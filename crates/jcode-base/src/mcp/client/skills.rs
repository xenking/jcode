//! Metadata-only discovery and explicit, verified reads for the MCP Skills extension.
//! Server URIs are opaque identifiers. Only the originating MCP server receives them.

use super::{McpHandle, STATELESS_PROTOCOL_VERSION};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

const MAX_RESOURCES: usize = 512;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_PAGES: usize = 256;

/// A particular server's snapshot. Names can collide even within one server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpSkill {
    server: String,
    entry: Arc<Entry>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Entry {
    uri: String,
    frontmatter: Frontmatter,
    resources: Resources,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Frontmatter {
    name: String,
    description: String,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
enum Resources {
    #[serde(rename = "dynamic")]
    Dynamic,
    #[serde(untagged)]
    Manifest(Vec<File>),
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct File {
    uri: String,
    size: usize,
    digest: String,
}

impl McpSkill {
    /// Validate before starting a server for an explicit lookup.
    pub fn valid_uri(uri: &str) -> bool {
        skill_directory(uri).is_ok()
    }

    pub fn name(&self) -> &str {
        &self.entry.frontmatter.name
    }

    pub fn description(&self) -> &str {
        &self.entry.frontmatter.description
    }

    pub fn uri(&self) -> &str {
        &self.entry.uri
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    /// Dynamic skills lack a content manifest and cannot be verified for reading.
    pub fn is_dynamic(&self) -> bool {
        matches!(self.entry.resources, Resources::Dynamic)
    }

    fn new(server: &str, mut entry: Entry) -> Result<Self> {
        let dir = skill_directory(&entry.uri)?;
        let (_, directory) = dir
            .rsplit_once('/')
            .context("Missing MCP skill directory")?;
        let name = &entry.frontmatter.name;
        let description = &entry.frontmatter.description;
        ensure!(
            (1..=64).contains(&name.chars().count())
                && name.split('-').all(|part| !part.is_empty()
                    && part.chars().all(|c| c.is_lowercase() || c.is_numeric()))
                && urlencoding::decode(directory)? == name.as_str(),
            "Invalid MCP skill name or directory mismatch"
        );
        ensure!(
            !description.trim().is_empty() && description.chars().count() <= 1024,
            "Invalid MCP skill description"
        );
        if let Resources::Manifest(files) = &mut entry.resources {
            ensure!(files.len() <= MAX_RESOURCES, "MCP skill exceeds 512 files");
            // Manifest order can change across list/get without a content change.
            files.sort_unstable_by(|a, b| a.uri.cmp(&b.uri));
            let mut remaining = MAX_BYTES;
            let mut previous = None;
            for file in files.iter() {
                ensure!(previous != Some(&file.uri), "Duplicate MCP skill file");
                previous = Some(&file.uri);
                ensure!(
                    file.uri
                        .strip_prefix(dir)
                        .is_some_and(|s| s.starts_with('/')),
                    "File outside the MCP skill directory"
                );
                validate_uri(&file.uri)?;
                remaining = remaining
                    .checked_sub(file.size)
                    .context("MCP skill exceeds 16 MiB")?;
                ensure!(
                    file.digest
                        .strip_prefix("sha256:")
                        .is_some_and(|hex| hex.len() == 64
                            && hex
                                .bytes()
                                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())),
                    "Invalid MCP skill digest"
                );
            }
            ensure!(
                files.iter().any(|file| file.uri == entry.uri),
                "Missing SKILL.md in MCP skill manifest"
            );
        }
        Ok(Self {
            server: server.to_owned(),
            entry: Arc::new(entry),
        })
    }

    fn document(&self) -> Result<&File> {
        let Resources::Manifest(files) = &self.entry.resources else {
            bail!("Dynamic MCP skill cannot be verified");
        };
        files
            .iter()
            .find(|f| f.uri == self.uri())
            .context("Missing SKILL.md")
    }

    fn verify(&self, result: Value) -> Result<String> {
        let file = self.document()?;
        let contents = result["contents"]
            .as_array()
            .context("Missing MCP resource contents")?;
        let [item] = contents.as_slice() else {
            bail!("Expected a single SKILL.md resource")
        };
        ensure!(item["uri"] == file.uri, "MCP resource URI mismatch");
        let text = match (item.get("text"), item.get("blob")) {
            (Some(Value::String(text)), None) => text.to_owned(),
            (None, Some(Value::String(blob))) if blob.len() <= file.size.div_ceil(3) * 4 => {
                String::from_utf8(STANDARD.decode(blob)?)?
            }
            _ => bail!("Invalid MCP skill content"),
        };
        ensure!(text.len() == file.size, "MCP skill size mismatch");
        ensure!(
            format!("sha256:{:x}", Sha256::digest(text.as_bytes())) == file.digest,
            "MCP skill digest mismatch"
        );
        // Hash raw bytes first, including CRLF. The YAML delimiters must be lines.
        let mut lines = text.split_inclusive('\n');
        ensure!(
            lines.next().is_some_and(|s| s.trim_end() == "---"),
            "Missing MCP skill frontmatter"
        );
        let mut yaml = String::new();
        for line in lines {
            if line.trim_end() == "---" {
                let fields: serde_yaml::Value = serde_yaml::from_str(&yaml)?;
                ensure!(
                    serde_yaml::from_value::<Frontmatter>(fields)? == self.entry.frontmatter,
                    "MCP skill frontmatter mismatch"
                );
                return Ok(text);
            }
            yaml.push_str(line);
        }
        bail!("Unclosed MCP skill frontmatter")
    }
}

fn validate_uri(uri: &str) -> Result<()> {
    let url = url::Url::parse(uri)?;
    ensure!(
        !uri.contains(['?', '#', '\\'])
            && !uri.chars().any(char::is_whitespace)
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "Invalid MCP skill URI"
    );
    // Inspect the original segments before URL normalization can erase dot paths.
    let (_, path) = uri.split_once("://").context("Missing MCP skill path")?;
    for segment in path.split('/') {
        let segment = urlencoding::decode(segment)?;
        ensure!(
            !matches!(segment.as_ref(), "" | "." | "..")
                && !segment.contains(['/', '\\'])
                && !segment.chars().any(char::is_control),
            "Invalid MCP skill path"
        );
    }
    Ok(())
}

pub(super) fn skill_directory(uri: &str) -> Result<&str> {
    validate_uri(uri)?;
    uri.strip_suffix("/SKILL.md")
        .context("Expected an MCP SKILL.md URI")
}

#[derive(Deserialize)]
struct Page {
    skills: Vec<Entry>,
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Single {
    skill: Entry,
}

impl McpHandle {
    pub(super) fn supports_skills(&self) -> bool {
        self.capabilities
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .supports_skills()
    }

    async fn skill_request(&self, method: &str, mut params: Value) -> Result<Value> {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion":STATELESS_PROTOCOL_VERSION,
            "io.modelcontextprotocol/clientInfo":{"name":"jcode","version":jcode_build_meta::pkg_version()},
            "io.modelcontextprotocol/clientCapabilities":{}
        });
        let result = self
            .request(method, Some(params))
            .await?
            .result
            .context("Missing MCP skill result")?;
        ensure!(
            result["resultType"] == "complete",
            "Incomplete {method} response"
        );
        Ok(result)
    }

    /// List advertised entries without retrieving files or invoking tools.
    pub async fn list_skills(&self) -> Result<Vec<McpSkill>> {
        if !self.supports_skills() {
            return Ok(Vec::new());
        }
        let mut params = json!({});
        let mut cursors = HashSet::new();
        let mut uris = HashSet::new();
        let mut skills = Vec::new();
        for _ in 0..MAX_PAGES {
            let page: Page =
                serde_json::from_value(self.skill_request("skills/list", params).await?)?;
            for entry in page.skills {
                ensure!(uris.insert(entry.uri.clone()), "Duplicate MCP skill URI");
                skills.push(McpSkill::new(self.name(), entry)?);
            }
            let Some(cursor) = page.next_cursor else {
                return Ok(skills);
            };
            ensure!(cursors.insert(cursor.clone()), "Repeated MCP skills cursor");
            params = json!({"cursor":cursor});
        }
        bail!("MCP skill listing exceeds {MAX_PAGES} pages")
    }

    /// Resolve metadata by URI even for a partial or empty listing.
    pub async fn get_skill(&self, uri: &str) -> Result<McpSkill> {
        ensure!(self.supports_skills(), "MCP server does not offer skills");
        skill_directory(uri)?;
        let single: Single =
            serde_json::from_value(self.skill_request("skills/get", json!({"uri":uri})).await?)?;
        ensure!(single.skill.uri == uri, "MCP skill URI mismatch");
        McpSkill::new(self.name(), single.skill)
    }

    /// Explicitly fetch a selected snapshot. Consistency does not establish trust.
    /// The caller decides whether to display or use the returned untrusted text.
    pub async fn read_skill(&self, skill: &McpSkill) -> Result<String> {
        ensure!(
            skill.server() == self.name(),
            "MCP skill belongs to a different server"
        );
        skill.document()?;
        let current = self.get_skill(skill.uri()).await?;
        ensure!(
            current == *skill,
            "MCP skill changed, refresh the listing and review it again"
        );
        let result = self
            .skill_request("resources/read", json!({"uri":skill.uri()}))
            .await?;
        skill.verify(result)
    }
}

#[cfg(test)]
#[path = "../tests/skills.rs"]
pub(super) mod tests;
