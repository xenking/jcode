//! Owner-only MCP actions on the local API listener. A menu read only projects
//! cached metadata. Explicit reads use the same client as session attachments.
use crate::mcp::{McpClient, McpConfig, McpSchemaCache, McpSkill, McpToolDef, fingerprint_config};
use jcode_harness_api::project_mcp::{Action, Catalog, Command, Preview, Server, Skill, Tool};
use jcode_harness_api_server::project_mcp::{self, ProjectMcp, Reply};
use std::{path::Path, time::Duration};
use uuid::Uuid;

pub(in crate::cli) fn install() {
    project_mcp::install(|| Box::<Project>::default());
}

#[derive(Default)]
struct Project(Vec<Entry>);

// Neither the launch fingerprint nor resource manifests cross the socket.
struct Entry {
    row: Server,
    fingerprint: String,
    skills: Vec<McpSkill>,
}

fn revision() -> String {
    Uuid::new_v4().to_string()
}

fn tool_rows(tools: &[McpToolDef]) -> Vec<Tool> {
    tools
        .iter()
        .map(|t| Tool {
            name: t.name.clone(),
            description: t
                .description
                .as_deref()
                .unwrap_or_default()
                .chars()
                .take(600)
                .collect(),
        })
        .collect()
}

impl ProjectMcp for Project {
    fn apply<'a>(&'a mut self, root: &'a Path, action: Action) -> Reply<'a> {
        Box::pin(async move {
            let config = McpConfig::inspect_for_dir(Some(root));
            self.run(root, action, &config).await
        })
    }
}

impl Project {
    async fn run(
        &mut self,
        root: &Path,
        action: Action,
        config: &McpConfig,
    ) -> Result<Catalog, &'static str> {
        let (preview, notice) = match action {
            Action::List => {
                let cache = McpSchemaCache::load();
                self.0 = config
                    .servers
                    .iter()
                    .map(|(name, cfg)| Entry {
                        row: Server {
                            name: name.clone(),
                            enabled: cfg.is_enabled(),
                            transport: cfg.remote_transport().map_or("Local", |t| t.label()).into(),
                            revision: revision(),
                            tools: tool_rows(cache.tools_for(name, cfg).unwrap_or_default()),
                            skills: Vec::new(),
                        },
                        fingerprint: fingerprint_config(cfg),
                        skills: Vec::new(),
                    })
                    .collect();
                self.0.sort_by(|a, b| a.row.name.cmp(&b.row.name));
                (
                    None,
                    Some(if self.0.is_empty() {
                        "No configured servers for this project."
                    } else {
                        "Showing cached tool descriptions. Choose Refresh to contact a server."
                    }),
                )
            }
            Action::Server {
                name,
                revision: expected,
                command,
            } => {
                let entry = self
                    .0
                    .iter_mut()
                    .find(|e| e.row.name == name && e.row.revision == expected)
                    .ok_or("Server list changed. Reopen the project.")?;
                let cfg = config
                    .servers
                    .get(&name)
                    .ok_or("Server no longer configured.")?;
                if cfg.is_enabled() != entry.row.enabled
                    || fingerprint_config(cfg) != entry.fingerprint
                {
                    return Err("Server configuration changed. Reload project servers.");
                }
                let result = if let Command::Startup { enabled } = command {
                    if enabled == entry.row.enabled {
                        return Err("Startup setting already applied. Reload project servers.");
                    }
                    McpConfig::set_server_enabled(Some(root), &name, &entry.fingerprint, enabled)
                        .map_err(|_| "Could not save project startup. Reload project servers.")?;
                    entry.row.enabled = enabled;
                    entry.skills.clear();
                    (
                        None,
                        Some("Startup saved for new sessions in this project."),
                    )
                } else {
                    entry.validate(&command)?;
                    let preview = tokio::time::timeout(Duration::from_secs(20), async {
                        let mut client =
                            McpClient::connect_for_attachment(name, cfg, root)
                                .await
                                .map_err(|_| "MCP connection failed. Check server settings.")?;
                        let result = entry.read(&client, command).await;
                        client.shutdown().await;
                        result
                    })
                    .await
                    .map_err(|_| "MCP request timed out. Refresh explicitly to retry.")??;
                    let notice = preview
                        .is_none()
                        .then_some("Refreshed tools and skills from this server.");
                    (preview, notice)
                };
                entry.row.revision = revision();
                result
            }
        };
        Ok(Catalog {
            servers: self.0.iter().map(Entry::snapshot).collect(),
            preview,
            notice: notice.map(str::to_owned),
        })
    }
}

impl Entry {
    fn snapshot(&self) -> Server {
        let mut row = self.row.clone();
        row.skills = self
            .skills
            .iter()
            .map(|skill| Skill {
                name: skill.name().into(),
                uri: skill.uri().into(),
                description: skill.description().into(),
                dynamic: skill.is_dynamic(),
            })
            .collect();
        row
    }

    fn listed(&self, uri: &str) -> Option<&McpSkill> {
        self.skills
            .iter()
            .find(|s| s.uri() == uri && !s.is_dynamic() && s.server() == self.row.name)
    }

    fn validate(&self, command: &Command) -> Result<(), &'static str> {
        if !self.row.enabled {
            return Err("Server disabled for this project.");
        }
        match command {
            Command::Lookup { uri } if uri.len() > 4096 || !McpSkill::valid_uri(uri) => {
                Err("Enter an exact skill URI ending in /SKILL.md.")
            }
            Command::Preview { uri } if self.listed(uri).is_none() => {
                Err("Choose a verifiable skill from this server's current listing.")
            }
            _ => Ok(()),
        }
    }

    async fn read(
        &mut self,
        client: &McpClient,
        command: Command,
    ) -> Result<Option<Preview>, &'static str> {
        let handle = client.handle();
        let skill = match command {
            Command::Refresh => {
                self.skills = handle
                    .list_skills()
                    .await
                    .map_err(|_| "Cannot verify the skill listing. Refresh and retry.")?;
                self.row.tools = tool_rows(&client.tools());
                return Ok(None);
            }
            Command::Preview { uri } => self
                .listed(&uri)
                .ok_or("Refresh this skill listing.")?
                .clone(),
            Command::Lookup { uri } => handle
                .get_skill(&uri)
                .await
                .map_err(|_| "Cannot verify this URI on the selected server.")?,
            Command::Startup { .. } => return Err("Startup settings cannot start a server."),
        };
        if skill.is_dynamic() || skill.server() != self.row.name {
            return Err("Cannot verify this resource on the selected server.");
        }
        // read_skill compares the exact listing and verifies the returned resource.
        let text = handle
            .read_skill(&skill)
            .await
            .map_err(|_| "Skill verification failed. Refresh the listing and review again.")?;
        if text.len() > 64 * 1024 || text.contains('\0') {
            return Err("Only text skills up to 64 KiB can be attached.");
        }
        let preview = Preview {
            server: self.row.name.clone(),
            uri: skill.uri().into(),
            text,
            receipt: revision(),
        };
        if let Some(item) = self.skills.iter_mut().find(|s| s.uri() == skill.uri()) {
            *item = skill;
        } else {
            self.skills.push(skill);
        }
        Ok(Some(preview))
    }
}

#[cfg(test)]
mod tests;
