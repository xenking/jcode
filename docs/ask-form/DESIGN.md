# Interactive ask bodies

- A field is an existing `Input`, `Toggle`, or `Select` node. Its `bind` is the stable field ID. Form metadata holds the label, default and required flag, plus length or number bounds.
- An answer is a field-ID map of strings, string lists, numbers or booleans. Missing optional fields are omitted. An explicit decline has no answer map.
- `Input` covers text, multiline and number. `Select` renders single or multiple choice pills, or a dropdown for long lists. `Toggle` returns a boolean.
- Compile native Express or typed View into the same node tree. Derive fields from that tree, not a second model-facing schema. Reject duplicate IDs, invalid defaults and executable actions.
- Plain questions remain valid. Their positional choices, Other text and attachments are adapted at the compatibility boundary and commit under the same revision check.
- Ordinary asks use either questions or a form body. Presentation-only bodies can accompany questions. Approval context fields are optional and never supply, change, or gate permission choices. The requester can observe their receipt through `wait` without changing the approval's lifetime.
- The daemon validates against the current snapshot before closing. Invalid submit returns a field-specific error and leaves the card open. Revisions and closes still use the existing ordered stream.
- A layout update retains drafts for unchanged field definitions. Changed or removed fields reset with an explicit notice. Never submit the previous revision or silently retry it.
- Desktop binds the existing applet renderer to request-local draft values and owns Submit and Discard. No arbitrary applet actions or nested card chrome.
- TUI lists the same named fields and accepts a JSON object in its existing text editor. It sends through the same revision and validation path, with errors available for retry.
- Teach authored decision forms in the system `ask` tool. Keep general applet mounting and its lifecycle opt-in via the native-ui skill.
- A reference form design contributes named typed fields, layout independent of answers, prefill, validation and a terminal fallback. Keep native View instead of HTML and omit hidden values, timeout submit, swipe decks and mandatory review tabs. They add another renderer, implicit answers, or unnecessary UI to a decision.
