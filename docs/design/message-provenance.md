# Message Provenance and Verifiable User Decisions

> **Status: exploratory, not safe to deploy.** The original HMAC minting prototype has been removed. Decision minting and verification are unavailable until the target design exists.
>
> **Target design.** An agent proposes a frozen list of typed operations, including GitLab instance, project, MR IID, source HEAD, target branch, and relevant options. Desktop renders the exact list and signs only its digest after an explicit approval click. A Desktop-held Ed25519 private key should be protected by a macOS Keychain access control bound to the Desktop application, while other processes receive only a pinned public key. An executor must verify the signature, audience, expiry and exact operation at the side effect, check the source SHA and use a durable per-operation replay ledger. Agents may relay a decision ID but cannot supply its authorized scope at mint time. TUI-only approval is unsupported until an equivalent trusted LocalAuthentication path exists.
>
> **Limitations.** The Keychain access control and trusted approval UI have not been implemented or verified. Accessibility automation that can click a Desktop approval card and a compromised Desktop binary remain risks. A file key readable by the same OS user is not isolation from an agent and is not sufficient for the stated guarantee. Caller-supplied provenance and client names are best-effort display metadata only, never evidence of authority. Legacy transcript entries have unknown origin.

## Goal

A message attributed to the human operator (Vlad) must only ever originate from the human operator. Automation (`review-hub`, schedulers, swarm coordinators, hooks) must talk to sessions through an explicit typed API, agents must address each other visibly, and human approvals (go / no-go / approve / deny) must be mechanically verifiable across sessions and separate processes without re-asking.

## 1. Reality Map at Starting Core Revision e48e816

This inventory predates the move to origin/master 6bfd4d10e and must be rechecked before it is treated as current path:line evidence.

Every non-human injection path currently lands in `StoredMessage` with `role: Role::User` (`crates/jcode-session-types/src/lib.rs:454-497`). `StoredMessage` has only `display_role: Option<StoredDisplayRole>` (`JarvisUser | System | BackgroundTask | FileActivity`) and no provenance or sender identity. `StoredMessage::to_message()` (`crates/jcode-session-types/src/lib.rs:514-548`) and `images::provider_message()` (`crates/jcode-base/src/session/images.rs:304-308`) drop `display_role` entirely, so the model sees every injected prompt as a raw `role: "user"` message.

| Source | Entrypoint (`path:line`) | Stored in Transcript | Desktop UI Rendering | Model Sees (`role: "user"`) | Indistinguishable from Vlad? |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `review-hub` prompt | `review-hub-rs/src/jcode.rs:280,388-395,537` -> `jcode-harness-api-server/src/translate/request.rs:550-569` -> `connection_loop.rs:725-822` -> `turn_execution.rs:288-295` | `Role::User`, `display_role: None` | Rendered as `Item::User` (`panel.rs:3970,4615`) | Raw `role: "user"` text | **Yes (transcript, UI, model)** |
| External `jcode api` / SDK `send_message`, `queue_prompt`, `soft_interrupt` | `turn_requests.rs:103-290,337-440`, `connection_loop.rs:725-822` | `Role::User`, `display_role: None` | `PeerUserMessage` renders as `Item::User` (`panel.rs:4615`) | Raw `role: "user"` text | **Yes (transcript, UI, model)** |
| Swarm DM / channel / broadcast | `client_comm_message.rs:560-715` -> `live_turn.rs:245` or `SoftInterruptSource::System` | `Role::User`, `display_role: Some(System)` (plus text prefix `"DM from <name>: ..."`) | Live `ApiEvent::AgentMessage` renders card (`panel_agent_message.rs:65`), but history drops `role == "system"` (`panel.rs:4066`) and only recovers DMs via string-prefix parsing on `role == "user"` (`panel_agent_message.rs:9-40`) | Raw `role: "user"` with prose prefix | **Model: yes (prose prefix only); History: dropped or fragile regex** |
| Background task / stall / swarm await / worker report | `background_tasks.rs:180-435` -> `live_turn.rs:245` or `SoftInterruptSource::BackgroundTask` -> `interrupts.rs:517-521` | `Role::User`, `display_role: Some(System \| BackgroundTask)` | Dropped in history (`panel.rs:4066`) | Raw `role: "user"` text | **Model: yes; Transcript: tagged by `display_role`** |
| Scheduled wakeups / `NotifySession` / ambient runner | `session_notifications.rs:24-132`, `ambient_runner.rs:502-609`, `channel.rs:267,476,736` | `Role::User`, `display_role: Some(System)` | Dropped in history (`panel.rs:4066`) | Raw `role: "user"` text | **Model: yes; Transcript: tagged by `display_role`** |
| System reminders, reload recovery, swarm alerts | `turn_execution.rs:163-201,350-354,486-541` | `Role::User`, `display_role: Some(System)` or `<system-reminder>` prefix | Hidden via `is_internal_system_reminder` (`render.rs:664-675`) | Raw `role: "user"` text | **Model: relies on XML tag** |
| File activity notices | `file_activity.rs:241,273` -> `SoftInterruptSource::FileActivity` | `Role::User`, `display_role: Some(FileActivity)` | Dropped in history (`panel.rs:4066`) | Raw `role: "user"` text | **Model: yes** |
| Legacy todo auto-pokes | `tui/app/remote.rs:1160-1163`, `session/render.rs:664-675` | `Role::User`, `display_role: None` | Filtered only by string prefix heuristic `is_auto_poke_user_message` | Raw `role: "user"` text | **Yes (without prefix heuristic)** |
| Human composer (Desktop / TUI / iOS) | Desktop: `jcode-desktop-harness/src/harness.rs:1487,4210,4475` (`client_name = "jcode-desktop-*"`); TUI: `jcode-tui/src/tui/backend.rs:751,1374` (`client_name = "jcode-tui"`) | `Role::User`, `display_role: None` | Rendered as `Item::User` | Raw `role: "user"` text | Genuine human input |

Secondary symptom in `review-hub`: `review-hub-rs/src/jcode_runtime.rs:152-177` scans `~/.jcode/sessions/*.json` for Vlad's typed commands by filtering out `display_role` values `system`, `background_task`, and `file_activity`. Because `review-hub`'s own `queue_prompt` messages have `display_role: None`, they look identical to Vlad's typing there too.

## 2. Data shapes and boundary

- `MessageProvenance` carries kind (human, agent, automation, system) and sender ID and label. It is display metadata. Socket clients can forge their names and supplied metadata. Legacy messages have unknown provenance.
- A proposed decision carries a unique proposal ID, origin session, audience, expiry and a finite list of typed operations. A merge operation includes GitLab instance, project, MR IID, source HEAD SHA, target branch and effect-changing options. Its digest covers the exact list shown to the operator.
- A `UserDecision` carries the frozen proposal, approval-event ID, issuer/key ID, timestamp and Ed25519 signature. IDs are lookup hints, not authority. There is currently no implementation of this record.

## 3. Decision flow

The agent proposes, but cannot approve. Desktop renders the frozen list and signs only after explicit approval. The private key belongs in macOS Keychain with an app-bound access control. Other processes get only a pinned public key. An executor verifies the signature, audience, expiry and exact operation before the side effect, uses GitLab's source SHA precondition, and maintains a durable per-operation replay ledger. Offline verification proves authenticity, not current revocation status. TUI approval is unsupported until an equivalent trusted LocalAuthentication path exists.

The Desktop key isolation and trusted card have not been implemented. Accessibility automation that clicks the card and a compromised Desktop binary remain risks. A file key readable by the same OS user is not an adequate boundary. The original socket-minted HMAC prototype was removed because it trusted spoofable client names, signed caller-selected scope, and gave verification processes the signing key. The current base has no decision mint or verify API.

## 4. Verification still required

Exercise real session delivery and reload for each provenance path. Prove Desktop shows sender labels in live and historical transcripts. For decisions, test altered proposals, forged signatures, wrong operations, changed HEAD, expiry, replay after restart and direct executor bypass. Confirm a forwarded valid decision works without a second prompt. No such decision path is implemented yet.
