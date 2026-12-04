# Paired Harness multiplexing
1. A tab carries its own attachment, request IDs, history and live events. The Desktop state link syncs layout. Discovery and accounts use short-lived calls.
2. At limit four, the isolated WORK build attached four of 17 tabs and refused layout sync and session creation. Raising the ceiling retains that failure mode.
3. Multiplex instead of detaching idle tabs: inactive tabs still need their own session events, and the state link cannot replace them.
4. Desktop shares one authenticated WebSocket per paired origin and credential across tabs, machine state, and short-lived requests.
5. The gateway counts physical sockets. A separate per-socket logical-channel bound protects bridge resources.
6. `/harness/v1` keeps its legacy text protocol unless the gateway echoes the client's mux upgrade header.
7. Binary Open, Data and Close frames tag chunks with a channel ID. The existing bridge reads each independent stream as NDJSON.
8. Reuse scoped-token checks, revocation, keepalive and account masking. Bound queues and isolate slow or closed logical streams.
9. After transport loss, existing clients reopen logical streams on one new socket. A capacity refusal on a tab is not a machine disconnect.

# Positioned pasted text

## Data shape

A prompt is authored text with attachment anchors and a typed attachment list, as with existing image markers and file attachments. Extend `Attachment::PastedText` and `StoredAttachment::PastedText` with an optional numbered anchor. `[#paste 1]` is an editor/wire key, not an instruction or the pasted bytes. Old payloads have no anchor. The SDK and daemon keep raw UTF-8 bytes in the typed item; no sentinel gets interpreted without its matching typed item. The daemon stores the compact prompt for history while substituting a named, closed verbatim block at each anchor for the model. Unpositioned attachments retain append semantics. Older daemons already recognize the `pasted_text` variant and ignore its extra field, so they still receive all pasted bytes, albeit appended.

The Desktop transcript retains a user prompt's typed paste items alongside the prompt string, rather than flattening them into Markdown at materialization. At render, use the existing prompt chip pattern for buttons and a scrollable monospace disclosure for raw bytes. Restoring a draft or an edited queue item restores the chip at its anchor. Short text keeps the existing inline path. Collapse uses more than 10 lines or 1,000 UTF-16 units, matching the existing Desktop and OMP thresholds. An ordinary chip click previews, and a distinct action converts the attachment to editable text.

## Evidence at the pinned base

- Desktop `input/submit.rs:119` routes clipboard text to `try_attach_pasted_text`. `input/session.rs:807` already creates atomic draft chips. Earlier fixes `14828321` (November 18, 2026) and `bf342810` (November 24, 2026) address how text enters the composer, not what is sent.
- The first wrong step on normal send is Desktop `input.rs:362`: `dispatch_submission` substitutes the exact pasted bytes for the chip in wire `content`. The queue editor repeats the flattening at `input/session.rs:290`. The image branch of the same dispatch retains a marker and sends the payload separately. A normal Desktop text paste never reaches the daemon's existing `pasted_text` attachment handling.
- The daemon prepares recognized attachments in `jcode-app-core/src/attachment.rs:178` and `:201`. Before this change it appends legacy paste text to `content`; `agent/turn/turn_execution.rs:541` emits the resulting provider `Text`. Separate display content and typed attachments already exist in `MessageAttachments` and SDK history. Desktop `panel/history/panel_history_items.rs:84` only uses attachment presence to classify the user item and drops the typed attachment list. `panel/composer/panel_prompt.rs:319` passes the user's text to the general Markdown renderer.
- Jcode TUI `tui/app/input.rs:1349` has a paste placeholder and already generates unpositioned `pasted_text` attachments for supported remote sends. Its transcript already summarizes typed attachments instead of rendering their contents.

## OMP and storage

Local OMP source snapshot at `omp1930-delivery.2N2lb1CT/memory-port/pristine-memory`: `ui/composer/attachments.ts:96` sets the threshold. `expandAtoms` replaces editor atoms on submit. `modes/controllers/input-controller.ts:2988` stages a chip by default, optionally offering a wrapped block, session-local `local://paste-N.md`, or editable raw text for larger input. Use its threshold, atomic chip, explicit raw conversion, wrapped model presentation, and session-local large-paste backing. Do not copy the interruption menu or its default submit-time flattening. For oversized content, keep Jcode's existing 64 KiB inline cutoff and session-owned attachment file with the existing bounded `read` tool. The Code Mode design in `docs/codemode/DESIGN.md` defines private immutable session artifacts and bounded reads. This feature follows the same ownership and read boundary without making user input look like a tool result. It retains the attachment write path and existing file `read` for now; `read_result` is for registry results. Neither path depends on the Desktop filesystem.

Use a dynamically sized Markdown fence exceeding any run of backticks in the clipboard payload, and place byte count and a conservative detected kind in the header. The model path preserves each raw payload exactly between framing newlines. Keep provider `ContentBlock` unchanged. The typed wire and session item are the source of truth for presentation; formatting is a provider projection, not a reconstruction from delimiters. A new ordered `ContentBlock` protocol was considered, but it would duplicate the attachment path, require provider-wide changes, and make older-client loss more likely.
