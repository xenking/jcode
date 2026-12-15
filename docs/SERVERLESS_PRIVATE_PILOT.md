# Private serverless pilot on ai-core

The pilot runs under `jcode-pilot`. Do not use the shared daemon's binaries,
units, credentials, sockets, or storage. This is a single-operator pilot, not a
public sandbox service. See [elastic Linux sandbox](elastic-linux-sandbox.md)
for the limits of its workspaces.

| Interface | Address | Access |
| --- | --- | --- |
| Gateway client listener | `127.0.0.1:28789` | Tailnet TLS through Tailscale Serve on `10443` |
| Gateway operator listener | `127.0.0.1:28788` | ai-core loopback or owner SSH tunnel, with an admin token |
| Auth proxy | `127.0.0.1:28787` | Gateway only |
| Sandbox runtime | `/run/user/<pilot-uid>/docker.sock` | Pilot service UID only |

Do not use Funnel. ai-core already has separate Serve and Funnel routes. Keep
them intact. Never use `tailscale serve reset` to roll back the pilot.

## Build

Use a full commit SHA that has landed on the fork's `master`. Build on ai-core
using its `rust:1-trixie` toolchain container. Work in a separate source,
registry, target, and release directory. Copy the existing registry cache
without writing to it.

```sh
SHA=$(git rev-parse HEAD)
git merge-base --is-ancestor "$SHA" origin/master
git archive "$SHA" | ssh ai-core "set -eu; umask 077; \
  mkdir -p /opt/jcode-pilot-build/src/$SHA; \
  tar -xf - -C /opt/jcode-pilot-build/src/$SHA"
ssh ai-core bash -s -- "$SHA" <<'SH'
set -euo pipefail
sha=$1
base=/opt/jcode-pilot-build
mkdir -p "$base/target" "$base/registry"
cp -an /opt/jcode-build/cargo-registry/. "$base/registry/"
docker run --rm --name jcode-pilot-build --memory 12g --cpus 4 \
  -v "$base/src/$sha":/work -v "$base/target":/work/target \
  -v "$base/registry":/usr/local/cargo/registry -w /work \
  -e JCODE_BUILD_GIT_HASH="$sha" -e CARGO_BUILD_JOBS=4 \
  -e CARGO_NET_GIT_FETCH_WITH_CLI=true rust:1-trixie \
  sh -ec 'apt-get update -qq && apt-get install -y -qq protobuf-compiler cmake clang libssl-dev pkg-config libasound2-dev libdbus-1-dev &&
    cargo build --locked --release -p jcode -p jcode-serverless -p jcode-serverless-tui --bin jcode --bin jcode-auth-proxy --bin jcode-serverless-tui'
prefix=/opt/jcode-pilot/releases/$sha
install -d "$prefix/bin" "$prefix/scripts"
install -m 755 "$base/target/release/"{jcode,jcode-auth-proxy,jcode-serverless-tui} "$prefix/bin/"
install -m 755 "$base/src/$sha/scripts/"{elastic_sandbox_relay.py,elastic-sandbox-worker} "$prefix/scripts/"
"$prefix/bin/jcode" --version
sha256sum "$prefix/bin/"{jcode,jcode-auth-proxy,jcode-serverless-tui}
SH
```

## Configure

1. Create the system user with subordinate IDs. Do not add it to the `docker`
   group. Create separate state directories and root-owned config.

   ```sh
   useradd --system --add-subids-for-system --user-group --no-create-home \
     --home-dir /var/lib/jcode-pilot --shell /usr/sbin/nologin jcode-pilot
   install -d -m 0750 -o root -g jcode-pilot /var/lib/jcode-pilot
   install -d -m 0700 -o jcode-pilot -g jcode-pilot \
     /var/lib/jcode-pilot/{gateway,vault,docker}
   install -d -m 0700 /etc/jcode-pilot/relay
   ```

   ai-core is an unprivileged LXC with outer UID and GID maps `0 100000
   65536`. Its default sub-ID allocator gave the pilot unmapped IDs. Check
   `/proc/self/{uid_map,gid_map}`, the real user and group IDs, and existing
   sub-ID assignments before changing the pilot's range. On this instance the
   free mapped range is `20000:40000`. Replace only the pilot's entries:

   ```sh
   usermod --del-subuids 165536-231071 --del-subgids 165536-231071 \
     --add-subuids 20000-59999 --add-subgids 20000-59999 jcode-pilot
   ```

2. Set the following in root-owned mode-0600 files. Generate independent random
   secrets for the signing and admin tokens. Do not enter secrets as arguments
   or echo them into receipts. Get account IDs from successful `jcode-cloud`
   `/me` responses, not from emails or client input. Do not add the old static
   account ID if the pilot uses the stable D1-issued ID. Read the actual
   tailnet name on ai-core and keep it in local configuration:

   ```sh
   PILOT_TAILNET_NAME=$(tailscale status --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["Self"]["DNSName"].rstrip("."))')
   PILOT_URL="https://$PILOT_TAILNET_NAME:10443"
   ```

   | File | Settings |
   | --- | --- |
   | `common.env` | `JCODE_PROXY_SIGNING_KEY` |
   | `gateway.env` | `JCODE_API_BASE=https://<tailnet-name>:9443/v1`, `JCODE_SERVERLESS_ALLOWED_ACCOUNT_IDS`, `JCODE_ADMIN_TOKEN`, `JCODE_SERVERLESS_ONBOARDING=off` |
   | `relay.env` | `JCODE_SERVERLESS_URL=<PILOT_URL>`, `JCODE_SANDBOX_IMAGE=jcode-elastic-worker:pilot-<sha>`, `DOCKER_HOST=unix:///run/user/<pilot-uid>/docker.sock` |
   | `relay/<session>.env` | `JCODE_TENANT_GRANT` for the admitted tenant, from gateway `/v1/auth/exchange` |

3. Give the gateway and relay a private hosts file. Do not edit the host's DNS.
   On ai-core, public DNS for its tailnet name can resolve to the Funnel rather
   than the tailnet listener.

   ```sh
   install -m 0644 /etc/hosts /etc/jcode-pilot/hosts
   printf '%s %s\n' "$(tailscale ip -4)" "$PILOT_TAILNET_NAME" >> /etc/jcode-pilot/hosts
   ```

4. Install the gateway, auth and relay units from `packaging/serverless-pilot/`
   into `/etc/systemd/system/`. Point `/opt/jcode-pilot/current` at the built
   release. Run `systemd-analyze verify /etc/systemd/system/jcode-pilot*.service`,
   then `systemctl daemon-reload`. Start `jcode-pilot-gateway.service`. The
   gateway starts `jcode-pilot-auth.service`. Confirm both listeners and the
   auth proxy bind only to loopback.

   ```sh
   install -m 0644 packaging/serverless-pilot/jcode-pilot-{gateway,auth,relay@}.service /etc/systemd/system/
   ln -s "/opt/jcode-pilot/releases/$SHA" /opt/jcode-pilot/current
   systemd-analyze verify /etc/systemd/system/jcode-pilot-{gateway,auth,relay@}.service
   systemctl daemon-reload
   systemctl enable --now jcode-pilot-gateway.service
   curl -fsS http://127.0.0.1:28789/health
   ```

5. Install the Docker unit in the pilot's user manager. Delegate cgroups only
   to that user, not every user on ai-core. From the source directory on ai-core:

   ```sh
   uid=$(id -u jcode-pilot)
   units=packaging/serverless-pilot
   user_units=/var/lib/jcode-pilot/.config/systemd/user
   install -d -m 0700 -o jcode-pilot -g jcode-pilot "$user_units"
   install -m 0644 "$units/jcode-pilot-docker.service" "$user_units/"
   install -D -m 0644 "$units/docker-user-delegate.conf" \
     "/etc/systemd/system/user@$uid.service.d/jcode-pilot.conf"
   systemctl daemon-reload
   loginctl enable-linger jcode-pilot
   systemctl start "user@$uid.service"
   runuser -u jcode-pilot -- env XDG_RUNTIME_DIR="/run/user/$uid" systemctl --user daemon-reload
   runuser -u jcode-pilot -- env XDG_RUNTIME_DIR="/run/user/$uid" systemctl --user enable --now jcode-pilot-docker.service
   ```

6. Build from the installed Linux binary and load the result into the pilot's
   offline RootlessKit engine. The guest UID `32760` fits its sub-ID map.

   ```sh
   uid=$(id -u jcode-pilot)
   image=jcode-elastic-worker:pilot-$SHA
   JCODE_SANDBOX_UID=32760 JCODE_SANDBOX_IMAGE="$image" \
     python3 scripts/build-elastic-sandbox-image /opt/jcode-pilot/current/bin/jcode
   docker save "$image" | runuser -u jcode-pilot -- docker -H "unix:///run/user/$uid/docker.sock" load
   ```

   Give the template `jcode-pilot-relay@.service` a per-session grant only when
   you need `elastic-linux`. Restart the relay with a fresh grant after a
   gateway restart. Do not replace a live workspace volume.

7. Check `tailscale serve status` before changing the route. If `10443` is free,
   run `tailscale serve --bg --https=10443 http://127.0.0.1:28789`. Confirm it
   says **tailnet only**. Keep the existing ACLs and Funnel paths intact.

## Accept from the Mac

1. Use an isolated `HOME`, `JCODE_HOME`, `TMPDIR`, and `--socket`. Set
   `JCODE_TEST_SESSION=1` for the smoke. Keep only the selected owner OAuth
   account in that home and the pilot D1 account key in `JCODE_API_KEY`.
2. Set `PILOT_URL` to the tailnet TLS URL from the previous section. Run
   `jcode --no-update --serverless --serverless-url "$PILOT_URL" --socket "$JCODE_HOME/pilot.sock" --provider openai run --ndjson '<ask read to recover a random file>'`.
   Require a successful `read`, streaming `text_delta`, and the same answer in
   the actual gateway transcript. A local fallback is not a pass.
3. Exchange an invalid key and a valid non-allowlisted key. Both must get 401.
   Exchange a replacement D1 key for the same owner account. Both issued keys
   must produce the same tenant ID. Confirm the new grant sees the original
   transcript after `systemctl restart jcode-pilot-gateway.service`.
4. Start the session's relay. Use `env` to switch to `elastic-linux`, then use a
   workspace tool to write a fresh random file under `/workspace`. Wait for the
   container to stop after idle and read the file in a fresh container. A
   Mac-worker read or a different volume is not a pass.
5. Verify `POST /v1/feedback/invite/<session>` returns `false` for a valid grant,
   and no `onboarding.json` or `onboarding.lock` appears. On the same tailnet
   URL, `/v1/admin/status` must get 404 even with the admin token.
6. On ai-core, load the admin token without putting it in a command argument.
   Run the installed dashboard with the admin address. Use the last prompt's
   unique prefix to identify the same session in the frame and admin snapshot.

   ```sh
   set -a
   . /etc/jcode-pilot/gateway.env
   set +a
   /opt/jcode-pilot/current/bin/jcode-serverless-tui --gateway http://127.0.0.1:28788 --dump 280x55
   ```

## Pilot acceptance on December 15, 2026 (UTC)

The Mac CLI, Linux gateway, auth proxy, dashboard, and sandbox worker use
fork commit `9977b3283f7f0f244753666748fe0d9151d19b8a`. The relay unit
uses the later socket-access fix; the binary and sandbox image are unchanged.

| Check | Observed result |
| --- | --- |
| Tailnet TLS and worker attachment | Mac health returned 200. A Mac `read` returned the random fixture through the gateway with 14 text deltas. |
| Account admission and admin split | Invalid and valid non-allowlisted keys both returned 401. The client listener returned 404 on `/v1/admin/status` even with the correct admin token. |
| Key reissue and restart | Two D1 keys for the same owner returned the same tenant. The replacement grant read identical transcript bytes before and after a gateway restart. |
| Vault and opt-out | The vault file mode was `0600` and contained only the selected OpenAI provider slot. The feedback invitation returned `false`. No onboarding files or admin onboarding rows were present. |
| Elastic Linux | A tool wrote the fixture in `/workspace`. The worker container stopped while idle. A new container read the same fixture from the same volume. |
| Operator dashboard | The admin snapshot identified `elastic-linux` for the same session. The `280x55` dashboard frame showed that session's last prompt prefix. |

The smoke imported only the selected login's current access token. To persist
refresh metadata, use a separately authorized pilot login. Do not share a
rotating refresh token with an unrelated daemon.

## Roll back

Take the pilot TLS route off first. Stop the active relay instance, then the
gateway, auth vault, and Docker runtime. Disable only pilot units.

```sh
tailscale serve --https=10443 off
systemctl stop 'jcode-pilot-relay@*.service'
systemctl disable --now jcode-pilot-gateway.service jcode-pilot-auth.service
uid=$(id -u jcode-pilot)
runuser -u jcode-pilot -- env XDG_RUNTIME_DIR="/run/user/$uid" systemctl --user disable --now jcode-pilot-docker.service
loginctl disable-linger jcode-pilot
```

Confirm old Serve/Funnel entries and shared services still match the preflight.
Use `unlink /opt/jcode-pilot/current`. When the owner approves deletion, remove
only the release directory with `rm -rI -- "/opt/jcode-pilot/releases/$SHA"`.
Preserve the private vault, tenant store, and workspace volumes for recovery.
Do not remove the shared daemon's builds or revoke its key.
