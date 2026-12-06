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

The drive checks spawn and list responses, the worktree's branch and base, and where files land. Both workers receive configured tool hooks. Only the reader's system prompt forbids changing the checkout. The reader can read, search, run a Bash pipeline and inspect swarm status. File tools refuse changes inside the checkout, but write, edit and patch a scratch report. The drive exec-restarts only the private daemon. Reads survive, the reader is still refused a checkout write, and the worktree keeps its uncommitted file. The reader updates its assigned todo and sends a message and a completion report to its spawner. The root receives one aggregate.

## Ready workers

Launch with `--nested-swarm` and run `drive --evidence "$E" ready-worker` to check explicit wake, notify and interrupt against a ready descendant. The drive exec-reloads the daemon and checks that the same leaf stays listed and handles both wake and resume.

In a separate run, launch with `--cold-workers` and run the same drive to check a direct wake and wake broadcast after two ready workers unload from memory. Both calls must return without parking for approval, and each intended worker must complete a turn on its original transcript.
