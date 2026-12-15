use crate::diff::{self, DiffStats};
use crate::template::{self, Expansion, RenderTrace};
use serde::Serialize;
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const UNREADABLE_UTF8_DESCRIPTION: &str = "[unreadable: invalid UTF-8]";
const HISTORY_DIR_NAME: &str = ".history";
const LEGACY_BACKUP_REVISION: &str = "bak";
const CURSOR_PREFIX: &str = "after:";
const MAX_HISTORY_REVISIONS: usize = 50;
pub const MIN_BACKUP_RETENTION: usize = 1;
pub const MAX_TAG_LEN: usize = 32;
pub const MAX_TAGS_PER_PROMPT: usize = 32;
const MAX_DESCRIPTION_LEN: usize = 200;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PromptMetadata {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptDocument {
    pub raw: String,
    pub body: String,
    pub metadata: PromptMetadata,
}

#[derive(Debug, Clone, Serialize)]
pub struct PromptSummary {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PromptEntry {
    pub summary: PromptSummary,
    pub content: Option<String>,
    pub body: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ListQuery<'a> {
    pub prefix: Option<&'a str>,
    pub query: Option<&'a str>,
    pub tags: &'a [String],
    pub cursor: Option<&'a str>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct PromptPage {
    pub entries: Vec<PromptEntry>,
    pub next_cursor: Option<String>,
    pub total_matched: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptRevision {
    pub revision: String,
    pub version: String,
    pub description: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestoreOutcome {
    pub name: String,
    pub restored_from: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptDiff {
    pub name: String,
    pub base_revision: String,
    pub base_version: String,
    pub target_label: String,
    pub target_version: String,
    pub identical: bool,
    pub stats: DiffStats,
    pub unified: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RenameOutcome {
    pub from: String,
    pub to: String,
    pub version: String,
    pub overwritten: bool,
    pub moved_history_revisions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CopyOutcome {
    pub from: String,
    pub to: String,
    pub version: String,
    pub overwritten: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrunePromptReport {
    pub name: String,
    pub total_before: usize,
    pub kept: usize,
    pub pruned: usize,
    pub reclaimed_bytes: u64,
    pub pruned_revisions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PruneReport {
    pub keep: usize,
    pub dry_run: bool,
    pub prompts_scanned: usize,
    pub prompts_pruned: usize,
    pub total_pruned: usize,
    pub total_kept: usize,
    pub reclaimed_bytes: u64,
    pub prompts: Vec<PrunePromptReport>,
}

#[derive(Debug, Clone)]
struct RevisionCandidate {
    info: PromptRevision,
    path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct PromptStore {
    root: PathBuf,
}

impl PromptStore {
    pub fn from_environment() -> Result<Self, String> {
        if let Some(root) = env::var_os("EXPANDER_MCP_DIR").filter(|value| !value.is_empty()) {
            return Ok(Self::new(PathBuf::from(root)));
        }

        let root = if cfg!(windows) {
            env::var_os("APPDATA")
                .map(PathBuf::from)
                .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from))
                .ok_or_else(|| "could not determine the user data directory".to_string())?
                .join("expander-mcp")
                .join("prompts")
        } else if let Some(data_home) =
            env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty())
        {
            PathBuf::from(data_home)
                .join("expander-mcp")
                .join("prompts")
        } else {
            env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| "HOME is not set".to_string())?
                .join(".local")
                .join("share")
                .join("expander-mcp")
                .join("prompts")
        };

        Ok(Self::new(root))
    }

    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Saves `content`, keeping the version it replaces as `.<name>.md.bak`.
    pub fn set(&self, name: &str, content: &str) -> Result<(), String> {
        self.set_checked(name, content, None)
    }

    /// Like [`set`](Self::set), but when `expected_version` is given the save is refused
    /// if the prompt no longer matches that [`version`], so an edit made from an earlier
    /// read cannot silently overwrite a newer change.
    pub fn set_checked(
        &self,
        name: &str,
        content: &str,
        expected_version: Option<&str>,
    ) -> Result<(), String> {
        validate_name(name)?;
        if content.trim().is_empty() {
            return Err("prompt content cannot be empty".into());
        }
        let destination = self.path_for(name);
        if destination.is_symlink() {
            return Err(format!("prompt '{name}' cannot be a symbolic link"));
        }

        if let Some(expected) = expected_version {
            if version(&self.get(name)?) != expected {
                return Err(format!(
                    "prompt '{name}' changed since it was read; read it again and reapply the change"
                ));
            }
        }

        fs::create_dir_all(&self.root)
            .map_err(|error| format!("could not create {}: {error}", self.root.display()))?;

        if destination.is_symlink() {
            return Err(format!("prompt '{name}' cannot be a symbolic link"));
        }
        if destination.is_file() {
            let existing = fs::read(&destination)
                .map_err(|error| format!("could not back up {}: {error}", destination.display()))?;
            self.record_backup(name, &existing)?;
        }

        write_atomic(&destination, content.as_bytes())
    }

    /// Saves `body` with optional frontmatter metadata (`tags`, `description`), returning
    /// the saved content's version hash. When metadata is empty, the file stays plain Markdown.
    pub fn set_with_metadata(
        &self,
        name: &str,
        body: &str,
        metadata: &PromptMetadata,
        expected_version: Option<&str>,
    ) -> Result<String, String> {
        let formatted = format_document(body, metadata)?;
        self.set_checked(name, &formatted, expected_version)?;
        Ok(version(&formatted))
    }

    pub fn get(&self, name: &str) -> Result<String, String> {
        validate_name(name)?;
        let path = self.path_for(name);
        if path.is_symlink() {
            return Err(format!("prompt '{name}' cannot be a symbolic link"));
        }
        let bytes = fs::read(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                format!("prompt '{name}' was not found")
            } else {
                format!("could not read {}: {error}", path.display())
            }
        })?;
        String::from_utf8(bytes)
            .map_err(|_| format!("prompt '{name}' is corrupted (not valid UTF-8)"))
    }

    pub fn get_document(&self, name: &str) -> Result<PromptDocument, String> {
        let raw = self.get(name)?;
        Ok(parse_document(&raw))
    }

    /// Loads `name` and recursively resolves any `{{> prompt_name}}` include directives
    /// using stripped prompt bodies, with cycle detection and bounded recursion depth.
    pub fn resolve_body(&self, name: &str) -> Result<String, String> {
        let doc = self.get_document(name)?;
        template::resolve_includes(Some(name), &doc.body, template::MAX_INCLUDE_DEPTH, |dep| {
            self.get_document(dep).map(|included| included.body)
        })
        .map_err(|error| error.to_string())
    }

    /// Loads `name`, resolves `{{> prompt_name}}` includes, and expands all placeholders in one pass.
    pub fn expand_prompt(
        &self,
        name: &str,
        arguments: &str,
        named: &HashMap<String, String>,
    ) -> Result<Expansion, String> {
        let doc = self.get_document(name)?;
        template::expand_with_includes(
            Some(name),
            &doc.body,
            arguments,
            named,
            template::MAX_INCLUDE_DEPTH,
            |dep| self.get_document(dep).map(|included| included.body),
        )
        .map_err(|error| error.to_string())
    }

    /// Loads `name`, resolves includes, expands placeholders, and returns a deterministic
    /// [`RenderTrace`] detailing the include chain, resolved variables, defaults, and stats.
    pub fn render_traced(
        &self,
        name: &str,
        arguments: &str,
        named: &HashMap<String, String>,
    ) -> Result<RenderTrace, String> {
        let doc = self.get_document(name)?;
        template::expand_with_includes_traced(
            name,
            &doc.body,
            arguments,
            named,
            template::MAX_INCLUDE_DEPTH,
            |dep| self.get_document(dep).map(|included| included.body),
        )
        .map_err(|error| error.to_string())
    }

    pub fn exists(&self, name: &str) -> Result<bool, String> {
        validate_name(name)?;
        let path = self.path_for(name);
        ensure_not_symlink(&path, &format!("prompt '{name}'"))?;
        Ok(path.is_file())
    }

    #[cfg(test)]
    pub fn list(&self) -> Result<Vec<PromptSummary>, String> {
        Ok(self
            .list_entries()?
            .into_iter()
            .map(|entry| entry.summary)
            .collect())
    }

    pub fn list_entries(&self) -> Result<Vec<PromptEntry>, String> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }

        let mut prompts = Vec::new();
        let entries = fs::read_dir(&self.root)
            .map_err(|error| format!("could not read {}: {error}", self.root.display()))?;

        for entry in entries {
            let entry = entry.map_err(|error| format!("could not read prompt entry: {error}"))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
            if !file_type.is_file()
                || path.extension().and_then(|value| value.to_str()) != Some("md")
            {
                continue;
            }
            let Some(name) = path
                .file_stem()
                .and_then(|value| value.to_str())
                .map(str::to_owned)
            else {
                continue;
            };
            if validate_name(&name).is_err() {
                continue;
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("could not read prompt '{name}': {error}")),
            };
            let (description, tags, content, body) = match String::from_utf8(bytes) {
                Ok(raw) => {
                    let doc = parse_document(&raw);
                    let description = summary_description(&doc);
                    (
                        description,
                        doc.metadata.tags,
                        Some(doc.raw),
                        Some(doc.body),
                    )
                }
                Err(_) => (
                    UNREADABLE_UTF8_DESCRIPTION.to_string(),
                    Vec::new(),
                    None,
                    None,
                ),
            };
            prompts.push(PromptEntry {
                summary: PromptSummary {
                    name,
                    description,
                    tags,
                },
                content,
                body,
            });
        }

        prompts.sort_by(|left, right| left.summary.name.cmp(&right.summary.name));
        Ok(prompts)
    }

    /// Lists prompts filtered by optional prefix, tags, and case-insensitive substring query,
    /// with deterministic keyset cursor pagination.
    pub fn list_page(&self, params: &ListQuery<'_>) -> Result<PromptPage, String> {
        if params.limit == Some(0) {
            return Err("limit must be at least 1".into());
        }
        let after_name = match params.cursor {
            None => None,
            Some(raw) => Some(decode_cursor(raw)?),
        };
        let prefix = params.prefix.filter(|value| !value.is_empty());
        let needle = params
            .query
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_lowercase);
        let required_tags = normalize_tags(params.tags)?;

        let mut matched: Vec<PromptEntry> = self
            .list_entries()?
            .into_iter()
            .filter(|entry| {
                if let Some(prefix) = prefix {
                    if !entry.summary.name.starts_with(prefix) {
                        return false;
                    }
                }
                if !required_tags.is_empty()
                    && !required_tags
                        .iter()
                        .all(|tag| entry.summary.tags.binary_search(tag).is_ok())
                {
                    return false;
                }
                if let Some(needle) = needle.as_deref() {
                    let in_name = entry.summary.name.to_lowercase().contains(needle);
                    let in_desc = entry.summary.description.to_lowercase().contains(needle);
                    let in_tags = entry.summary.tags.iter().any(|tag| tag.contains(needle));
                    let in_body = entry
                        .body
                        .as_deref()
                        .or(entry.content.as_deref())
                        .is_some_and(|text| text.to_lowercase().contains(needle));
                    if !(in_name || in_desc || in_tags || in_body) {
                        return false;
                    }
                }
                true
            })
            .collect();

        let total_matched = matched.len();
        if let Some(after) = after_name {
            matched.retain(|entry| entry.summary.name.as_str() > after);
        }

        let next_cursor = match params.limit {
            Some(limit) if matched.len() > limit => {
                matched.truncate(limit);
                matched
                    .last()
                    .map(|entry| encode_cursor(&entry.summary.name))
            }
            _ => None,
        };

        Ok(PromptPage {
            entries: matched,
            next_cursor,
            total_matched,
        })
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        validate_name(name)?;
        let path = self.path_for(name);
        ensure_not_symlink(&path, &format!("prompt '{name}'"))?;
        let existing = fs::read(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                format!("prompt '{name}' was not found")
            } else {
                format!("could not read {}: {error}", path.display())
            }
        })?;
        self.record_backup(name, &existing)?;
        fs::remove_file(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                format!("prompt '{name}' was not found")
            } else {
                format!("could not delete {}: {error}", path.display())
            }
        })
    }

    /// Atomically copies prompt `from` to `to`, preserving frontmatter metadata and leaving
    /// `from` untouched. Refuses symlinks and refuses overwriting an existing `to` unless `force`
    /// is true (in which case the overwritten prompt is backed up first).
    pub fn copy(&self, from: &str, to: &str, force: bool) -> Result<CopyOutcome, String> {
        validate_name(from)?;
        validate_name(to)?;
        if from == to {
            return Err(format!(
                "source and destination prompt names must differ ('{from}')"
            ));
        }

        let source_path = self.path_for(from);
        let dest_path = self.path_for(to);
        ensure_not_symlink(&source_path, &format!("prompt '{from}'"))?;
        ensure_not_symlink(&dest_path, &format!("prompt '{to}'"))?;
        ensure_not_symlink(
            &self.backup_path_for(to),
            &format!("backup for prompt '{to}'"),
        )?;

        let content = self.get(from)?;
        if content.trim().is_empty() {
            return Err(format!("prompt '{from}' is empty"));
        }

        let dest_exists = inspect_regular_file(&dest_path, &format!("prompt '{to}'"))?;
        if dest_exists && !force {
            return Err(format!("prompt '{to}' already exists"));
        }

        fs::create_dir_all(&self.root)
            .map_err(|error| format!("could not create {}: {error}", self.root.display()))?;

        if force {
            if dest_exists {
                ensure_not_symlink(&dest_path, &format!("prompt '{to}'"))?;
                let existing = fs::read(&dest_path).map_err(|error| {
                    format!("could not back up {}: {error}", dest_path.display())
                })?;
                self.record_backup(to, &existing)?;
            }
            ensure_not_symlink(&dest_path, &format!("prompt '{to}'"))?;
            write_atomic(&dest_path, content.as_bytes())?;
        } else {
            match write_atomic_create_new(&dest_path, content.as_bytes()) {
                Ok(()) => {}
                Err(CreateNewError::AlreadyExists) => {
                    return Err(format!("prompt '{to}' already exists"));
                }
                Err(CreateNewError::Io(message)) => return Err(message),
            }
        }

        Ok(CopyOutcome {
            from: from.to_string(),
            to: to.to_string(),
            version: version(&content),
            overwritten: dest_exists,
        })
    }

    /// Atomically renames prompt `from` to `to`, migrating backup history and refusing symlinks
    /// or collisions unless `force` is true (in which case any replaced `to` is backed up first).
    pub fn rename(&self, from: &str, to: &str, force: bool) -> Result<RenameOutcome, String> {
        validate_name(from)?;
        validate_name(to)?;
        if from == to {
            return Err(format!(
                "source and destination prompt names must differ ('{from}')"
            ));
        }

        let source_path = self.path_for(from);
        let dest_path = self.path_for(to);
        let source_backup = self.backup_path_for(from);
        let dest_backup = self.backup_path_for(to);
        let history_root = self.history_root();
        let source_history_dir = self.history_dir_for(from);
        let dest_history_dir = self.history_dir_for(to);

        ensure_not_symlink(&source_path, &format!("prompt '{from}'"))?;
        ensure_not_symlink(&dest_path, &format!("prompt '{to}'"))?;
        ensure_not_symlink(&source_backup, &format!("backup for prompt '{from}'"))?;
        ensure_not_symlink(&dest_backup, &format!("backup for prompt '{to}'"))?;
        ensure_safe_directory(&history_root, "history directory")?;
        ensure_safe_directory(
            &source_history_dir,
            &format!("history directory for prompt '{from}'"),
        )?;
        ensure_safe_directory(
            &dest_history_dir,
            &format!("history directory for prompt '{to}'"),
        )?;

        let content = self.get(from)?;
        if content.trim().is_empty() {
            return Err(format!("prompt '{from}' is empty"));
        }

        let dest_exists = inspect_regular_file(&dest_path, &format!("prompt '{to}'"))?;
        if dest_exists && !force {
            return Err(format!("prompt '{to}' already exists"));
        }

        // Pre-validate source history entries for symlinks before mutating anything.
        if source_history_dir.exists() {
            let _ = self.read_history_files(from, &source_history_dir)?;
        }
        if dest_history_dir.exists() {
            let _ = self.read_history_files(to, &dest_history_dir)?;
        }

        fs::create_dir_all(&self.root)
            .map_err(|error| format!("could not create {}: {error}", self.root.display()))?;

        if force {
            if dest_exists {
                ensure_not_symlink(&dest_path, &format!("prompt '{to}'"))?;
                let existing = fs::read(&dest_path).map_err(|error| {
                    format!("could not back up {}: {error}", dest_path.display())
                })?;
                self.record_backup(to, &existing)?;
            }
            ensure_not_symlink(&dest_path, &format!("prompt '{to}'"))?;
            write_atomic(&dest_path, content.as_bytes())?;
        } else {
            match write_atomic_create_new(&dest_path, content.as_bytes()) {
                Ok(()) => {}
                Err(CreateNewError::AlreadyExists) => {
                    return Err(format!("prompt '{to}' already exists"));
                }
                Err(CreateNewError::Io(message)) => return Err(message),
            }
        }

        if let Err(error) = fs::remove_file(&source_path) {
            if !dest_exists {
                let _ = fs::remove_file(&dest_path);
            }
            return Err(format!(
                "could not remove source prompt '{}': {error}",
                source_path.display()
            ));
        }

        let moved_history_revisions = self.migrate_history(from, to, dest_exists)?;

        Ok(RenameOutcome {
            from: from.to_string(),
            to: to.to_string(),
            version: version(&content),
            overwritten: dest_exists,
            moved_history_revisions,
        })
    }

    fn migrate_history(&self, from: &str, to: &str, dest_existed: bool) -> Result<usize, String> {
        let source_history_dir = self.history_dir_for(from);
        let dest_history_dir = self.history_dir_for(to);
        let source_backup = self.backup_path_for(from);
        let dest_backup = self.backup_path_for(to);

        let mut moved = 0usize;

        if source_history_dir.exists() {
            let mut source_files = self.read_history_files(from, &source_history_dir)?;
            source_files
                .sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

            if !dest_history_dir.exists() {
                fs::rename(&source_history_dir, &dest_history_dir).map_err(|error| {
                    format!("could not move history from '{from}' to '{to}': {error}")
                })?;
                moved += source_files.len();
            } else {
                let existing_dest = self.read_history_files(to, &dest_history_dir)?;
                let mut next_seq = existing_dest
                    .iter()
                    .map(|(seq, _, _)| *seq)
                    .max()
                    .unwrap_or(0);
                for (_, _, old_path) in source_files {
                    let bytes = fs::read(&old_path).map_err(|error| {
                        format!("could not read history {}: {error}", old_path.display())
                    })?;
                    next_seq = next_seq.saturating_add(1);
                    let new_path = dest_history_dir
                        .join(format!("{next_seq:06}-{}.md", version_bytes(&bytes)));
                    ensure_not_symlink(&new_path, &format!("history revision for prompt '{to}'"))?;
                    write_atomic(&new_path, &bytes)?;
                    let _ = fs::remove_file(&old_path);
                    moved += 1;
                }
                let _ = fs::remove_dir(&source_history_dir);
                self.prune_history(to, &dest_history_dir)?;
            }
        }

        if let Ok(meta) = fs::symlink_metadata(&source_backup) {
            if meta.is_file() {
                let bytes = fs::read(&source_backup).map_err(|error| {
                    format!("could not read backup for prompt '{from}': {error}")
                })?;
                if !dest_existed && !dest_backup.exists() {
                    ensure_not_symlink(&dest_backup, &format!("backup for prompt '{to}'"))?;
                    write_atomic(&dest_backup, &bytes)?;
                } else {
                    // Preserve legacy-only backup in destination history if not already captured.
                    let dest_versions = self.revision_candidates(to)?;
                    let backup_ver = version_bytes(&bytes);
                    if !dest_versions
                        .iter()
                        .any(|candidate| candidate.info.version == backup_ver)
                    {
                        fs::create_dir_all(&dest_history_dir).map_err(|error| {
                            format!("could not create {}: {error}", dest_history_dir.display())
                        })?;
                        let existing_dest = self.read_history_files(to, &dest_history_dir)?;
                        let next_seq = existing_dest
                            .iter()
                            .map(|(seq, _, _)| *seq)
                            .max()
                            .unwrap_or(0)
                            .saturating_add(1);
                        let new_path =
                            dest_history_dir.join(format!("{next_seq:06}-{backup_ver}.md"));
                        write_atomic(&new_path, &bytes)?;
                        moved += 1;
                    }
                }
                let _ = fs::remove_file(&source_backup);
            }
        }

        Ok(moved)
    }

    fn prune_history(&self, name: &str, prompt_history_dir: &Path) -> Result<(), String> {
        let mut all_files = self.read_history_files(name, prompt_history_dir)?;
        if all_files.len() > MAX_HISTORY_REVISIONS {
            all_files
                .sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
            for (_, _, old_path) in all_files.into_iter().skip(MAX_HISTORY_REVISIONS) {
                let _ = fs::remove_file(old_path);
            }
        }
        Ok(())
    }

    /// Lists saved backup revisions for `name`, ordered newest first.
    pub fn history(&self, name: &str, limit: Option<usize>) -> Result<Vec<PromptRevision>, String> {
        validate_name(name)?;
        if limit == Some(0) {
            return Err("limit must be at least 1".into());
        }
        let mut revisions: Vec<PromptRevision> = self
            .revision_candidates(name)?
            .into_iter()
            .map(|candidate| candidate.info)
            .collect();
        if let Some(limit) = limit {
            revisions.truncate(limit);
        }
        Ok(revisions)
    }

    /// Restores a prompt from its latest backup or a specific revision ID / version hash.
    /// When `expected_version` is given, the restore fails if the current prompt changed.
    pub fn restore_checked(
        &self,
        name: &str,
        revision: Option<&str>,
        expected_version: Option<&str>,
    ) -> Result<RestoreOutcome, String> {
        validate_name(name)?;
        if let Some(selector) = revision {
            validate_revision_selector(selector)?;
        }

        let destination = self.path_for(name);
        ensure_not_symlink(&destination, &format!("prompt '{name}'"))?;

        let current_bytes = match fs::read(&destination) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("could not read {}: {error}", destination.display())),
        };
        let previous_version = current_bytes.as_deref().map(version_bytes);

        if let Some(expected) = expected_version {
            match previous_version.as_deref() {
                Some(current) if current == expected => {}
                Some(_) => {
                    return Err(format!(
                        "prompt '{name}' changed since it was read; read it again and reapply the change"
                    ));
                }
                None => return Err(format!("prompt '{name}' was not found")),
            }
        }

        let candidates = self.revision_candidates(name)?;
        if candidates.is_empty() {
            return Err(format!("no backup history found for prompt '{name}'"));
        }

        let chosen = match revision {
            None => &candidates[0],
            Some(selector) => candidates
                .iter()
                .find(|candidate| {
                    candidate.info.revision == selector || candidate.info.version == selector
                })
                .ok_or_else(|| {
                    format!("backup revision '{selector}' was not found for prompt '{name}'")
                })?,
        };

        ensure_not_symlink(
            &chosen.path,
            &format!(
                "backup revision '{}' for prompt '{name}'",
                chosen.info.revision
            ),
        )?;
        let restored_bytes = fs::read(&chosen.path).map_err(|error| {
            format!(
                "could not read backup revision '{}' for prompt '{name}': {error}",
                chosen.info.revision
            )
        })?;
        let restored_content = String::from_utf8(restored_bytes).map_err(|_| {
            format!(
                "backup revision '{}' for prompt '{name}' is corrupted (not valid UTF-8)",
                chosen.info.revision
            )
        })?;
        if restored_content.trim().is_empty() {
            return Err(format!(
                "backup revision '{}' for prompt '{name}' is empty",
                chosen.info.revision
            ));
        }

        fs::create_dir_all(&self.root)
            .map_err(|error| format!("could not create {}: {error}", self.root.display()))?;
        ensure_not_symlink(&destination, &format!("prompt '{name}'"))?;

        if let Some(existing) = current_bytes {
            self.record_backup(name, &existing)?;
        }

        write_atomic(&destination, restored_content.as_bytes())?;

        Ok(RestoreOutcome {
            name: name.to_string(),
            restored_from: chosen.info.revision.clone(),
            version: version(&restored_content),
            previous_version,
        })
    }

    /// Computes a unified diff from a saved backup revision (defaults to latest backup)
    /// to the current prompt text, or to another saved backup revision when `against` is set.
    pub fn diff(
        &self,
        name: &str,
        revision: Option<&str>,
        against: Option<&str>,
        context_lines: usize,
    ) -> Result<PromptDiff, String> {
        validate_name(name)?;
        if let Some(selector) = revision {
            validate_revision_selector(selector)?;
        }
        if let Some(selector) = against {
            validate_revision_selector(selector)?;
        }

        let candidates = self.revision_candidates(name)?;
        if candidates.is_empty() {
            return Err(format!("no backup history found for prompt '{name}'"));
        }

        let base = select_revision_candidate(name, &candidates, revision)?;
        let base_text = read_revision_text(name, base)?;

        let (target_label, target_text) = match against {
            None => ("current".to_string(), self.get(name)?),
            Some(selector) => {
                let target = select_revision_candidate(name, &candidates, Some(selector))?;
                (
                    target.info.revision.clone(),
                    read_revision_text(name, target)?,
                )
            }
        };

        let result = diff::unified_diff(
            &format!("{name} ({})", base.info.revision),
            &base_text,
            &format!("{name} ({target_label})"),
            &target_text,
            context_lines,
        );

        Ok(PromptDiff {
            name: name.to_string(),
            base_revision: base.info.revision.clone(),
            base_version: version(&base_text),
            target_label,
            target_version: version(&target_text),
            identical: result.identical,
            stats: result.stats,
            unified: result.unified,
        })
    }

    /// Prunes older versioned backup snapshots in `.history/<name>/` while keeping at least
    /// `keep` (>= `MIN_BACKUP_RETENTION`) newest revisions per prompt. Active prompt files
    /// (`<name>.md`) and latest `.bak` files are never modified or deleted.
    ///
    /// When `dry_run` is true, no filesystem mutations occur. When `dry_run` is false, all
    /// targeted history directories and files are validated for symlinks up front and each
    /// prompt's pruned snapshots are staged atomically before unlinking, rolling back on error.
    pub fn prune_backups(
        &self,
        name: Option<&str>,
        keep: usize,
        dry_run: bool,
    ) -> Result<PruneReport, String> {
        if keep < MIN_BACKUP_RETENTION {
            return Err(format!(
                "keep must be at least {MIN_BACKUP_RETENTION} to preserve minimum backup retention"
            ));
        }

        let history_root = self.history_root();
        ensure_safe_directory(&history_root, "history directory")?;

        let target_names: Vec<String> = match name {
            Some(target) => {
                validate_name(target)?;
                ensure_not_symlink(&self.path_for(target), &format!("prompt '{target}'"))?;
                ensure_not_symlink(
                    &self.backup_path_for(target),
                    &format!("backup for prompt '{target}'"),
                )?;
                let dir = self.history_dir_for(target);
                ensure_safe_directory(&dir, &format!("history directory for prompt '{target}'"))?;
                if dir.exists() {
                    vec![target.to_string()]
                } else {
                    Vec::new()
                }
            }
            None => {
                if !history_root.exists() {
                    Vec::new()
                } else {
                    let mut names = Vec::new();
                    let entries = fs::read_dir(&history_root).map_err(|error| {
                        format!("could not read {}: {error}", history_root.display())
                    })?;
                    for entry in entries {
                        let entry = entry.map_err(|error| {
                            format!("could not read history directory entry: {error}")
                        })?;
                        let path = entry.path();
                        let file_type = entry.file_type().map_err(|error| {
                            format!("could not inspect {}: {error}", path.display())
                        })?;
                        if file_type.is_symlink() {
                            return Err(format!(
                                "history entry '{}' cannot be a symbolic link",
                                path.display()
                            ));
                        }
                        if !file_type.is_dir() {
                            continue;
                        }
                        let Some(dir_name) = path
                            .file_name()
                            .and_then(|value| value.to_str())
                            .map(str::to_owned)
                        else {
                            continue;
                        };
                        if validate_name(&dir_name).is_err() {
                            continue;
                        }
                        ensure_not_symlink(
                            &self.path_for(&dir_name),
                            &format!("prompt '{dir_name}'"),
                        )?;
                        ensure_not_symlink(
                            &self.backup_path_for(&dir_name),
                            &format!("backup for prompt '{dir_name}'"),
                        )?;
                        names.push(dir_name);
                    }
                    names.sort();
                    names
                }
            }
        };

        // Pre-validate every targeted history directory and collect pruning plans before any write.
        struct PromptPrunePlan {
            name: String,
            dir: PathBuf,
            total_before: usize,
            kept: usize,
            to_prune: Vec<(String, PathBuf, u64)>,
        }

        let mut plans: Vec<PromptPrunePlan> = Vec::with_capacity(target_names.len());
        for prompt_name in target_names {
            let dir = self.history_dir_for(&prompt_name);
            ensure_safe_directory(
                &dir,
                &format!("history directory for prompt '{prompt_name}'"),
            )?;
            let mut files = self.read_history_files(&prompt_name, &dir)?;
            files.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));

            let total_before = files.len();
            let kept = total_before.min(keep);
            let mut to_prune = Vec::new();
            for (_, rev, path) in files.into_iter().skip(keep) {
                let meta = fs::symlink_metadata(&path).map_err(|error| {
                    format!(
                        "could not inspect backup revision '{rev}' for prompt '{prompt_name}': {error}"
                    )
                })?;
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "history entry for prompt '{prompt_name}' cannot be a symbolic link"
                    ));
                }
                if !meta.is_file() {
                    return Err(format!(
                        "history entry '{rev}' for prompt '{prompt_name}' must be a regular file"
                    ));
                }
                to_prune.push((rev, path, meta.len()));
            }
            plans.push(PromptPrunePlan {
                name: prompt_name,
                dir,
                total_before,
                kept,
                to_prune,
            });
        }

        let mut prompt_reports = Vec::with_capacity(plans.len());
        let mut prompts_pruned = 0usize;
        let mut total_pruned = 0usize;
        let mut total_kept = 0usize;
        let mut total_reclaimed = 0u64;

        for plan in plans {
            let pruned_count = plan.to_prune.len();
            let reclaimed: u64 = plan.to_prune.iter().map(|(_, _, bytes)| *bytes).sum();
            let pruned_revisions: Vec<String> = plan
                .to_prune
                .iter()
                .map(|(rev, _, _)| rev.clone())
                .collect();

            if !dry_run && !plan.to_prune.is_empty() {
                // Stage removals atomically via same-directory renames so concurrent readers
                // never see partially pruned state, rolling back if any rename fails.
                let mut staged: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(plan.to_prune.len());
                for (_, orig_path, _) in &plan.to_prune {
                    ensure_not_symlink(
                        orig_path,
                        &format!("history revision for prompt '{}'", plan.name),
                    )?;
                    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                    let temp_path = plan
                        .dir
                        .join(format!(".expander.prune.{}.{seq}.tmp", std::process::id()));
                    if let Err(error) = fs::rename(orig_path, &temp_path) {
                        for (src, dst) in staged.into_iter().rev() {
                            let _ = fs::rename(dst, src);
                        }
                        return Err(format!(
                            "could not stage backup prune for '{}': {error}",
                            orig_path.display()
                        ));
                    }
                    staged.push((orig_path.clone(), temp_path));
                }

                for (_, temp_path) in staged {
                    fs::remove_file(&temp_path).map_err(|error| {
                        format!(
                            "could not remove pruned backup snapshot '{}': {error}",
                            temp_path.display()
                        )
                    })?;
                }
            }

            if pruned_count > 0 {
                prompts_pruned += 1;
            }
            total_pruned += pruned_count;
            total_kept += plan.kept;
            total_reclaimed = total_reclaimed.saturating_add(reclaimed);

            prompt_reports.push(PrunePromptReport {
                name: plan.name,
                total_before: plan.total_before,
                kept: plan.kept,
                pruned: pruned_count,
                reclaimed_bytes: reclaimed,
                pruned_revisions,
            });
        }

        Ok(PruneReport {
            keep,
            dry_run,
            prompts_scanned: prompt_reports.len(),
            prompts_pruned,
            total_pruned,
            total_kept,
            reclaimed_bytes: total_reclaimed,
            prompts: prompt_reports,
        })
    }

    fn record_backup(&self, name: &str, existing: &[u8]) -> Result<(), String> {
        let backup = self.backup_path_for(name);
        ensure_not_symlink(&backup, &format!("backup for prompt '{name}'"))?;
        write_atomic(&backup, existing)
            .map_err(|error| format!("could not back up prompt '{name}': {error}"))?;

        let history_root = self.history_root();
        ensure_safe_directory(&history_root, "history directory")?;
        let prompt_history_dir = self.history_dir_for(name);
        ensure_safe_directory(
            &prompt_history_dir,
            &format!("history directory for prompt '{name}'"),
        )?;

        fs::create_dir_all(&prompt_history_dir).map_err(|error| {
            format!("could not create {}: {error}", prompt_history_dir.display())
        })?;
        ensure_safe_directory(&history_root, "history directory")?;
        ensure_safe_directory(
            &prompt_history_dir,
            &format!("history directory for prompt '{name}'"),
        )?;

        let existing_files = self.read_history_files(name, &prompt_history_dir)?;
        let next_seq = existing_files
            .iter()
            .map(|(seq, _, _)| *seq)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let revision_file =
            prompt_history_dir.join(format!("{next_seq:06}-{}.md", version_bytes(existing)));
        ensure_not_symlink(
            &revision_file,
            &format!("history revision for prompt '{name}'"),
        )?;
        write_atomic(&revision_file, existing)
            .map_err(|error| format!("could not save history for prompt '{name}': {error}"))?;

        // Prune oldest revisions beyond MAX_HISTORY_REVISIONS (best-effort under concurrency).
        self.prune_history(name, &prompt_history_dir)?;

        Ok(())
    }

    fn revision_candidates(&self, name: &str) -> Result<Vec<RevisionCandidate>, String> {
        let history_root = self.history_root();
        ensure_safe_directory(&history_root, "history directory")?;
        let prompt_history_dir = self.history_dir_for(name);
        ensure_safe_directory(
            &prompt_history_dir,
            &format!("history directory for prompt '{name}'"),
        )?;

        let mut indexed: Vec<(u64, RevisionCandidate)> = Vec::new();
        if prompt_history_dir.exists() {
            for (seq, revision, path) in self.read_history_files(name, &prompt_history_dir)? {
                let bytes = match fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(format!(
                            "could not read backup revision '{revision}' for prompt '{name}': {error}"
                        ));
                    }
                };
                let info = revision_from_bytes(revision, &bytes);
                indexed.push((seq, RevisionCandidate { info, path }));
            }
        }
        indexed.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| right.1.info.revision.cmp(&left.1.info.revision))
        });

        let mut candidates: Vec<RevisionCandidate> = indexed
            .into_iter()
            .map(|(_, candidate)| candidate)
            .collect();

        let backup = self.backup_path_for(name);
        ensure_not_symlink(&backup, &format!("backup for prompt '{name}'"))?;
        if let Ok(meta) = fs::symlink_metadata(&backup) {
            if meta.is_file() {
                let bytes = fs::read(&backup).map_err(|error| {
                    format!("could not read backup for prompt '{name}': {error}")
                })?;
                let info = revision_from_bytes(LEGACY_BACKUP_REVISION.to_string(), &bytes);
                let already_present = candidates
                    .iter()
                    .any(|entry| entry.info.version == info.version);
                if !already_present {
                    candidates.insert(0, RevisionCandidate { info, path: backup });
                }
            }
        }

        Ok(candidates)
    }

    fn read_history_files(
        &self,
        name: &str,
        dir: &Path,
    ) -> Result<Vec<(u64, String, PathBuf)>, String> {
        let mut files = Vec::new();
        let entries = fs::read_dir(dir)
            .map_err(|error| format!("could not read {}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry
                .map_err(|error| format!("could not read history entry for '{name}': {error}"))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
            if file_type.is_symlink() {
                return Err(format!(
                    "history entry for prompt '{name}' cannot be a symbolic link"
                ));
            }
            if !file_type.is_file()
                || path.extension().and_then(|value| value.to_str()) != Some("md")
            {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            if let Some(seq) = parse_revision_stem(stem) {
                files.push((seq, stem.to_string(), path));
            }
        }
        Ok(files)
    }

    fn path_for(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}.md"))
    }

    fn backup_path_for(&self, name: &str) -> PathBuf {
        self.root.join(format!(".{name}.md.bak"))
    }

    fn history_root(&self) -> PathBuf {
        self.root.join(HISTORY_DIR_NAME)
    }

    fn history_dir_for(&self, name: &str) -> PathBuf {
        self.history_root().join(name)
    }
}

enum CreateNewError {
    AlreadyExists,
    Io(String),
}

fn write_atomic_create_new(destination: &Path, bytes: &[u8]) -> Result<(), CreateNewError> {
    let parent = match destination.parent() {
        Some(path) if !path.as_os_str().is_empty() => path,
        Some(_) => Path::new("."),
        None => {
            return Err(CreateNewError::Io(format!(
                "invalid file path: {}",
                destination.display()
            )));
        }
    };
    fs::create_dir_all(parent).map_err(|error| {
        CreateNewError::Io(format!("could not create {}: {error}", parent.display()))
    })?;

    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(".expander.{}.{sequence}.tmp", std::process::id()));

    let write_result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        });
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(CreateNewError::Io(format!(
            "could not write {}: {error}",
            temporary.display()
        )));
    }

    match fs::hard_link(&temporary, destination) {
        Ok(()) => {
            let _ = fs::remove_file(&temporary);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&temporary);
            Err(CreateNewError::AlreadyExists)
        }
        Err(_) => {
            let _ = fs::remove_file(&temporary);
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(destination)
                .and_then(|mut file| {
                    file.write_all(bytes)?;
                    file.sync_all()
                })
                .map_err(|error| {
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        CreateNewError::AlreadyExists
                    } else {
                        CreateNewError::Io(format!(
                            "could not create {}: {error}",
                            destination.display()
                        ))
                    }
                })
        }
    }
}

fn inspect_regular_file(path: &Path, label: &str) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("{label} cannot be a symbolic link"))
        }
        Ok(meta) if !meta.is_file() => Err(format!("{label} must be a regular file")),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

pub fn write_atomic(destination: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = match destination.parent() {
        Some(path) if !path.as_os_str().is_empty() => path,
        Some(_) => Path::new("."),
        None => return Err(format!("invalid file path: {}", destination.display())),
    };
    fs::create_dir_all(parent)
        .map_err(|error| format!("could not create {}: {error}", parent.display()))?;

    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(".expander.{}.{sequence}.tmp", std::process::id()));

    let write_result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        });
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not write {}: {error}", temporary.display()));
    }

    if let Err(first_error) = fs::rename(&temporary, destination) {
        if cfg!(windows) && destination.exists() {
            if let Err(error) = fs::remove_file(destination) {
                let _ = fs::remove_file(&temporary);
                return Err(format!(
                    "could not replace {}: {error}",
                    destination.display()
                ));
            }
            if let Err(error) = fs::rename(&temporary, destination) {
                let _ = fs::remove_file(&temporary);
                return Err(format!(
                    "could not move file into place after {first_error}: {error}"
                ));
            }
        } else {
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "could not save {}: {first_error}",
                destination.display()
            ));
        }
    }

    Ok(())
}

/// A short fingerprint of a prompt's text (64-bit FNV-1a), stable across builds.
pub fn version(content: &str) -> String {
    version_bytes(content.as_bytes())
}

fn version_bytes(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}")
}

fn select_revision_candidate<'a>(
    name: &str,
    candidates: &'a [RevisionCandidate],
    selector: Option<&str>,
) -> Result<&'a RevisionCandidate, String> {
    match selector {
        None => Ok(&candidates[0]),
        Some(selector) => candidates
            .iter()
            .find(|candidate| {
                candidate.info.revision == selector || candidate.info.version == selector
            })
            .ok_or_else(|| {
                format!("backup revision '{selector}' was not found for prompt '{name}'")
            }),
    }
}

fn read_revision_text(name: &str, candidate: &RevisionCandidate) -> Result<String, String> {
    ensure_not_symlink(
        &candidate.path,
        &format!(
            "backup revision '{}' for prompt '{name}'",
            candidate.info.revision
        ),
    )?;
    let bytes = fs::read(&candidate.path).map_err(|error| {
        format!(
            "could not read backup revision '{}' for prompt '{name}': {error}",
            candidate.info.revision
        )
    })?;
    String::from_utf8(bytes).map_err(|_| {
        format!(
            "backup revision '{}' for prompt '{name}' is corrupted (not valid UTF-8)",
            candidate.info.revision
        )
    })
}

fn revision_from_bytes(revision: String, bytes: &[u8]) -> PromptRevision {
    let description = match std::str::from_utf8(bytes) {
        Ok(content) => summary_description(&parse_document(content)),
        Err(_) => UNREADABLE_UTF8_DESCRIPTION.to_string(),
    };
    PromptRevision {
        revision,
        version: version_bytes(bytes),
        description,
        bytes: bytes.len(),
    }
}

fn parse_revision_stem(stem: &str) -> Option<u64> {
    let (seq_part, hash_part) = stem.split_once('-')?;
    if seq_part.is_empty()
        || !seq_part.bytes().all(|b| b.is_ascii_digit())
        || hash_part.len() != 16
        || !hash_part
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    seq_part.parse::<u64>().ok()
}

fn encode_cursor(name: &str) -> String {
    format!("{CURSOR_PREFIX}{name}")
}

fn decode_cursor(cursor: &str) -> Result<&str, String> {
    let Some(name) = cursor.strip_prefix(CURSOR_PREFIX) else {
        return Err(format!("invalid cursor '{cursor}'"));
    };
    validate_name(name).map_err(|_| format!("invalid cursor '{cursor}'"))?;
    Ok(name)
}

fn validate_revision_selector(selector: &str) -> Result<(), String> {
    if selector.is_empty()
        || selector.len() > 128
        || selector.contains("..")
        || !selector
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!("invalid revision selector '{selector}'"));
    }
    Ok(())
}

fn ensure_not_symlink(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("{label} cannot be a symbolic link"))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

fn ensure_safe_directory(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("{label} cannot be a symbolic link"))
        }
        Ok(meta) if !meta.is_dir() => Err(format!("{label} must be a directory")),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

pub(crate) fn validate_name(name: &str) -> Result<(), String> {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return Err("prompt name cannot be empty".into());
    };
    if !first.is_ascii_alphanumeric()
        || name.len() > 64
        || name.ends_with('.')
        || name.contains("..")
        || !characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
    {
        return Err(
            "prompt names must start with a letter or number, contain only letters, numbers, '.', '-' or '_', not contain '..' or end with '.' (64 characters max)"
                .into(),
        );
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
        return Err(format!(
            "prompt name '{name}' is reserved on Windows and cannot be used"
        ));
    }
    Ok(())
}

fn summary_description(doc: &PromptDocument) -> String {
    if let Some(description) = doc
        .metadata
        .description
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return first_line(description);
    }
    first_line(&doc.body)
}

/// Validates and normalizes a single prompt tag (trimmed, lowercased ASCII).
pub fn normalize_tag(raw: &str) -> Result<String, String> {
    let tag = raw.trim().to_ascii_lowercase();
    let mut chars = tag.chars();
    let Some(first) = chars.next() else {
        return Err("tag cannot be empty".into());
    };
    if !first.is_ascii_alphanumeric()
        || tag.len() > MAX_TAG_LEN
        || tag.ends_with('/')
        || tag.contains("//")
        || !chars.all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_' | '/')
        })
    {
        return Err(format!(
            "invalid tag '{raw}' (use letters, digits, '-', '_', or '/'; max {MAX_TAG_LEN} chars)"
        ));
    }
    Ok(tag)
}

/// Normalizes, sorts, and deduplicates a list of prompt tags.
pub fn normalize_tags<I, S>(tags: I) -> Result<Vec<String>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for tag in tags {
        out.push(normalize_tag(tag.as_ref())?);
    }
    out.sort();
    out.dedup();
    if out.len() > MAX_TAGS_PER_PROMPT {
        return Err(format!(
            "too many tags ({}; maximum is {MAX_TAGS_PER_PROMPT})",
            out.len()
        ));
    }
    Ok(out)
}

/// Parses optional YAML-style frontmatter (`tags`, `description`) from a prompt file.
/// Plain Markdown files without frontmatter, or files whose leading `---` block does not
/// represent valid Expander metadata, are returned intact with empty metadata.
pub fn parse_document(raw: &str) -> PromptDocument {
    match parse_frontmatter(raw) {
        Some((metadata, body)) if !body.trim().is_empty() => PromptDocument {
            raw: raw.to_string(),
            body: body.to_string(),
            metadata,
        },
        _ => PromptDocument {
            raw: raw.to_string(),
            body: raw.to_string(),
            metadata: PromptMetadata::default(),
        },
    }
}

/// Formats a prompt body with optional frontmatter metadata. When metadata is empty,
/// returns `body` untouched so plain prompt files stay plain Markdown.
pub fn format_document(body: &str, metadata: &PromptMetadata) -> Result<String, String> {
    if body.trim().is_empty() {
        return Err("prompt content cannot be empty".into());
    }
    let tags = normalize_tags(&metadata.tags)?;
    let description = match metadata.description.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(value) => {
            if value.contains(['\n', '\r']) {
                return Err("prompt description must be a single line".into());
            }
            if value.chars().count() > MAX_DESCRIPTION_LEN {
                return Err(format!(
                    "prompt description is too long (maximum is {MAX_DESCRIPTION_LEN} characters)"
                ));
            }
            Some(value)
        }
    };

    if tags.is_empty() && description.is_none() {
        return Ok(body.to_string());
    }

    let mut out = String::from("---\n");
    if let Some(description) = description {
        let encoded = if needs_quoting(description) {
            serde_json::to_string(description)
                .map_err(|error| format!("could not encode description: {error}"))?
        } else {
            description.to_string()
        };
        out.push_str(&format!("description: {encoded}\n"));
    }
    if !tags.is_empty() {
        out.push_str(&format!("tags: [{}]\n", tags.join(", ")));
    }
    out.push_str("---\n");
    out.push_str(body);
    Ok(out)
}

fn needs_quoting(value: &str) -> bool {
    value.contains([':', '#', '"', '\'', '\t'])
        || value.starts_with(['-', '[', '{', ' ', '*'])
        || value.ends_with(' ')
}

fn parse_frontmatter(raw: &str) -> Option<(PromptMetadata, &str)> {
    let after_open = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))?;

    let mut offset = 0;
    let mut close_range: Option<(usize, usize)> = None;
    for chunk in after_open.split_inclusive('\n') {
        let line = chunk.trim_end_matches(['\r', '\n']);
        if line == "---" {
            close_range = Some((offset, offset + chunk.len()));
            break;
        }
        offset += chunk.len();
    }
    let (header_end, body_start) = close_range?;
    let header = &after_open[..header_end];
    let body = &after_open[body_start..];

    let mut saw_known_key = false;
    let mut in_tags_list = false;
    let mut raw_tags = Vec::new();
    let mut description: Option<String> = None;

    for raw_line in header.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_tags_list {
            if let Some(item) = trimmed.strip_prefix('-') {
                let value = unquote_frontmatter_value(item.trim());
                if value.is_empty() {
                    return None;
                }
                raw_tags.push(value);
                continue;
            }
            in_tags_list = false;
        }

        let (key, raw_value) = trimmed.split_once(':')?;
        let key = key.trim();
        let value = raw_value.trim();
        match key {
            "tags" => {
                saw_known_key = true;
                if value.is_empty() {
                    in_tags_list = true;
                } else if let Some(inner) =
                    value.strip_prefix('[').and_then(|v| v.strip_suffix(']'))
                {
                    if !inner.trim().is_empty() {
                        for item in inner.split(',') {
                            let tag = unquote_frontmatter_value(item.trim());
                            if tag.is_empty() {
                                return None;
                            }
                            raw_tags.push(tag);
                        }
                    }
                } else {
                    for item in value.split(',') {
                        let tag = unquote_frontmatter_value(item.trim());
                        if tag.is_empty() {
                            return None;
                        }
                        raw_tags.push(tag);
                    }
                }
            }
            "description" => {
                saw_known_key = true;
                let parsed = unquote_frontmatter_value(value);
                if !parsed.is_empty() {
                    description = Some(parsed);
                }
            }
            _ => return None,
        }
    }

    if !saw_known_key {
        return None;
    }
    let tags = normalize_tags(raw_tags).ok()?;
    Some((PromptMetadata { tags, description }, body))
}

fn unquote_frontmatter_value(value: &str) -> String {
    if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
        if let Ok(decoded) = serde_json::from_str::<String>(value) {
            return decoded;
        }
        return value[1..value.len() - 1].to_string();
    }
    if value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2 {
        return value[1..value.len() - 1].replace("''", "'");
    }
    value.to_string()
}

fn first_line(content: &str) -> String {
    let line = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut description: String = line.chars().take(100).collect();
    if line.chars().count() > 100 {
        description.push('…');
    }
    description
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    struct TestStore {
        store: PromptStore,
    }

    impl TestStore {
        fn new() -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = env::temp_dir().join(format!(
                "expander-mcp-store-test-{}-{seq}",
                std::process::id()
            ));
            Self {
                store: PromptStore::new(root),
            }
        }
    }

    impl Drop for TestStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.store.root());
        }
    }

    #[test]
    fn saves_lists_reads_and_replaces_prompts() {
        let test = TestStore::new();
        let store = &test.store;
        store
            .set("review-prompt", "Review this diff.\nBe strict.")
            .unwrap();
        assert_eq!(
            store.get("review-prompt").unwrap(),
            "Review this diff.\nBe strict."
        );
        assert_eq!(store.list().unwrap()[0].name, "review-prompt");
        store.set("review-prompt", "Review it again.").unwrap();
        assert_eq!(store.get("review-prompt").unwrap(), "Review it again.");
    }

    #[test]
    fn keeps_the_previous_version_and_refuses_stale_edits() {
        let test = TestStore::new();
        let store = &test.store;
        store.set("review", "First.").unwrap();
        let read = version(&store.get("review").unwrap());
        store.set("review", "Second.").unwrap();
        assert_eq!(
            fs::read_to_string(store.root().join(".review.md.bak")).unwrap(),
            "First."
        );
        assert_eq!(store.list().unwrap().len(), 1);

        assert!(store.set_checked("review", "Edited.", Some(&read)).is_err());
        assert_eq!(store.get("review").unwrap(), "Second.");
        let current = version("Second.");
        store
            .set_checked("review", "Edited.", Some(&current))
            .unwrap();
        assert_eq!(store.get("review").unwrap(), "Edited.");
    }

    #[test]
    fn rejects_invalid_and_reserved_names() {
        let test = TestStore::new();
        let store = &test.store;
        for invalid in [
            "",
            "../escape",
            "/tmp/escape",
            ".hidden",
            "-leading-dash",
            "trailing.",
            "double..dot",
            "has space",
            "CON",
            "nul.v1",
            "com1",
            "LPT9.prompt",
            &"a".repeat(65),
        ] {
            assert!(
                store.set(invalid, "content").is_err(),
                "expected '{invalid}' to be rejected"
            );
        }

        // Valid names including dots, hyphens, underscores, and max length 64.
        let max_name = "a".repeat(64);
        for valid in ["review-prompt", "code_v1.2", "0-start", max_name.as_str()] {
            store.set(valid, "ok").unwrap();
            assert_eq!(store.get(valid).unwrap(), "ok");
        }
    }

    #[test]
    fn rejects_empty_content_and_missing_prompts() {
        let test = TestStore::new();
        let store = &test.store;
        assert!(store.set("empty", "   \n\t ").is_err());
        assert!(store.get("missing").unwrap_err().contains("was not found"));
        assert!(
            store
                .delete("missing")
                .unwrap_err()
                .contains("was not found")
        );
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn list_survives_corrupted_non_utf8_files() {
        let test = TestStore::new();
        let store = &test.store;
        store.set("alpha", "Valid prompt.").unwrap();
        fs::write(store.root().join("broken.md"), [0xff, 0xfe, 0xfd]).unwrap();
        store.set("zeta", "Another valid prompt.").unwrap();

        let summaries = store.list().unwrap();
        assert_eq!(summaries.len(), 3);
        assert_eq!(summaries[0].name, "alpha");
        assert_eq!(summaries[0].description, "Valid prompt.");
        assert_eq!(summaries[1].name, "broken");
        assert_eq!(summaries[1].description, UNREADABLE_UTF8_DESCRIPTION);
        assert_eq!(summaries[2].name, "zeta");
        assert_eq!(summaries[2].description, "Another valid prompt.");

        let error = store.get("broken").unwrap_err();
        assert!(error.contains("not valid UTF-8"), "unexpected: {error}");
    }

    #[test]
    fn handles_concurrent_writes_without_temp_collisions() {
        let test = TestStore::new();
        let store = Arc::new(test.store.clone());
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let store = Arc::clone(&store);
                thread::spawn(move || {
                    for round in 0..10 {
                        store
                            .set("shared", &format!("worker-{index}-round-{round}"))
                            .unwrap();
                        store
                            .set(&format!("worker-{index}"), &format!("round-{round}"))
                            .unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert!(store.get("shared").unwrap().starts_with("worker-"));
        assert_eq!(store.list().unwrap().len(), 9);
    }

    #[test]
    fn truncates_multibyte_first_line_cleanly() {
        let long = "é".repeat(105);
        let summary = first_line(&format!("\n  {long}\nsecond line"));
        assert_eq!(summary.chars().count(), 101);
        assert!(summary.ends_with('…'));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_on_set_get_delete_and_backup() {
        use std::os::unix::fs::symlink;

        let test = TestStore::new();
        let store = &test.store;
        fs::create_dir_all(store.root()).unwrap();

        let outside = env::temp_dir().join(format!(
            "expander-mcp-outside-{}-{}.txt",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&outside, "secret").unwrap();

        // Symlink as prompt file must be rejected by set, get, delete, and ignored by list.
        let prompt_link = store.root().join("linked.md");
        symlink(&outside, &prompt_link).unwrap();
        assert!(store.get("linked").is_err());
        assert!(store.set("linked", "overwrite").is_err());
        assert!(store.delete("linked").is_err());
        assert!(store.list().unwrap().is_empty());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");

        // Symlink as backup file must be rejected on overwrite.
        store.set("real", "original").unwrap();
        let backup_link = store.root().join(".real.md.bak");
        symlink(&outside, &backup_link).unwrap();
        assert!(store.set("real", "updated").is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
        assert_eq!(store.get("real").unwrap(), "original");

        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn records_ordered_backup_history_and_restores_revisions() {
        let test = TestStore::new();
        let store = &test.store;

        store.set("review", "Version one.").unwrap();
        assert!(store.history("review", None).unwrap().is_empty());

        store.set("review", "Version two.").unwrap();
        store.set("review", "Version three.").unwrap();

        let revisions = store.history("review", None).unwrap();
        assert_eq!(revisions.len(), 2);
        assert_eq!(revisions[0].description, "Version two.");
        assert_eq!(revisions[0].version, version("Version two."));
        assert_eq!(revisions[1].description, "Version one.");
        assert_eq!(revisions[1].version, version("Version one."));

        // Limit restricts returned revisions without losing older ones.
        let limited = store.history("review", Some(1)).unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0], revisions[0]);
        assert!(store.history("review", Some(0)).is_err());

        // Stale expected_version is refused without modifying current content.
        let stale = store.restore_checked("review", None, Some(&version("Version one.")));
        assert!(stale.is_err());
        assert_eq!(store.get("review").unwrap(), "Version three.");

        // Restore specific older revision by version hash with matching expected_version.
        let current_ver = version("Version three.");
        let restored = store
            .restore_checked("review", Some(&revisions[1].version), Some(&current_ver))
            .unwrap();
        assert_eq!(restored.restored_from, revisions[1].revision);
        assert_eq!(restored.version, version("Version one."));
        assert_eq!(
            restored.previous_version.as_deref(),
            Some(current_ver.as_str())
        );
        assert_eq!(store.get("review").unwrap(), "Version one.");

        // Restoring saved the overwritten "Version three." as the newest backup.
        let after_restore = store.history("review", None).unwrap();
        assert_eq!(after_restore.len(), 3);
        assert_eq!(after_restore[0].version, version("Version three."));

        // Restoring with None picks the latest backup ("Version three.").
        let undo = store.restore_checked("review", None, None).unwrap();
        assert_eq!(undo.version, version("Version three."));
        assert_eq!(store.get("review").unwrap(), "Version three.");
    }

    #[test]
    fn supports_legacy_single_bak_file_and_recovering_deleted_prompts() {
        let test = TestStore::new();
        let store = &test.store;

        // Legacy prompt with only .legacy.md.bak and no .history directory.
        store.set("legacy", "Current text.").unwrap();
        fs::write(store.root().join(".legacy.md.bak"), "Legacy backup.").unwrap();

        let history = store.history("legacy", None).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].revision, LEGACY_BACKUP_REVISION);
        assert_eq!(history[0].description, "Legacy backup.");

        let outcome = store.restore_checked("legacy", Some("bak"), None).unwrap();
        assert_eq!(outcome.restored_from, "bak");
        assert_eq!(store.get("legacy").unwrap(), "Legacy backup.");

        // Deleting a prompt preserves a backup so it can be restored.
        store.delete("legacy").unwrap();
        assert!(store.get("legacy").is_err());
        // Passing expected_version when prompt does not exist must fail.
        assert!(
            store
                .restore_checked("legacy", None, Some(&version("Legacy backup.")))
                .is_err()
        );
        let recovered = store.restore_checked("legacy", None, None).unwrap();
        assert_eq!(recovered.previous_version, None);
        assert_eq!(store.get("legacy").unwrap(), "Legacy backup.");
    }

    #[test]
    fn rejects_invalid_revision_selectors_and_corrupted_backups() {
        let test = TestStore::new();
        let store = &test.store;

        store.set("notes", "First.").unwrap();
        store.set("notes", "Second.").unwrap();

        for bad in ["", "../escape", "a/b", "a\\b", "has space"] {
            assert!(
                store.restore_checked("notes", Some(bad), None).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
        assert!(
            store
                .restore_checked("notes", Some("nonexistent"), None)
                .is_err()
        );

        // Corrupt the latest backup file with invalid UTF-8.
        let history_dir = store.root().join(HISTORY_DIR_NAME).join("notes");
        let bad_rev = history_dir.join("000099-deadbeef00000000.md");
        fs::write(&bad_rev, [0xff, 0xfe, 0xfd]).unwrap();

        let listed = store.history("notes", None).unwrap();
        assert_eq!(listed[0].description, UNREADABLE_UTF8_DESCRIPTION);
        let err = store
            .restore_checked("notes", Some("000099-deadbeef00000000"), None)
            .unwrap_err();
        assert!(err.contains("not valid UTF-8"), "unexpected: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_in_history_directory_and_revisions() {
        use std::os::unix::fs::symlink;

        let test = TestStore::new();
        let store = &test.store;
        store.set("safe", "v1").unwrap();
        store.set("safe", "v2").unwrap();

        let outside = env::temp_dir().join(format!(
            "expander-mcp-history-outside-{}-{}.txt",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&outside, "secret-data").unwrap();

        // Symlinked revision file must fail history and restore.
        let rev_link = store
            .root()
            .join(HISTORY_DIR_NAME)
            .join("safe")
            .join("000099-0123456789abcdef.md");
        symlink(&outside, &rev_link).unwrap();
        assert!(store.history("safe", None).is_err());
        assert!(store.restore_checked("safe", None, None).is_err());
        let _ = fs::remove_file(&rev_link);

        // Symlinked prompt history dir must fail set, history, and restore.
        let prompt_hist = store.root().join(HISTORY_DIR_NAME).join("safe");
        fs::remove_dir_all(&prompt_hist).unwrap();
        symlink(env::temp_dir(), &prompt_hist).unwrap();
        assert!(store.history("safe", None).is_err());
        assert!(store.set("safe", "v3").is_err());
        assert!(store.restore_checked("safe", None, None).is_err());
        let _ = fs::remove_file(&prompt_hist);

        // Symlinked .history root must fail.
        let hist_root = store.root().join(HISTORY_DIR_NAME);
        fs::remove_dir_all(&hist_root).unwrap();
        symlink(env::temp_dir(), &hist_root).unwrap();
        assert!(store.history("safe", None).is_err());
        assert!(store.set("safe", "v3").is_err());

        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret-data");
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn filters_by_prefix_and_query_and_paginates_deterministically() {
        let test = TestStore::new();
        let store = &test.store;

        for idx in 0..25 {
            let group = if idx % 2 == 0 { "review" } else { "deploy" };
            let name = format!("{group}-{idx:02}");
            let focus = if idx % 3 == 0 { "Security" } else { "Speed" };
            store
                .set(&name, &format!("Prompt {idx}\nCheck for {focus} issues."))
                .unwrap();
        }

        // Prefix filter matches only review-* prompts in deterministic sorted order.
        let prefix_page = store
            .list_page(&ListQuery {
                prefix: Some("review-"),
                ..ListQuery::default()
            })
            .unwrap();
        assert_eq!(prefix_page.total_matched, 13);
        assert_eq!(prefix_page.entries.len(), 13);
        assert!(prefix_page.next_cursor.is_none());
        assert!(
            prefix_page
                .entries
                .iter()
                .all(|entry| entry.summary.name.starts_with("review-"))
        );

        // Case-insensitive query searches across prompt body as well as name.
        let combined = store
            .list_page(&ListQuery {
                prefix: Some("review-"),
                query: Some("security"),
                ..ListQuery::default()
            })
            .unwrap();
        let expected_names: Vec<String> = (0..25)
            .filter(|i| i % 2 == 0 && i % 3 == 0)
            .map(|i| format!("review-{i:02}"))
            .collect();
        let actual_names: Vec<String> = combined
            .entries
            .iter()
            .map(|entry| entry.summary.name.clone())
            .collect();
        assert_eq!(actual_names, expected_names);
        assert_eq!(combined.total_matched, expected_names.len());

        // Paginate across all 25 prompts with page size 6 (5 pages: 6, 6, 6, 6, 1).
        let mut collected = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let page = store
                .list_page(&ListQuery {
                    cursor: cursor.as_deref(),
                    limit: Some(6),
                    ..ListQuery::default()
                })
                .unwrap();
            assert_eq!(page.total_matched, 25);
            pages += 1;
            collected.extend(page.entries.into_iter().map(|entry| entry.summary.name));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(pages, 5);
        assert_eq!(collected.len(), 25);
        let mut sorted = collected.clone();
        sorted.sort();
        assert_eq!(collected, sorted);

        // Exact divisor page size emits no dangling nextCursor on the last page.
        let exact = store
            .list_page(&ListQuery {
                limit: Some(25),
                ..ListQuery::default()
            })
            .unwrap();
        assert_eq!(exact.entries.len(), 25);
        assert!(exact.next_cursor.is_none());
    }

    #[test]
    fn keyset_cursor_survives_deletions_and_rejects_invalid_cursors_or_limits() {
        let test = TestStore::new();
        let store = &test.store;
        for name in ["a", "b", "c", "d", "e"] {
            store.set(name, &format!("Prompt {name}")).unwrap();
        }

        let first = store
            .list_page(&ListQuery {
                limit: Some(2),
                ..ListQuery::default()
            })
            .unwrap();
        assert_eq!(
            first
                .entries
                .iter()
                .map(|e| e.summary.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        let cursor = first.next_cursor.unwrap();

        // Deleting an already-seen item does not shift or skip items on the next page.
        store.delete("a").unwrap();
        let second = store
            .list_page(&ListQuery {
                cursor: Some(&cursor),
                limit: Some(2),
                ..ListQuery::default()
            })
            .unwrap();
        assert_eq!(
            second
                .entries
                .iter()
                .map(|e| e.summary.name.as_str())
                .collect::<Vec<_>>(),
            vec!["c", "d"]
        );

        for bad_cursor in ["", "bogus", "after:", "after:../escape", "after:.hidden"] {
            assert!(
                store
                    .list_page(&ListQuery {
                        cursor: Some(bad_cursor),
                        ..ListQuery::default()
                    })
                    .is_err(),
                "expected cursor '{bad_cursor}' to fail"
            );
        }
        assert!(
            store
                .list_page(&ListQuery {
                    limit: Some(0),
                    ..ListQuery::default()
                })
                .is_err()
        );
    }

    #[test]
    fn saves_parses_and_filters_prompt_tags_without_breaking_plain_files() {
        let test = TestStore::new();
        let store = &test.store;

        // Legacy plain prompt file without frontmatter continues working identically.
        store
            .set("plain", "Plain prompt without metadata.")
            .unwrap();
        let plain_doc = store.get_document("plain").unwrap();
        assert_eq!(plain_doc.body, "Plain prompt without metadata.");
        assert!(plain_doc.metadata.tags.is_empty());
        assert_eq!(plain_doc.metadata.description, None);

        // Prompt with Markdown horizontal rules that are not frontmatter stays untouched.
        let markdown_rules = "---\nNot frontmatter heading\n---\nActual body.\n";
        store.set("rules", markdown_rules).unwrap();
        let rules_doc = store.get_document("rules").unwrap();
        assert_eq!(rules_doc.body, markdown_rules);
        assert!(rules_doc.metadata.tags.is_empty());

        // Tagged prompt normalizes, sorts, and deduplicates tags deterministically.
        let meta = PromptMetadata {
            tags: vec![
                "Security".into(),
                "rust".into(),
                "RUST".into(),
                "team/backend".into(),
            ],
            description: Some("Strict Rust security audit: v2".into()),
        };
        let saved_ver = store
            .set_with_metadata("audit", "Review {{FILE}} for bugs.", &meta, None)
            .unwrap();
        let doc = store.get_document("audit").unwrap();
        assert_eq!(version(&doc.raw), saved_ver);
        assert_eq!(doc.body, "Review {{FILE}} for bugs.");
        assert_eq!(doc.metadata.tags, vec!["rust", "security", "team/backend"]);
        assert_eq!(
            doc.metadata.description.as_deref(),
            Some("Strict Rust security audit: v2")
        );

        // YAML block-list frontmatter written by hand also parses cleanly.
        let yaml_block = "---\ntags:\n  - Rust\n  - docs\n---\nWrite docs for {{TOPIC}}.\n";
        store.set("docs-guide", yaml_block).unwrap();
        let yaml_doc = store.get_document("docs-guide").unwrap();
        assert_eq!(yaml_doc.metadata.tags, vec!["docs", "rust"]);
        assert_eq!(yaml_doc.body, "Write docs for {{TOPIC}}.\n");

        // Deterministic tag filtering (AND semantics, case-insensitive).
        let rust_page = store
            .list_page(&ListQuery {
                tags: &["RUST".to_string()],
                ..ListQuery::default()
            })
            .unwrap();
        let rust_names: Vec<&str> = rust_page
            .entries
            .iter()
            .map(|e| e.summary.name.as_str())
            .collect();
        assert_eq!(rust_names, vec!["audit", "docs-guide"]);

        let multi_tag = store
            .list_page(&ListQuery {
                tags: &["rust".to_string(), "security".to_string()],
                ..ListQuery::default()
            })
            .unwrap();
        assert_eq!(multi_tag.entries.len(), 1);
        assert_eq!(multi_tag.entries[0].summary.name, "audit");
        assert_eq!(
            multi_tag.entries[0].summary.description,
            "Strict Rust security audit: v2"
        );

        // Query search also matches tags.
        let by_query = store
            .list_page(&ListQuery {
                query: Some("team/backend"),
                ..ListQuery::default()
            })
            .unwrap();
        assert_eq!(by_query.entries.len(), 1);
        assert_eq!(by_query.entries[0].summary.name, "audit");

        // Invalid tags are rejected cleanly on save and filter.
        for bad_tag in [
            "",
            "   ",
            "-leading",
            "has space",
            "bad//slash",
            "end/",
            &"a".repeat(33),
        ] {
            assert!(
                normalize_tag(bad_tag).is_err(),
                "expected tag '{bad_tag}' to fail"
            );
            assert!(
                store
                    .list_page(&ListQuery {
                        tags: &[bad_tag.to_string()],
                        ..ListQuery::default()
                    })
                    .is_err()
            );
        }
    }

    #[test]
    fn diffs_current_prompt_against_latest_and_specific_backup_revisions() {
        let test = TestStore::new();
        let store = &test.store;

        store
            .set("review", "Line 1\nFocus on speed.\nLine 3")
            .unwrap();
        // No backup yet.
        assert!(
            store
                .diff("review", None, None, diff::DEFAULT_CONTEXT_LINES)
                .unwrap_err()
                .contains("no backup history")
        );

        store
            .set("review", "Line 1\nFocus on security.\nLine 3")
            .unwrap();
        store
            .set(
                "review",
                "Line 1\nFocus on security.\nLine 3\nCite exact lines.",
            )
            .unwrap();

        let history = store.history("review", None).unwrap();
        assert_eq!(history.len(), 2);

        // Default diff compares latest backup (v2) to current (v3).
        let latest = store
            .diff("review", None, None, diff::DEFAULT_CONTEXT_LINES)
            .unwrap();
        assert!(!latest.identical);
        assert_eq!(latest.base_revision, history[0].revision);
        assert_eq!(latest.target_label, "current");
        assert_eq!(latest.stats.additions, 1);
        assert_eq!(latest.stats.deletions, 0);
        assert!(latest.unified.contains("+Cite exact lines."));

        // Diff against oldest revision by version hash.
        let oldest = store
            .diff(
                "review",
                Some(&history[1].version),
                None,
                diff::DEFAULT_CONTEXT_LINES,
            )
            .unwrap();
        assert_eq!(oldest.base_revision, history[1].revision);
        assert_eq!(oldest.stats.additions, 2);
        assert_eq!(oldest.stats.deletions, 1);
        assert!(oldest.unified.contains("-Focus on speed."));
        assert!(oldest.unified.contains("+Focus on security."));

        // Diff between two historical revisions (oldest -> newest backup).
        let rev_to_rev = store
            .diff(
                "review",
                Some(&history[1].revision),
                Some(&history[0].revision),
                1,
            )
            .unwrap();
        assert_eq!(rev_to_rev.target_label, history[0].revision);
        assert_eq!(rev_to_rev.stats.additions, 1);
        assert_eq!(rev_to_rev.stats.deletions, 1);

        // Diffing identical text reports identical = true and empty unified output.
        store
            .set(
                "review",
                "Line 1\nFocus on security.\nLine 3\nCite exact lines.",
            )
            .unwrap();
        let same = store
            .diff("review", None, None, diff::DEFAULT_CONTEXT_LINES)
            .unwrap();
        assert!(same.identical);
        assert!(same.unified.is_empty());

        // Invalid selector fails cleanly.
        assert!(store.diff("review", Some("../evil"), None, 3).is_err());
        assert!(store.diff("review", Some("missing-rev"), None, 3).is_err());
    }

    #[test]
    fn expands_nested_includes_stripping_frontmatter_and_rejecting_cycles() {
        let test = TestStore::new();
        let store = &test.store;

        store
            .set_with_metadata(
                "guidelines",
                "Cite exact files for {{FOCUS=security}}.",
                &PromptMetadata {
                    tags: vec!["shared".into()],
                    description: Some("Shared review rules".into()),
                },
                None,
            )
            .unwrap();
        store
            .set("review", "Inspect {{FILE}}.\n{{> guidelines}}")
            .unwrap();

        let expanded = store
            .expand_prompt("review", "FILE=src/store.rs", &HashMap::new())
            .unwrap();
        assert_eq!(
            expanded.text,
            "Inspect src/store.rs.\nCite exact files for security."
        );
        assert!(expanded.unresolved.is_empty());

        store.set("loop-a", "A {{> loop-b}}").unwrap();
        store.set("loop-b", "B {{> loop-a}}").unwrap();
        let err = store
            .expand_prompt("loop-a", "", &HashMap::new())
            .unwrap_err();
        assert!(err.contains("include cycle detected: loop-a -> loop-b -> loop-a"));
    }

    #[test]
    fn copy_preserves_metadata_enforces_collisions_and_backs_up_overwrites() {
        let test = TestStore::new();
        let store = &test.store;

        let meta = PromptMetadata {
            tags: vec!["rust".into(), "security".into()],
            description: Some("Security audit".into()),
        };
        store
            .set_with_metadata("src-audit", "Audit {{FILE}}.", &meta, None)
            .unwrap();

        let copied = store.copy("src-audit", "dst-audit", false).unwrap();
        assert_eq!(copied.from, "src-audit");
        assert_eq!(copied.to, "dst-audit");
        assert!(!copied.overwritten);
        assert_eq!(
            store.get("dst-audit").unwrap(),
            store.get("src-audit").unwrap()
        );
        let dst_doc = store.get_document("dst-audit").unwrap();
        assert_eq!(dst_doc.metadata.tags, vec!["rust", "security"]);
        assert_eq!(
            dst_doc.metadata.description.as_deref(),
            Some("Security audit")
        );

        // Self-copy and collision without force are rejected.
        assert!(store.copy("src-audit", "src-audit", true).is_err());
        assert!(
            store
                .copy("src-audit", "dst-audit", false)
                .unwrap_err()
                .contains("already exists")
        );

        // Overwriting with force replaces destination and preserves previous destination in history.
        store.set("dst-audit", "Local custom version.").unwrap();
        let replaced = store.copy("src-audit", "dst-audit", true).unwrap();
        assert!(replaced.overwritten);
        assert_eq!(
            store.get("dst-audit").unwrap(),
            store.get("src-audit").unwrap()
        );

        let restored = store.restore_checked("dst-audit", None, None).unwrap();
        assert_eq!(restored.version, version("Local custom version."));
        assert_eq!(store.get("dst-audit").unwrap(), "Local custom version.");
    }

    #[test]
    fn rename_moves_prompt_and_history_enforces_collisions_and_backs_up_overwrites() {
        let test = TestStore::new();
        let store = &test.store;

        store.set("draft", "Draft v1.").unwrap();
        store.set("draft", "Draft v2.").unwrap();
        store.set("draft", "Draft v3.").unwrap();
        assert_eq!(store.history("draft", None).unwrap().len(), 2);

        let renamed = store.rename("draft", "final", false).unwrap();
        assert_eq!(renamed.from, "draft");
        assert_eq!(renamed.to, "final");
        assert!(!renamed.overwritten);
        assert_eq!(renamed.moved_history_revisions, 2);
        assert!(!store.exists("draft").unwrap());
        assert_eq!(store.get("final").unwrap(), "Draft v3.");
        let final_hist = store.history("final", None).unwrap();
        assert_eq!(final_hist.len(), 2);
        assert_eq!(final_hist[0].description, "Draft v2.");
        assert_eq!(final_hist[1].description, "Draft v1.");

        // Collision refused without force; source remains untouched.
        store.set("other", "Other prompt.").unwrap();
        assert!(
            store
                .rename("final", "other", false)
                .unwrap_err()
                .contains("already exists")
        );
        assert_eq!(store.get("final").unwrap(), "Draft v3.");
        assert_eq!(store.get("other").unwrap(), "Other prompt.");

        // Force overwrite replaces destination, removes source, and keeps replaced dest in history.
        let forced = store.rename("final", "other", true).unwrap();
        assert!(forced.overwritten);
        assert!(!store.exists("final").unwrap());
        assert_eq!(store.get("other").unwrap(), "Draft v3.");
        let other_hist = store.history("other", None).unwrap();
        assert!(
            other_hist
                .iter()
                .any(|rev| rev.description == "Other prompt.")
        );
        assert!(other_hist.iter().any(|rev| rev.description == "Draft v2."));

        // Invalid names and missing source fail cleanly.
        assert!(store.rename("missing", "target", false).is_err());
        assert!(store.rename("other", "../evil", true).is_err());
        assert!(store.rename("other", "other", true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rename_and_copy_reject_symlink_sources_destinations_and_history() {
        use std::os::unix::fs::symlink;

        let test = TestStore::new();
        let store = &test.store;
        store.set("real", "Real content.").unwrap();

        let outside = test.store.root().join("outside-target.txt");
        fs::write(&outside, "secret").unwrap();

        // Symlink source rejected.
        symlink(&outside, store.path_for("sym-src")).unwrap();
        assert!(store.copy("sym-src", "copied", false).is_err());
        assert!(store.rename("sym-src", "moved", false).is_err());
        assert!(!store.exists("copied").unwrap());
        assert!(!store.exists("moved").unwrap());

        // Symlink destination rejected even with force = true.
        symlink(&outside, store.path_for("sym-dst")).unwrap();
        assert!(store.copy("real", "sym-dst", true).is_err());
        assert!(store.rename("real", "sym-dst", true).is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
        assert_eq!(store.get("real").unwrap(), "Real content.");

        // Symlink history directory rejected on rename without modifying source or destination.
        fs::create_dir_all(store.history_root()).unwrap();
        let outside_dir = test.store.root().join("outside-dir");
        fs::create_dir_all(&outside_dir).unwrap();
        symlink(&outside_dir, store.history_dir_for("real")).unwrap();
        assert!(store.rename("real", "moved-ok", false).is_err());
        assert_eq!(store.get("real").unwrap(), "Real content.");
        assert!(!store.exists("moved-ok").unwrap());
    }

    #[test]
    fn render_traced_matches_expand_prompt_and_strips_included_frontmatter() {
        let test = TestStore::new();
        let store = &test.store;
        store
            .set_with_metadata(
                "part",
                "Focus on {{FOCUS=security}} with {{env|staging}}.",
                &PromptMetadata {
                    tags: vec!["shared".into()],
                    description: Some("Shared rules".into()),
                },
                None,
            )
            .unwrap();
        store
            .set("main-prompt", "Target $1 ({{FILE}}).\n{{> part}}")
            .unwrap();

        let named = HashMap::from([("FILE".to_string(), "src/lib.rs".to_string())]);
        let trace = store
            .render_traced("main-prompt", "alpha env=prod", &named)
            .unwrap();
        let expanded = store
            .expand_prompt("main-prompt", "alpha env=prod", &named)
            .unwrap();

        assert_eq!(trace.rendered, expanded.text);
        assert_eq!(
            trace.rendered,
            "Target alpha (src/lib.rs).\nFocus on security with prod."
        );
        assert_eq!(trace.include_chain.len(), 1);
        assert_eq!(trace.include_chain[0].from, "main-prompt");
        assert_eq!(trace.include_chain[0].target, "part");
        assert_eq!(trace.defaults_used.len(), 1);
        assert_eq!(trace.defaults_used[0].name, "FOCUS");
        assert_eq!(trace.defaults_used[0].value, "security");
        assert_eq!(trace.stats.lines, 2);
        assert_eq!(trace.stats.chars, trace.rendered.chars().count());
    }

    #[test]
    fn prune_backups_enforces_retention_dry_run_and_preserves_active_prompts() {
        let test = TestStore::new();
        let store = &test.store;

        // Create 5 versions of alpha (4 backups) and 3 versions of beta (2 backups).
        for i in 1..=5 {
            store.set("alpha", &format!("Alpha revision {i}.")).unwrap();
        }
        for i in 1..=3 {
            store.set("beta", &format!("Beta revision {i}.")).unwrap();
        }

        // Minimum retention bound: keep = 0 is always rejected without mutating anything.
        assert!(store.prune_backups(None, 0, false).is_err());
        assert!(store.prune_backups(Some("alpha"), 0, true).is_err());

        let before_alpha = store.history("alpha", None).unwrap();
        let before_beta = store.history("beta", None).unwrap();
        assert_eq!(before_alpha.len(), 4);
        assert_eq!(before_beta.len(), 2);

        // Dry run previews exact removals and leaves every file untouched.
        let dry = store.prune_backups(None, 2, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.keep, 2);
        assert_eq!(dry.prompts_scanned, 2);
        assert_eq!(dry.prompts_pruned, 1);
        assert_eq!(dry.total_pruned, 2);
        assert_eq!(dry.total_kept, 4);
        assert!(dry.reclaimed_bytes > 0);
        assert_eq!(store.history("alpha", None).unwrap(), before_alpha);
        assert_eq!(store.history("beta", None).unwrap(), before_beta);

        // Real prune removes only the 2 oldest alpha snapshots and preserves active prompts.
        let applied = store.prune_backups(None, 2, false).unwrap();
        assert!(!applied.dry_run);
        assert_eq!(applied.total_pruned, dry.total_pruned);
        assert_eq!(applied.reclaimed_bytes, dry.reclaimed_bytes);

        let after_alpha = store.history("alpha", None).unwrap();
        assert_eq!(after_alpha.len(), 2);
        assert_eq!(after_alpha, before_alpha[..2]);
        assert_eq!(store.history("beta", None).unwrap(), before_beta);
        assert_eq!(store.get("alpha").unwrap(), "Alpha revision 5.");
        assert_eq!(store.get("beta").unwrap(), "Beta revision 3.");

        // Second prune with same keep is a no-op.
        let noop = store.prune_backups(None, 2, false).unwrap();
        assert_eq!(noop.total_pruned, 0);
        assert_eq!(noop.prompts_pruned, 0);

        // Single-prompt prune keeping 1 preserves newest revision and active prompt.
        let single = store.prune_backups(Some("alpha"), 1, false).unwrap();
        assert_eq!(single.prompts_scanned, 1);
        assert_eq!(single.total_pruned, 1);
        assert_eq!(single.total_kept, 1);
        assert_eq!(store.history("alpha", None).unwrap().len(), 1);
        assert_eq!(store.get("alpha").unwrap(), "Alpha revision 5.");
    }

    #[cfg(unix)]
    #[test]
    fn prune_backups_rejects_symlinks_without_deleting_anything() {
        use std::os::unix::fs::symlink;

        let test = TestStore::new();
        let store = &test.store;
        for i in 1..=4 {
            store.set("safe", &format!("Safe v{i}")).unwrap();
        }
        let before = store.history("safe", None).unwrap();
        assert_eq!(before.len(), 3);

        let outside = store.root().join("outside.md");
        fs::write(&outside, "do not touch").unwrap();
        let sym_rev = store
            .history_dir_for("safe")
            .join("000000-0123456789abcdef.md");
        symlink(&outside, &sym_rev).unwrap();

        assert!(store.prune_backups(None, 1, false).is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "do not touch");
        // Remove the symlink and confirm all 3 original revisions survived untouched.
        fs::remove_file(&sym_rev).unwrap();
        assert_eq!(store.history("safe", None).unwrap(), before);
    }
}
