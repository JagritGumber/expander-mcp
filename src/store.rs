use serde::Serialize;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const UNREADABLE_UTF8_DESCRIPTION: &str = "[unreadable: invalid UTF-8]";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

#[derive(Debug, Clone, Serialize)]
pub struct PromptSummary {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct PromptEntry {
    pub summary: PromptSummary,
    pub content: Option<String>,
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
            let backup = self.root.join(format!(".{name}.md.bak"));
            if backup.is_symlink() {
                return Err(format!(
                    "backup for prompt '{name}' cannot be a symbolic link"
                ));
            }
            let existing = fs::read(&destination)
                .map_err(|error| format!("could not back up {}: {error}", destination.display()))?;
            write_atomic(&backup, &existing)
                .map_err(|error| format!("could not back up {}: {error}", destination.display()))?;
        }

        write_atomic(&destination, content.as_bytes())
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
            let (description, content) = match String::from_utf8(bytes) {
                Ok(content) => (first_line(&content), Some(content)),
                Err(_) => (UNREADABLE_UTF8_DESCRIPTION.to_string(), None),
            };
            prompts.push(PromptEntry {
                summary: PromptSummary { name, description },
                content,
            });
        }

        prompts.sort_by(|left, right| left.summary.name.cmp(&right.summary.name));
        Ok(prompts)
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        validate_name(name)?;
        let path = self.path_for(name);
        if path.is_symlink() {
            return Err(format!("prompt '{name}' cannot be a symbolic link"));
        }
        fs::remove_file(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                format!("prompt '{name}' was not found")
            } else {
                format!("could not delete {}: {error}", path.display())
            }
        })
    }

    fn path_for(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}.md"))
    }
}

pub fn write_atomic(destination: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("invalid file path: {}", destination.display()))?;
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
    let hash = content
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}")
}

fn validate_name(name: &str) -> Result<(), String> {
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
}
