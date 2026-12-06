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

The fixture gives the private root a depth of two and creates three disposable Git worktrees. The root uses the real `swarm spawn` tool to give its orchestrator depth one, two descendant slots, a tool allowlist, and the `poteto-mode` and `swarm` skill fixtures. Check both skill bodies in the orchestrator's first inference. The orchestrator spawns two leaves with narrower tool access and starts a real background `await_members`.

Both leaves complete a read before the loopback model holds their responses. The drive exec-restarts only the private daemon. Each leaf must resume with its read result intact and without `swarm` in its tool catalog. Then the model releases both leaves, the recovered await delivers their results to the orchestrator, and the root receives one combined report. Compare the saved before and after rosters for identical session IDs, parent edges, and grants. The drive retains the provider requests, reload trace, rosters, frames, and cleanup result.

## Ready workers

Launch with `--nested-swarm` and run `drive --evidence "$E" ready-worker` to check explicit wake, notify and interrupt against a ready descendant. The drive exec-reloads the daemon and checks that the same leaf stays listed and handles both wake and resume.

In a separate run, launch with `--cold-workers` and run the same drive to check a direct wake and wake broadcast after two ready workers unload from memory. Both calls must return without parking for approval, and each intended worker must complete a turn on its original transcript.
