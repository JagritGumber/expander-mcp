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
        self.run_with_env(args, stdin_data, &[])
    }

    fn run_with_env(
        &self,
        args: &[&str],
        stdin_data: Option<&str>,
        extra_env: &[(&str, &std::path::Path)],
    ) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_expander-mcp"));
        command
            .args(args)
            .env("EXPANDER_MCP_DIR", &self.0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in extra_env {
            command.env(key, value);
        }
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
    assert_eq!(
        responses[3]["result"]["tools"].as_array().unwrap().len(),
        15
    );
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

#[test]
fn cli_history_and_restore_workflow_with_optimistic_locking() {
    let env = TempDir::new();

    assert!(
        env.run(&["set", "review", "Draft one."], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "review", "Draft two."], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "review", "Draft three."], None)
            .status
            .success()
    );

    let hist_text = env.run(&["history", "review"], None);
    assert!(hist_text.status.success());
    let stdout = String::from_utf8(hist_text.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("Draft two."));
    assert!(lines[1].contains("Draft one."));

    let hist_json = env.run(&["history", "review", "--json"], None);
    assert!(hist_json.status.success());
    let parsed: Value = serde_json::from_slice(&hist_json.stdout).unwrap();
    let current_version = parsed["current_version"].as_str().unwrap().to_string();
    let oldest_rev = parsed["revisions"][1]["revision"]
        .as_str()
        .unwrap()
        .to_string();

    // Limit works via CLI.
    let limited_json = env.run(&["history", "review", "--limit", "1", "--json"], None);
    assert!(limited_json.status.success());
    let limited: Value = serde_json::from_slice(&limited_json.stdout).unwrap();
    assert_eq!(limited["revisions"].as_array().unwrap().len(), 1);

    // Wrong expected version fails without changing content.
    let stale = env.run(
        &[
            "restore",
            "review",
            "--revision",
            &oldest_rev,
            "--expected-version",
            "0000000000000000",
        ],
        None,
    );
    assert!(!stale.status.success());
    assert_eq!(
        String::from_utf8(env.run(&["get", "review"], None).stdout).unwrap(),
        "Draft three.\n"
    );

    // Matching expected version succeeds and restores oldest revision.
    let restored = env.run(
        &[
            "restore",
            "review",
            "--revision",
            &oldest_rev,
            "--expected-version",
            &current_version,
            "--json",
        ],
        None,
    );
    assert!(restored.status.success());
    let restored_json: Value = serde_json::from_slice(&restored.stdout).unwrap();
    assert_eq!(restored_json["restored_from"], oldest_rev);
    assert_eq!(
        String::from_utf8(env.run(&["get", "review"], None).stdout).unwrap(),
        "Draft one.\n"
    );

    // Default restore picks the latest backup ("Draft three.").
    assert!(env.run(&["restore", "review"], None).status.success());
    assert_eq!(
        String::from_utf8(env.run(&["get", "review"], None).stdout).unwrap(),
        "Draft three.\n"
    );

    // Deleted prompt can still be restored from backup history.
    assert!(env.run(&["delete", "review"], None).status.success());
    assert!(!env.run(&["get", "review"], None).status.success());
    assert!(env.run(&["restore", "review"], None).status.success());
    assert_eq!(
        String::from_utf8(env.run(&["get", "review"], None).stdout).unwrap(),
        "Draft three.\n"
    );

    // Invalid flags fail cleanly.
    for bad in [
        &["history"][..],
        &["history", "review", "--limit", "0"][..],
        &["history", "review", "--bogus"][..],
        &["restore"][..],
        &["restore", "review", "--bogus"][..],
    ] {
        assert!(
            !env.run(bad, None).status.success(),
            "expected failure for {bad:?}"
        );
    }
}

#[test]
fn mcp_prompt_history_and_restore_over_stdio() {
    let env = TempDir::new();

    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"set_prompt","arguments":{"name":"audit","prompt":"V1 audit"}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"set_prompt","arguments":{"name":"audit","prompt":"V2 audit"}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"prompt_history","arguments":{"name":"audit"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"prompt_restore","arguments":{"name":"audit","expected_version":"deadbeefdeadbeef"}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"prompt_restore","arguments":{"name":"audit"}}}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"get_prompt","arguments":{"name":"audit"}}}"#,
    ]
    .join("\n")
        + "\n";

    let output = env.run(&["serve"], Some(&session));
    assert!(output.status.success());
    let responses: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    assert_eq!(responses.len(), 6);
    assert_eq!(
        responses[2]["result"]["structuredContent"]["revisions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        responses[2]["result"]["structuredContent"]["revisions"][0]["description"],
        "V1 audit"
    );
    assert_eq!(responses[3]["result"]["isError"], true);
    assert_eq!(
        responses[4]["result"]["structuredContent"]["restored"],
        true
    );
    assert_eq!(
        responses[5]["result"]["structuredContent"]["prompt"],
        "V1 audit"
    );
}

#[test]
fn cli_and_mcp_list_search_prefix_and_cursor_pagination() {
    let env = TempDir::new();

    for idx in 0..12 {
        let prefix = if idx < 7 { "code" } else { "docs" };
        let topic = if idx % 2 == 0 { "Rust" } else { "TypeScript" };
        let name = format!("{prefix}-{idx:02}");
        let body = format!("Checklist for {topic} task {idx}.");
        assert!(env.run(&["set", &name, &body], None).status.success());
    }

    // CLI JSON pagination with prefix and case-insensitive query.
    let mut collected = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = vec![
            "list".to_string(),
            "--prefix".to_string(),
            "code-".to_string(),
            "--query".to_string(),
            "rust".to_string(),
            "--limit".to_string(),
            "2".to_string(),
            "--json".to_string(),
        ];
        if let Some(ref c) = cursor {
            args.push("--cursor".to_string());
            args.push(c.clone());
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = env.run(&arg_refs, None);
        assert!(output.status.success());
        let page: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(page["total"], 4);
        for item in page["prompts"].as_array().unwrap() {
            collected.push(item["name"].as_str().unwrap().to_string());
        }
        cursor = page
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(collected, vec!["code-00", "code-02", "code-04", "code-06"]);

    // Plain-text CLI list emits nextCursor when paginated and accepts it on the next page.
    let plain1 = env.run(&["list", "--prefix=docs-", "--limit=2"], None);
    assert!(plain1.status.success());
    let plain1_text = String::from_utf8(plain1.stdout).unwrap();
    let next_line = plain1_text
        .lines()
        .find(|line| line.starts_with("nextCursor: "))
        .unwrap();
    let next_cursor = next_line.strip_prefix("nextCursor: ").unwrap();

    let plain2 = env.run(
        &[
            "list",
            "--prefix=docs-",
            "--limit=10",
            "--cursor",
            next_cursor,
        ],
        None,
    );
    assert!(plain2.status.success());
    let plain2_text = String::from_utf8(plain2.stdout).unwrap();
    assert!(!plain2_text.contains("nextCursor:"));
    assert!(plain2_text.contains("docs-09"));
    assert!(plain2_text.contains("docs-11"));

    // Invalid CLI flags fail cleanly.
    for bad in [
        &["list", "--limit", "0"][..],
        &["list", "--cursor", "invalid"][..],
        &["list", "--prefix"][..],
    ] {
        assert!(
            !env.run(bad, None).status.success(),
            "expected failure for {bad:?}"
        );
    }

    // MCP stdio pagination for both prompts/list and list_prompts.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"prompts/list","params":{"prefix":"docs-","limit":2}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"prompts/list","params":{"prefix":"docs-","limit":5,"cursor":"after:docs-08"}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_prompts","arguments":{"query":"typescript","limit":2}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"prompts/list","params":{"cursor":"bad-cursor"}}"#,
    ]
    .join("\n")
        + "\n";
    let output = env.run(&["serve"], Some(&session));
    assert!(output.status.success());
    let responses: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    assert_eq!(
        responses[0]["result"]["prompts"].as_array().unwrap().len(),
        2
    );
    assert_eq!(responses[0]["result"]["nextCursor"], "after:docs-08");
    assert_eq!(
        responses[1]["result"]["prompts"].as_array().unwrap().len(),
        3
    );
    assert!(responses[1]["result"].get("nextCursor").is_none());
    assert_eq!(responses[2]["result"]["structuredContent"]["total"], 6);
    assert_eq!(
        responses[2]["result"]["structuredContent"]["prompts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(
        responses[2]["result"]["structuredContent"]
            .get("nextCursor")
            .is_some()
    );
    assert_eq!(responses[3]["error"]["code"], -32602);
}

#[test]
fn cli_export_and_import_bundle_with_dry_run_and_conflict_modes() {
    let source = TempDir::new();
    let target = TempDir::new();

    assert!(
        source
            .run(&["set", "code-review", "Review {{FILE}} carefully."], None)
            .status
            .success()
    );
    assert!(
        source
            .run(&["set", "code-test", "Write tests for $1."], None)
            .status
            .success()
    );
    assert!(
        source
            .run(&["set", "notes-daily", "Summarize today."], None)
            .status
            .success()
    );

    // Export filtered subset to stdout.
    let exported_stdout = source.run(&["export", "--prefix", "code-"], None);
    assert!(exported_stdout.status.success());
    let bundle_text = String::from_utf8(exported_stdout.stdout).unwrap();
    let bundle_json: Value = serde_json::from_str(&bundle_text).unwrap();
    assert_eq!(bundle_json["format"], "expander-mcp-bundle");
    assert_eq!(bundle_json["version"], 1);
    assert_eq!(bundle_json["prompts"].as_array().unwrap().len(), 2);

    // Also export full library to a file.
    let bundle_file = target.0.join("exported-bundle.json");
    let export_file = source.run(&["export", "--output", bundle_file.to_str().unwrap()], None);
    assert!(export_file.status.success());
    assert!(bundle_file.is_file());

    // Pre-populate target with a conflicting prompt.
    assert!(
        target
            .run(&["set", "code-review", "Local original review."], None)
            .status
            .success()
    );

    // Default conflict mode (fail) aborts before importing anything.
    let fail_import = target.run(&["import"], Some(&bundle_text));
    assert!(!fail_import.status.success());
    assert!(
        String::from_utf8(fail_import.stderr)
            .unwrap()
            .contains("code-review")
    );
    assert!(!target.run(&["get", "code-test"], None).status.success());

    // Dry-run with skip plans changes without writing.
    let dry_skip = target.run(
        &["import", "--on-conflict=skip", "--dry-run", "--json"],
        Some(&bundle_text),
    );
    assert!(dry_skip.status.success());
    let dry_report: Value = serde_json::from_slice(&dry_skip.stdout).unwrap();
    assert_eq!(dry_report["dry_run"], true);
    assert_eq!(dry_report["imported"], 1);
    assert_eq!(dry_report["skipped"], 1);
    assert_eq!(dry_report["overwritten"], 0);
    assert!(!target.run(&["get", "code-test"], None).status.success());

    // Real import with skip keeps local prompt and adds missing one.
    let skip_import = target.run(
        &["import", "--on-conflict", "skip", "--json"],
        Some(&bundle_text),
    );
    assert!(skip_import.status.success());
    let skip_report: Value = serde_json::from_slice(&skip_import.stdout).unwrap();
    assert_eq!(skip_report["imported"], 1);
    assert_eq!(skip_report["skipped"], 1);
    assert_eq!(
        String::from_utf8(target.run(&["get", "code-review"], None).stdout).unwrap(),
        "Local original review.\n"
    );
    assert_eq!(
        String::from_utf8(target.run(&["get", "code-test", "auth"], None).stdout).unwrap(),
        "Write tests for auth.\n"
    );

    // Import full bundle file with overwrite replaces existing and backs up previous content.
    let overwrite_import = target.run(
        &[
            "import",
            bundle_file.to_str().unwrap(),
            "--on-conflict",
            "overwrite",
            "--json",
        ],
        None,
    );
    assert!(overwrite_import.status.success());
    let overwrite_report: Value = serde_json::from_slice(&overwrite_import.stdout).unwrap();
    assert_eq!(overwrite_report["imported"], 1);
    assert_eq!(overwrite_report["overwritten"], 2);
    assert_eq!(overwrite_report["skipped"], 0);
    assert_eq!(
        String::from_utf8(
            target
                .run(&["get", "code-review", "FILE=a.rs"], None)
                .stdout
        )
        .unwrap(),
        "Review a.rs carefully.\n"
    );
    assert_eq!(
        String::from_utf8(target.run(&["get", "notes-daily"], None).stdout).unwrap(),
        "Summarize today.\n"
    );

    // Overwritten prompt can still be rolled back via restore!
    assert!(
        target
            .run(&["restore", "code-review"], None)
            .status
            .success()
    );
    assert_eq!(
        String::from_utf8(target.run(&["get", "code-review"], None).stdout).unwrap(),
        "Local original review.\n"
    );

    // Invalid export/import flags fail cleanly.
    for bad in [
        &["export", "unexpected"][..],
        &["import", "--on-conflict", "merge"][..],
        &["import", "--unknown"][..],
    ] {
        assert!(
            !target.run(bad, Some("{}")).status.success(),
            "expected failure for {bad:?}"
        );
    }
}

#[test]
fn mcp_stdio_recovers_from_malformed_jsonrpc_and_utf8_stress_storm() {
    let env = TempDir::new();

    let lines = [
        "",
        "   \r",
        "{truncated",
        "[]",
        "null",
        "{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"ping\"}",
        "{\"jsonrpc\":\"2.0\",\"id\":true,\"method\":\"ping\"}",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\",\"params\":[]}",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}",
        "🦀 漢字 {{not json}}",
        r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"set_prompt","arguments":{"name":"utf8-check","prompt":"Check {{TARGET: 🦀 target}} with {{NOTE=\"a\"}}."}}}"#,
        r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"expand_prompt","arguments":{"name":"utf8-check","arguments":"TARGET=\"漢字 \\\"🦀\\\" \\\\ ok\""}}}"#,
        r#"{"jsonrpc":"2.0","id":12,"method":"ping"}"#,
    ];
    let payload = lines.join("\n") + "\n";

    let output = env.run(&["serve"], Some(&payload));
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

    // 7 error frames + 3 valid requests (2 blank lines and 1 notification emit nothing).
    assert_eq!(responses.len(), 10);
    for response in &responses {
        assert_eq!(response["jsonrpc"], "2.0");
    }
    assert_eq!(responses[7]["id"], 10);
    assert_eq!(responses[7]["result"]["structuredContent"]["saved"], true);
    assert_eq!(responses[8]["id"], 11);
    assert_eq!(
        responses[8]["result"]["content"][0]["text"],
        "Check 漢字 \"🦀\" \\ ok with \"a\"."
    );
    assert_eq!(responses[9]["id"], 12);
    assert_eq!(responses[9]["result"], json!({}));
}

#[test]
fn cli_and_mcp_named_parameters_pipe_defaults_and_strict_escaping() {
    let env = TempDir::new();

    let template_body = r"Deploy {{service}} to {{env|staging}} ({{env}}) at {{url|http://localhost:8080}} with $1. Literal \{{env|staging}} \$1 and \\{{env|staging}}.";
    assert!(
        env.run(&["set", "deploy", template_body], None)
            .status
            .success()
    );

    // show lists pipe-default named parameters and positional forms, ignoring escaped ones.
    let show = env.run(&["show", "deploy"], None);
    assert!(show.status.success());
    let show_text = String::from_utf8(show.stdout).unwrap();
    assert!(show_text.contains("env"));
    assert!(show_text.contains("default: staging"));
    assert!(show_text.contains("default: http://localhost:8080"));
    assert!(show_text.contains("Positional: $1"));

    // Expand using defaults + positional + lowercase named value.
    let expanded_defaults = env.run(&["expand", "deploy", "canary", "service=payments"], None);
    assert!(expanded_defaults.status.success());
    assert_eq!(
        String::from_utf8(expanded_defaults.stdout).unwrap(),
        r"Deploy payments to staging (staging) at http://localhost:8080 with canary. Literal {{env|staging}} $1 and \staging."
            .to_string()
            + "\n"
    );

    // Override pipe defaults including values with spaces.
    let expanded_override = env.run(
        &[
            "get",
            "deploy",
            "release",
            "service=auth api",
            "env=production",
            "url=https://api.example.com:8443",
        ],
        None,
    );
    assert!(expanded_override.status.success());
    assert_eq!(
        String::from_utf8(expanded_override.stdout).unwrap(),
        r"Deploy auth api to production (production) at https://api.example.com:8443 with release. Literal {{env|staging}} $1 and \production."
            .to_string()
            + "\n"
    );

    // Template with conflicting defaults surfaces warnings in show and MCP get_prompt.
    assert!(
        env.run(&["set", "warn-tpl", "{{env|dev}} vs {{env|prod}}"], None)
            .status
            .success()
    );
    let warn_show = env.run(&["show", "warn-tpl"], None);
    assert!(
        String::from_utf8(warn_show.stdout)
            .unwrap()
            .contains("Template warnings:")
    );

    // Verify MCP prompts/list, prompts/get, get_prompt, and expand_prompt over stdio.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"prompts/list"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"prompts/get","params":{"name":"deploy","arguments":{"arguments":"rollout service=core","env":"prod"}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_prompt","arguments":{"name":"warn-tpl"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"expand_prompt","arguments":{"name":"deploy","arguments":"v2 service=edge env=qa"}}}"#,
    ]
    .join("\n")
        + "\n";
    let mcp_out = env.run(&["serve"], Some(&session));
    assert!(mcp_out.status.success());
    let responses: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    let deploy_args = responses[0]["result"]["prompts"][0]["arguments"]
        .as_array()
        .unwrap();
    assert!(deploy_args.iter().any(|arg| arg["name"] == "env"));
    assert!(deploy_args.iter().any(|arg| arg["name"] == "url"));
    assert_eq!(
        responses[1]["result"]["messages"][0]["content"]["text"],
        r"Deploy core to prod (prod) at http://localhost:8080 with rollout. Literal {{env|staging}} $1 and \prod."
    );
    assert_eq!(
        responses[2]["result"]["structuredContent"]["warnings"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        responses[3]["result"]["content"][0]["text"],
        r"Deploy edge to qa (qa) at http://localhost:8080 with v2. Literal {{env|staging}} $1 and \qa."
    );
}

#[test]
fn cli_and_mcp_prompt_tags_metadata_filtering_and_bundle_roundtrip() {
    let source = TempDir::new();
    let target = TempDir::new();

    // Legacy untagged prompt file remains 100% compatible.
    assert!(
        source
            .run(&["set", "legacy-plain", "Legacy untagged prompt."], None)
            .status
            .success()
    );

    // Tagged prompts created via CLI flags and via frontmatter stdin.
    assert!(
        source
            .run(
                &[
                    "set",
                    "rust-sec",
                    "--tag",
                    "Rust",
                    "--tag",
                    "security",
                    "--description",
                    "Strict Rust security checklist",
                    "Review {{file|src/main.rs}} for security."
                ],
                None
            )
            .status
            .success()
    );
    assert!(
        source
            .run(
                &["set", "rust-perf", "--tags=rust,perf"],
                Some("Benchmark {{target|hot_loop}}.\n")
            )
            .status
            .success()
    );
    assert!(
        source
            .run(
                &["set", "docs-api"],
                Some("---\ntags:\n  - docs\n  - rust\n---\nDocument {{module|api}}.\n")
            )
            .status
            .success()
    );

    // get strips frontmatter cleanly while show displays tags and description.
    let expanded = source.run(&["get", "rust-sec"], None);
    assert!(expanded.status.success());
    assert_eq!(
        String::from_utf8(expanded.stdout).unwrap(),
        "Review src/main.rs for security.\n"
    );
    let shown = source.run(&["show", "rust-sec"], None);
    let shown_text = String::from_utf8(shown.stdout).unwrap();
    assert!(shown_text.contains("Tags: rust, security"));
    assert!(shown_text.contains("Description: Strict Rust security checklist"));

    // CLI list --tag with deterministic sorting and cursor pagination.
    let page1 = source.run(&["list", "--tag", "RUST", "--limit", "2", "--json"], None);
    assert!(page1.status.success());
    let p1: Value = serde_json::from_slice(&page1.stdout).unwrap();
    assert_eq!(p1["total"], 3);
    assert_eq!(p1["prompts"][0]["name"], "docs-api");
    assert_eq!(p1["prompts"][1]["name"], "rust-perf");
    let cursor = p1["nextCursor"].as_str().unwrap();

    let page2 = source.run(
        &[
            "list", "--tag", "rust", "--limit", "2", "--cursor", cursor, "--json",
        ],
        None,
    );
    assert!(page2.status.success());
    let p2: Value = serde_json::from_slice(&page2.stdout).unwrap();
    assert_eq!(p2["prompts"].as_array().unwrap().len(), 1);
    assert_eq!(p2["prompts"][0]["name"], "rust-sec");
    assert_eq!(p2["prompts"][0]["tags"], json!(["rust", "security"]));

    // Multi-tag AND filtering.
    let narrow = source.run(
        &["list", "--tag", "rust", "--tag", "security", "--json"],
        None,
    );
    let narrow_json: Value = serde_json::from_slice(&narrow.stdout).unwrap();
    assert_eq!(narrow_json["total"], 1);
    assert_eq!(narrow_json["prompts"][0]["name"], "rust-sec");

    // Invalid tag fails cleanly.
    assert!(
        !source
            .run(&["list", "--tag", "bad tag"], None)
            .status
            .success()
    );

    // export --tag + import preserves frontmatter tags faithfully.
    let exported = source.run(&["export", "--tag", "rust"], None);
    assert!(exported.status.success());
    let bundle_text = String::from_utf8(exported.stdout).unwrap();
    let imported = target.run(&["import", "--json"], Some(&bundle_text));
    assert!(imported.status.success());
    let imp_json: Value = serde_json::from_slice(&imported.stdout).unwrap();
    assert_eq!(imp_json["imported"], 3);

    // MCP stdio session verifying set_prompt tags, list_prompts, and prompts/list tag filtering.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"set_prompt","arguments":{"name":"mcp-tagged","prompt":"Check {{item|all}}.","tags":["ops","rust"]}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"prompts/list","params":{"tags":["rust","security"]}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"prompts/list","params":{"tag":"ops"}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_prompts","arguments":{"tag":"rust","limit":2}}}"#,
    ]
    .join("\n")
        + "\n";
    let mcp_out = target.run(&["serve"], Some(&session));
    assert!(mcp_out.status.success());
    let responses: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        responses[0]["result"]["structuredContent"]["tags"],
        json!(["ops", "rust"])
    );
    assert_eq!(
        responses[1]["result"]["prompts"].as_array().unwrap().len(),
        1
    );
    assert_eq!(responses[1]["result"]["prompts"][0]["name"], "rust-sec");
    assert_eq!(responses[2]["result"]["prompts"][0]["name"], "mcp-tagged");
    assert_eq!(responses[3]["result"]["structuredContent"]["total"], 4);
}

#[test]
fn cli_and_mcp_versioned_prompt_diff_workflow() {
    let env = TempDir::new();

    assert!(
        env.run(&["set", "audit", "Line 1\nCheck speed.\nLine 3"], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "audit", "Line 1\nCheck security.\nLine 3"], None)
            .status
            .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "audit",
                "Line 1\nCheck security.\nLine 3\nCite exact lines."
            ],
            None
        )
        .status
        .success()
    );

    let hist_out = env.run(&["history", "audit", "--json"], None);
    let hist: Value = serde_json::from_slice(&hist_out.stdout).unwrap();
    let newest_rev = hist["revisions"][0]["revision"].as_str().unwrap();
    let oldest_rev = hist["revisions"][1]["revision"].as_str().unwrap();

    // Default CLI diff compares latest backup to current.
    let diff_default = env.run(&["diff", "audit"], None);
    assert!(diff_default.status.success());
    let diff_text = String::from_utf8(diff_default.stdout).unwrap();
    assert!(diff_text.contains("--- audit ("));
    assert!(diff_text.contains("+++ audit (current)"));
    assert!(diff_text.contains("+Cite exact lines."));

    // CLI diff with specific revision and --json.
    let diff_oldest = env.run(
        &["diff", "audit", oldest_rev, "--context", "0", "--json"],
        None,
    );
    assert!(diff_oldest.status.success());
    let diff_json: Value = serde_json::from_slice(&diff_oldest.stdout).unwrap();
    assert_eq!(diff_json["identical"], false);
    assert_eq!(diff_json["stats"]["additions"], 2);
    assert_eq!(diff_json["stats"]["deletions"], 1);
    assert_eq!(diff_json["base_revision"], oldest_rev);

    // Revision-to-revision diff via --against.
    let rev_diff = env.run(
        &[
            "diff",
            "audit",
            "--revision",
            oldest_rev,
            "--against",
            newest_rev,
            "--json",
        ],
        None,
    );
    assert!(rev_diff.status.success());
    let rev_json: Value = serde_json::from_slice(&rev_diff.stdout).unwrap();
    assert_eq!(rev_json["target_label"], newest_rev);
    assert_eq!(rev_json["stats"]["additions"], 1);
    assert_eq!(rev_json["stats"]["deletions"], 1);

    // Invalid CLI diff invocations fail cleanly.
    for bad in [
        &["diff"][..],
        &["diff", "audit", "--revision", "nonexistent"][..],
        &["diff", "audit", "--context", "-1"][..],
        &["diff", "audit", "--bogus"][..],
    ] {
        assert!(
            !env.run(bad, None).status.success(),
            "expected failure for {bad:?}"
        );
    }

    // MCP prompt_diff over stdio JSON-RPC.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"prompt_diff","arguments":{"name":"audit"}}}"#,
        &json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"prompt_diff","arguments":{"name":"audit","revision":oldest_rev,"context":1}}
        })
        .to_string(),
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"prompt_diff","arguments":{"name":"audit","revision":"missing"}}}"#,
    ]
    .join("\n")
        + "\n";
    let mcp_out = env.run(&["serve"], Some(&session));
    assert!(mcp_out.status.success());
    let responses: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        responses[0]["result"]["structuredContent"]["stats"]["additions"],
        1
    );
    assert!(
        responses[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("-Check speed.")
    );
    assert_eq!(responses[2]["result"]["isError"], true);
}

#[test]
fn cli_doctor_diagnostics_read_only_corrupt_files_symlinks_and_client_configs() {
    let base = TempDir::new();
    let home_dir = base.0.join("fake-home");
    let prompts_dir = base.0.join("prompts-store");
    fs::create_dir_all(&home_dir).unwrap();
    let home_var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

    // Fresh nonexistent prompts_dir passes doctor and is NOT created (read-only).
    let fresh = Command::new(env!("CARGO_BIN_EXE_expander-mcp"))
        .args(["doctor", "--json"])
        .env("EXPANDER_MCP_DIR", &prompts_dir)
        .env(home_var, &home_dir)
        .output()
        .unwrap();
    assert!(fresh.status.success());
    let fresh_json: Value = serde_json::from_slice(&fresh.stdout).unwrap();
    assert_eq!(fresh_json["summary"]["healthy"], true);
    assert!(!prompts_dir.exists());

    // Populate healthy prompt, backup, and valid Cursor + Codex configs.
    let env = TempDir::new();
    assert!(
        env.run(&["set", "clean", "Version one."], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "clean", "Version two."], None)
            .status
            .success()
    );
    fs::create_dir_all(home_dir.join(".cursor")).unwrap();
    fs::write(
        home_dir.join(".cursor/mcp.json"),
        r#"{"mcpServers":{"expander":{"command":"expander-mcp","args":["serve"]}}}"#,
    )
    .unwrap();
    fs::create_dir_all(home_dir.join(".codex")).unwrap();
    fs::write(
        home_dir.join(".codex/config.toml"),
        "[mcp_servers.expander]\ncommand = \"expander-mcp\"\n",
    )
    .unwrap();

    let healthy = env.run_with_env(&["doctor", "--json"], None, &[(home_var, &home_dir)]);
    assert!(
        healthy.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&healthy.stderr)
    );
    let healthy_json: Value = serde_json::from_slice(&healthy.stdout).unwrap();
    assert_eq!(healthy_json["summary"]["healthy"], true);
    assert_eq!(healthy_json["summary"]["prompt_count"], 1);
    assert_eq!(healthy_json["summary"]["backup_count"], 2);

    // Introduce corrupt non-UTF-8 prompt, corrupt backup, and broken Cursor JSON.
    fs::write(env.0.join("broken.md"), [0xff, 0xfe, 0xfd]).unwrap();
    fs::write(env.0.join(".broken.md.bak"), [0xff, 0xfe]).unwrap();
    fs::write(home_dir.join(".cursor/mcp.json"), "{broken json").unwrap();

    #[cfg(unix)]
    let outside = {
        use std::os::unix::fs::symlink;
        let target = base.0.join("outside.txt");
        fs::write(&target, "immutable").unwrap();
        symlink(&target, env.0.join("linked.md")).unwrap();
        target
    };

    let unhealthy = env.run_with_env(&["doctor", "--json"], None, &[(home_var, &home_dir)]);
    assert!(!unhealthy.status.success());
    let report: Value = serde_json::from_slice(&unhealthy.stdout).unwrap();
    assert_eq!(report["summary"]["healthy"], false);
    assert!(report["summary"]["error"].as_u64().unwrap() >= 3);
    let checks = report["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["target"] == "broken.md" && c["status"] == "error")
    );
    assert!(
        checks
            .iter()
            .any(|c| c["target"] == ".broken.md.bak" && c["status"] == "error")
    );
    assert!(checks.iter().any(|c| {
        c["target"]
            .as_str()
            .is_some_and(|t| t.starts_with("cursor:"))
            && c["status"] == "error"
    }));
    #[cfg(unix)]
    {
        assert!(
            checks
                .iter()
                .any(|c| c["target"] == "linked.md" && c["category"] == "symlinks")
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "immutable");
    }

    // Human-readable output also runs and rejects unknown flags.
    let human = env.run_with_env(&["doctor"], None, &[(home_var, &home_dir)]);
    assert!(!human.status.success());
    assert!(
        String::from_utf8(human.stdout)
            .unwrap()
            .contains("Summary:")
    );
    assert!(!env.run(&["doctor", "--unknown"], None).status.success());
}

#[test]
fn cli_and_mcp_prompt_includes_nesting_cycles_depth_and_escaping() {
    let env = TempDir::new();

    // Nested includes with frontmatter stripped, shared defaults, diamond reuse, and escaping.
    assert!(
        env.run(
            &[
                "set",
                "footer",
                "--tag",
                "shared",
                "--description",
                "Shared footer",
                "Output format: {{FORMAT=markdown}}."
            ],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run(
            &["set", "header", "Target: {{FILE}} ($1).\n{{> footer}}"],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "review",
                "{{> header}}\nFocus: {{focus|security}}.\nAgain: {{> footer}}\nEscaped: \\{{> footer}}"
            ],
            None
        )
        .status
        .success()
    );

    // show lists direct includes.
    let show = env.run(&["show", "review"], None);
    assert!(show.status.success());
    let show_text = String::from_utf8(show.stdout).unwrap();
    assert!(show_text.contains("Includes: header, footer"));

    // CLI expand resolves nested/diamond includes, strips frontmatter, and honors escaping.
    let expanded = env.run(
        &[
            "expand",
            "review",
            "alpha",
            "FILE=src/lib.rs",
            "focus=correctness",
        ],
        None,
    );
    assert!(expanded.status.success());
    assert_eq!(
        String::from_utf8(expanded.stdout).unwrap(),
        "Target: src/lib.rs (alpha).\nOutput format: markdown.\nFocus: correctness.\nAgain: Output format: markdown.\nEscaped: {{> footer}}\n"
    );

    // Single-pass safety: argument value containing an include directive is never expanded.
    let injected = env.run(&["get", "header", "arg1", "FILE={{> footer}}"], None);
    assert!(injected.status.success());
    assert_eq!(
        String::from_utf8(injected.stdout).unwrap(),
        "Target: {{> footer}} (arg1).\nOutput format: markdown.\n"
    );

    // Cycle detection (self and multi-hop).
    assert!(
        env.run(&["set", "cyc-self", "Self {{> cyc-self}}"], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "cyc-a", "A {{> cyc-b}}"], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "cyc-b", "B {{> cyc-c}}"], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "cyc-c", "C {{> cyc-a}}"], None)
            .status
            .success()
    );

    let self_err = env.run(&["get", "cyc-self"], None);
    assert!(!self_err.status.success());
    assert!(
        String::from_utf8(self_err.stderr)
            .unwrap()
            .contains("include cycle detected: cyc-self -> cyc-self")
    );

    let chain_err = env.run(&["get", "cyc-a"], None);
    assert!(!chain_err.status.success());
    assert!(
        String::from_utf8(chain_err.stderr)
            .unwrap()
            .contains("include cycle detected: cyc-a -> cyc-b -> cyc-c -> cyc-a")
    );

    // Bounded recursion depth (> 8 fails cleanly).
    for idx in 0..=9 {
        let name = format!("depth-{idx}");
        let body = if idx < 9 {
            format!("D{idx} {{{{> depth-{}}}}}", idx + 1)
        } else {
            "END".to_string()
        };
        assert!(env.run(&["set", &name, &body], None).status.success());
    }
    assert!(env.run(&["get", "depth-1"], None).status.success());
    let deep_err = env.run(&["get", "depth-0"], None);
    assert!(!deep_err.status.success());
    assert!(
        String::from_utf8(deep_err.stderr)
            .unwrap()
            .contains("maximum include depth (8) exceeded")
    );

    // MCP stdio session verifying expand_prompt, get_prompt, prompts/list, prompts/get, and cycle errors.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_prompt","arguments":{"name":"review"}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"expand_prompt","arguments":{"name":"review","arguments":"beta FILE=src/main.rs FORMAT=json"}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"prompts/get","params":{"name":"review","arguments":{"arguments":"gamma","FILE":"src/mcp.rs"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"expand_prompt","arguments":{"name":"cyc-a"}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"expand_prompt","arguments":{"name":"depth-0"}}}"#,
    ]
    .join("\n")
        + "\n";
    let mcp_out = env.run(&["serve"], Some(&session));
    assert!(mcp_out.status.success());
    let responses: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    assert_eq!(
        responses[0]["result"]["structuredContent"]["includes"],
        json!(["header", "footer"])
    );
    assert_eq!(
        responses[1]["result"]["content"][0]["text"],
        "Target: src/main.rs (beta).\nOutput format: json.\nFocus: security.\nAgain: Output format: json.\nEscaped: {{> footer}}"
    );
    assert_eq!(
        responses[2]["result"]["messages"][0]["content"]["text"],
        "Target: src/mcp.rs (gamma).\nOutput format: markdown.\nFocus: security.\nAgain: Output format: markdown.\nEscaped: {{> footer}}"
    );
    assert_eq!(responses[3]["result"]["isError"], true);
    assert!(
        responses[3]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("include cycle detected")
    );
    assert_eq!(responses[4]["result"]["isError"], true);
    assert!(
        responses[4]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("maximum include depth")
    );
}

#[test]
fn cli_and_mcp_rename_and_copy_with_collision_and_symlink_guards() {
    let env = TempDir::new();

    assert!(
        env.run(
            &[
                "set",
                "base",
                "--tag",
                "rust",
                "--description",
                "Base template",
                "Version one {{FILE}}."
            ],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "base",
                "--tag",
                "rust",
                "--description",
                "Base template",
                "Version two {{FILE}}."
            ],
            None
        )
        .status
        .success()
    );

    // Copy preserves metadata and leaves source intact.
    let copied = env.run(&["copy", "base", "cloned", "--json"], None);
    assert!(copied.status.success());
    let copy_json: Value = serde_json::from_slice(&copied.stdout).unwrap();
    assert_eq!(copy_json["from"], "base");
    assert_eq!(copy_json["to"], "cloned");
    assert_eq!(copy_json["overwritten"], false);
    assert!(
        env.run(&["get", "base", "FILE=a.rs"], None)
            .status
            .success()
    );
    assert_eq!(
        String::from_utf8(env.run(&["get", "cloned", "FILE=a.rs"], None).stdout).unwrap(),
        "Version two a.rs.\n"
    );

    // Collision refused without --force.
    assert!(!env.run(&["cp", "base", "cloned"], None).status.success());
    assert!(!env.run(&["mv", "base", "cloned"], None).status.success());

    // Modify cloned and overwrite via copy --force; previous cloned content is backed up and restorable.
    assert!(
        env.run(&["set", "cloned", "Custom clone body."], None)
            .status
            .success()
    );
    let forced_copy = env.run(&["copy", "base", "cloned", "--force"], None);
    assert!(forced_copy.status.success());
    assert!(
        String::from_utf8(forced_copy.stdout)
            .unwrap()
            .contains("replaced existing 'cloned'")
    );
    assert!(env.run(&["restore", "cloned"], None).status.success());
    assert_eq!(
        String::from_utf8(env.run(&["get", "cloned"], None).stdout).unwrap(),
        "Custom clone body.\n"
    );

    // Rename migrates history and removes source.
    let renamed = env.run(&["rename", "base", "moved", "--json"], None);
    assert!(renamed.status.success());
    let rename_json: Value = serde_json::from_slice(&renamed.stdout).unwrap();
    assert_eq!(rename_json["from"], "base");
    assert_eq!(rename_json["to"], "moved");
    assert_eq!(rename_json["moved_history_revisions"], 1);
    assert!(!env.run(&["get", "base"], None).status.success());
    let hist = env.run(&["history", "moved", "--json"], None);
    let hist_json: Value = serde_json::from_slice(&hist.stdout).unwrap();
    assert_eq!(hist_json["revisions"].as_array().unwrap().len(), 1);

    // Invalid invocations fail cleanly.
    for bad in [
        &["rename", "moved"][..],
        &["rename", "moved", "moved"][..],
        &["copy", "moved", "../escape"][..],
        &["copy", "moved", "other", "--bogus"][..],
    ] {
        assert!(
            !env.run(bad, None).status.success(),
            "expected failure for {bad:?}"
        );
    }

    // Unix symlink guard on destination and source.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = env.0.join("outside.txt");
        fs::write(&outside, "immutable").unwrap();
        symlink(&outside, env.0.join("sym-target.md")).unwrap();
        assert!(
            !env.run(&["copy", "moved", "sym-target", "--force"], None)
                .status
                .success()
        );
        assert!(
            !env.run(&["rename", "moved", "sym-target", "--force"], None)
                .status
                .success()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "immutable");
        assert!(
            env.run(&["get", "moved", "FILE=a.rs"], None)
                .status
                .success()
        );
    }

    // MCP copy_prompt and rename_prompt over stdio JSON-RPC.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"copy_prompt","arguments":{"from":"moved","to":"mcp-copy"}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"copy_prompt","arguments":{"from":"moved","to":"mcp-copy"}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rename_prompt","arguments":{"from":"mcp-copy","to":"mcp-final","overwrite":false}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rename_prompt","arguments":{"from":"mcp-final","to":"cloned","overwrite":true}}}"#,
    ]
    .join("\n")
        + "\n";
    let mcp_out = env.run(&["serve"], Some(&session));
    assert!(mcp_out.status.success());
    let responses: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(responses[0]["result"]["structuredContent"]["copied"], true);
    assert_eq!(responses[1]["result"]["isError"], true);
    assert_eq!(responses[2]["result"]["structuredContent"]["renamed"], true);
    assert_eq!(
        responses[3]["result"]["structuredContent"]["overwritten"],
        true
    );
}

#[test]
fn cli_and_mcp_template_introspection() {
    let env = TempDir::new();

    assert!(
        env.run(&["set", "shared", "Use {{env|staging}} and $2."], None)
            .status
            .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "audit",
                "--tag",
                "rust",
                "--tag",
                "security",
                "--description",
                "Audit workflow",
                "v1 {{FILE}}"
            ],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "audit",
                "--tag",
                "rust",
                "--tag",
                "security",
                "--description",
                "Audit workflow",
                "Check {{FILE: path}} with $1 and $ARGUMENTS.\n{{> shared}}\nFocus: {{FOCUS=safety}}."
            ],
            None
        )
        .status
        .success()
    );

    let json_out = env.run(&["inspect", "audit", "--json"], None);
    assert!(json_out.status.success());
    let report: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(report["name"], "audit");
    assert_eq!(report["description"], "Audit workflow");
    assert_eq!(report["tags"], json!(["rust", "security"]));
    assert_eq!(report["positional_arg_count"], 2);
    assert_eq!(report["uses_all_arguments"], true);
    assert_eq!(report["includes"], json!(["shared"]));
    assert_eq!(report["missing_includes"], json!([]));
    assert!(report.get("include_error").is_none());
    assert_eq!(report["backup_history_count"], 1);
    assert_eq!(
        report["defaults"],
        json!({"FOCUS": "safety", "env": "staging"})
    );
    assert_eq!(report["named_variables"].as_array().unwrap().len(), 3);

    // Human-readable output also works and rejects invalid CLI flags.
    let human = env.run(&["inspect", "audit"], None);
    assert!(human.status.success());
    let human_text = String::from_utf8(human.stdout).unwrap();
    assert!(human_text.contains("Prompt: audit"));
    assert!(human_text.contains("Backup history: 1 revision(s)"));
    assert!(!env.run(&["inspect"], None).status.success());
    assert!(
        !env.run(&["inspect", "audit", "--bogus"], None)
            .status
            .success()
    );

    // MCP prompt_inspect over stdio JSON-RPC.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"prompt_inspect","arguments":{"name":"audit"}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"prompt_inspect","arguments":{"name":"missing"}}}"#,
    ]
    .join("\n")
        + "\n";
    let mcp_out = env.run(&["serve"], Some(&session));
    assert!(mcp_out.status.success());
    let responses: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(responses[0]["result"]["structuredContent"], report);
    assert_eq!(responses[1]["result"]["isError"], true);
}

#[test]
fn cli_completions_for_bash_zsh_and_fish() {
    let env = TempDir::new();

    for (shell, marker) in [
        ("bash", "complete -F _expander_mcp_completions expander-mcp"),
        ("zsh", "#compdef expander-mcp"),
        ("fish", "complete -c expander-mcp -f"),
    ] {
        let first = env.run(&["completions", shell], None);
        let second = env.run(&["completions", shell], None);
        assert!(first.status.success(), "completions failed for {shell}");
        assert_eq!(first.stdout, second.stdout, "non-deterministic {shell}");
        let script = String::from_utf8(first.stdout).unwrap();
        assert!(script.contains(marker));
        assert!(script.contains("inspect"));
        assert!(script.contains("lint"));
        assert!(script.contains("render"));
        assert!(script.contains("search"));
        assert!(script.contains("prune"));
        assert!(script.contains("rename"));
        assert!(script.contains("copy"));
        assert!(script.contains("completions"));
    }

    for bad in [
        &["completions"][..],
        &["completions", "nushell"][..],
        &["completions", "bash", "extra"][..],
    ] {
        assert!(
            !env.run(bad, None).status.success(),
            "expected failure for {bad:?}"
        );
    }
}

#[test]
fn cli_and_mcp_static_prompt_lint_diagnostics_and_strict_mode() {
    let env = TempDir::new();

    assert!(
        env.run(
            &[
                "set",
                "shared",
                "--tag",
                "rust",
                "Check {{FOCUS=security}} with {{env|staging}}.",
            ],
            None,
        )
        .status
        .success()
    );
    assert!(
        env.run(&["set", "clean", "Inspect {{FILE}}.\n{{> shared}}"], None)
            .status
            .success()
    );

    // Clean library passes lint and lint --strict.
    let clean_out = env.run(&["lint", "--strict", "--json"], None);
    assert!(clean_out.status.success());
    let clean_report: Value = serde_json::from_slice(&clean_out.stdout).unwrap();
    assert_eq!(clean_report["summary"]["prompts_checked"], 2);
    assert_eq!(clean_report["summary"]["errors"], 0);
    assert_eq!(clean_report["summary"]["warnings"], 0);
    assert_eq!(clean_report["summary"]["passed"], true);

    // Add a warnings-only prompt (duplicate/empty tags + unused default override).
    let warn_content =
        "---\ntags: [rust, RUST, ]\n---\nFirst {{env|dev}} then {{env|prod}}.\n{{> shared}}";
    assert!(
        env.run(&["set", "warn-only"], Some(warn_content))
            .status
            .success()
    );

    // Without --strict, warnings still exit 0; with --strict, warnings exit non-zero.
    let warn_ok = env.run(&["lint", "warn-only", "--json"], None);
    assert!(warn_ok.status.success());
    let warn_report: Value = serde_json::from_slice(&warn_ok.stdout).unwrap();
    assert_eq!(warn_report["summary"]["errors"], 0);
    assert!(warn_report["summary"]["warnings"].as_u64().unwrap() >= 3);
    assert_eq!(warn_report["summary"]["passed"], true);

    let warn_strict = env.run(&["lint", "warn-only", "--strict"], None);
    assert!(!warn_strict.status.success());
    assert!(
        String::from_utf8(warn_strict.stderr)
            .unwrap()
            .contains("--strict")
    );

    // Add prompts with dangling include, include cycle, and malformed placeholders.
    assert!(
        env.run(
            &[
                "set",
                "dangling",
                "Use {{> ghost-part}} and {{args|bad}} and {{env=dev}}"
            ],
            None,
        )
        .status
        .success()
    );
    assert!(
        env.run(&["set", "cyc-a", "A {{> cyc-b}}"], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "cyc-b", "B {{> cyc-a}}"], None)
            .status
            .success()
    );

    let fail_out = env.run(&["lint", "--json"], None);
    assert!(!fail_out.status.success());
    let fail_report: Value = serde_json::from_slice(&fail_out.stdout).unwrap();
    assert_eq!(fail_report["summary"]["passed"], false);
    let codes: Vec<&str> = fail_report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"dangling_include"));
    assert!(codes.contains(&"include_cycle"));
    assert!(codes.contains(&"malformed_placeholder"));
    assert!(codes.contains(&"duplicate_tag"));
    assert!(codes.contains(&"empty_tag"));
    assert!(codes.contains(&"unused_default_override"));

    // MCP prompt_lint over stdio JSON-RPC returns identical structured report.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"prompt_lint","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"prompt_lint","arguments":{"name":"clean"}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"prompt_lint","arguments":{"name":"does-not-exist"}}}"#,
    ]
    .join("\n")
        + "\n";
    let mcp_out = env.run(&["serve"], Some(&session));
    assert!(mcp_out.status.success());
    let responses: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(responses[0]["result"]["structuredContent"], fail_report);
    assert_eq!(
        responses[1]["result"]["structuredContent"]["summary"]["passed"],
        true
    );
    assert_eq!(responses[2]["result"]["isError"], true);
}

#[test]
fn cli_render_trace_json_and_human_explain_mode() {
    let env = TempDir::new();

    assert!(
        env.run(
            &[
                "set",
                "leaf",
                "--tag",
                "shared",
                "Leaf env={{env|staging}} focus={{FOCUS=security}}.",
            ],
            None,
        )
        .status
        .success()
    );
    assert!(
        env.run(&["set", "mid", "Mid arg1=$1 -> {{> leaf}}"], None)
            .status
            .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "root",
                "Review {{FILE: file path}} ($ARGUMENTS) {{NOTES?}}\n{{> mid}}",
            ],
            None,
        )
        .status
        .success()
    );

    // Compare `get` output with `render --trace --json` rendered output.
    let get_out = env.run(
        &["get", "root", "alpha", "FILE=src/my file.rs", "FOCUS=perf"],
        None,
    );
    assert!(get_out.status.success());

    let trace_out = env.run(
        &[
            "render",
            "root",
            "--trace",
            "--json",
            "alpha",
            "FILE=src/my file.rs",
            "FOCUS=perf",
        ],
        None,
    );
    assert!(trace_out.status.success());
    let trace: Value = serde_json::from_slice(&trace_out.stdout).unwrap();
    assert_eq!(trace["name"], "root");
    assert_eq!(
        format!("{}\n", trace["rendered"].as_str().unwrap()),
        String::from_utf8(get_out.stdout).unwrap()
    );
    assert_eq!(trace["include_chain"].as_array().unwrap().len(), 2);
    assert_eq!(trace["include_chain"][0]["from"], "root");
    assert_eq!(trace["include_chain"][0]["target"], "mid");
    assert_eq!(trace["include_chain"][0]["depth"], 1);
    assert_eq!(trace["include_chain"][1]["from"], "mid");
    assert_eq!(trace["include_chain"][1]["target"], "leaf");
    assert_eq!(trace["include_chain"][1]["depth"], 2);
    assert_eq!(
        trace["defaults_used"],
        json!([{"name": "env", "value": "staging", "occurrences": 1}])
    );
    assert_eq!(trace["unresolved"].as_array().unwrap().len(), 1);
    assert_eq!(trace["unresolved"][0]["name"], "NOTES");
    assert_eq!(trace["stats"]["lines"], 2);
    assert_eq!(trace["stats"]["include_count"], 2);
    assert_eq!(trace["stats"]["max_include_depth"], 2);
    assert_eq!(
        trace["stats"]["bytes"].as_u64().unwrap() as usize,
        trace["rendered"].as_str().unwrap().len()
    );
    assert_eq!(
        trace["stats"]["chars"].as_u64().unwrap() as usize,
        trace["rendered"].as_str().unwrap().chars().count()
    );

    // Determinism across repeated calls.
    let trace_second = env.run(
        &[
            "render",
            "--trace",
            "--json",
            "root",
            "alpha",
            "FILE=src/my file.rs",
            "FOCUS=perf",
        ],
        None,
    );
    assert!(trace_second.status.success());
    assert_eq!(trace_out.stdout, trace_second.stdout);

    // Human-readable trace mode works.
    let human = env.run(
        &["render", "root", "--trace", "alpha", "FILE=src/lib.rs"],
        None,
    );
    assert!(human.status.success());
    let human_text = String::from_utf8(human.stdout).unwrap();
    assert!(human_text.contains("Render trace: root"));
    assert!(human_text.contains("[depth 1] root -> mid"));
    assert!(human_text.contains("[depth 2] mid -> leaf"));
    assert!(human_text.contains("--- Rendered Output ---"));

    // Usage errors fail cleanly.
    assert!(!env.run(&["render"], None).status.success());
    assert!(
        !env.run(&["render", "root", "--bogus"], None)
            .status
            .success()
    );
}

#[test]
fn cli_and_mcp_ranked_prompt_search_and_snippets() {
    let env = TempDir::new();

    assert!(
        env.run(&["set", "audit", "Baseline engineering checklist."], None)
            .status
            .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "audit-rust",
                "--tag",
                "rust",
                "Inspect lifetimes and unsafe blocks.",
            ],
            None,
        )
        .status
        .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "memory-guide",
                "--tag",
                "audit",
                "--tag",
                "rust",
                "Verify allocation limits and buffer bounds.",
            ],
            None,
        )
        .status
        .success()
    );
    assert!(
        env.run(
            &["set", "zeta-note", "Always run an audit before shipping."],
            None,
        )
        .status
        .success()
    );
    assert!(
        env.run(
            &["set", "alpha-note", "Always run an audit before shipping."],
            None,
        )
        .status
        .success()
    );

    let cli_out = env.run(&["search", "audit", "--json"], None);
    assert!(cli_out.status.success());
    let report: Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_eq!(report["query"], "audit");
    assert_eq!(report["total"], 5);
    let names: Vec<&str> = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "audit",
            "audit-rust",
            "memory-guide",
            "alpha-note",
            "zeta-note",
        ]
    );
    assert!(
        report["results"][3]["snippet"]
            .as_str()
            .unwrap()
            .contains("audit")
    );

    // Tag filter and limit work via CLI.
    let filtered = env.run(
        &["search", "audit", "--tag", "rust", "--limit", "1", "--json"],
        None,
    );
    assert!(filtered.status.success());
    let filtered_json: Value = serde_json::from_slice(&filtered.stdout).unwrap();
    assert_eq!(filtered_json["total"], 2);
    assert_eq!(filtered_json["results"].as_array().unwrap().len(), 1);
    assert_eq!(filtered_json["results"][0]["name"], "audit-rust");

    // Human-readable output works and empty/invalid arguments fail.
    let human = env.run(&["search", "audit"], None);
    assert!(human.status.success());
    assert!(
        String::from_utf8(human.stdout)
            .unwrap()
            .contains("1. audit")
    );
    assert!(!env.run(&["search"], None).status.success());
    assert!(
        !env.run(&["search", "audit", "--limit", "0"], None)
            .status
            .success()
    );

    // MCP prompt_search over stdio JSON-RPC matches CLI JSON report.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"prompt_search","arguments":{"query":"audit"}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"prompt_search","arguments":{"query":"audit","tag":"rust","limit":1}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"prompt_search","arguments":{"query":""}}}"#,
    ]
    .join("\n")
        + "\n";
    let mcp_out = env.run(&["serve"], Some(&session));
    assert!(mcp_out.status.success());
    let responses: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(responses[0]["result"]["structuredContent"], report);
    assert_eq!(responses[1]["result"]["structuredContent"], filtered_json);
    assert_eq!(responses[2]["result"]["isError"], true);
}

#[test]
fn cli_prune_backup_retention_dry_run_and_safety_bounds() {
    let env = TempDir::new();

    for i in 1..=6 {
        assert!(
            env.run(&["set", "review", &format!("Review version {i}.")], None)
                .status
                .success()
        );
    }
    for i in 1..=3 {
        assert!(
            env.run(&["set", "notes", &format!("Notes version {i}.")], None)
                .status
                .success()
        );
    }

    // Missing --keep or --keep 0 fails cleanly without mutating history.
    assert!(!env.run(&["prune"], None).status.success());
    let keep_zero = env.run(&["prune", "--keep", "0"], None);
    assert!(!keep_zero.status.success());
    assert!(
        String::from_utf8(keep_zero.stderr)
            .unwrap()
            .contains("minimum backup retention")
    );

    let before_review_hist: Value =
        serde_json::from_slice(&env.run(&["history", "review", "--json"], None).stdout).unwrap();
    assert_eq!(before_review_hist["revisions"].as_array().unwrap().len(), 5);

    // Dry run previews pruning without modifying any snapshots or active prompts.
    let dry_out = env.run(&["prune", "--keep", "2", "--dry-run", "--json"], None);
    assert!(dry_out.status.success());
    let dry_report: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry_report["dry_run"], true);
    assert_eq!(dry_report["keep"], 2);
    assert_eq!(dry_report["prompts_scanned"], 2);
    assert_eq!(dry_report["prompts_pruned"], 1);
    assert_eq!(dry_report["total_pruned"], 3);
    assert_eq!(dry_report["total_kept"], 4);

    let still_review_hist: Value =
        serde_json::from_slice(&env.run(&["history", "review", "--json"], None).stdout).unwrap();
    assert_eq!(
        still_review_hist["revisions"],
        before_review_hist["revisions"]
    );

    // Apply prune and verify only oldest 3 snapshots were removed while active prompts stay intact.
    let apply_out = env.run(&["prune", "--keep", "2", "--json"], None);
    assert!(apply_out.status.success());
    let apply_report: Value = serde_json::from_slice(&apply_out.stdout).unwrap();
    assert_eq!(apply_report["dry_run"], false);
    assert_eq!(apply_report["total_pruned"], 3);
    assert_eq!(
        apply_report["reclaimed_bytes"],
        dry_report["reclaimed_bytes"]
    );

    let after_review_hist: Value =
        serde_json::from_slice(&env.run(&["history", "review", "--json"], None).stdout).unwrap();
    let kept_revs = after_review_hist["revisions"].as_array().unwrap();
    assert_eq!(kept_revs.len(), 2);
    assert_eq!(kept_revs[0], before_review_hist["revisions"][0]);
    assert_eq!(kept_revs[1], before_review_hist["revisions"][1]);

    // Active prompts remain untouched and doctor reports healthy store.
    assert_eq!(
        String::from_utf8(env.run(&["get", "review"], None).stdout).unwrap(),
        "Review version 6.\n"
    );
    assert_eq!(
        String::from_utf8(env.run(&["get", "notes"], None).stdout).unwrap(),
        "Notes version 3.\n"
    );
    assert!(env.run(&["doctor"], None).status.success());
}

#[test]
fn cli_and_mcp_include_graph_cycles_and_reverse_dependents() {
    let env = TempDir::new();

    assert!(
        env.run(&["set", "base", "Base guidance."], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "header", "Header {{> base}}"], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "footer", "Footer {{> base}}"], None)
            .status
            .success()
    );
    assert!(
        env.run(
            &["set", "app", "App {{> header}} {{> footer}} {{> missing}}"],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run(&["set", "orphan", "Standalone prompt."], None)
            .status
            .success()
    );

    // Whole-store CLI graph --json.
    let cli_all = env.run(&["graph", "--json"], None);
    assert!(cli_all.status.success());
    let all_json: Value = serde_json::from_slice(&cli_all.stdout).unwrap();
    assert_eq!(all_json["has_cycles"], false);
    assert_eq!(
        all_json["topological_order"],
        json!(["base", "footer", "header", "app", "orphan"])
    );
    assert_eq!(
        all_json["reverse_dependents"]["base"],
        json!(["footer", "header"])
    );
    assert_eq!(all_json["unreferenced"], json!(["app", "orphan"]));
    assert_eq!(all_json["missing_targets"], json!(["missing"]));

    // Focused CLI graph on `base` reports transitive callers.
    let cli_focus = env.run(&["graph", "base", "--json"], None);
    assert!(cli_focus.status.success());
    let focus_json: Value = serde_json::from_slice(&cli_focus.stdout).unwrap();
    assert_eq!(focus_json["focus"], "base");
    assert_eq!(
        focus_json["transitive_dependents"],
        json!(["app", "footer", "header"])
    );

    // Human output succeeds and avoids em-dashes.
    let human_out = env.run(&["graph"], None);
    assert!(human_out.status.success());
    let human_text = String::from_utf8(human_out.stdout).unwrap();
    assert!(human_text.contains("base <- footer, header"));
    assert!(human_text.contains("app -> missing [missing]"));
    assert!(!human_text.contains('\u{2014}'));

    // MCP prompt_graph matches CLI JSON output for both full and focused queries.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"prompt_graph","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"prompt_graph","arguments":{"name":"base"}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"prompt_graph","arguments":{"name":"does-not-exist"}}}"#,
    ]
    .join("\n")
        + "\n";
    let mcp_out = env.run(&["serve"], Some(&session));
    assert!(mcp_out.status.success());
    let responses: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(responses[0]["result"]["structuredContent"], all_json);
    assert_eq!(responses[1]["result"]["structuredContent"], focus_json);
    assert_eq!(responses[2]["result"]["isError"], true);

    // Introduce a cycle and verify both CLI and MCP report exact canonical cycle paths.
    assert!(
        env.run(&["set", "cyc-a", "A {{> cyc-b}}"], None)
            .status
            .success()
    );
    assert!(
        env.run(&["set", "cyc-b", "B {{> cyc-a}}"], None)
            .status
            .success()
    );
    let cyc_cli = env.run(&["graph", "--json"], None);
    assert!(cyc_cli.status.success());
    let cyc_json: Value = serde_json::from_slice(&cyc_cli.stdout).unwrap();
    assert_eq!(cyc_json["has_cycles"], true);
    assert_eq!(cyc_json["topological_order"], json!([]));
    assert_eq!(cyc_json["cycles"], json!([["cyc-a", "cyc-b", "cyc-a"]]));
}

#[test]
fn cli_fmt_canonicalizer_and_check_ci_mode() {
    let env = TempDir::new();

    let messy_raw = concat!(
        "---\r\n",
        "tags:\r\n",
        "  - Security\r\n",
        "  - rust\r\n",
        "  - security\r\n",
        "description:   \"Strict: audit\"   \r\n",
        "---\r\n",
        "\r\n",
        "Review {{FILE}}   \t\r\n",
        "  - check {{FOCUS=safety}}  \r\n",
        "\r\n",
    );
    fs::write(env.0.join("messy.md"), messy_raw).unwrap();
    fs::write(env.0.join("clean.md"), "Already clean.\n").unwrap();

    // --check fails with non-zero status and performs zero writes.
    let check_fail = env.run(&["fmt", "--check", "--json"], None);
    assert!(!check_fail.status.success());
    let check_json: Value = serde_json::from_slice(&check_fail.stdout).unwrap();
    assert_eq!(check_json["check"], true);
    assert_eq!(check_json["all_formatted"], false);
    assert_eq!(check_json["changed_count"], 1);
    assert_eq!(check_json["unchanged_count"], 1);
    assert_eq!(
        fs::read_to_string(env.0.join("messy.md")).unwrap(),
        messy_raw
    );

    // Single-prompt --check on already-clean prompt succeeds.
    assert!(env.run(&["fmt", "clean", "--check"], None).status.success());

    // Format in place and verify canonical output + preserved semantics.
    let fmt_apply = env.run(&["fmt", "--json"], None);
    assert!(fmt_apply.status.success());
    let apply_json: Value = serde_json::from_slice(&fmt_apply.stdout).unwrap();
    assert_eq!(apply_json["changed_count"], 1);
    assert_eq!(apply_json["unchanged_count"], 1);

    let canonical = fs::read_to_string(env.0.join("messy.md")).unwrap();
    assert_eq!(
        canonical,
        "---\ndescription: \"Strict: audit\"\ntags: [rust, security]\n---\nReview {{FILE}}\n  - check {{FOCUS=safety}}\n"
    );

    // Subsequent --check passes cleanly (idempotent) and expansion still works.
    let check_pass = env.run(&["fmt", "--check"], None);
    assert!(check_pass.status.success());
    let check_human = String::from_utf8(check_pass.stdout).unwrap();
    assert!(check_human.contains("All 2 prompt(s) are properly formatted."));
    assert!(!check_human.contains('\u{2014}'));

    let expanded = env.run(&["get", "messy", "FILE=src/auth.rs"], None);
    assert!(expanded.status.success());
    assert_eq!(
        String::from_utf8(expanded.stdout).unwrap(),
        "Review src/auth.rs\n  - check safety\n"
    );
}

#[test]
fn cli_and_mcp_validate_parameters_includes_and_type_constraints() {
    let env = TempDir::new();

    assert!(
        env.run(
            &["set", "shared", "Retries={{RETRIES: positive_int}}"],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "deploy",
                "Deploy {{SERVICE}} env={{ENV=staging: enum(dev,staging,prod)}} url={{URL: url}} $1\n{{> shared}}"
            ],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run(&["set", "broken", "Use {{> nonexistent}}"], None)
            .status
            .success()
    );

    // Missing required named and positional params fail validation cleanly.
    let missing_out = env.run(&["validate", "deploy", "--json"], None);
    assert!(!missing_out.status.success());
    let missing_json: Value = serde_json::from_slice(&missing_out.stdout).unwrap();
    assert_eq!(missing_json["valid"], false);
    assert_eq!(
        missing_json["missing_required"],
        json!(["SERVICE", "URL", "RETRIES"])
    );
    assert_eq!(missing_json["missing_positional"], json!(["$1"]));

    // Valid invocation with an extra unused arg passes without --strict, fails under --strict.
    let extra_ok = env.run(
        &[
            "validate",
            "deploy",
            "--type",
            "SERVICE=enum(api,worker)",
            "--json",
            "release-v1",
            "SERVICE=api",
            "RETRIES=2",
            "ENV=prod",
            "URL=https://deploy.example.com",
            "EXTRA=ignored",
        ],
        None,
    );
    assert!(extra_ok.status.success());
    let extra_json: Value = serde_json::from_slice(&extra_ok.stdout).unwrap();
    assert_eq!(extra_json["valid"], true);
    assert_eq!(extra_json["warnings"], 1);
    assert_eq!(extra_json["unused_arguments"], json!(["EXTRA"]));
    assert!(
        extra_json["dry_run_rendered"]
            .as_str()
            .unwrap()
            .contains("Deploy api env=prod url=https://deploy.example.com release-v1")
    );

    let extra_strict = env.run(
        &[
            "validate",
            "deploy",
            "--strict",
            "release-v1",
            "SERVICE=api",
            "RETRIES=2",
            "URL=https://deploy.example.com",
            "EXTRA=ignored",
        ],
        None,
    );
    assert!(!extra_strict.status.success());

    // Invalid type constraint and missing include both fail.
    let bad_type = env.run(
        &[
            "validate",
            "deploy",
            "--json",
            "release-v1",
            "SERVICE=api",
            "RETRIES=0",
            "URL=not-a-url",
        ],
        None,
    );
    assert!(!bad_type.status.success());
    let bad_type_json: Value = serde_json::from_slice(&bad_type.stdout).unwrap();
    assert_eq!(bad_type_json["valid"], false);
    assert_eq!(bad_type_json["errors"], 2);

    let broken_inc = env.run(&["validate", "broken", "--json"], None);
    assert!(!broken_inc.status.success());
    let broken_json: Value = serde_json::from_slice(&broken_inc.stdout).unwrap();
    assert_eq!(broken_json["missing_includes"], json!(["nonexistent"]));

    // MCP prompt_validate over stdio JSON-RPC matches CLI validation behavior.
    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"prompt_validate","arguments":{"name":"deploy"}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"prompt_validate","arguments":{"name":"deploy","arguments":"release-v1","values":{"SERVICE":"api","RETRIES":"2","URL":"https://deploy.example.com"},"types":{"SERVICE":"enum(api,worker)"},"strict":true}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"prompt_validate","arguments":{"name":"broken"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"prompt_validate","arguments":{"name":"deploy","values":{"RETRIES":42}}}}"#,
    ]
    .join("\n")
        + "\n";
    let mcp_out = env.run(&["serve"], Some(&session));
    assert!(mcp_out.status.success());
    let responses: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(responses[0]["result"]["structuredContent"], missing_json);
    assert_eq!(responses[1]["result"]["structuredContent"]["valid"], true);
    assert_eq!(responses[1]["result"]["structuredContent"]["errors"], 0);
    assert_eq!(responses[1]["result"]["structuredContent"]["warnings"], 0);
    assert_eq!(responses[2]["result"]["structuredContent"], broken_json);
    assert_eq!(responses[3]["result"]["isError"], true);
}

#[test]
fn cli_stats_offline_corpus_and_backup_storage_metrics() {
    let env = TempDir::new();
    let fresh_dir = env.0.join("uninitialized");

    // Read-only on uninitialized store: never creates directory.
    let empty_out = Command::new(env!("CARGO_BIN_EXE_expander-mcp"))
        .env("EXPANDER_MCP_DIR", &fresh_dir)
        .args(["stats", "--json"])
        .output()
        .unwrap();
    assert!(empty_out.status.success());
    assert!(!fresh_dir.exists());
    let empty_json: Value = serde_json::from_slice(&empty_out.stdout).unwrap();
    assert_eq!(empty_json["prompt_count"], 0);
    assert_eq!(empty_json["max_include_depth"], 0);
    assert_eq!(empty_json["backups"]["total_backup_files"], 0);

    // Populate store with tagged prompts, nested includes, params, and backup revisions.
    assert!(
        env.run(&["set", "leaf", "--tag", "rust", "Leaf {{ENV=prod}}"], None)
            .status
            .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "mid",
                "--tag",
                "rust,security",
                "--description",
                "Mid layer",
                "Mid {{> leaf}} {{FILE}}"
            ],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "top",
                "--tag",
                "security",
                "Top v1 {{> mid}} $1 {{NOTES?}}"
            ],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run(
            &[
                "set",
                "top",
                "--tag",
                "security",
                "Top v2 {{> mid}} $1 {{NOTES?}}"
            ],
            None
        )
        .status
        .success()
    );

    let stats_json_out = env.run(&["stats", "--json"], None);
    assert!(stats_json_out.status.success());
    let report: Value = serde_json::from_slice(&stats_json_out.stdout).unwrap();
    assert_eq!(report["prompt_count"], 3);
    assert_eq!(report["readable_prompt_count"], 3);
    assert_eq!(report["tagged_prompt_count"], 3);
    assert_eq!(report["described_prompt_count"], 1);
    assert_eq!(report["max_include_depth"], 2);
    assert_eq!(report["has_include_cycles"], false);
    assert_eq!(
        report["tag_frequencies"],
        json!([
            {"tag": "rust", "count": 2},
            {"tag": "security", "count": 2}
        ])
    );
    assert_eq!(report["parameters"]["total_named_parameters"], 3);
    assert_eq!(report["parameters"]["required_named_parameters"], 1);
    assert_eq!(report["parameters"]["optional_named_parameters"], 1);
    assert_eq!(report["parameters"]["defaulted_named_parameters"], 1);
    assert_eq!(report["parameters"]["prompts_with_positional_args"], 1);
    assert_eq!(report["backups"]["prompts_with_backups"], 1);
    assert_eq!(report["backups"]["history_revision_count"], 1);
    assert_eq!(report["backups"]["legacy_backup_count"], 1);
    assert_eq!(report["backups"]["total_backup_files"], 2);
    assert!(report["backups"]["total_backup_bytes"].as_u64().unwrap() > 0);

    // Human output works and completions include all Wave 6 commands.
    let human = env.run(&["stats"], None);
    assert!(human.status.success());
    let human_text = String::from_utf8(human.stdout).unwrap();
    assert!(human_text.contains("Prompts: 3 total"));
    assert!(human_text.contains("max depth 2"));
    assert!(!human_text.contains('\u{2014}'));

    for shell in ["bash", "zsh", "fish"] {
        let comp = env.run(&["completions", shell], None);
        assert!(comp.status.success());
        let script = String::from_utf8(comp.stdout).unwrap();
        for cmd in ["graph", "fmt", "validate", "stats"] {
            assert!(
                script.contains(cmd),
                "missing '{cmd}' in {shell} completions"
            );
        }
    }
}
