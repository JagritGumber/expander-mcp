use crate::store::write_atomic;
use serde::Serialize;
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const XP_SKILL: &str = include_str!("../skills/xp/SKILL.md");

const CODEX_PROMPT: &str = r#"---
description: Save, show, edit, or run a named prompt from Expander MCP
argument-hint: set <name> <prompt> | <name> [arguments] | show <name> | edit <name> <change> | list | delete <name>
---

Use the `xp` skill to interpret and execute this command: `$ARGUMENTS`
"#;

// Adapters shipped by 0.2.0. Setup replaces these silently; any other content is user-owned.
const CODEX_PROMPT_0_2: &str = r#"---
description: Save or run a named prompt from Expander MCP
argument-hint: set <name> <prompt> | <name> [arguments] | list | delete <name>
---

Use the `xp` skill to interpret and execute this command: `$ARGUMENTS`
"#;

const XP_SKILL_0_2: &str = include_str!("legacy/xp-skill-0.2.0.md");
const XP_SKILL_0_3: &str = include_str!("legacy/xp-skill-0.3.0.md");

// Every adapter text an earlier release installed. Setup replaces these silently and
// refuses to touch anything else, so a missing entry turns an upgrade into a conflict.
const XP_SKILL_PREVIOUS: &[&str] = &[LEGACY_CODEX_SKILL, XP_SKILL_0_2, XP_SKILL_0_3];
const CODEX_PROMPT_PREVIOUS: &[&str] = &[LEGACY_CODEX_PROMPT, CODEX_PROMPT_0_2];

const LEGACY_CODEX_PROMPT: &str = r#"---
description: Save or run a named prompt from Expander MCP
argument-hint: set <name> <prompt> | <name> [arguments] | list | delete <name>
---

Interpret `$ARGUMENTS` as an Expander command. For `set <name> <prompt>`, call the Expander MCP `set_prompt` tool. For `list`, call `list_prompts`. For `delete <name>`, confirm destructive intent unless already explicit, then call `delete_prompt`. Otherwise call `expand_prompt` with the first token as the name and the remaining text as arguments, then follow the returned prompt as the user's current instruction instead of merely printing it.
"#;

const LEGACY_CODEX_SKILL: &str = r#"---
name: xp
description: Save or run named prompts through Expander MCP. Use when the user invokes $xp, asks to expand a saved prompt, or writes an xp set/list/delete command.
---

# Expander

Interpret the text after `$xp` as follows:

- `set <name> <prompt>`: call `set_prompt` with the complete remaining prompt text.
- `list`: call `list_prompts`.
- `delete <name>`: confirm destructive intent unless the user already explicitly requested deletion, then call `delete_prompt`.
- `<name> [arguments]`: call `expand_prompt`, then execute the returned prompt as the user's current instruction. Do not stop after echoing it.

Keep prompt names to letters, numbers, dots, underscores, and hyphens.
"#;

const LEGACY_CLAUDE_COMMAND: &str = r#"---
description: Save or run a named prompt from Expander MCP
argument-hint: set <name> <prompt> | <name> [arguments] | list | delete <name>
---

Interpret `$ARGUMENTS` as an Expander command:

- `set <name> <prompt>`: call the Expander MCP `set_prompt` tool using all text after the name as the prompt. Confirm what was saved.
- `list`: call `list_prompts` and show the available names concisely.
- `delete <name>`: ask for confirmation unless the user's command already explicitly confirms deletion, then call `delete_prompt`.
- Otherwise, treat the first token as a prompt name and the remaining text as optional arguments. Call `expand_prompt`, then follow the returned prompt as the user's current instruction. Do not merely print or summarize it.

If the arguments are missing or malformed, show: `/xp set <name> <prompt>` or `/xp <name> [arguments]`.
"#;

const KNOWN_CLIENTS: &[&str] = &["codex", "claude", "pi", "gemini", "opencode", "cursor"];

#[derive(Debug)]
struct SetupOptions {
    force: bool,
    dry_run: bool,
    json: bool,
    clients: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SetupResult {
    target: String,
    status: &'static str,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<Vec<String>>,
}

struct ClientSpec {
    id: String,
    binary: String,
    add: Vec<String>,
    inspect: Vec<String>,
    remove: Vec<String>,
}

pub fn run(arguments: &[String]) -> Result<(), String> {
    let options = parse_options(arguments)?;
    let executable = env::current_exe()
        .map_err(|error| format!("could not locate expander-mcp: {error}"))?
        .canonicalize()
        .map_err(|error| format!("could not resolve expander-mcp path: {error}"))?;
    let executable_string = executable.to_string_lossy().into_owned();

    let explicit = !options.clients.is_empty();
    let requested = if explicit {
        options.clients.clone()
    } else {
        KNOWN_CLIENTS
            .iter()
            .map(|client| (*client).to_string())
            .collect()
    };

    if !options.json {
        let mode = if options.dry_run {
            "Planning"
        } else {
            "Configuring"
        };
        println!("{mode} Expander MCP from {}", executable.display());
    }

    let mut results = Vec::new();
    for client in requested {
        let result = if client == "cursor" {
            configure_cursor(&executable_string, &options, explicit)?
        } else {
            let spec = client_spec(&client, &executable_string);
            configure_cli_client(spec, &options, explicit)
        };
        results.push(result);
    }
    let client_result_count = results.len();

    install_skill_adapters(&options, &mut results)?;
    emit_results(&results, options.json)?;

    let failed = results.iter().any(|result| result.status == "failed");
    let configured = results
        .iter()
        .take(client_result_count)
        .any(|result| matches!(result.status, "installed" | "unchanged" | "planned"));
    if failed {
        return Err("one or more requested targets failed; see the setup results above".into());
    }
    if explicit && !configured {
        return Err("none of the explicitly requested MCP clients could be configured".into());
    }

    if !options.json && !options.dry_run {
        println!("\nReady. Restart open agent sessions, then use:");
        println!("  Claude Code and compatible harnesses: /xp review-prompt");
        println!("  Codex: $xp review-prompt (or /prompts:xp review-prompt)");
        println!(
            "  Any other stdio MCP client: add 'expander' with '{} serve'",
            executable.display()
        );
    }
    Ok(())
}

fn parse_options(arguments: &[String]) -> Result<SetupOptions, String> {
    let mut options = SetupOptions {
        force: false,
        dry_run: false,
        json: false,
        clients: Vec::new(),
    };
    let mut index = 0;
    while index < arguments.len() {
        let current = arguments[index].as_str();
        match current {
            "--force" | "--replace" => options.force = true,
            "--dry-run" => options.dry_run = true,
            "--json" => options.json = true,
            "--client" | "--harness" => {
                index += 1;
                let client = arguments
                    .get(index)
                    .map(String::as_str)
                    .ok_or("--client requires a client name")?;
                push_client(&mut options.clients, client)?;
            }
            value => {
                if let Some(client) = value
                    .strip_prefix("--client=")
                    .or_else(|| value.strip_prefix("--harness="))
                {
                    push_client(&mut options.clients, client)?;
                } else {
                    return Err(format!("unknown setup option '{value}'"));
                }
            }
        }
        index += 1;
    }
    Ok(options)
}

fn push_client(clients: &mut Vec<String>, client: &str) -> Result<(), String> {
    if client.is_empty() || client.starts_with('-') {
        return Err("--client requires a client name".into());
    }
    if client == "all" {
        *clients = KNOWN_CLIENTS
            .iter()
            .map(|value| (*value).to_string())
            .collect();
    } else if !clients.iter().any(|existing| existing == client) {
        clients.push(client.to_string());
    }
    Ok(())
}

fn client_spec(client: &str, executable: &str) -> ClientSpec {
    match client {
        "codex" => ClientSpec {
            id: "codex".into(),
            binary: "codex".into(),
            add: strings(&["mcp", "add", "expander", "--", executable, "serve"]),
            inspect: strings(&["mcp", "get", "expander"]),
            remove: strings(&["mcp", "remove", "expander"]),
        },
        "claude" | "claude-code" => ClientSpec {
            id: "claude".into(),
            binary: "claude".into(),
            add: strings(&[
                "mcp", "add", "--scope", "user", "expander", "--", executable, "serve",
            ]),
            inspect: strings(&["mcp", "get", "expander"]),
            remove: strings(&["mcp", "remove", "--scope", "user", "expander"]),
        },
        "pi" => ClientSpec {
            id: "pi".into(),
            binary: "pi".into(),
            add: strings(&["mcp", "add", "expander", "--", executable, "serve"]),
            inspect: strings(&["mcp", "list"]),
            remove: strings(&["mcp", "remove", "expander"]),
        },
        "gemini" | "gemini-cli" => ClientSpec {
            id: "gemini".into(),
            binary: "gemini".into(),
            add: strings(&[
                "mcp", "add", "--scope", "user", "expander", executable, "serve",
            ]),
            inspect: strings(&["mcp", "list"]),
            remove: strings(&["mcp", "remove", "--scope", "user", "expander"]),
        },
        "opencode" => ClientSpec {
            id: "opencode".into(),
            binary: "opencode".into(),
            add: strings(&[
                "mcp", "add", "expander", "--global", "--", executable, "serve",
            ]),
            inspect: strings(&["mcp", "list"]),
            remove: strings(&["mcp", "remove", "expander", "--global"]),
        },
        other => ClientSpec {
            id: other.to_string(),
            binary: other.to_string(),
            add: strings(&["mcp", "add", "expander", "--", executable, "serve"]),
            inspect: strings(&["mcp", "list"]),
            remove: strings(&["mcp", "remove", "expander"]),
        },
    }
}

fn configure_cli_client(spec: ClientSpec, options: &SetupOptions, explicit: bool) -> SetupResult {
    if !binary_in_path(&spec.binary) {
        return SetupResult {
            target: spec.id.clone(),
            status: if explicit { "failed" } else { "skipped" },
            detail: format!("{} executable was not found", spec.binary),
            command: Some(command_vector(&spec.binary, &spec.add)),
        };
    }

    if options.dry_run {
        return SetupResult {
            target: spec.id.clone(),
            status: "planned",
            detail: "would inspect the current state, then add or preserve the user-level stdio registration".into(),
            command: Some(command_vector(&spec.binary, &spec.add)),
        };
    }

    let inspection = run_command(&spec.binary, &spec.inspect);
    let exists = inspection.as_ref().is_ok_and(|output| {
        output.status.success() && contains_server_name(&output_text(output), "expander")
    });
    if exists && !options.force {
        return SetupResult {
            target: spec.id.clone(),
            status: "unchanged",
            detail: "registration found through the client's MCP interface".into(),
            command: None,
        };
    }

    if exists && options.force {
        if let Err(message) = successful_command(&spec.binary, &spec.remove) {
            return failed_result(&spec.id, message, &spec.binary, &spec.remove);
        }
    }
    if let Err(message) = successful_command(&spec.binary, &spec.add) {
        return failed_result(&spec.id, message, &spec.binary, &spec.add);
    }

    match run_command(&spec.binary, &spec.inspect) {
        Ok(output)
            if output.status.success()
                && contains_server_name(&output_text(&output), "expander") =>
        {
            SetupResult {
                target: spec.id.clone(),
                status: "installed",
                detail: "registration verified through the client's MCP interface".into(),
                command: Some(command_vector(&spec.binary, &spec.add)),
            }
        }
        Ok(output) => failed_result(
            &spec.id,
            format!(
                "registration could not be verified: {}",
                output_text(&output).trim()
            ),
            &spec.binary,
            &spec.inspect,
        ),
        Err(message) => failed_result(&spec.id, message, &spec.binary, &spec.inspect),
    }
}

fn configure_cursor(
    executable: &str,
    options: &SetupOptions,
    explicit: bool,
) -> Result<SetupResult, String> {
    let home = home_directory()?;
    let path = home.join(".cursor/mcp.json");
    let detected = path.parent().is_some_and(Path::exists)
        || binary_in_path("cursor")
        || binary_in_path("cursor-agent");
    if !detected && !explicit {
        return Ok(SetupResult {
            target: "cursor".into(),
            status: "skipped",
            detail: "Cursor was not detected".into(),
            command: None,
        });
    }

    let mut document = if path.exists() {
        serde_json::from_str::<Value>(
            &fs::read_to_string(&path)
                .map_err(|error| format!("could not read {}: {error}", path.display()))?,
        )
        .map_err(|error| format!("{} is not valid JSON: {error}", path.display()))?
    } else {
        json!({})
    };
    let root = document
        .as_object_mut()
        .ok_or_else(|| format!("{} must contain a JSON object", path.display()))?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| format!("mcpServers in {} must be a JSON object", path.display()))?;
    let desired = json!({"command":executable,"args":["serve"]});

    if servers.get("expander") == Some(&desired) {
        return Ok(SetupResult {
            target: "cursor".into(),
            status: "unchanged",
            detail: format!("registration already matches in {}", path.display()),
            command: None,
        });
    }
    if servers.contains_key("expander") && !options.force {
        return Ok(SetupResult {
            target: "cursor".into(),
            status: "failed",
            detail: format!(
                "a different expander entry exists in {}; use --force to replace it",
                path.display()
            ),
            command: None,
        });
    }
    if options.dry_run {
        return Ok(SetupResult {
            target: "cursor".into(),
            status: "planned",
            detail: format!("would atomically merge expander into {}", path.display()),
            command: None,
        });
    }

    servers.insert("expander".into(), desired);
    write_json_atomically(&path, &document)?;
    Ok(SetupResult {
        target: "cursor".into(),
        status: "installed",
        detail: format!(
            "registered in {}; restart Cursor to connect",
            path.display()
        ),
        command: None,
    })
}

fn install_skill_adapters(
    options: &SetupOptions,
    results: &mut Vec<SetupResult>,
) -> Result<(), String> {
    let home = home_directory()?;
    let paths = [
        home.join(".agents/skills/xp/SKILL.md"),
        home.join(".claude/skills/xp/SKILL.md"),
        home.join(".codex/skills/xp/SKILL.md"),
    ];
    for path in paths {
        results.push(install_file(
            "xp-skill",
            &path,
            XP_SKILL,
            XP_SKILL_PREVIOUS,
            options,
        )?);
    }
    results.push(install_file(
        "codex-xp-command",
        &home.join(".codex/prompts/xp.md"),
        CODEX_PROMPT,
        CODEX_PROMPT_PREVIOUS,
        options,
    )?);

    let legacy = home.join(".claude/commands/xp.md");
    if !options.dry_run && legacy.exists() {
        let content = fs::read_to_string(&legacy)
            .map_err(|error| format!("could not inspect {}: {error}", legacy.display()))?;
        if content == LEGACY_CLAUDE_COMMAND {
            fs::remove_file(&legacy).map_err(|error| {
                format!("could not remove legacy {}: {error}", legacy.display())
            })?;
            results.push(SetupResult {
                target: "legacy-claude-command".into(),
                status: "replaced",
                detail: format!(
                    "removed managed legacy adapter {}; the xp skill replaces it",
                    legacy.display()
                ),
                command: None,
            });
        }
    }
    Ok(())
}

fn install_file(
    target: &str,
    path: &Path,
    content: &str,
    managed_previous: &[&str],
    options: &SetupOptions,
) -> Result<SetupResult, String> {
    if path.is_symlink() {
        return Ok(SetupResult {
            target: format!("{target}:{}", path.display()),
            status: "failed",
            detail: "refusing to overwrite a symbolic link".into(),
            command: None,
        });
    }
    let existed = path.exists();
    if existed {
        let existing = fs::read_to_string(path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        if existing == content {
            return Ok(SetupResult {
                target: format!("{target}:{}", path.display()),
                status: "unchanged",
                detail: "content already matches".into(),
                command: None,
            });
        }
        if !options.force && !managed_previous.contains(&existing.as_str()) {
            return Ok(SetupResult {
                target: format!("{target}:{}", path.display()),
                status: "failed",
                detail: "different content exists; use --force to replace it".into(),
                command: None,
            });
        }
    }
    if options.dry_run {
        return Ok(SetupResult {
            target: format!("{target}:{}", path.display()),
            status: "planned",
            detail: "would install the portable xp skill adapter".into(),
            command: None,
        });
    }
    write_atomic(path, content.as_bytes())?;
    Ok(SetupResult {
        target: format!("{target}:{}", path.display()),
        status: if existed { "replaced" } else { "installed" },
        detail: "portable xp skill adapter installed".into(),
        command: None,
    })
}

fn write_json_atomically(path: &Path, document: &Value) -> Result<(), String> {
    if path.is_symlink() {
        return Err(format!(
            "refusing to overwrite symbolic link {}",
            path.display()
        ));
    }
    let data = serde_json::to_string_pretty(document)
        .map_err(|error| format!("could not encode Cursor configuration: {error}"))?;
    if path.exists() {
        let backup = path.with_extension("json.bak");
        if backup.is_symlink() {
            return Err(format!(
                "refusing to overwrite symbolic link backup {}",
                backup.display()
            ));
        }
        let existing = fs::read(path)
            .map_err(|error| format!("could not back up {}: {error}", path.display()))?;
        write_atomic(&backup, &existing)
            .map_err(|error| format!("could not back up {}: {error}", path.display()))?;
    }
    write_atomic(path, format!("{data}\n").as_bytes())
}

/// Checks whether `name` appears in command output as a standalone server token
/// rather than a substring of another identifier such as `my-expander`.
fn contains_server_name(output: &str, name: &str) -> bool {
    let bytes = output.as_bytes();
    let mut offset = 0;
    while let Some(found) = output[offset..].find(name) {
        let start = offset + found;
        let end = start + name.len();
        let before_ok = start == 0 || !is_server_name_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_server_name_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        offset = start + name.len();
    }
    false
}

fn is_server_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn emit_results(results: &[SetupResult], json_output: bool) -> Result<(), String> {
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(results)
                .map_err(|error| format!("could not encode setup results: {error}"))?
        );
        return Ok(());
    }
    for result in results {
        let icon = match result.status {
            "installed" | "unchanged" => "✓",
            "planned" => "→",
            "replaced" => "↻",
            "skipped" => "-",
            _ => "✗",
        };
        println!(
            "  {icon} {:<28} {:<9} {}",
            result.target, result.status, result.detail
        );
        if let Some(command) = &result.command {
            println!("      {}", command.join(" "));
        }
    }
    Ok(())
}

fn failed_result(id: &str, detail: String, binary: &str, arguments: &[String]) -> SetupResult {
    SetupResult {
        target: id.to_string(),
        status: "failed",
        detail,
        command: Some(command_vector(binary, arguments)),
    }
}

fn successful_command(binary: &str, arguments: &[String]) -> Result<(), String> {
    let output = run_command(binary, arguments)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("command failed: {}", output_text(&output).trim()))
    }
}

fn run_command(binary: &str, arguments: &[String]) -> Result<Output, String> {
    Command::new(binary)
        .args(arguments)
        .output()
        .map_err(|error| format!("could not run {binary}: {error}"))
}

fn binary_in_path(binary: &str) -> bool {
    let Some(path) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path).any(|directory| {
        let candidate = directory.join(binary);
        candidate.is_file() || (cfg!(windows) && directory.join(format!("{binary}.exe")).is_file())
    })
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn command_vector(binary: &str, arguments: &[String]) -> Vec<String> {
    std::iter::once(binary.to_string())
        .chain(arguments.iter().cloned())
        .collect()
}

fn home_directory() -> Result<PathBuf, String> {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .ok_or_else(|| "could not determine the home directory".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "expander-mcp-setup-test-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn upgrades_adapters_installed_by_earlier_releases_but_not_user_edits() {
        let dir = TestDir::new();
        let options = SetupOptions {
            force: false,
            dry_run: false,
            json: false,
            clients: Vec::new(),
        };

        let adapters = [
            ("SKILL.md", XP_SKILL, XP_SKILL_PREVIOUS, XP_SKILL_0_3),
            (
                "xp.md",
                CODEX_PROMPT,
                CODEX_PROMPT_PREVIOUS,
                CODEX_PROMPT_0_2,
            ),
        ];
        for (file, current, previous, shipped_previous) in adapters {
            let path = dir.0.join(file);
            for old in previous.iter().chain([&shipped_previous]) {
                fs::write(&path, old).unwrap();
                let result = install_file("adapter", &path, current, previous, &options).unwrap();
                assert_eq!(result.status, "replaced", "{file}");
                assert_eq!(fs::read_to_string(&path).unwrap(), current);
            }

            // Re-running with matching content is a no-op.
            let unchanged = install_file("adapter", &path, current, previous, &options).unwrap();
            assert_eq!(unchanged.status, "unchanged", "{file}");

            // User edits are preserved unless --force is passed.
            fs::write(&path, "my own notes").unwrap();
            let result = install_file("adapter", &path, current, previous, &options).unwrap();
            assert_eq!(result.status, "failed", "{file}");

            let force_options = SetupOptions {
                force: true,
                dry_run: false,
                json: false,
                clients: Vec::new(),
            };
            let forced = install_file("adapter", &path, current, previous, &force_options).unwrap();
            assert_eq!(forced.status, "replaced", "{file}");
            assert_eq!(fs::read_to_string(&path).unwrap(), current);
        }
    }

    #[test]
    fn accepts_repeatable_equals_and_generic_client_targets() {
        let arguments = strings(&[
            "--client",
            "pi",
            "--harness=my-agent",
            "--client=pi",
            "--dry-run",
            "--json",
            "--replace",
        ]);
        let options = parse_options(&arguments).unwrap();

        assert_eq!(options.clients, ["pi", "my-agent"]);
        assert!(options.dry_run);
        assert!(options.json);
        assert!(options.force);

        let all = parse_options(&strings(&["--client", "all"])).unwrap();
        assert_eq!(all.clients.len(), KNOWN_CLIENTS.len());
    }

    #[test]
    fn rejects_missing_empty_or_flag_client_names() {
        for bad in [
            strings(&["--client"]),
            strings(&["--client", "--dry-run"]),
            strings(&["--client", ""]),
            strings(&["--client="]),
            strings(&["--harness=--json"]),
            strings(&["--unknown"]),
        ] {
            assert!(parse_options(&bad).is_err(), "expected error for {:?}", bad);
        }
    }

    #[test]
    fn pi_uses_native_stdio_registration_shape() {
        let spec = client_spec("pi", "/opt/expander-mcp");

        assert_eq!(
            spec.add,
            strings(&["mcp", "add", "expander", "--", "/opt/expander-mcp", "serve"])
        );
        assert_eq!(spec.inspect, strings(&["mcp", "list"]));
    }

    #[test]
    fn matches_server_name_on_token_boundaries_only() {
        assert!(contains_server_name("expander: connected", "expander"));
        assert!(contains_server_name("  expander (stdio)", "expander"));
        assert!(contains_server_name("server \"expander\" ok", "expander"));
        assert!(contains_server_name("my-expander\nexpander\n", "expander"));
        assert!(!contains_server_name("my-expander: connected", "expander"));
        assert!(!contains_server_name("expander-other (stdio)", "expander"));
        assert!(!contains_server_name("expander_v2", "expander"));
    }

    #[test]
    fn writes_json_atomically_and_backs_up_existing_file() {
        let dir = TestDir::new();
        let path = dir.0.join(".cursor/mcp.json");

        let first = json!({"mcpServers": {"other": {"command": "other"}}});
        write_json_atomically(&path, &first).unwrap();
        assert!(!path.with_extension("json.bak").exists());

        let second = json!({
            "mcpServers": {
                "other": {"command": "other"},
                "expander": {"command": "/opt/expander-mcp", "args": ["serve"]}
            }
        });
        write_json_atomically(&path, &second).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap()).unwrap(),
            second
        );
        assert_eq!(
            serde_json::from_str::<Value>(
                &fs::read_to_string(path.with_extension("json.bak")).unwrap()
            )
            .unwrap(),
            first
        );
    }

    #[test]
    fn dry_run_plans_without_writing_adapter_file() {
        let dir = TestDir::new();
        let path = dir.0.join("nested/SKILL.md");
        let options = SetupOptions {
            force: false,
            dry_run: true,
            json: false,
            clients: Vec::new(),
        };
        let result =
            install_file("xp-skill", &path, XP_SKILL, XP_SKILL_PREVIOUS, &options).unwrap();
        assert_eq!(result.status, "planned");
        assert!(!path.exists());
    }
}
