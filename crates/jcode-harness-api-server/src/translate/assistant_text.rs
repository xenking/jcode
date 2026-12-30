use jcode_harness_api::{ApiEvent, ServerFrame};
use jcode_session_types::assistant_text::AssistantTextFrame;
use std::collections::HashMap;

#[derive(Debug, Default)]
pub(super) struct AssistantTextProjection(HashMap<String, usize>);

impl AssistantTextProjection {
    pub(super) fn reset(&mut self) {
        self.0.clear();
    }

    pub(super) fn project(
        &mut self,
        session_id: &str,
        delta: Option<&str>,
        frames: Vec<AssistantTextFrame>,
    ) -> Vec<ServerFrame> {
        let mut out = Vec::new();
        for frame in frames {
            let replace = |id: String, text| {
                ServerFrame::event(ApiEvent::TextReplace {
                    session_id: session_id.into(),
                    text,
                    message_id: Some(id),
                })
            };
            match frame {
                AssistantTextFrame::Append { message_id, offset } => {
                    let Some(text) = delta else { continue };
                    let delivered = self.0.entry(message_id.clone()).or_default();
                    // A reattachment may have missed the prefix. Publishing
                    // this delta would either corrupt it or create a tail-only
                    // duplicate. Wait for the exact block at completion.
                    if offset != *delivered {
                        continue;
                    }
                    *delivered += text.len();
                    out.push(ServerFrame::event(ApiEvent::TextDelta {
                        session_id: session_id.into(),
                        text: text.into(),
                        message_id: Some(message_id),
                    }));
                }
                AssistantTextFrame::Replace { message_id, text } => {
                    if text.is_empty() {
                        self.0.remove(&message_id);
                    } else {
                        self.0.insert(message_id.clone(), text.len());
                    }
                    out.push(replace(message_id, text));
                }
                AssistantTextFrame::Complete { message_id, text } => {
                    if self.0.remove(&message_id) != Some(text.len()) {
                        out.push(replace(message_id.clone(), text));
                    }
                    out.push(ServerFrame::event(ApiEvent::TextDone {
                        session_id: session_id.into(),
                        message_id: Some(message_id),
                    }));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_prefix_recovers_a_skipped_tail_once_then_uses_byte_offsets() {
        let mut projection = AssistantTextProjection::default();
        let prefix = "first \u{732b}";
        let append = |offset| {
            vec![AssistantTextFrame::Append {
                message_id: "m".into(),
                offset,
            }]
        };
        assert!(
            projection
                .project("s", Some("\u{732b}"), append(6))
                .is_empty()
        );
        let restored = projection.project(
            "s",
            None,
            vec![AssistantTextFrame::Replace {
                message_id: "m".into(),
                text: prefix.into(),
            }],
        );
        assert!(matches!(&restored[0].event, ApiEvent::TextReplace {text, ..} if text == prefix));
        assert!(
            projection
                .project("s", Some("\u{732b}"), append(6))
                .is_empty()
        );
        let next = projection.project("s", Some(" next"), append(prefix.len()));
        assert!(matches!(&next[0].event, ApiEvent::TextDelta {text, ..} if text == " next"));
        let done = projection.project(
            "s",
            None,
            vec![AssistantTextFrame::Complete {
                message_id: "m".into(),
                text: format!("{prefix} next"),
            }],
        );
        assert_eq!(done.len(), 1);
        assert!(matches!(&done[0].event, ApiEvent::TextDone { .. }));
    }
}
