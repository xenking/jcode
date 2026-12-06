Delegate parallel work. By default, skip standalone review, audit, critique, verification, and research-only scouting.

Assign work in todo lanes. A missing lane is seeded from `prompt` or `label`.

Workers need a `spawn` grant to delegate. Grants only narrow downstream. Drain children with `await_members` before reporting to your parent.

Track progress with `list` or `plan_status`. `summary` reads tool calls without waking workers.
