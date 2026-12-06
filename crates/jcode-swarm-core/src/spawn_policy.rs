use jcode_session_types::{SpawnGrant, SpawnLimits, SpawnRights};
use std::fmt;

/// Independent of the host's configured or approved depth.
pub const MAX_SWARM_DEPTH: u8 = 3;

#[derive(Debug, PartialEq, Eq)]
pub enum GrantError {
    NoSpawnRight,
    EmptySpawnRight,
    Depth { requested: u8, available: u8 },
    RootDepth { requested: u8, available: u8 },
    Capacity { requested: usize, available: usize },
    LevelFull { level: u8, max_agents: u16 },
    LevelClosed { level: u8 },
    Tool(String),
    Profile(String),
    Model(String),
    Limit(&'static str),
}

impl GrantError {
    /// Capacity that frees up when agents finish, so the spawn is worth retrying.
    pub const RETRYABLE_MARKERS: [&'static str; 2] =
        ["agent slots including its subtree", "reached its cap of"];
}

impl fmt::Display for GrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSpawnRight => write!(f, "the parent did not grant this session `spawn` rights"),
            Self::EmptySpawnRight => write!(
                f,
                "`spawn.depth` and `spawn.max_agents` must be positive; omit `spawn` for a leaf"
            ),
            Self::Depth {
                requested,
                available,
            } => {
                write!(
                    f,
                    "spawn depth {requested} exceeds the available depth {available}. \
                     Nested escalation is unsupported: ask your parent for a deeper `spawn.depth`"
                )
            }
            Self::RootDepth {
                requested,
                available,
            } => write!(
                f,
                "spawn depth {requested} exceeds this root's limit {available}. \
                 The owner can raise `max_depth` in `[agents.nesting]`, up to {MAX_SWARM_DEPTH}"
            ),
            Self::Capacity {
                requested,
                available,
            } => write!(
                f,
                "spawn needs {requested} agent slots including its subtree, but only {available} remain"
            ),
            Self::LevelFull { level, max_agents } => write!(
                f,
                "spawn level {level} reached its cap of {max_agents} agents"
            ),
            Self::LevelClosed { level } => write!(f, "spawn level {level} allows no agents"),
            Self::Tool(tool) => write!(f, "the spawner cannot grant tool `{tool}`"),
            Self::Profile(profile) => write!(f, "the spawner cannot grant profile `{profile}`"),
            Self::Model(model) => write!(f, "the spawner cannot grant model `{model}`"),
            Self::Limit(limit) => write!(f, "the requested `{limit}` limit exceeds policy"),
        }
    }
}

impl std::error::Error for GrantError {}

/// Daemon-derived authority at a particular spawn, not caller input.
pub struct SpawnAuthority<'a> {
    pub rights: Option<&'a SpawnRights>,
    pub remaining_depth: u8,
    pub remaining_slots: usize,
    pub limits: SpawnLimits,
}

impl SpawnAuthority<'_> {
    pub fn narrow(
        &self,
        mut requested: SpawnGrant,
        allows_tool: impl Fn(&str) -> bool,
    ) -> Result<SpawnGrant, GrantError> {
        // A right with no agent slots is no right: nothing would ever free one.
        let parent = self
            .rights
            .filter(|rights| rights.depth > 0 && rights.max_agents > 0)
            .ok_or(GrantError::NoSpawnRight)?;
        let available = parent.depth.min(self.remaining_depth).min(MAX_SWARM_DEPTH);
        let child_depth = requested.spawn.as_ref().map_or(0, |spawn| spawn.depth);
        if available == 0 || child_depth >= available {
            return Err(GrantError::Depth {
                requested: child_depth,
                available: available.saturating_sub(1),
            });
        }
        let slots = 1 + requested
            .spawn
            .as_ref()
            .map_or(0, |spawn| usize::from(spawn.max_agents));
        let available = self.remaining_slots.min(usize::from(parent.max_agents));
        if slots > available {
            return Err(GrantError::Capacity {
                requested: slots,
                available,
            });
        }
        for tool in requested.tools.iter().flatten() {
            if !allows_tool(tool) {
                return Err(GrantError::Tool(tool.clone()));
            }
        }
        if !parent.profiles.is_empty() {
            let profile = requested.profile.as_deref().unwrap_or("(default)");
            if !parent.profiles.iter().any(|allowed| allowed == profile) {
                return Err(GrantError::Profile(profile.to_owned()));
            }
        }
        if let Some(spawn) = &mut requested.spawn {
            if spawn.depth == 0 || spawn.max_agents == 0 {
                return Err(GrantError::EmptySpawnRight);
            }
            narrow_names(&parent.profiles, &mut spawn.profiles, GrantError::Profile)?;
            narrow_names(&parent.models, &mut spawn.models, GrantError::Model)?;
        }
        requested.budget_only = false;
        requested.limits = SpawnLimits {
            requests: narrow_limit("requests", self.limits.requests, requested.limits.requests)?,
            tool_calls: narrow_limit(
                "tool_calls",
                self.limits.tool_calls,
                requested.limits.tool_calls,
            )?,
            runtime_secs: narrow_limit(
                "runtime_secs",
                self.limits.runtime_secs,
                requested.limits.runtime_secs,
            )?,
            cost_usd_milli: narrow_limit(
                "cost_usd_milli",
                self.limits.cost_usd_milli,
                requested.limits.cost_usd_milli,
            )?,
            context_tokens: narrow_limit(
                "context_tokens",
                self.limits.context_tokens,
                requested.limits.context_tokens,
            )?,
        };
        Ok(requested)
    }
}

fn narrow_names(
    allowed: &[String],
    requested: &mut Vec<String>,
    error: impl FnOnce(String) -> GrantError,
) -> Result<(), GrantError> {
    if !allowed.is_empty() {
        if requested.is_empty() {
            requested.extend_from_slice(allowed);
        } else if let Some(wider) = requested.iter().find(|name| !allowed.contains(name)) {
            return Err(error(wider.clone()));
        }
    }
    Ok(())
}

fn narrow_limit<T: Ord>(
    name: &'static str,
    ceiling: Option<T>,
    request: Option<T>,
) -> Result<Option<T>, GrantError> {
    if let (Some(ceiling), Some(request)) = (&ceiling, &request)
        && request > ceiling
    {
        return Err(GrantError::Limit(name));
    }
    Ok(request.or(ceiling))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authority(rights: &SpawnRights) -> SpawnAuthority<'_> {
        SpawnAuthority {
            rights: Some(rights),
            remaining_depth: rights.depth,
            remaining_slots: rights.max_agents.into(),
            limits: SpawnLimits::default(),
        }
    }

    fn rights(depth: u8, max_agents: u16) -> SpawnRights {
        SpawnRights {
            depth,
            max_agents,
            profiles: vec![],
            models: vec![],
        }
    }

    fn delegation(depth: u8, max_agents: u16) -> SpawnGrant {
        SpawnGrant {
            spawn: Some(rights(depth, max_agents)),
            ..SpawnGrant::default()
        }
    }

    #[test]
    fn spawn_grant_is_required_even_for_leaf_children() {
        let parent = SpawnAuthority {
            rights: None,
            remaining_depth: 1,
            remaining_slots: 1,
            limits: SpawnLimits::default(),
        };
        assert_eq!(
            parent.narrow(SpawnGrant::default(), |_| true),
            Err(GrantError::NoSpawnRight)
        );
    }

    #[test]
    fn spawn_grant_rejects_excess_depth() {
        let parent = rights(2, 8);
        assert_eq!(
            authority(&parent).narrow(delegation(2, 1), |_| true),
            Err(GrantError::Depth {
                requested: 2,
                available: 1,
            })
        );
        let refusal = authority(&parent)
            .narrow(delegation(2, 1), |_| true)
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("ask your parent"), "{refusal}");
        assert!(
            authority(&parent)
                .narrow(delegation(1, 1), |_| true)
                .is_ok()
        );
    }

    #[test]
    fn spawn_grant_reserves_child_and_subtree() {
        let parent = rights(2, 3);
        assert_eq!(
            authority(&parent).narrow(delegation(1, 3), |_| true),
            Err(GrantError::Capacity {
                requested: 4,
                available: 3,
            })
        );
        assert!(
            authority(&parent)
                .narrow(delegation(1, 2), |_| true)
                .is_ok()
        );
    }

    #[test]
    fn spawn_grant_rejects_a_wider_tool_allowlist() {
        let parent = rights(2, 3);
        let requested = SpawnGrant {
            tools: Some(vec!["read".into(), "slack_post".into()]),
            ..SpawnGrant::default()
        };
        assert_eq!(
            authority(&parent).narrow(requested, |tool| tool == "read"),
            Err(GrantError::Tool("slack_post".into()))
        );
    }

    #[test]
    fn worker_budget_narrows_tool_calls_and_runtime_independently() {
        let parent = rights(2, 8);
        let policy = SpawnAuthority {
            limits: SpawnLimits {
                tool_calls: Some(5),
                runtime_secs: Some(60),
                ..Default::default()
            },
            ..authority(&parent)
        };
        let inherited = policy.narrow(delegation(1, 2), |_| true).unwrap();
        assert_eq!(inherited.limits.tool_calls, Some(5));
        assert_eq!(inherited.limits.runtime_secs, Some(60));

        let narrower = SpawnGrant {
            limits: SpawnLimits {
                tool_calls: Some(2),
                ..Default::default()
            },
            ..delegation(1, 2)
        };
        assert_eq!(
            policy.narrow(narrower, |_| true).unwrap().limits.tool_calls,
            Some(2)
        );
        let wider = SpawnGrant {
            limits: SpawnLimits {
                tool_calls: Some(6),
                ..Default::default()
            },
            ..delegation(1, 2)
        };
        assert_eq!(
            policy.narrow(wider, |_| true),
            Err(GrantError::Limit("tool_calls"))
        );
    }

    #[test]
    fn spawn_grant_inherits_profiles_models_and_limits() {
        let mut parent = rights(2, 3);
        parent.profiles = vec!["task".into()];
        parent.models = vec!["provider:model".into()];
        let policy = SpawnAuthority {
            limits: SpawnLimits {
                requests: Some(40),
                ..SpawnLimits::default()
            },
            ..authority(&parent)
        };
        let with_profile = || SpawnGrant {
            profile: Some("task".into()),
            ..delegation(1, 2)
        };
        assert_eq!(
            policy.narrow(delegation(1, 2), |_| true),
            Err(GrantError::Profile("(default)".into()))
        );
        let effective = policy
            .narrow(with_profile(), |_| true)
            .expect("valid grant");
        let child = effective.spawn.expect("child can spawn");
        assert_eq!(child.profiles, parent.profiles);
        assert_eq!(child.models, parent.models);
        assert_eq!(effective.limits.requests, Some(40));

        let wider = SpawnGrant {
            limits: SpawnLimits {
                requests: Some(41),
                ..SpawnLimits::default()
            },
            ..with_profile()
        };
        assert_eq!(
            policy.narrow(wider, |_| true),
            Err(GrantError::Limit("requests"))
        );
    }
}
