use serde_json::{Value, json};
use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("expander-mcp-it-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn run(&self, args: &[&str], stdin_data: Option<&str>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_expander-mcp"));
        command
            .args(args)
            .env("EXPANDER_MCP_DIR", &self.0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin_data.is_some() {
            command.stdin(Stdio::piped());
        } else {
            command.stdin(Stdio::null());
        }

        let mut child = command.spawn().unwrap();
        if let Some(input) = stdin_data {
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
        }
        child.wait_with_output().unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn cli_full_prompt_lifecycle_and_shell_quoted_values() {
    let env = TempDir::new();

    // path reports the configured EXPANDER_MCP_DIR.
    let path_out = env.run(&["path"], None);
    assert!(path_out.status.success());
    assert_eq!(
        String::from_utf8(path_out.stdout).unwrap().trim(),
        env.0.display().to_string()
    );

    // set via inline args and via stdin.
    let set_inline = env.run(
        &[
            "set",
            "review",
            "Review {{FILE: path to file}} for {{FOCUS=security}}.",
        ],
        None,
    );
    assert!(set_inline.status.success());

    let set_stdin = env.run(
        &["set", "stdin-prompt"],
        Some("Line one with $100 budget.\nCheck $1.\n"),
    );
    assert!(set_stdin.status.success());

    // list shows both prompts sorted alphabetically.
    let list_out = env.run(&["list"], None);
    assert!(list_out.status.success());
    let listed = String::from_utf8(list_out.stdout).unwrap();
    let lines: Vec<&str> = listed.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("review"));
    assert!(lines[1].starts_with("stdin-prompt"));

    // show prints template and blanks.
    let show_out = env.run(&["show", "review"], None);
    assert!(show_out.status.success());
    let shown = String::from_utf8(show_out.stdout).unwrap();
    assert!(shown.contains("Blanks:"));
    assert!(shown.contains("FILE"));
    assert!(shown.contains("default: security"));

    // get without required blank prints unresolved warning on stderr.
    let unresolved = env.run(&["get", "review"], None);
    assert!(unresolved.status.success());
    assert_eq!(
        String::from_utf8(unresolved.stdout).unwrap(),
        "Review {{FILE: path to file}} for security.\n"
    );
    let stderr = String::from_utf8(unresolved.stderr).unwrap();
    assert!(stderr.contains("unfilled: FILE (required)"));

    // get preserves spaces inside shell-unquoted KEY=value arguments.
    let expanded = env.run(
        &[
            "expand",
            "review",
            "FILE=src/my file.rs",
            "FOCUS=error handling",
        ],
        None,
    );
    assert!(expanded.status.success());
    assert_eq!(
        String::from_utf8(expanded.stdout).unwrap(),
        "Review src/my file.rs for error handling.\n"
    );
    assert!(expanded.stderr.is_empty());

    // $100 stays literal while $1 expands cleanly.
    let dollar = env.run(&["get", "stdin-prompt", "auth.rs"], None);
    assert!(dollar.status.success());
    assert_eq!(
        String::from_utf8(dollar.stdout).unwrap(),
        "Line one with $100 budget.\nCheck auth.rs.\n"
    );

    // delete removes the prompt and fails on subsequent get.
    let deleted = env.run(&["delete", "review"], None);
    assert!(deleted.status.success());
    let missing = env.run(&["get", "review"], None);
    assert!(!missing.status.success());
}

#[test]
fn cli_rejects_invalid_commands_and_unexpected_extra_arguments() {
    let env = TempDir::new();
    env.run(&["set", "keep", "Keep me."], None);

    for bad_args in [
        &["unknown-cmd"][..],
        &["show", "keep", "extra"][..],
        &["delete", "keep", "extra"][..],
        &["list", "extra"][..],
        &["path", "extra"][..],
        &["serve", "extra"][..],
    ] {
        let output = env.run(bad_args, None);
        assert!(
            !output.status.success(),
            "expected failure for {:?}",
            bad_args
        );
    }

    // Prompt must still exist after rejected delete with extra args.
    let check = env.run(&["get", "keep"], None);
    assert!(check.status.success());

    let version = env.run(&["--version"], None);
    assert!(version.status.success());
    assert!(
        String::from_utf8(version.stdout)
            .unwrap()
            .starts_with("expander-mcp ")
    );

    let help = env.run(&["--help"], None);
    assert!(help.status.success());
    assert!(String::from_utf8(help.stdout).unwrap().contains("Usage:"));
}

#[test]
fn mcp_serve_handles_full_stdio_protocol_session() {
    let env = TempDir::new();

    let session = [
        "{bad json",
        r#"{"jsonrpc":"2.0","id":0,"method":""}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"set_prompt","arguments":{"name":"audit","prompt":"Audit {{TARGET: module}} with {{LENS=safety}}."}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_prompt","arguments":{"name":"audit"}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"expand_prompt","arguments":{"name":"audit","arguments":"TARGET=\"auth module\" LENS=perf"}}}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"prompts/list"}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"prompts/get","params":{"name":"audit","arguments":{"TARGET":"payments"}}}"#,
        r#"{"jsonrpc":"2.0","id":8,"method":"no/such/method"}"#,
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"delete_prompt","arguments":{"name":"audit"}}}"#,
    ]
    .join("\n")
        + "\n";

    let output = env.run(&["serve"], Some(&session));
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let responses: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    assert_eq!(responses.len(), 11);
    assert_eq!(responses[0]["error"]["code"], -32700);
    assert_eq!(responses[1]["error"]["code"], -32600);
    assert_eq!(responses[2]["id"], 1);
    assert_eq!(responses[2]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(responses[3]["id"], 2);
    assert_eq!(responses[3]["result"]["tools"].as_array().unwrap().len(), 5);
    assert_eq!(responses[4]["id"], 3);
    assert_eq!(responses[4]["result"]["structuredContent"]["saved"], true);
    assert_eq!(responses[5]["id"], 4);
    assert_eq!(
        responses[5]["result"]["structuredContent"]["placeholders"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(responses[6]["id"], 5);
    assert_eq!(
        responses[6]["result"]["content"][0]["text"],
        "Audit auth module with perf."
    );
    assert_eq!(responses[7]["id"], 6);
    assert_eq!(responses[7]["result"]["prompts"][0]["name"], "audit");
    assert_eq!(responses[8]["id"], 7);
    assert_eq!(
        responses[8]["result"]["messages"][0]["content"]["text"],
        "Audit payments with safety."
    );
    assert_eq!(responses[9]["id"], 8);
    assert_eq!(responses[9]["error"]["code"], -32601);
    assert_eq!(responses[10]["id"], 9);
    assert_eq!(
        responses[10]["result"]["structuredContent"]["deleted"],
        true
    );
    assert_eq!(
        responses[10]["result"]["structuredContent"]["name"],
        "audit"
    );
    assert_eq!(
        responses[4]["result"]["structuredContent"]["version"],
        responses[5]["result"]["structuredContent"]["version"]
    );
    assert_eq!(
        json!(env.run(&["list"], None).stdout),
        json!(Vec::<u8>::new())
    );
}
