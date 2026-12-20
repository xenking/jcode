use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::sync::RwLock;

pub mod advice;
mod arguments;
mod builtin;
mod invocation;
pub use invocation::SkillInvocation;

pub const MODE_OFF_REMINDER: &str = "# Active Skill\n\nSession mode is off. Previously activated skill instructions are no longer session-wide instructions. Follow them only when explicitly requested again.";

pub fn unknown_skill_message(name: &str) -> String {
    endorsed_skills()
        .iter()
        .find(|skill| skill.name == name)
        .map(|skill| match skill.install {
            Some(install) => format!(
                "Skill /{name} is endorsed but not installed. Install it with `{install}`, then run /skills or skill_manage reload_all."
            ),
            None => format!(
                "Skill /{name} is endorsed but not installed (source: {}). Install it into ~/.jcode/skills/{name}/SKILL.md.",
                skill.source
            ),
        })
        .unwrap_or_else(|| format!("Unknown skill: /{name}"))
}

/// The scope that supplied the winning skill definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    User,
    Project,
    Bundled,
}

/// A skill definition from SKILL.md
#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub icon: Option<String>,
    pub mode: Option<bool>,
    pub allowed_tools: Option<Vec<String>>,
    disable_model_invocation: bool,
    command: Option<String>,
    arguments: Vec<String>,
    /// Skills this mode proposes while pinned (`suggests` frontmatter).
    suggests: Vec<String>,
    /// Declared mode states, in order (`states` frontmatter).
    states: Vec<SkillState>,
    pub content: String,
    pub path: PathBuf,
    source: SkillSource,
    package: Option<String>,
    /// Normalized search text, built on first use. Normalizing every skill
    /// body eagerly dominated `load_global` (the TUI loads it before its first
    /// frame), yet only memory-entry conversion ever reads it.
    search_text: std::sync::OnceLock<String>,
}

#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    name: String,
    description: String,
    icon: Option<String>,
    package: Option<String>,
    mode: Option<bool>,
    #[serde(rename = "allowed-tools")]
    allowed_tools: Option<NameList>,
    #[serde(rename = "disable-model-invocation")]
    disable_model_invocation: Option<serde_yaml::Value>,
    command: Option<String>,
    arguments: Option<NameList>,
    suggests: Option<NameList>,
    states: Option<NameList>,
}

/// One state a mode can be in, declared as `- <id> | <label> | <icon>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillState {
    pub id: String,
    /// Display label. Falls back to the id when the declaration omits it.
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

impl SkillState {
    /// Parse `<id> | <label> | <icon>`. Label and icon are optional; an empty
    /// id yields `None`.
    fn parse(item: &str) -> Option<Self> {
        let mut parts = item.split('|').map(str::trim);
        let id = parts.next().filter(|id| !id.is_empty())?.to_owned();
        let label = parts
            .next()
            .filter(|label| !label.is_empty())
            .map_or_else(|| id.clone(), str::to_owned);
        let icon = parts
            .next()
            .filter(|icon| !icon.is_empty())
            .map(str::to_owned);
        Some(Self { id, label, icon })
    }
}

impl NameList {
    /// Trimmed, non-empty items of an inline comma list or a sequence.
    fn into_items(self) -> Vec<String> {
        let items = match self {
            NameList::CommaDelimited(items) => {
                items.split(',').map(str::to_owned).collect::<Vec<_>>()
            }
            NameList::Sequence(items) => items,
        };
        items
            .into_iter()
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect()
    }
}

/// A frontmatter list: an inline comma string or a YAML sequence.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum NameList {
    CommaDelimited(String),
    Sequence(Vec<String>),
}

/// Registry of available skills
#[derive(Debug, Default, Clone)]
pub struct SkillRegistry {
    // Snapshots keep independent maps but share immutable skill definitions.
    skills: HashMap<String, Arc<Skill>>,
    // SKILL.md files that were found but could not be loaded, so reloads and
    // listings can say why a skill is missing instead of omitting it silently.
    load_errors: Vec<SkillLoadError>,
}

/// A `SKILL.md` that was discovered but rejected while loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillLoadError {
    pub path: PathBuf,
    pub error: String,
}

/// Maximum directory depth scanned under a Claude Code plugin root when
/// looking for `skills/<name>/SKILL.md` entries. Plugin layouts vary across
/// Claude Code versions (`cache/<marketplace>/<plugin>/<version>/skills/...`,
/// `repos/<owner>/<repo>/skills/...`, nested `.claude/skills/...`), so we scan
/// defensively but with a bound to avoid walking arbitrarily deep trees.
const PLUGIN_SCAN_MAX_DEPTH: usize = 5;

/// Outcome of importing one external skills directory.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SkillCopyStats {
    copied: usize,
    skipped: usize,
    failed: usize,
}

/// True only the first time `winner` is seen shadowing `name` since boot, across
/// every jcode process sharing this temp dir: the registry reloads on every skill
/// refresh and each client/daemon process loads it, so a per-process set repeats
/// the same fact for every start. The in-process set avoids touching the disk on
/// each reload; the marker file (`create_new`, atomic) dedupes across processes.
fn shadow_warning_is_new(name: &str, winner: &Path) -> bool {
    use std::hash::{Hash, Hasher};
    static SEEN: OnceLock<std::sync::Mutex<std::collections::HashSet<(String, PathBuf)>>> =
        OnceLock::new();
    let first_in_process = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert((name.to_string(), winner.to_path_buf()));
    if !first_in_process {
        return false;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (name, winner).hash(&mut hasher);
    let dir = std::env::temp_dir().join("jcode-skill-shadow-warned");
    let marker = dir.join(format!("{:016x}", hasher.finish()));
    // A marker we cannot create (read-only tmp) must not hide the warning.
    std::fs::create_dir_all(&dir).is_err()
        || std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(marker)
            .is_ok()
}

impl SkillRegistry {
    /// Process-wide shared mutable registry used by both `skill_manage` and
    /// direct slash invocation paths. Keeping a single registry prevents slash
    /// commands from seeing a stale startup-only skill snapshot after reloads.
    ///
    /// Holds GLOBAL skills only (plugins, `~/.jcode/skills/`,
    /// `~/.agents/skills/`). Project-local skills are a per-session overlay
    /// composed at read time from the session's workspace root (issue #457);
    /// they must never enter this shared registry, and the daemon's startup
    /// cwd must never influence its contents.
    pub fn shared_registry() -> Arc<RwLock<Self>> {
        #[cfg(test)]
        {
            Arc::new(RwLock::new(Self::load_global().unwrap_or_default()))
        }

        #[cfg(not(test))]
        {
            static SHARED: OnceLock<Arc<RwLock<SkillRegistry>>> = OnceLock::new();
            SHARED
                .get_or_init(|| {
                    Arc::new(RwLock::new(
                        SkillRegistry::load_global().unwrap_or_default(),
                    ))
                })
                .clone()
        }
    }

    /// Load a process-wide shared immutable snapshot of global skills for
    /// startup paths that only need read access.
    pub fn shared_snapshot() -> Arc<Self> {
        #[cfg(test)]
        {
            Arc::new(Self::load_global().unwrap_or_default())
        }

        #[cfg(not(test))]
        {
            if let Ok(skills) = Self::shared_registry().try_read() {
                Arc::new(skills.clone())
            } else {
                Arc::new(SkillRegistry::load_global().unwrap_or_default())
            }
        }
    }

    /// Import skills from Claude Code and Codex CLI on first run.
    /// Only runs if ~/.jcode/skills/ doesn't exist yet.
    fn import_from_external() {
        let jcode_skills = match crate::storage::jcode_dir() {
            Ok(dir) => dir.join("skills"),
            Err(_) => return,
        };

        if jcode_skills.exists() {
            return; // Not first run
        }

        let mut sources = Vec::new();
        let mut copied = Vec::new();

        // Import from Claude Code (~/.claude/skills/)
        if let Ok(claude_skills) = crate::storage::user_home_path(".claude/skills")
            && claude_skills.is_dir()
        {
            let count = Self::copy_skills_dir(&claude_skills, &jcode_skills).copied;
            if count > 0 {
                sources.push(format!("{} from Claude Code", count));
                copied.extend(Self::list_skill_names(&jcode_skills));
            }
        }

        // Import from Codex CLI (~/.codex/skills/)
        if let Ok(codex_skills) = crate::storage::user_home_path(".codex/skills")
            && codex_skills.is_dir()
        {
            let count = Self::copy_skills_dir(&codex_skills, &jcode_skills).copied;
            if count > 0 {
                sources.push(format!("{} from Codex CLI", count));
                copied.extend(Self::list_skill_names(&jcode_skills));
            }
        }

        if !sources.is_empty() {
            // Deduplicate names
            copied.sort();
            copied.dedup();
            crate::logging::info(&format!(
                "Skills: Imported {} ({}) from {}",
                copied.len(),
                copied.join(", "),
                sources.join(" + "),
            ));
        }
    }

    /// Copy skill directories from src to dst.
    fn copy_skills_dir(src: &Path, dst: &Path) -> SkillCopyStats {
        let mut stats = SkillCopyStats::default();
        let entries = match std::fs::read_dir(src) {
            Ok(e) => e,
            Err(_) => return stats,
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };

            // Skip Codex system skills
            if name.starts_with('.') {
                continue;
            }

            // Only copy if SKILL.md exists
            if !path.join("SKILL.md").exists() {
                continue;
            }

            let dest = dst.join(&name);
            // An earlier source (e.g. ~/.claude/skills) may already have imported
            // this skill, often because ~/.codex/skills links to the same
            // directory. Copying over it fails on read-only files such as
            // `.git/objects/**` (issue #1404), and the first copy wins anyway.
            if dest.exists() {
                stats.skipped += 1;
                continue;
            }
            if let Err(e) = Self::copy_dir_recursive(&path, &dest) {
                crate::logging::error(&format!("Failed to copy skill '{}': {}", name, e));
                stats.failed += 1;
                continue;
            }
            stats.copied += 1;
        }
        stats
    }

    /// Recursively copy a directory
    fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let src_path = entry.path();
            let dst_path = dst.join(entry.file_name());

            if src_path.is_dir() {
                Self::copy_dir_recursive(&src_path, &dst_path)?;
            } else if src_path.is_symlink() {
                // Resolve symlink and copy the target
                let target = std::fs::read_link(&src_path)?;
                // Try to create symlink, fall back to copying the file
                if crate::platform::symlink_or_copy(&target, &dst_path).is_err()
                    && let Ok(resolved) = std::fs::canonicalize(&src_path)
                {
                    std::fs::copy(&resolved, &dst_path)?;
                }
            } else {
                std::fs::copy(&src_path, &dst_path)?;
            }
        }
        Ok(())
    }

    /// List skill directory names
    fn list_skill_names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .ok()
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.path().is_dir())
                    .filter_map(|e| e.file_name().to_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Load skills from all standard locations
    pub fn load() -> Result<Self> {
        Self::load_for_working_dir(None)
    }

    /// Load only the shared global skill sources: Claude Code plugin installs,
    /// `~/.jcode/skills/`, and `~/.agents/skills/`.
    ///
    /// This is what the process-wide shared registry holds. Project-local
    /// skills are intentionally excluded: they are a per-session overlay
    /// resolved from the active session's workspace root (issue #457), never
    /// from the daemon's startup cwd, and never shared across sessions.
    pub fn load_global() -> Result<Self> {
        // First-run import from Claude Code / Codex CLI
        Self::import_from_external();
        Self::load_installed_global()
    }

    fn load_installed_global() -> Result<Self> {
        let mut registry = Self::default();
        registry.insert_builtin_skills();

        // Load skills provided by Claude Code plugins/marketplace installs
        // first, so explicit jcode/agents skills with the same name win below.
        if let Some(plugins_root) = Self::claude_plugins_root() {
            registry.load_plugin_skills_from_root(&plugins_root);
        }

        // Later inserts win: plugins < shared agents < explicit jcode skills.
        if let Ok(agents_skills) = crate::storage::user_home_path(".agents/skills")
            && agents_skills.exists()
        {
            registry.load_from_dir(&agents_skills, SkillSource::User)?;
        }

        // Load from ~/.jcode/skills/ (jcode's own global skills)
        if let Ok(jcode_dir) = crate::storage::jcode_dir() {
            let jcode_skills = jcode_dir.join("skills");
            if jcode_skills.exists() {
                registry.load_from_dir(&jcode_skills, SkillSource::User)?;
            }
        }

        Ok(registry)
    }

    /// Load only the project-local skill overlay for a workspace root:
    /// `./.jcode/skills/`, `./.agents/skills/`, and `./.claude/skills/`.
    ///
    /// Loaded fresh from disk on access so edits are visible without daemon
    /// restarts and two sessions in different repositories never see each
    /// other's project skills. `working_dir = None` resolves against the
    /// process cwd (single-process CLI mode).
    pub fn load_project_overlay(working_dir: Option<&Path>) -> Result<Self> {
        let mut overlay = Self::default();
        overlay.load_project_local_dirs(working_dir)?;
        Ok(overlay)
    }

    /// Merge a project-local overlay into this registry. Overlay skills win
    /// over same-named global skills, mirroring the historical load order
    /// (project dirs loaded last).
    pub fn merge_overlay(&mut self, overlay: Self) {
        for skill in overlay.skills.into_values() {
            self.insert_shared_skill(skill);
        }
        for failed in overlay.load_errors {
            if !self.load_errors.contains(&failed) {
                self.load_errors.push(failed);
            }
        }
    }

    /// Effective skills for a session: shared global skills plus the
    /// project-local overlay for the session's workspace root.
    pub fn effective_for_working_dir(base: &Self, working_dir: Option<&Path>) -> Self {
        let mut effective = base.clone();
        if let Ok(overlay) = Self::load_project_overlay(working_dir) {
            effective.merge_overlay(overlay);
        }
        effective
    }

    /// Load skills from all standard locations, with project-local locations
    /// resolved against an optional active session working directory.
    pub fn load_for_working_dir(working_dir: Option<&Path>) -> Result<Self> {
        let mut registry = Self::load_global()?;
        registry.load_project_local_dirs(working_dir)?;
        Ok(registry)
    }

    /// Read the installed catalog without importing skills or creating files.
    pub fn load_installed() -> Result<Self> {
        let mut registry = Self::load_installed_global()?;
        registry.load_project_local_dirs(None)?;
        Ok(registry)
    }

    fn project_local_dir(working_dir: Option<&Path>, name: &str) -> PathBuf {
        let path = Path::new(name).join("skills");
        working_dir.map(|dir| dir.join(&path)).unwrap_or(path)
    }

    fn load_project_local_dirs(&mut self, working_dir: Option<&Path>) -> Result<()> {
        // Later inserts win within the project: .jcode > .agents > .claude.
        // Every project source still overrides global skills.
        for scope in [".claude", ".agents", ".jcode"] {
            let dir = Self::project_local_dir(working_dir, scope);
            if dir.exists() {
                self.load_from_dir(&dir, SkillSource::Project)?;
            }
        }

        Ok(())
    }

    /// Root of the Claude Code plugin store (`~/.claude/plugins`), if present.
    fn claude_plugins_root() -> Option<PathBuf> {
        crate::storage::user_home_path(".claude/plugins")
            .ok()
            .filter(|p| p.is_dir())
    }

    /// Load skills provided by Claude Code plugins under `plugins_root`.
    /// Returns the number of skills loaded. Errors are skipped so a broken
    /// plugin never prevents jcode's own skills from loading.
    fn load_plugin_skills_from_root(&mut self, plugins_root: &Path) -> usize {
        let mut count = 0;
        for dir in Self::plugin_skill_dirs_under(plugins_root) {
            count += self.load_from_dir(&dir, SkillSource::User).unwrap_or(0);
        }
        count
    }

    /// Discover `skills/` directories provided by Claude Code plugins under
    /// the given plugins root (normally `~/.claude/plugins`).
    ///
    /// Sources, in order of trust:
    /// - `installed_plugins.json` install paths (current Claude Code layout,
    ///   pointing into `cache/<marketplace>/<plugin>/<version>/`).
    /// - `repos/` checkouts (legacy plugin layout).
    /// - `cache/` as a fallback only when the manifest is missing/unparsable,
    ///   since the cache holds installed plugins.
    ///
    /// `marketplaces/` is intentionally not scanned: it mirrors the full
    /// marketplace catalog, including plugins the user never installed.
    fn plugin_skill_dirs_under(plugins_root: &Path) -> Vec<PathBuf> {
        if !plugins_root.is_dir() {
            return Vec::new();
        }

        let mut roots: Vec<PathBuf> =
            Self::installed_plugin_paths(&plugins_root.join("installed_plugins.json"));
        if roots.is_empty() {
            let cache = plugins_root.join("cache");
            if cache.is_dir() {
                roots.push(cache);
            }
        }
        let repos = plugins_root.join("repos");
        if repos.is_dir() {
            roots.push(repos);
        }

        let mut dirs = std::collections::BTreeSet::new();
        for root in roots {
            Self::collect_plugin_skills_dirs(&root, PLUGIN_SCAN_MAX_DEPTH, &mut dirs);
        }
        dirs.into_iter().collect()
    }

    /// Parse install paths from a Claude Code `installed_plugins.json`
    /// manifest. Tolerates both a list of installs per plugin (version 2) and
    /// a single install object, and skips paths that no longer exist.
    fn installed_plugin_paths(manifest: &Path) -> Vec<PathBuf> {
        let Ok(raw) = std::fs::read_to_string(manifest) else {
            return Vec::new();
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Vec::new();
        };
        let Some(plugins) = value.get("plugins").and_then(|p| p.as_object()) else {
            return Vec::new();
        };

        let mut paths = Vec::new();
        for installs in plugins.values() {
            let installs: Vec<&serde_json::Value> = match installs {
                serde_json::Value::Array(list) => list.iter().collect(),
                other => vec![other],
            };
            for install in installs {
                if let Some(path) = install.get("installPath").and_then(|p| p.as_str()) {
                    let path = PathBuf::from(path);
                    if path.is_dir() {
                        paths.push(path);
                    }
                }
            }
        }
        paths
    }

    /// Recursively collect directories named `skills` that contain at least
    /// one `<name>/SKILL.md`, up to `depth` levels below `root`.
    fn collect_plugin_skills_dirs(
        root: &Path,
        depth: usize,
        out: &mut std::collections::BTreeSet<PathBuf>,
    ) {
        if depth == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() || path.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == ".git" || name == "node_modules" {
                continue;
            }
            if name == "skills" && Self::dir_contains_skill(&path) {
                out.insert(path);
                continue;
            }
            Self::collect_plugin_skills_dirs(&path, depth - 1, out);
        }
    }

    /// True if `dir` has at least one immediate subdirectory with a SKILL.md.
    fn dir_contains_skill(dir: &Path) -> bool {
        std::fs::read_dir(dir).ok().is_some_and(|entries| {
            entries
                .flatten()
                .any(|e| e.path().join("SKILL.md").is_file())
        })
    }

    /// Load skills from a directory and return the number loaded.
    fn load_from_dir(&mut self, dir: &Path, source: SkillSource) -> Result<usize> {
        if !dir.is_dir() {
            return Ok(0);
        }

        let mut count = 0;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_dir() {
                let skill_file = path.join("SKILL.md");
                if skill_file.exists() && self.load_skill_file(&skill_file, source) {
                    count += 1;
                }
            }
        }

        Ok(count)
    }

    /// Parse one discovered `SKILL.md` and register it, or record why it was
    /// rejected. Returns whether the skill loaded.
    fn load_skill_file(&mut self, skill_file: &Path, source: SkillSource) -> bool {
        match Self::parse_skill(skill_file, source) {
            Ok(skill) => {
                self.load_errors.retain(|failed| failed.path != skill_file);
                self.insert_loaded_skill(skill);
                true
            }
            Err(error) => {
                self.load_errors.retain(|failed| failed.path != skill_file);
                self.load_errors.push(SkillLoadError {
                    path: skill_file.to_path_buf(),
                    error: format!("{error:#}"),
                });
                false
            }
        }
    }

    /// `SKILL.md` files that were found but could not be loaded, sorted by
    /// path for stable output.
    pub fn load_errors(&self) -> Vec<&SkillLoadError> {
        let mut errors: Vec<&SkillLoadError> = self.load_errors.iter().collect();
        errors.sort_by(|a, b| a.path.cmp(&b.path));
        errors
    }

    /// Parse a SKILL.md file
    fn parse_skill(path: &Path, source: SkillSource) -> Result<Skill> {
        Self::parse_skill_inner(path, source).map_err(|error| {
            crate::logging::warn(&format!(
                "Failed to parse skill file '{}': {}",
                path.display(),
                error
            ));
            error
        })
    }

    fn parse_skill_inner(path: &Path, source: SkillSource) -> Result<Skill> {
        Self::parse_skill_content(&std::fs::read_to_string(path)?, path.to_path_buf(), source)
    }

    fn parse_skill_content(content: &str, path: PathBuf, source: SkillSource) -> Result<Skill> {
        // Parse YAML frontmatter
        let (frontmatter, body) = Self::parse_frontmatter(content)?;

        let SkillFrontmatter {
            name,
            package,
            description,
            icon,
            mode,
            allowed_tools,
            disable_model_invocation,
            command,
            arguments,
            suggests,
            states,
        } = frontmatter;

        let allowed_tools = allowed_tools.map(|tools| match tools {
            NameList::CommaDelimited(tools) => tools
                .split(',')
                .map(|tool| tool.trim().to_string())
                .collect(),
            NameList::Sequence(tools) => tools,
        });
        let package = package.filter(|p| !p.trim().is_empty()).or_else(|| {
            if source == SkillSource::Bundled || path.file_name()? != "SKILL.md" {
                return None;
            }
            let dir = path.parent()?;
            [
                (".pstack-upstream", "Poteto"),
                (".egm-upstream", "EGM"),
                (".mattpocock-upstream", "Matt"),
            ]
            .into_iter()
            .find_map(|(marker, family)| dir.join(marker).is_file().then(|| family.to_owned()))
        });
        Ok(Skill {
            package,
            name,
            description,
            icon,
            mode,
            allowed_tools,
            disable_model_invocation: disable_model_invocation
                == Some(serde_yaml::Value::Bool(true)),
            command: command
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()),
            arguments: arguments::names(arguments),
            suggests: suggests.map(NameList::into_items).unwrap_or_default(),
            states: states
                .map(NameList::into_items)
                .unwrap_or_default()
                .iter()
                .filter_map(|item| SkillState::parse(item))
                .collect(),
            content: body,
            path,
            source,
            search_text: std::sync::OnceLock::new(),
        })
    }

    /// Parse YAML frontmatter from markdown
    fn parse_frontmatter(content: &str) -> Result<(SkillFrontmatter, String)> {
        let content = content.trim();

        if !content.starts_with("---") {
            anyhow::bail!("Missing YAML frontmatter");
        }

        let rest = &content[3..];
        let end = rest
            .find("---")
            .ok_or_else(|| anyhow::anyhow!("Unclosed frontmatter"))?;

        let yaml = &rest[..end];
        let body = rest[end + 3..].trim().to_string();

        let frontmatter: SkillFrontmatter = match serde_yaml::from_str(yaml) {
            Ok(frontmatter) => frontmatter,
            // Skills written for other agents often carry a long unquoted
            // `description:` containing `: ` (for example "deltas: b.args"),
            // which strict YAML rejects as a nested mapping. Those tools read
            // the field as plain text, so do the same rather than dropping
            // the whole skill.
            // Only for syntax errors: well-formed YAML with a wrong field type
            // is a real mistake and stays an error.
            Err(strict_error) if serde_yaml::from_str::<serde_yaml::Value>(yaml).is_ok() => {
                anyhow::bail!("invalid skill frontmatter: {strict_error}")
            }
            Err(strict_error) => Self::parse_frontmatter_lenient(yaml).ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid YAML frontmatter: {strict_error}. Quote values that contain ': ' \
                     or use a block scalar (description: >-)"
                )
            })?,
        };

        Ok((frontmatter, body))
    }

    /// Fallback for frontmatter that is not valid YAML: read the top-level
    /// recognized fields from individual entries. Returns `None` unless both
    /// required keys are present.
    fn parse_frontmatter_lenient(yaml: &str) -> Option<SkillFrontmatter> {
        fn top_level_key(line: &str) -> Option<(&str, &str)> {
            if line.starts_with([' ', '\t', '#', '-']) {
                return None;
            }
            let (key, rest) = line.split_once(':')?;
            let valid = !key.is_empty()
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            (valid && (rest.is_empty() || rest.starts_with([' ', '\t']))).then_some((key, rest))
        }
        fn unquote(value: &str) -> String {
            let value = value.trim();
            for quote in ['"', '\''] {
                if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
                    return value[1..value.len() - 1].to_string();
                }
            }
            value.to_string()
        }

        let mut entries: Vec<(&str, Vec<&str>)> = Vec::new();
        for line in yaml.lines() {
            if let Some((key, rest)) = top_level_key(line) {
                entries.push((key, vec![rest]));
            } else if let Some((_, lines)) = entries.last_mut() {
                lines.push(line);
            }
        }
        let scalar = |key: &str| -> Option<String> {
            let (_, lines) = entries.iter().find(|(entry, _)| *entry == key)?;
            let first = lines[0].trim();
            // Block scalar indicators (`>-`, `|`) carry no text of their own.
            let head = if first.starts_with(['>', '|']) {
                ""
            } else {
                first
            };
            let joined = std::iter::once(head)
                .chain(lines[1..].iter().map(|line| line.trim()))
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let value = unquote(&joined);
            (!value.is_empty()).then_some(value)
        };

        let name = scalar("name")?;
        let description = scalar("description")?;
        let icon = scalar("icon");
        let disable_model_invocation = entries
            .iter()
            .find(|(key, _)| *key == "disable-model-invocation")
            .and_then(|(_, lines)| match serde_yaml::from_str(lines[0].trim()) {
                Ok(value) => Some(value),
                Err(error) => {
                    crate::logging::warn(&format!(
                        "Ignoring invalid disable-model-invocation for skill {name}: {error}"
                    ));
                    None
                }
            });
        let mode = scalar("mode").and_then(|value| value.parse().ok());
        // An inline `[a, b]`/`a, b` list or one `- item` per following line.
        let list = |key: &str| {
            entries
                .iter()
                .find(|(entry, _)| *entry == key)
                .and_then(|(_, lines)| {
                    let inline = lines[0]
                        .trim()
                        .trim_start_matches('[')
                        .trim_end_matches(']');
                    if !inline.is_empty() {
                        return Some(NameList::CommaDelimited(inline.to_string()));
                    }
                    let items: Vec<String> = lines[1..]
                        .iter()
                        .filter_map(|line| line.trim().strip_prefix('-'))
                        .map(unquote)
                        .filter(|item| !item.is_empty())
                        .collect();
                    (!items.is_empty()).then_some(NameList::Sequence(items))
                })
        };
        let allowed_tools = list("allowed-tools");
        Some(SkillFrontmatter {
            package: scalar("package"),
            name,
            description,
            icon,
            mode,
            allowed_tools,
            command: scalar("command"),
            arguments: scalar("arguments").map(NameList::CommaDelimited),
            suggests: list("suggests"),
            states: list("states"),
            disable_model_invocation,
        })
    }

    /// Get a skill by name
    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.get(name).map(Arc::as_ref)
    }

    /// The skill whose `SKILL.md` is `path`, compared as real paths so a
    /// relative or symlinked spelling matches.
    pub fn skill_at_path(&self, path: &Path) -> Option<&Skill> {
        let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let path = real(path);
        self.skills
            .values()
            .map(Arc::as_ref)
            .find(|skill| real(&skill.path) == path)
    }

    /// `<skill>/<file>` when `path` is inside a skill's directory.
    pub fn skill_file_label(&self, path: &Path) -> Option<String> {
        let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let path = real(path);
        self.skills.values().find_map(|skill| {
            let dir = real(skill.path.parent()?);
            let file = path.strip_prefix(&dir).ok()?;
            Some(format!("{}/{}", skill.name, file.display()))
        })
    }

    /// List all available skills.
    ///
    /// Sorted by skill name so the ordering is deterministic. The backing store
    /// is a `HashMap`, whose iteration order is randomized per instance; without
    /// this sort, two snapshots of the same skill set (e.g. the lock-contended
    /// `self.skills.clone()` fallback in `current_skills_snapshot`) could emit
    /// the "Available Skills" prompt section in different orders. That produces a
    /// system prompt with identical length but different bytes, silently busting
    /// the Anthropic strict-prefix KV cache mid-conversation.
    pub fn list(&self) -> Vec<&Skill> {
        let mut skills: Vec<&Skill> = self.skills.values().map(Arc::as_ref).collect();
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        skills
    }

    /// Reload a specific skill by name
    pub fn reload(&mut self, name: &str) -> Result<bool> {
        // Find the skill's path first
        let definition = self.skills.get(name).map(|s| (&s.path, s.source));

        if let Some((path, source)) = definition {
            if source == SkillSource::Bundled {
                // Embedded in the binary: nothing on disk to re-read or lose.
                Ok(true)
            } else if path.exists() {
                let skill = Self::parse_skill(path, source)?;
                self.skills.insert(skill.name.clone(), Arc::new(skill));
                Ok(true)
            } else {
                // Skill file was deleted
                self.skills.remove(name);
                Ok(false)
            }
        } else {
            Ok(false)
        }
    }

    /// Reload all skills from all locations
    pub fn reload_all(&mut self) -> Result<usize> {
        self.reload_global()
    }

    /// Reload the shared global skill sources (plugins, `~/.jcode/skills/`,
    /// `~/.agents/skills/`) into this registry.
    ///
    /// Project-local skills are intentionally NOT loaded here: they are a
    /// per-session overlay composed at read time via
    /// [`Self::effective_for_working_dir`], so one session's `reload_all`
    /// can never leak its project skills into the shared registry that other
    /// sessions see (issue #457).
    pub fn reload_global(&mut self) -> Result<usize> {
        // The available-skills list is embedded in the static system prompt,
        // so a reload that changes it legitimately invalidates warm KV cache
        // prefixes. Document it so the miss is attributed instead of alarmed.
        crate::cache_invalidation::record(
            "skill reload",
            "reloaded all skills; the skills list in the system prompt may have changed",
        );
        self.skills.clear();
        self.load_errors.clear();
        self.insert_builtin_skills();

        let mut count = 0;

        // Load skills provided by Claude Code plugins/marketplace installs
        // first, so explicit jcode/agents skills with the same name win below.
        if let Some(plugins_root) = Self::claude_plugins_root() {
            count += self.load_plugin_skills_from_root(&plugins_root);
        }

        // Keep the same precedence as load_global: plugins < agents < jcode.
        if let Ok(agents_skills) = crate::storage::user_home_path(".agents/skills")
            && agents_skills.exists()
        {
            count += self.load_from_dir(&agents_skills, SkillSource::User)?;
        }

        // Load from ~/.jcode/skills/ (jcode's own global skills)
        if let Ok(jcode_dir) = crate::storage::jcode_dir() {
            let jcode_skills = jcode_dir.join("skills");
            if jcode_skills.exists() {
                count += self.load_from_dir(&jcode_skills, SkillSource::User)?;
            }
        }

        Ok(count)
    }

    fn insert_loaded_skill(&mut self, skill: Skill) {
        self.insert_shared_skill(Arc::new(skill));
    }

    fn insert_shared_skill(&mut self, skill: Arc<Skill>) {
        if let Some(shadowed) = self.skills.get(&skill.name)
            && shadowed.path != skill.path
            && shadowed.source != SkillSource::Bundled
            && shadow_warning_is_new(&skill.name, &skill.path)
        {
            crate::logging::warn(&format!(
                "Skill '{}' from '{}' shadows '{}'",
                skill.name,
                skill.path.display(),
                shadowed.path.display()
            ));
        }
        self.skills.insert(skill.name.clone(), skill);
    }

    /// Parse `/skill-name` and `/skill-name prompt...` invocations.
    ///
    /// The trailing prompt is kept verbatim apart from surrounding whitespace.
    /// Quotes are intentionally not interpreted as shell syntax, so incomplete
    /// or literal quotes can never put the input path into a continuation state.
    /// Skill command tokens are limited to identifier-like names. In particular,
    /// path separators and filename punctuation are rejected so a terminal file
    /// drop such as `/tmp/screenshot.png` remains ordinary user input.
    pub fn parse_invocation(input: &str) -> Option<SkillInvocation<'_>> {
        let trimmed = input.trim();
        let invocation = trimmed.strip_prefix('/')?;
        let name_end = invocation
            .find(char::is_whitespace)
            .unwrap_or(invocation.len());
        let name = &invocation[..name_end];
        if name.is_empty()
            || !name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        {
            return None;
        }

        let prompt = invocation[name_end..].trim();
        let prompt = match prompt.as_bytes() {
            [b'"', .., b'"'] | [b'\'', .., b'\''] if prompt.len() >= 2 => {
                &prompt[1..prompt.len() - 1]
            }
            _ => prompt,
        };
        Some(SkillInvocation {
            name,
            prompt: (!prompt.is_empty()).then_some(prompt),
        })
    }

    /// Return true if a skill with the given name is currently loaded.
    pub fn contains(&self, name: &str) -> bool {
        self.skills.contains_key(name)
    }
}

/// A skill recommended/curated by jcode that the user may want to install.
#[derive(Debug, Clone, Copy)]
pub struct EndorsedSkill {
    /// Skill name (matches the `name` field in SKILL.md and the slash command).
    pub name: &'static str,
    /// One-line description of what the skill does.
    pub description: &'static str,
    /// Grouping label used to organize the endorsed list (e.g. "jcode",
    /// "NVIDIA CUDA-X").
    pub category: &'static str,
    /// Where users can get the skill (repo path, URL, or short note).
    pub source: &'static str,
    /// Optional install command/hint shown when the skill is not installed.
    pub install: Option<&'static str>,
}

/// Curated list of skills endorsed by jcode. Used by the `/skills` command to
/// show users which recommended skills they have installed and which they are
/// missing. This is the single source of truth for endorsed skills.
///
/// The NVIDIA CUDA-X entries mirror the official NVIDIA-verified catalog at
/// <https://github.com/NVIDIA/skills>; install them with
/// `npx skills add nvidia/skills --skill <name> --yes`.
pub const ENDORSED_SKILLS: &[EndorsedSkill] = &[
    EndorsedSkill {
        name: "optimization",
        description: "Improve performance, latency, throughput, memory usage, or general efficiency by defining metrics, measuring, attributing bottlenecks, and prioritizing macro-optimizations.",
        category: "jcode",
        source: "bundled in jcode repo (.jcode/skills/optimization)",
        install: None,
    },
    EndorsedSkill {
        name: "todo-planning-skill",
        description: "Create thorough, well-structured todo lists for long tasks, including reflection, static analysis, verification, and next-step updates.",
        category: "jcode",
        source: "bundled with jcode / Claude Code skills",
        install: None,
    },
    EndorsedSkill {
        name: "firefox-browser",
        description: "Control the user's Firefox browser with their logins and cookies intact to browse, fill forms, click, screenshot, and read authenticated pages.",
        category: "jcode",
        source: "bundled with jcode / Claude Code skills",
        install: None,
    },
    // Anthropic official skills (github.com/anthropics/skills, Apache-2.0).
    EndorsedSkill {
        name: "frontend-design",
        description: "Create distinctive, production-grade frontend interfaces with high design quality (web components, pages, apps). Generates creative, polished code that avoids generic AI aesthetics.",
        category: "Anthropic Design",
        source: "anthropics/skills (official Anthropic catalog)",
        install: Some(
            "npx skills add anthropics/skills --skill frontend-design --yes (or Claude Code: /plugin marketplace add anthropics/skills)",
        ),
    },
    // NVIDIA CUDA-X / GPU accelerated-computing skills from the official
    // NVIDIA-verified catalog (github.com/NVIDIA/skills).
    EndorsedSkill {
        name: "cuopt-developer",
        description: "Modify, build, test, debug, and contribute to NVIDIA cuOpt (C++/CUDA, Python, server, CI) — solver internals, PRs, DCO, and code conventions.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cuopt-developer --yes"),
    },
    EndorsedSkill {
        name: "cuopt-install",
        description: "Install NVIDIA cuOpt for Python, C, or server via pip, conda, or Docker, and verify the install.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cuopt-install --yes"),
    },
    EndorsedSkill {
        name: "cuopt-numerical-optimization-api-c",
        description: "Solve LP, MILP, and QP (beta) with the cuOpt C API for embedding optimization in C/C++.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some(
            "npx skills add nvidia/skills --skill cuopt-numerical-optimization-api-c --yes",
        ),
    },
    EndorsedSkill {
        name: "cuopt-numerical-optimization-api-cli",
        description: "Solve LP, MILP, and QP (beta) with cuOpt from MPS files via the cuopt_cli command line.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some(
            "npx skills add nvidia/skills --skill cuopt-numerical-optimization-api-cli --yes",
        ),
    },
    EndorsedSkill {
        name: "cuopt-numerical-optimization-api-python",
        description: "Solve LP, MILP, and QP (beta) with the cuOpt Python API — linear/quadratic objectives, integer variables, scheduling, portfolio, and least squares.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some(
            "npx skills add nvidia/skills --skill cuopt-numerical-optimization-api-python --yes",
        ),
    },
    EndorsedSkill {
        name: "cuopt-numerical-optimization-formulation",
        description: "LP, MILP, and QP concepts and formulation patterns (parameters, constraints, decisions, objective). Concepts only; no API.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some(
            "npx skills add nvidia/skills --skill cuopt-numerical-optimization-formulation --yes",
        ),
    },
    EndorsedSkill {
        name: "cuopt-routing-api-python",
        description: "Solve vehicle routing (VRP, TSP, PDP) with the cuOpt Python API.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cuopt-routing-api-python --yes"),
    },
    EndorsedSkill {
        name: "cuopt-routing-formulation",
        description: "Vehicle routing (VRP, TSP, PDP) problem types and data requirements. Domain concepts; no API or interface.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cuopt-routing-formulation --yes"),
    },
    EndorsedSkill {
        name: "cuopt-server-api-python",
        description: "Run the cuOpt REST server — start it, call endpoints, and use Python/curl client examples.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cuopt-server-api-python --yes"),
    },
    EndorsedSkill {
        name: "cuopt-server-common",
        description: "Understand what the cuOpt REST server does and how requests flow. Concepts only; no deploy or client code.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cuopt-server-common --yes"),
    },
    EndorsedSkill {
        name: "cuopt-user-rules",
        description: "Base rules for end users calling NVIDIA cuOpt (routing/LP/MILP/QP/install/server).",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cuopt-user-rules --yes"),
    },
    EndorsedSkill {
        name: "cupynumeric-install",
        description: "Install and verify NVIDIA cuPyNumeric (NumPy/SciPy on multi-node multi-GPU) for Python — requirements, commands, and verification.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cupynumeric-install --yes"),
    },
    EndorsedSkill {
        name: "cupynumeric-migration-readiness",
        description: "Assess NumPy code before porting to cuPyNumeric — which patterns scale on GPU, what must be refactored, and a READY/REFACTOR/NOT-RECOMMENDED verdict.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cupynumeric-migration-readiness --yes"),
    },
    EndorsedSkill {
        name: "cupynumeric-hdf5",
        description: "Read and write large cuPyNumeric arrays to HDF5 with Legate's parallel, distributed HDF5 I/O (legate.io.hdf5), including GPUDirect Storage.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cupynumeric-hdf5 --yes"),
    },
    EndorsedSkill {
        name: "cupynumeric-parallel-data-load",
        description: "Load sharded on-disk datasets (.npy, Parquet/Arrow, raw binary, sharded HDF5) into a distributed cuPyNumeric ndarray via manual partition + leaf task launch.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cupynumeric-parallel-data-load --yes"),
    },
    EndorsedSkill {
        name: "accelerated-computing-cudf",
        description: "Official NVIDIA guidance for cuDF GPU DataFrames, pandas acceleration, dask-cuDF, ETL, joins, groupby, CSV/Parquet I/O, and multi-GPU DataFrame workloads.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill accelerated-computing-cudf --yes"),
    },
    EndorsedSkill {
        name: "cudaq-guide",
        description: "NVIDIA CUDA-Q (CUDA Quantum) onboarding guide for installation, test programs, GPU simulation, QPU hardware, and quantum applications.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill cudaq-guide --yes"),
    },
    EndorsedSkill {
        name: "tilegym-adding-cutile-kernel",
        description: "Add a new cuTile GPU kernel operator to NVIDIA TileGym — dispatch registration, cuTile backend implementation, exports, tests, and benchmarks.",
        category: "NVIDIA CUDA-X",
        source: "NVIDIA/skills (official NVIDIA-verified catalog)",
        install: Some("npx skills add nvidia/skills --skill tilegym-adding-cutile-kernel --yes"),
    },
];

/// Return the curated list of skills endorsed by jcode.
pub fn endorsed_skills() -> &'static [EndorsedSkill] {
    ENDORSED_SKILLS
}

/// Whether a skill with this name and no explicit `mode:` frontmatter is a
/// session mode. Every client (TUI picker, Desktop picker, runtime snapshot)
/// classifies through this one rule, so a skill never shows as a mode in one
/// place and as a plain skill in another.
pub fn name_implies_mode(name: &str) -> bool {
    name.ends_with("-mode")
}

/// These workflows each choose the next step for the session. Other pins
/// (for example native-ui) augment a workflow and survive switching it.
pub fn is_workflow_mode(name: &str) -> bool {
    matches!(name, "poteto-mode" | "matt-mode" | "egm-mode")
}

pub fn toggle_session_mode(pins: &mut Vec<String>, name: &str) {
    if let Some(index) = pins.iter().position(|pin| pin == name) {
        pins.remove(index);
    } else {
        if is_workflow_mode(name) {
            pins.retain(|pin| !is_workflow_mode(pin));
        }
        pins.push(name.to_owned());
    }
}

impl Skill {
    pub fn source(&self) -> SkillSource {
        self.source
    }

    /// Picker metadata shared by the runtime listing and local fallback.
    pub fn listing_entry(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name, "description": self.description, "icon": self.icon,
            "package": self.package, "mode": self.is_mode(), "path": self.path, "source": self.source(),
            "allowed_tools": self.allowed_tools,
            "suggests": self.suggests, "states": self.states,
        })
    }

    /// Skills this mode proposes while it is pinned.
    pub fn suggests(&self) -> &[String] {
        &self.suggests
    }

    /// States this mode declares, in declaration order.
    pub fn states(&self) -> &[SkillState] {
        &self.states
    }

    /// Whether this skill acts as a session mode: an explicit `mode:`
    /// frontmatter value wins, otherwise the name decides.
    pub fn is_mode(&self) -> bool {
        self.mode.unwrap_or_else(|| name_implies_mode(&self.name))
    }

    /// Load additional files from the skill directory
    pub fn load_file(&self, filename: &str) -> Result<String> {
        let skill_dir = self
            .path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("No parent dir"))?;
        let file_path = skill_dir.join(filename);
        Ok(std::fs::read_to_string(file_path)?)
    }

    pub fn as_memory_entry(&self) -> jcode_memory_types::MemoryEntry {
        let now = Utc::now() - chrono::Duration::days(365);
        let mut entry = jcode_memory_types::MemoryEntry::new(
            jcode_memory_types::MemoryCategory::Custom("Skills".to_string()),
            format!(
                "Use skill `/{} ` when relevant.\n\n{}",
                self.name,
                self.get_prompt()
            ),
        )
        .with_id(format!("skill:{}", self.name))
        .with_tags(vec!["skill".to_string(), self.name.clone()])
        .with_source("skill_registry")
        .with_trust(jcode_memory_types::TrustLevel::Medium)
        .with_timestamps(now, now);
        // Use the precomputed skill search text rather than the tag-derived one.
        entry.search_text = self
            .search_text
            .get_or_init(|| build_skill_search_text(&self.name, &self.description, &self.content))
            .clone();
        entry
    }
}

fn build_skill_search_text(name: &str, description: &str, content: &str) -> String {
    normalize_skill_search_text(&format!("{}\n{}\n{}", name, description, content))
}

fn normalize_skill_search_text(text: &str) -> String {
    // Single pass: lowercase, map non-alphanumerics to separators, and
    // collapse whitespace runs. Equivalent to lowercase -> map -> split -> join.
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(c);
        } else {
            pending_space = true;
        }
    }
    out
}

#[cfg(test)]
#[path = "skill_tests.rs"]
mod tests;
