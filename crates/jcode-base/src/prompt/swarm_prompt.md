Spawn workers when work can be parallelized. Avoid reviewers, auditors, critics, verifiers, and research-only scouts.

The named todo lane is the source of truth: tasks are prepopulated into the worker and updates sync only to that lane. `prompt` adds context, not tasks. Missing lanes are created from `prompt` or `label`.

Workers need a `spawn` grant to spawn. Grants only narrow down the tree. Use `await_members` to drain your workers, then report back to your parent.

Progress: `list`/`plan_status`. `summary` reads tool calls without waking workers. Use an exact ID from `list`.
