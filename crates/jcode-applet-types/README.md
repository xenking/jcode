# Native Express authoring

Use text for explanations, progress updates, and answers. Use `applet` when the user can do something useful with the card. A code review with a note and two decisions is a good fit; an announcement of a completed build usually isn't. A click is user input, not permission to bypass tool approvals.

## Tool access

The `applet` tool is available to standard agent profiles without a skill or mode, subject to the session's tool policy. It requires a compatible Desktop client attached to the owning session. Use `action=catalog` for authoring details and plain text in unsupported clients. The built-in `native-ui` skill is an optional reference.

Compose widgets with nested calls, for example:

```text
root = Card("Progress", [Text("Indexing"), Input("note", "Add a note"), Button("Refresh", "status.refresh", {"key":"refresh"})])
```

Arguments can be JSON values, calls, or lists of calls. An optional final object adds View properties such as `key`, `tone` or `field`. The same syntax works in `applet.express` and `ask.body.express`. It creates only native View data and uses the same document policy as typed JSON. Source is limited to 64 KiB and the tree uses the normal View depth and node limits. Use `action=catalog` for signatures.

The catalog call does not create an applet. Use it to look up constructors or typed View properties, then supply either `express` or `view`. Omit `action` to mount. Legacy calls such as `ReviewChange("Review patch", "src/ui.rs", "change42")` still work. Use `wait: true` only when the next step needs the owner's answer. A waiting tool stays in the current turn and can be stopped by the owner. The default wait is one hour. Use `timeout_seconds` for a shorter wait.

## Measured cost

With `js-tiktoken` 1.0.21 (`cl100k_base`), the first OpenAI-compatible request's serialized tool catalog grew by 204 tokens when `applet` became available. The syntax reference is fetched on demand. For the same three mount calls and equivalent View data, typed JSON used 92, 86, and 82 tokens, while Express used 68, 70, and 65. These are serialized token counts, not billing or latency. See the [offline argument benchmark](examples/token-comparison/README.md) to reproduce the counts.

Express produces Jcode View data rendered by GPUI. It is not a general A2UI runtime or wire protocol.

The [upstream inference formats](https://a2ui.org/concepts/inference-formats/) distinguish what a model writes from what a renderer consumes. [Upstream macros](https://a2ui.org/guides/macros/) expand on the producer side. These are the patterns reused here. [CopilotKit's examples](https://github.com/CopilotKit/generative-ui) illustrate several frontend choices; they are not dependencies or a native GPUI conformance suite.
