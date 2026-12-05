# Native Express authoring

Use text for explanations, progress updates, and answers. Use `applet` when the user can do something useful with the card. A code review with a note and two decisions is a good fit; an announcement of a completed build usually isn't. A click is user input, not permission to bypass tool approvals.

## Optional mode

The `applet` tool is available to standard agent profiles without a skill or mode, subject to the session's tool policy. It requires a compatible Desktop client attached to the owning session. Use `action=catalog` for authoring details and plain text in unsupported clients. The built-in `native-ui` skill is an optional reference.

Compose widgets with nested calls, for example:

```text
root = Card("Progress", [Text("Indexing"), Input("note", "Add a note"), Button("Refresh", "status.refresh", {"key":"refresh"})])
```

Arguments can be JSON values, calls, or lists of calls. An optional final object adds View properties such as `key`, `tone` or `field`. The same syntax works in `applet.express` and `ask.body.express`. It creates only native View data and uses the same document policy as typed JSON. Source is limited to 64 KiB and the tree uses the normal View depth and node limits. Use `action=catalog` for signatures.

The model can call `applet` with `{"express":"root = ReviewChange(\"Review patch\", \"src/ui.rs\", \"change42\")"}`. Add `wait: true` only when the next step actually depends on the answer. For a single named action use `GreetingButton(label,event,recipient)`. For other layouts request `{"action":"catalog"}` once, then send a `view`. The catalog request does not create an applet. Desktop renders the expanded applet nodes with GPUI. No JS process runs in the client.

## Measured cost

Using `js-tiktoken` 1.0.21 (`cl100k_base`), the complete applet definition returned by `tools:full` on two isolated daemons took **829 tokens before, 414 after** (compact `JSON.stringify` of the `name`, `description` and `input_schema` object). Its description alone went from 459 to 68. This is a one-definition comparison, not a per-turn billing or latency claim. Fetching `catalog` costs a tool round trip and its output tokens, so only fetch it when the concise signatures are insufficient. See the [offline argument benchmark](examples/token-comparison/README.md) for separate English/Japanese measurements against serialized native views.

## Order of work

1. **Compact discovery (this change).** Keep the available macro signatures and the text-versus-UI rule in the ordinary tool definition. Load the full view reference only for custom layouts. Macro names in the model hint and the parser come from one declaration in the existing `jcode-applet-types` package. Measure authoring arguments using a named tokenizer, not JSON byte length.
2. **Composable choices and forms (next).** Add stable IDs, a small layout vocabulary and bound inputs when there is a concrete workflow the two macros cannot express. Require a keyboard-operable control, stable focus on update and a typed action round trip. Benchmark against the equivalent explicit view before keeping new syntax. Do not add another spelling of the built-in `ask` flow without a distinct use case.
3. **External A2UI interoperability (later).** Negotiate a versioned renderer catalog and validate create/update/delete plus returned actions against pinned upstream wire fixtures. Today this compiler targets Jcode applet documents, not arbitrary A2UI streams. Avoid a new transport until a real external producer needs it.

The [upstream inference formats](https://a2ui.org/concepts/inference-formats/) distinguish what a model writes from what a renderer consumes. [Upstream macros](https://a2ui.org/guides/macros/) expand on the producer side. These are the patterns reused here. [CopilotKit's examples](https://github.com/CopilotKit/generative-ui) illustrate several frontend choices; they are not dependencies or a native GPUI conformance suite.
