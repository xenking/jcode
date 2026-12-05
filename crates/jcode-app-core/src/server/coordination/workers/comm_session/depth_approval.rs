use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use crate::protocol::{AskKind, AskOption, AskQuestion};
use crate::tool::interactive::AskRequest;
use jcode_swarm_core::{GrantError, MAX_SWARM_DEPTH};

const ALLOW: &str = "Allow for this session";

pub(super) struct DepthApproval {
    pub depth: u8,
    pending: Option<PathBuf>,
}

impl DepthApproval {
    pub(super) fn check(
        root: &str,
        policy: Option<&jcode_config_types::NestingConfig>,
        requested: u8,
    ) -> Result<Self> {
        let Some(policy) = policy else {
            return Self::within(requested, 1, None);
        };
        let ceiling = policy.max_depth.min(MAX_SWARM_DEPTH);
        if requested > ceiling {
            return Self::within(requested, ceiling, None);
        }
        let default = policy.default_depth.min(ceiling);
        if requested <= default {
            return Self::within(requested, default, None);
        }
        let path = crate::storage::jcode_dir()?
            .join("swarm-depth-approvals")
            .join(format!("{:x}.json", Sha256::digest(root.as_bytes())));
        match std::fs::read(&path) {
            Ok(bytes) => {
                let approved: u8 =
                    serde_json::from_slice(&bytes).context("invalid saved swarm depth approval")?;
                let approved = approved.min(ceiling).max(default);
                if requested <= approved {
                    return Self::within(requested, approved, None);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("cannot read swarm depth approval"),
        }
        Self::within(requested, requested, Some(path))
    }

    fn within(requested: u8, depth: u8, pending: Option<PathBuf>) -> Result<Self> {
        if requested > depth {
            return Err(GrantError::RootDepth {
                requested: requested.saturating_sub(1),
                available: depth.saturating_sub(1),
            }
            .into());
        }
        Ok(Self { depth, pending })
    }

    pub(super) async fn authorize(
        self,
        root: &str,
        is_headless: bool,
        policy: Option<&jcode_config_types::NestingConfig>,
    ) -> Result<()> {
        let Some(path) = self.pending else {
            return Ok(());
        };
        ensure!(
            !is_headless,
            "Nested spawn depth {} requires an attached owner",
            self.depth
        );
        let policy = policy.context("missing nesting policy for depth approval")?;
        let levels = (1..=self.depth)
            .map(|depth| format!("Level {depth}: {}", policy.policy_at(depth).describe()))
            .collect::<Vec<_>>()
            .join("\n");
        let question = AskQuestion {
            question: format!(
                "Allow {root} to spawn up to {} levels below it?\n{levels}",
                self.depth
            ),
            header: Some("Swarm depth".into()),
            options: vec![
                AskOption {
                    label: "Deny".into(),
                    description: None,
                },
                AskOption {
                    label: ALLOW.into(),
                    description: None,
                },
            ],
            multi_select: false,
            allow_other: false,
            approval: None,
        };
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            crate::tool::interactive::ask(AskRequest {
                requester: root.to_owned(),
                call: format!("swarm-depth-{}", uuid::Uuid::new_v4()),
                questions: vec![question],
                kind: AskKind::PremiumSpawn,
                chain: Some(Vec::new()),
                direct: None,
                attach_wait: Some(std::time::Duration::ZERO),
                parks_turn: false,
            }),
        )
        .await
        .context("swarm depth approval timed out")??;
        ensure!(response.answers.is_some_and(|answers| {
            matches!(answers.as_slice(), [answer] if answer.selected == [ALLOW] && answer.other.is_none())
        }), "Nested spawn depth {} requires explicit owner approval", self.depth);
        ensure!(
            !crate::turn_activity::session_is_stopped(root),
            "Stopped sessions cannot receive a swarm depth approval"
        );
        crate::storage::write_json(&path, &self.depth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawn_grant_depth_approval_requires_owner_and_persists_per_session() {
        let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let policy = jcode_config_types::NestingConfig::default();
        let root = "root-with-depth-approval";
        assert!(DepthApproval::check(root, None, 2).is_err());
        assert!(DepthApproval::check(root, Some(&policy), 4).is_err());
        let pending = DepthApproval::check(root, Some(&policy), 2).unwrap();
        assert!(pending.authorize(root, true, Some(&policy)).await.is_err());
        for choice in ["Deny", ALLOW] {
            let pending = DepthApproval::check(root, Some(&policy), 2).unwrap();
            assert!(pending.pending.is_some());
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let client = crate::tool::interactive::attach_client(root, tx, true);
            let answer = async {
                let ask = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let text = ask.ask_questions.unwrap().to_string();
                assert!(text.contains("Level 2: no limits"));
                assert!(!text.contains("NestingLevel"));
                assert!(text.contains(root));
                assert!(!crate::tool::interactive::answer_with_text(
                    root,
                    ALLOW,
                    vec![]
                ));
                ask.response_tx
                    .send(serde_json::json!({"answers":[{"selected":[choice]}]}).to_string())
                    .unwrap();
            };
            let (result, ()) = tokio::join!(pending.authorize(root, false, Some(&policy)), answer);
            assert_eq!(result.is_ok(), choice == ALLOW);
            drop(client);
        }
        let recovered = DepthApproval::check(root, Some(&policy), 2).unwrap();
        assert_eq!(recovered.depth, 2);
        recovered
            .authorize(root, true, Some(&policy))
            .await
            .unwrap();
        assert!(
            DepthApproval::check("other-root", Some(&policy), 2)
                .unwrap()
                .pending
                .is_some()
        );
    }
}
