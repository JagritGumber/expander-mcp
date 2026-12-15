use crate::store::{self, PromptStore};
use crate::template;
use serde::Serialize;
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagnosticCheck {
    pub category: &'static str,
    pub target: String,
    pub status: CheckStatus,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorSummary {
    pub ok: usize,
    pub warn: usize,
    pub error: usize,
    pub prompt_count: usize,
    pub backup_count: usize,
    pub healthy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub storage_dir: String,
    pub summary: DoctorSummary,
    pub checks: Vec<DiagnosticCheck>,
}

/// Runs all read-only diagnostics against `store` and detected MCP client configs
/// under `home` (if provided). Never creates, writes, or deletes any files.
pub fn diagnose(store: &PromptStore, home: Option<&Path>) -> DoctorReport {
    let mut checks = Vec::new();
    let mut prompt_count = 0usize;
    let mut backup_count = 0usize;

    check_storage(
        store.root(),
        &mut checks,
        &mut prompt_count,
        &mut backup_count,
    );
    check_clients(home, &mut checks);

    let ok = checks
        .iter()
        .filter(|check| check.status == CheckStatus::Ok)
        .count();
    let warn = checks
        .iter()
        .filter(|check| check.status == CheckStatus::Warn)
        .count();
    let error = checks
        .iter()
        .filter(|check| check.status == CheckStatus::Error)
        .count();

    DoctorReport {
        storage_dir: store.root().display().to_string(),
        summary: DoctorSummary {
            ok,
            warn,
            error,
            prompt_count,
            backup_count,
            healthy: error == 0,
        },
        checks,
    }
}

pub fn home_directory() -> Option<PathBuf> {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn format_human(report: &DoctorReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("Storage: {}\n", report.storage_dir));
    for check in &report.checks {
        let icon = match check.status {
            CheckStatus::Ok => "✓",
            CheckStatus::Warn => "!",
            CheckStatus::Error => "✗",
        };
        out.push_str(&format!(
            "  {icon} [{:<8}] {}: {}\n",
            check.category, check.target, check.message
        ));
    }
    out.push_str(&format!(
        "\nSummary: {} ok, {} warning(s), {} error(s) ({} prompt(s), {} backup(s)).\n",
        report.summary.ok,
        report.summary.warn,
        report.summary.error,
        report.summary.prompt_count,
        report.summary.backup_count
    ));
    out
}

fn check_storage(
    root: &Path,
    checks: &mut Vec<DiagnosticCheck>,
    prompt_count: &mut usize,
    backup_count: &mut usize,
) {
    let meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            checks.push(DiagnosticCheck {
                category: "storage",
                target: root.display().to_string(),
                status: CheckStatus::Ok,
                message: "prompt directory does not exist yet (created on first save)".into(),
            });
            return;
        }
        Err(error) => {
            checks.push(DiagnosticCheck {
                category: "storage",
                target: root.display().to_string(),
                status: CheckStatus::Error,
                message: format!("could not inspect prompt directory: {error}"),
            });
            return;
        }
    };

    if meta.file_type().is_symlink() {
        checks.push(DiagnosticCheck {
            category: "symlinks",
            target: root.display().to_string(),
            status: CheckStatus::Error,
            message: "prompt storage directory cannot be a symbolic link".into(),
        });
        return;
    }

    if !meta.is_dir() {
        checks.push(DiagnosticCheck {
            category: "storage",
            target: root.display().to_string(),
            status: CheckStatus::Error,
            message: "prompt storage path exists but is not a directory".into(),
        });
        return;
    }

    let entries = match read_sorted_dir(root) {
        Ok(entries) => {
            checks.push(DiagnosticCheck {
                category: "storage",
                target: root.display().to_string(),
                status: CheckStatus::Ok,
                message: "prompt directory exists and is readable".into(),
            });
            entries
        }
        Err(error) => {
            checks.push(DiagnosticCheck {
                category: "storage",
                target: root.display().to_string(),
                status: CheckStatus::Error,
                message: error,
            });
            return;
        }
    };

    let mut prompt_errors = 0usize;
    let mut history_errors = 0usize;

    for (name, path, file_type) in entries {
        if file_type.is_symlink() {
            checks.push(DiagnosticCheck {
                category: "symlinks",
                target: name,
                status: CheckStatus::Error,
                message: "symbolic link inside prompt storage is unsafe and refused by operations"
                    .into(),
            });
            continue;
        }

        if name == ".history" {
            inspect_history_root(&path, &file_type, checks, backup_count, &mut history_errors);
            continue;
        }

        if name.starts_with(".expander.") && name.ends_with(".tmp") {
            checks.push(DiagnosticCheck {
                category: "storage",
                target: name,
                status: CheckStatus::Warn,
                message: "leftover temporary file from an interrupted write".into(),
            });
            continue;
        }

        if name.starts_with('.') && name.ends_with(".md.bak") && file_type.is_file() {
            *backup_count += 1;
            match fs::read(&path) {
                Ok(bytes) => {
                    if std::str::from_utf8(&bytes).is_err() {
                        history_errors += 1;
                        checks.push(DiagnosticCheck {
                            category: "history",
                            target: name,
                            status: CheckStatus::Error,
                            message: "corrupted backup file (not valid UTF-8)".into(),
                        });
                    }
                }
                Err(error) => {
                    history_errors += 1;
                    checks.push(DiagnosticCheck {
                        category: "history",
                        target: name,
                        status: CheckStatus::Error,
                        message: format!("could not read backup file: {error}"),
                    });
                }
            }
            continue;
        }

        if file_type.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            *prompt_count += 1;
            let stem = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or(&name);
            if let Err(reason) = store::validate_name(stem) {
                checks.push(DiagnosticCheck {
                    category: "prompts",
                    target: name.clone(),
                    status: CheckStatus::Warn,
                    message: format!("ignored due to invalid prompt name: {reason}"),
                });
            }

            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    prompt_errors += 1;
                    checks.push(DiagnosticCheck {
                        category: "prompts",
                        target: name,
                        status: CheckStatus::Error,
                        message: format!("could not read prompt file: {error}"),
                    });
                    continue;
                }
            };

            let Ok(text) = String::from_utf8(bytes) else {
                prompt_errors += 1;
                checks.push(DiagnosticCheck {
                    category: "prompts",
                    target: name,
                    status: CheckStatus::Error,
                    message: "corrupted prompt file (not valid UTF-8)".into(),
                });
                continue;
            };

            if text.trim().is_empty() {
                checks.push(DiagnosticCheck {
                    category: "prompts",
                    target: name,
                    status: CheckStatus::Warn,
                    message: "prompt file is empty or whitespace-only".into(),
                });
                continue;
            }

            let doc = store::parse_document(&text);
            if looks_like_malformed_frontmatter(&text, &doc) {
                checks.push(DiagnosticCheck {
                    category: "prompts",
                    target: name.clone(),
                    status: CheckStatus::Warn,
                    message: "frontmatter metadata appears malformed and was treated as plain text"
                        .into(),
                });
            }

            for issue in template::validate_template(&doc.body) {
                checks.push(DiagnosticCheck {
                    category: "prompts",
                    target: name.clone(),
                    status: CheckStatus::Warn,
                    message: format!("template issue in {}: {}", issue.token, issue.message),
                });
            }
        }
    }

    if *prompt_count > 0 && prompt_errors == 0 {
        checks.push(DiagnosticCheck {
            category: "prompts",
            target: "prompt-files".into(),
            status: CheckStatus::Ok,
            message: format!("all {} prompt file(s) are valid UTF-8", *prompt_count),
        });
    }
    if *backup_count > 0 && history_errors == 0 {
        checks.push(DiagnosticCheck {
            category: "history",
            target: "backup-files".into(),
            status: CheckStatus::Ok,
            message: format!("all {} backup file(s) are valid UTF-8", *backup_count),
        });
    }
}

fn inspect_history_root(
    history_root: &Path,
    file_type: &fs::FileType,
    checks: &mut Vec<DiagnosticCheck>,
    backup_count: &mut usize,
    history_errors: &mut usize,
) {
    if !file_type.is_dir() {
        *history_errors += 1;
        checks.push(DiagnosticCheck {
            category: "history",
            target: ".history".into(),
            status: CheckStatus::Error,
            message: ".history exists but is not a directory".into(),
        });
        return;
    }

    let prompt_dirs = match read_sorted_dir(history_root) {
        Ok(entries) => entries,
        Err(error) => {
            *history_errors += 1;
            checks.push(DiagnosticCheck {
                category: "history",
                target: ".history".into(),
                status: CheckStatus::Error,
                message: error,
            });
            return;
        }
    };

    for (prompt_name, dir_path, dir_type) in prompt_dirs {
        let rel_dir = format!(".history/{prompt_name}");
        if dir_type.is_symlink() {
            *history_errors += 1;
            checks.push(DiagnosticCheck {
                category: "symlinks",
                target: rel_dir,
                status: CheckStatus::Error,
                message: "history subdirectory cannot be a symbolic link".into(),
            });
            continue;
        }
        if !dir_type.is_dir() {
            checks.push(DiagnosticCheck {
                category: "history",
                target: rel_dir,
                status: CheckStatus::Warn,
                message: "unexpected non-directory entry inside .history".into(),
            });
            continue;
        }

        let revisions = match read_sorted_dir(&dir_path) {
            Ok(entries) => entries,
            Err(error) => {
                *history_errors += 1;
                checks.push(DiagnosticCheck {
                    category: "history",
                    target: rel_dir,
                    status: CheckStatus::Error,
                    message: error,
                });
                continue;
            }
        };

        for (rev_name, rev_path, rev_type) in revisions {
            let rel_rev = format!("{rel_dir}/{rev_name}");
            if rev_type.is_symlink() {
                *history_errors += 1;
                checks.push(DiagnosticCheck {
                    category: "symlinks",
                    target: rel_rev,
                    status: CheckStatus::Error,
                    message: "history revision cannot be a symbolic link".into(),
                });
                continue;
            }
            if rev_type.is_file() && rev_path.extension().and_then(|ext| ext.to_str()) == Some("md")
            {
                *backup_count += 1;
                match fs::read(&rev_path) {
                    Ok(bytes) => match std::str::from_utf8(&bytes) {
                        Ok(text) if text.trim().is_empty() => {
                            checks.push(DiagnosticCheck {
                                category: "history",
                                target: rel_rev,
                                status: CheckStatus::Warn,
                                message: "backup revision is empty".into(),
                            });
                        }
                        Ok(_) => {}
                        Err(_) => {
                            *history_errors += 1;
                            checks.push(DiagnosticCheck {
                                category: "history",
                                target: rel_rev,
                                status: CheckStatus::Error,
                                message: "corrupted backup revision (not valid UTF-8)".into(),
                            });
                        }
                    },
                    Err(error) => {
                        *history_errors += 1;
                        checks.push(DiagnosticCheck {
                            category: "history",
                            target: rel_rev,
                            status: CheckStatus::Error,
                            message: format!("could not read backup revision: {error}"),
                        });
                    }
                }
            }
        }
    }
}

fn looks_like_malformed_frontmatter(raw: &str, doc: &store::PromptDocument) -> bool {
    if !doc.metadata.tags.is_empty() || doc.metadata.description.is_some() {
        return false;
    }
    let Some(after_open) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
    else {
        return false;
    };
    let mut header_lines = Vec::new();
    let mut closed = false;
    for line in after_open.lines() {
        if line.trim_end_matches('\r') == "---" {
            closed = true;
            break;
        }
        header_lines.push(line.trim());
    }
    if !closed {
        return false;
    }
    header_lines
        .iter()
        .any(|line| line.starts_with("tags:") || line.starts_with("description:"))
}

fn check_clients(home: Option<&Path>, checks: &mut Vec<DiagnosticCheck>) {
    let Some(home) = home else {
        checks.push(DiagnosticCheck {
            category: "clients",
            target: "home".into(),
            status: CheckStatus::Warn,
            message: "could not determine home directory to inspect MCP client configs".into(),
        });
        return;
    };

    let mut detected_any = false;

    let json_configs = [
        ("cursor", home.join(".cursor/mcp.json"), true),
        ("claude", home.join(".claude.json"), true),
        ("claude-settings", home.join(".claude/settings.json"), false),
        ("gemini", home.join(".gemini/settings.json"), true),
        (
            "opencode",
            home.join(".config/opencode/opencode.json"),
            false,
        ),
    ];
    for (client, path, check_mcp_servers) in json_configs {
        if inspect_json_client_config(client, &path, check_mcp_servers, checks) {
            detected_any = true;
        }
    }

    let codex_config = home.join(".codex/config.toml");
    if inspect_codex_toml(&codex_config, checks) {
        detected_any = true;
    }

    let skill_adapters = [
        ("xp-skill:agents", home.join(".agents/skills/xp/SKILL.md")),
        ("xp-skill:claude", home.join(".claude/skills/xp/SKILL.md")),
        ("xp-skill:codex", home.join(".codex/skills/xp/SKILL.md")),
        ("codex-xp-command", home.join(".codex/prompts/xp.md")),
    ];
    for (label, path) in skill_adapters {
        if inspect_adapter_file(label, &path, checks) {
            detected_any = true;
        }
    }

    if !detected_any {
        checks.push(DiagnosticCheck {
            category: "clients",
            target: "detected-clients".into(),
            status: CheckStatus::Ok,
            message: "no MCP client config files detected under home directory".into(),
        });
    }
}

fn inspect_json_client_config(
    client: &str,
    path: &Path,
    check_mcp_servers: bool,
    checks: &mut Vec<DiagnosticCheck>,
) -> bool {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => {
            checks.push(DiagnosticCheck {
                category: "clients",
                target: format!("{client}:{}", path.display()),
                status: CheckStatus::Error,
                message: format!("could not inspect config file: {error}"),
            });
            return true;
        }
    };

    let target = format!("{client}:{}", path.display());
    if meta.file_type().is_symlink() {
        checks.push(DiagnosticCheck {
            category: "symlinks",
            target,
            status: CheckStatus::Error,
            message: "client config file is a symbolic link".into(),
        });
        return true;
    }
    if !meta.is_file() {
        checks.push(DiagnosticCheck {
            category: "clients",
            target,
            status: CheckStatus::Error,
            message: "client config path exists but is not a regular file".into(),
        });
        return true;
    }

    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            checks.push(DiagnosticCheck {
                category: "clients",
                target,
                status: CheckStatus::Error,
                message: format!("could not read config file: {error}"),
            });
            return true;
        }
    };
    let Ok(raw) = String::from_utf8(bytes) else {
        checks.push(DiagnosticCheck {
            category: "clients",
            target,
            status: CheckStatus::Error,
            message: "config file is not valid UTF-8".into(),
        });
        return true;
    };

    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(error) => {
            checks.push(DiagnosticCheck {
                category: "clients",
                target,
                status: CheckStatus::Error,
                message: format!("invalid JSON: {error}"),
            });
            return true;
        }
    };

    let Some(root) = parsed.as_object() else {
        checks.push(DiagnosticCheck {
            category: "clients",
            target,
            status: CheckStatus::Error,
            message: "config JSON root must be an object".into(),
        });
        return true;
    };

    if check_mcp_servers {
        if let Some(servers_val) = root.get("mcpServers") {
            let Some(servers) = servers_val.as_object() else {
                checks.push(DiagnosticCheck {
                    category: "clients",
                    target,
                    status: CheckStatus::Error,
                    message: "'mcpServers' must be a JSON object".into(),
                });
                return true;
            };
            if let Some(expander) = servers.get("expander") {
                match validate_mcp_server_entry(expander) {
                    Ok(()) => {
                        checks.push(DiagnosticCheck {
                            category: "clients",
                            target,
                            status: CheckStatus::Ok,
                            message: "valid JSON with valid 'expander' MCP server registration"
                                .into(),
                        });
                    }
                    Err(reason) => {
                        checks.push(DiagnosticCheck {
                            category: "clients",
                            target,
                            status: CheckStatus::Error,
                            message: format!("invalid 'expander' MCP server entry: {reason}"),
                        });
                    }
                }
                return true;
            }
        }
    }

    checks.push(DiagnosticCheck {
        category: "clients",
        target,
        status: CheckStatus::Ok,
        message: "valid JSON config".into(),
    });
    true
}

fn validate_mcp_server_entry(entry: &Value) -> Result<(), String> {
    let Some(object) = entry.as_object() else {
        return Err("server entry must be a JSON object".into());
    };
    let Some(command) = object.get("command").and_then(Value::as_str) else {
        return Err("missing string 'command' field".into());
    };
    if command.trim().is_empty() {
        return Err("'command' cannot be empty".into());
    }
    if let Some(args) = object.get("args") {
        let Some(items) = args.as_array() else {
            return Err("'args' must be an array of strings".into());
        };
        if !items.iter().all(Value::is_string) {
            return Err("'args' must contain only strings".into());
        }
    }
    Ok(())
}

fn inspect_codex_toml(path: &Path, checks: &mut Vec<DiagnosticCheck>) -> bool {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => {
            checks.push(DiagnosticCheck {
                category: "clients",
                target: format!("codex:{}", path.display()),
                status: CheckStatus::Error,
                message: format!("could not inspect Codex config: {error}"),
            });
            return true;
        }
    };

    let target = format!("codex:{}", path.display());
    if meta.file_type().is_symlink() {
        checks.push(DiagnosticCheck {
            category: "symlinks",
            target,
            status: CheckStatus::Error,
            message: "Codex config file is a symbolic link".into(),
        });
        return true;
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            checks.push(DiagnosticCheck {
                category: "clients",
                target,
                status: CheckStatus::Error,
                message: format!("could not read Codex config: {error}"),
            });
            return true;
        }
    };
    let Ok(raw) = String::from_utf8(bytes) else {
        checks.push(DiagnosticCheck {
            category: "clients",
            target,
            status: CheckStatus::Error,
            message: "Codex config is not valid UTF-8".into(),
        });
        return true;
    };

    if let Err(reason) = basic_toml_sanity(&raw) {
        checks.push(DiagnosticCheck {
            category: "clients",
            target,
            status: CheckStatus::Error,
            message: format!("malformed TOML syntax: {reason}"),
        });
        return true;
    }

    let has_expander = raw.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == "[mcp_servers.expander]" || trimmed == "[mcp_servers.\"expander\"]"
    });
    let message = if has_expander {
        "valid UTF-8 TOML with [mcp_servers.expander] section"
    } else {
        "valid UTF-8 TOML config"
    };
    checks.push(DiagnosticCheck {
        category: "clients",
        target,
        status: CheckStatus::Ok,
        message: message.into(),
    });
    true
}

fn basic_toml_sanity(content: &str) -> Result<(), String> {
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            let header = trimmed.split('#').next().unwrap_or(trimmed).trim();
            if !header.ends_with(']') {
                return Err(format!("unclosed table header on line {}", idx + 1));
            }
        }
    }
    Ok(())
}

fn inspect_adapter_file(label: &str, path: &Path, checks: &mut Vec<DiagnosticCheck>) -> bool {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => {
            checks.push(DiagnosticCheck {
                category: "clients",
                target: format!("{label}:{}", path.display()),
                status: CheckStatus::Error,
                message: format!("could not inspect adapter file: {error}"),
            });
            return true;
        }
    };

    let target = format!("{label}:{}", path.display());
    if meta.file_type().is_symlink() {
        checks.push(DiagnosticCheck {
            category: "symlinks",
            target,
            status: CheckStatus::Error,
            message: "skill adapter file is a symbolic link".into(),
        });
        return true;
    }
    match fs::read(path) {
        Ok(bytes) => {
            if std::str::from_utf8(&bytes).is_err() {
                checks.push(DiagnosticCheck {
                    category: "clients",
                    target,
                    status: CheckStatus::Error,
                    message: "skill adapter file is not valid UTF-8".into(),
                });
            } else {
                checks.push(DiagnosticCheck {
                    category: "clients",
                    target,
                    status: CheckStatus::Ok,
                    message: "adapter file is readable UTF-8".into(),
                });
            }
        }
        Err(error) => {
            checks.push(DiagnosticCheck {
                category: "clients",
                target,
                status: CheckStatus::Error,
                message: format!("could not read adapter file: {error}"),
            });
        }
    }
    true
}

fn read_sorted_dir(dir: &Path) -> Result<Vec<(String, PathBuf, fs::FileType)>, String> {
    let entries =
        fs::read_dir(dir).map_err(|error| format!("could not read {}: {error}", dir.display()))?;
    let mut list = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("could not read directory entry: {error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
        list.push((name, path, file_type));
    }
    list.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Sandbox {
        base: PathBuf,
        prompts: PathBuf,
        home: PathBuf,
    }

    impl Sandbox {
        fn new() -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let base = env::temp_dir().join(format!(
                "expander-mcp-doctor-test-{}-{seq}",
                std::process::id()
            ));
            let prompts = base.join("prompts");
            let home = base.join("home");
            fs::create_dir_all(&home).unwrap();
            Self {
                base,
                prompts,
                home,
            }
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn healthy_uninitialized_and_populated_stores_stay_read_only() {
        let box_dir = Sandbox::new();
        let store = PromptStore::new(box_dir.prompts.clone());

        // Non-existent storage directory passes and is NOT created by doctor.
        let fresh = diagnose(&store, Some(&box_dir.home));
        assert!(fresh.summary.healthy);
        assert_eq!(fresh.summary.error, 0);
        assert!(!box_dir.prompts.exists());

        // Populate store and valid client configs.
        store.set("review", "Review {{file|src/main.rs}}.").unwrap();
        store.set("review", "Review {{file|src/lib.rs}}.").unwrap();
        fs::create_dir_all(box_dir.home.join(".cursor")).unwrap();
        fs::write(
            box_dir.home.join(".cursor/mcp.json"),
            r#"{"mcpServers":{"expander":{"command":"expander-mcp","args":["serve"]}}}"#,
        )
        .unwrap();
        fs::create_dir_all(box_dir.home.join(".codex")).unwrap();
        fs::write(
            box_dir.home.join(".codex/config.toml"),
            "[mcp_servers.expander]\ncommand = \"expander-mcp\"\n",
        )
        .unwrap();

        let report = diagnose(&store, Some(&box_dir.home));
        assert!(report.summary.healthy, "report: {report:?}");
        assert_eq!(report.summary.error, 0);
        assert_eq!(report.summary.prompt_count, 1);
        assert_eq!(report.summary.backup_count, 2); // .review.md.bak + .history/review/000001-*.md
        assert!(format_human(&report).contains("Summary:"));
    }

    #[test]
    fn detects_corrupt_utf8_template_warnings_and_malformed_client_configs() {
        let box_dir = Sandbox::new();
        let store = PromptStore::new(box_dir.prompts.clone());
        store
            .set("good", "Valid {{env|prod}} and {{env|dev}}.")
            .unwrap();
        fs::write(box_dir.prompts.join("corrupt.md"), [0xff, 0xfe, 0x00]).unwrap();
        fs::write(box_dir.prompts.join(".corrupt.md.bak"), [0xff, 0xfe]).unwrap();
        fs::write(box_dir.prompts.join(".expander.1.0.tmp"), "stale").unwrap();

        // Corrupt Cursor JSON and broken Codex TOML.
        fs::create_dir_all(box_dir.home.join(".cursor")).unwrap();
        fs::write(box_dir.home.join(".cursor/mcp.json"), "{not json").unwrap();
        fs::create_dir_all(box_dir.home.join(".claude")).unwrap();
        fs::write(
            box_dir.home.join(".claude.json"),
            r#"{"mcpServers":{"expander":{"command":""}}}"#,
        )
        .unwrap();
        fs::create_dir_all(box_dir.home.join(".codex")).unwrap();
        fs::write(
            box_dir.home.join(".codex/config.toml"),
            "[mcp_servers.expander\n",
        )
        .unwrap();

        let report = diagnose(&store, Some(&box_dir.home));
        assert!(!report.summary.healthy);
        assert!(report.summary.error >= 5, "report: {report:?}");
        assert!(report.summary.warn >= 2, "report: {report:?}");
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.target == "corrupt.md" && c.status == CheckStatus::Error)
        );
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.target == ".corrupt.md.bak" && c.status == CheckStatus::Error)
        );
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.target.starts_with("cursor:") && c.status == CheckStatus::Error)
        );
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.target.starts_with("claude:") && c.status == CheckStatus::Error)
        );
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.target.starts_with("codex:") && c.status == CheckStatus::Error)
        );
    }

    #[cfg(unix)]
    #[test]
    fn detects_symlinks_in_prompts_history_and_client_configs() {
        use std::os::unix::fs::symlink;

        let box_dir = Sandbox::new();
        let store = PromptStore::new(box_dir.prompts.clone());
        store.set("safe", "v1").unwrap();
        store.set("safe", "v2").unwrap();

        let outside = box_dir.base.join("outside.txt");
        fs::write(&outside, "secret").unwrap();

        symlink(&outside, box_dir.prompts.join("linked.md")).unwrap();
        symlink(
            &outside,
            box_dir
                .prompts
                .join(".history/safe/000099-deadbeef00000000.md"),
        )
        .unwrap();
        fs::create_dir_all(box_dir.home.join(".cursor")).unwrap();
        symlink(&outside, box_dir.home.join(".cursor/mcp.json")).unwrap();

        let report = diagnose(&store, Some(&box_dir.home));
        assert!(!report.summary.healthy);
        let symlink_errors: Vec<_> = report
            .checks
            .iter()
            .filter(|c| c.category == "symlinks" && c.status == CheckStatus::Error)
            .collect();
        assert_eq!(symlink_errors.len(), 3, "checks: {symlink_errors:?}");
        // Read-only guarantee: outside target untouched.
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
    }
}
