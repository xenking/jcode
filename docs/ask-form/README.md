# Native forms in `ask`

Use the system `ask` tool for an answer you need from the user. It already contains the form authoring contract, so no skill needs to be active. Use `/native-ui` and `applet` to mount other UI with its own lifetime and actions.

```json
{
  "intent": "Configure a preview",
  "body": {
    "express": "root = Form([{\"type\":\"input\",\"bind\":\"name\",\"field\":{\"label\":\"Preview name\",\"required\":true}}])"
  }
}
```

`Form` wraps a JSON array of native View nodes in a vertical stack. For custom layouts, use `body.view` and compose the same nodes with stacks, grids, text, and other presentation. An ask body cannot dispatch applet actions. For an ordinary choice card, keep `questions` and use the body for read-only context.

| View widget | Field mode | Answer value |
| --- | --- | --- |
| `input` | Default, optionally `multiline: true` on the node | String |
| `input` | `number` | JSON number |
| `toggle` | Default | Boolean, including `false` |
| `select` | Default or `dropdown` | One offered `value` string |
| `select` | `multiple` | Array of offered `value` strings |

Set `bind` to a unique, stable field ID. Set `field.label`, and optionally `field.default`, `field.required`, `min`/`max` for numbers, or `min_length`/`max_length` for text. Options are `{ "label": "…", "value": "…" }` objects. Required means a value must be present. It does not mean a toggle must be on. Defaults prefill the editor, not the daemon. A missing optional field has no answer. A submitted empty object and a decline are different outcomes.

An answer includes the shown `revision` and `fields`, for example `{"revision":0,"fields":{"name":"Preview"}}`. The daemon checks the revision first, then the fields. `ask_field_invalid` names the field, and `ask_revision_changed` asks the client to show the current snapshot. Neither failure closes the card. `ask` or `wait` returns the typed object to the model. Plain questions return the same named values using `question_1`, `question_2`, and so on, with their original notes and attachments preserved.

Desktop keeps values and editor focus when a field's definition stays the same. Changing a field's label, kind, constraints, options, or default makes it a different definition. Changed and removed answers clear with a notice. Terminal users can edit or paste a JSON object against the field list. The terminal keeps that text on revision changes and asks the user to review it before submitting.

Approval arguments and permission controls are outside the body. Approval context widgets are optional. A context value is never a permission answer and is never passed as a tool argument. In the terminal, `f` opens the context editor and Enter saves the context without answering the permission question. After adding optional context fields through `update`, the requesting session can use `wait` to read the submitted values. That observer cannot cancel the underlying approval by stopping its own wait. Context-only changes do not discard an existing permission choice, but submitting that choice still requires the current revision.
