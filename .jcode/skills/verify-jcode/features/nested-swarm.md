# Nested swarm grants across restart

Run with the selfdev executable under verification:

```bash
justrust build --target-dir "$PWD/target/verify-jcode" --profile selfdev -p jcode --bin jcode
V=.jcode/skills/verify-jcode/scripts/verify-jcode
E=/absolute/path/to/new-evidence-dir
"$V" launch --nested-swarm --binary "$PWD/target/verify-jcode/selfdev/jcode" --evidence "$E"
"$V" drive --evidence "$E" nested-swarm
"$V" cleanup --evidence "$E"
```

The fixture gives the private root a depth of two and a local bare Git origin whose default branch differs from the coordinator's branch. The root uses `swarm spawn` to give a `shared` orchestrator depth one, two descendant slots, a tool allowlist, and both skill fixtures. The orchestrator writes to the root checkout, spawns a `worktree` writer and a `read-only` reader, lists both workspaces, and starts a real background `await_members`.

The drive checks the spawn and list responses, the worktree's branch and base, and where the files actually land. Both leaves read successfully and the read-only leaf's write is refused. The drive exec-restarts only the private daemon. Both leaves resume with their reads intact, the read-only leaf is still refused a new write, and the worktree keeps its uncommitted file. The orchestrator receives both results through the normal completion routes. Its final answer reaches the root as one automatic report, without an explicit message to the root. The drive retains the provider requests, checkout evidence, reload trace, rosters, frames, and cleanup result.

## Ready workers

Launch with `--nested-swarm` and run `drive --evidence "$E" ready-worker` to check explicit wake, notify and interrupt against a ready descendant. The drive exec-reloads the daemon and checks that the same leaf stays listed and handles both wake and resume.

In a separate run, launch with `--cold-workers` and run the same drive to check a direct wake and wake broadcast after two ready workers unload from memory. Both calls must return without parking for approval, and each intended worker must complete a turn on its original transcript.

## Read-only checkout

The `nested-swarm` drive checks that both leaves receive tool hooks but only the reader gets the checkout restriction in its system prompt. The reader runs a normal Bash pipeline, updates its assigned todo and messages its spawner. Its file tools refuse checkout writes, including after reload, but can write, edit and patch a scratch report.
