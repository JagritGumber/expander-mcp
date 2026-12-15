use crate::store::{self, PromptStore};
use crate::template::{self, MAX_INCLUDE_DEPTH, MAX_PARAM_NAME_LEN};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LintSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LintDiagnostic {
    pub prompt: String,
    pub code: &'static str,
    pub severity: LintSeverity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LintSummary {
    pub prompts_checked: usize,
    pub errors: usize,
    pub warnings: usize,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LintReport {
    pub summary: LintSummary,
    pub diagnostics: Vec<LintDiagnostic>,
}

/// Runs static prompt linting on a single prompt (when `name` is `Some`) or across
/// every saved prompt in deterministic sorted order (when `name` is `None`).
pub fn lint_store(store: &PromptStore, name: Option<&str>) -> Result<LintReport, String> {
    let mut diagnostics = Vec::new();
    let prompts_checked = match name {
        Some(target) => {
            let raw = store.get(target)?;
            lint_prompt_raw(store, target, &raw, &mut diagnostics);
            1
        }
        None => {
            let entries = store.list_entries()?;
            let count = entries.len();
            for entry in entries {
                match entry.content {
                    Some(raw) => {
                        lint_prompt_raw(store, &entry.summary.name, &raw, &mut diagnostics);
                    }
                    None => {
                        diagnostics.push(LintDiagnostic {
                            prompt: entry.summary.name,
                            code: "unreadable_prompt",
                            severity: LintSeverity::Error,
                            line: None,
                            token: None,
                            message: "prompt file is corrupted (not valid UTF-8)".into(),
                        });
                    }
                }
            }
            count
        }
    };

    let errors = diagnostics
        .iter()
        .filter(|diag| diag.severity == LintSeverity::Error)
        .count();
    let warnings = diagnostics
        .iter()
        .filter(|diag| diag.severity == LintSeverity::Warning)
        .count();

    Ok(LintReport {
        summary: LintSummary {
            prompts_checked,
            errors,
            warnings,
            passed: errors == 0,
        },
        diagnostics,
    })
}

/// Formats a deterministic human-readable lint report for terminal output.
pub fn format_human(report: &LintReport) -> String {
    let mut out = String::new();
    for diag in &report.diagnostics {
        let level = match diag.severity {
            LintSeverity::Error => "error",
            LintSeverity::Warning => "warning",
        };
        let location = match diag.line {
            Some(line) => format!("{}:{line}", diag.prompt),
            None => diag.prompt.clone(),
        };
        match diag.token.as_deref() {
            Some(token) => {
                out.push_str(&format!(
                    "{level}[{}] {location} ({token}): {}\n",
                    diag.code, diag.message
                ));
            }
            None => {
                out.push_str(&format!(
                    "{level}[{}] {location}: {}\n",
                    diag.code, diag.message
                ));
            }
        }
    }
    out.push_str(&format!(
        "Linted {} prompt(s): {} error(s), {} warning(s).\n",
        report.summary.prompts_checked, report.summary.errors, report.summary.warnings
    ));
    out
}

fn lint_prompt_raw(
    store: &PromptStore,
    prompt_name: &str,
    raw: &str,
    diagnostics: &mut Vec<LintDiagnostic>,
) {
    let body_start_line = lint_frontmatter(prompt_name, raw, diagnostics);
    let doc = store::parse_document(raw);
    let body = if body_start_line > 1 {
        // When frontmatter is recognized syntactically (even if it had tag issues that made
        // parse_document fall back), lint template syntax only on the body after the closing `---`.
        strip_frontmatter_header(raw).unwrap_or(doc.body.as_str())
    } else {
        doc.body.as_str()
    };

    // 1. Check malformed placeholders and direct include syntax/existence in this prompt's body.
    lint_body_syntax_and_direct_includes(store, prompt_name, body, body_start_line, diagnostics);

    // 2. Walk the include graph to check cycles, depth limits, transitive dangling includes,
    //    and intra-prompt or cross-include unused default overrides in expansion order.
    let mut stack = vec![prompt_name.to_string()];
    let mut seen_cycles: HashSet<String> = HashSet::new();
    let mut seen_depth_chains: HashSet<String> = HashSet::new();
    let mut seen_transitive_missing: HashSet<String> = HashSet::new();
    let mut seen_defaults: HashMap<String, (String, String)> = HashMap::new();
    let mut total_bytes = 0usize;
    let mut reported_size_limit = false;

    walk_prompt_graph(
        store,
        prompt_name,
        prompt_name,
        body,
        body_start_line,
        0,
        &mut stack,
        &mut seen_cycles,
        &mut seen_depth_chains,
        &mut seen_transitive_missing,
        &mut seen_defaults,
        &mut total_bytes,
        &mut reported_size_limit,
        diagnostics,
    );
}

fn strip_frontmatter_header(raw: &str) -> Option<&str> {
    let after_open = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))?;
    let mut offset = 0usize;
    for chunk in after_open.split_inclusive('\n') {
        let line = chunk.trim_end_matches(['\r', '\n']);
        if line == "---" {
            return Some(&after_open[offset + chunk.len()..]);
        }
        offset += chunk.len();
    }
    None
}

/// Inspects an optional YAML-style frontmatter block for duplicate, empty, or invalid tags.
/// Returns the 1-based line number where the prompt body begins.
fn lint_frontmatter(prompt_name: &str, raw: &str, diagnostics: &mut Vec<LintDiagnostic>) -> usize {
    let Some(after_open) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
    else {
        return 1;
    };

    let mut header_lines: Vec<(usize, &str)> = Vec::new();
    let mut close_line: Option<usize> = None;
    for (idx, chunk) in after_open.split_inclusive('\n').enumerate() {
        let line_no = idx + 2; // line 1 is opening "---"
        let line = chunk.trim_end_matches(['\r', '\n']);
        if line == "---" {
            close_line = Some(line_no);
            break;
        }
        header_lines.push((line_no, line));
    }
    let Some(close_line) = close_line else {
        return 1;
    };

    // Only treat the `--- ... ---` block as frontmatter when it contains a known metadata key
    // (`tags` or `description`) and every non-empty non-list line looks like `key: value`.
    let mut saw_known_key = false;
    let mut in_tags_block = false;
    for &(_, raw_line) in &header_lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_tags_block && trimmed.starts_with('-') {
            continue;
        }
        in_tags_block = false;
        let Some((key, value)) = trimmed.split_once(':') else {
            return 1;
        };
        match key.trim() {
            "tags" => {
                saw_known_key = true;
                if value.trim().is_empty() {
                    in_tags_block = true;
                }
            }
            "description" => {
                saw_known_key = true;
            }
            _ => return 1,
        }
    }

    if !saw_known_key {
        return 1;
    }

    let mut seen_tags: HashMap<String, usize> = HashMap::new();
    let mut tags_key_line: Option<usize> = None;
    let mut tags_block_items = 0usize;
    let mut in_tags_list = false;

    for (line_no, raw_line) in header_lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_tags_list {
            if let Some(item) = trimmed.strip_prefix('-') {
                tags_block_items += 1;
                let value = unquote_frontmatter(item.trim());
                check_tag_value(prompt_name, line_no, &value, &mut seen_tags, diagnostics);
                continue;
            }
            if tags_block_items == 0 {
                diagnostics.push(LintDiagnostic {
                    prompt: prompt_name.to_string(),
                    code: "empty_tag",
                    severity: LintSeverity::Warning,
                    line: tags_key_line,
                    token: Some("tags:".into()),
                    message: "frontmatter 'tags' list is empty".into(),
                });
            }
            in_tags_list = false;
        }

        let Some((key, raw_value)) = trimmed.split_once(':') else {
            continue;
        };
        if key.trim() != "tags" {
            continue;
        }

        let value = raw_value.trim();
        tags_key_line = Some(line_no);
        tags_block_items = 0;

        if value.is_empty() {
            in_tags_list = true;
        } else if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
            if inner.trim().is_empty() {
                diagnostics.push(LintDiagnostic {
                    prompt: prompt_name.to_string(),
                    code: "empty_tag",
                    severity: LintSeverity::Warning,
                    line: Some(line_no),
                    token: Some("tags: []".into()),
                    message: "frontmatter 'tags' list is empty".into(),
                });
            } else {
                for item in inner.split(',') {
                    let parsed = unquote_frontmatter(item.trim());
                    check_tag_value(prompt_name, line_no, &parsed, &mut seen_tags, diagnostics);
                }
            }
        } else {
            for item in value.split(',') {
                let parsed = unquote_frontmatter(item.trim());
                check_tag_value(prompt_name, line_no, &parsed, &mut seen_tags, diagnostics);
            }
        }
    }

    if in_tags_list && tags_block_items == 0 {
        diagnostics.push(LintDiagnostic {
            prompt: prompt_name.to_string(),
            code: "empty_tag",
            severity: LintSeverity::Warning,
            line: tags_key_line,
            token: Some("tags:".into()),
            message: "frontmatter 'tags' list is empty".into(),
        });
    }

    close_line + 1
}

fn check_tag_value(
    prompt_name: &str,
    line_no: usize,
    raw_tag: &str,
    seen_tags: &mut HashMap<String, usize>,
    diagnostics: &mut Vec<LintDiagnostic>,
) {
    if raw_tag.trim().is_empty() {
        diagnostics.push(LintDiagnostic {
            prompt: prompt_name.to_string(),
            code: "empty_tag",
            severity: LintSeverity::Warning,
            line: Some(line_no),
            token: Some("\"\"".into()),
            message: "frontmatter contains an empty tag entry".into(),
        });
        return;
    }
    match store::normalize_tag(raw_tag) {
        Ok(normalized) => {
            if let Some(first_line) = seen_tags.get(&normalized) {
                diagnostics.push(LintDiagnostic {
                    prompt: prompt_name.to_string(),
                    code: "duplicate_tag",
                    severity: LintSeverity::Warning,
                    line: Some(line_no),
                    token: Some(raw_tag.to_string()),
                    message: format!(
                        "duplicate tag '{normalized}' (already declared on line {first_line})"
                    ),
                });
            } else {
                seen_tags.insert(normalized, line_no);
            }
        }
        Err(reason) => {
            diagnostics.push(LintDiagnostic {
                prompt: prompt_name.to_string(),
                code: "invalid_tag",
                severity: LintSeverity::Error,
                line: Some(line_no),
                token: Some(raw_tag.to_string()),
                message: reason,
            });
        }
    }
}

fn unquote_frontmatter(value: &str) -> String {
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

fn lint_body_syntax_and_direct_includes(
    store: &PromptStore,
    prompt_name: &str,
    body: &str,
    body_start_line: usize,
    diagnostics: &mut Vec<LintDiagnostic>,
) {
    for (idx, line) in body.lines().enumerate() {
        let line_no = body_start_line + idx;
        let mut rest = line;
        while let Some(pos) = rest.find(['\\', '{']) {
            rest = &rest[pos..];
            if rest.starts_with('\\') {
                if let Some((_, _, after)) = template::scan_escape_run(rest) {
                    rest = after;
                } else {
                    let slash_count = rest.bytes().take_while(|&b| b == b'\\').count();
                    rest = &rest[slash_count..];
                }
                continue;
            }

            if !rest.starts_with("{{") {
                rest = &rest[1..];
                continue;
            }

            if let Some((inner, after)) = template::braces(rest) {
                let token = &rest[..rest.len() - after.len()];
                if inner.trim().is_empty() {
                    diagnostics.push(LintDiagnostic {
                        prompt: prompt_name.to_string(),
                        code: "malformed_placeholder",
                        severity: LintSeverity::Error,
                        line: Some(line_no),
                        token: Some(token.to_string()),
                        message: "empty placeholder '{{}}' is not valid".into(),
                    });
                    rest = after;
                } else if let Some(include_res) = template::parse_include(inner) {
                    match include_res {
                        Ok(target) => match store.exists(target) {
                            Ok(true) => {}
                            Ok(false) => {
                                diagnostics.push(LintDiagnostic {
                                    prompt: prompt_name.to_string(),
                                    code: "dangling_include",
                                    severity: LintSeverity::Error,
                                    line: Some(line_no),
                                    token: Some(token.to_string()),
                                    message: format!("included prompt '{target}' does not exist"),
                                });
                            }
                            Err(reason) => {
                                diagnostics.push(LintDiagnostic {
                                    prompt: prompt_name.to_string(),
                                    code: "dangling_include",
                                    severity: LintSeverity::Error,
                                    line: Some(line_no),
                                    token: Some(token.to_string()),
                                    message: format!(
                                        "could not verify included prompt '{target}': {reason}"
                                    ),
                                });
                            }
                        },
                        Err(reason) => {
                            diagnostics.push(LintDiagnostic {
                                prompt: prompt_name.to_string(),
                                code: "malformed_placeholder",
                                severity: LintSeverity::Error,
                                line: Some(line_no),
                                token: Some(token.to_string()),
                                message: format!("invalid include directive: {reason}"),
                            });
                        }
                    }
                    rest = after;
                } else if inner == "args" || template::parse(inner).is_some() {
                    rest = after;
                } else if template::is_reserved_args_modifier(inner) {
                    diagnostics.push(LintDiagnostic {
                        prompt: prompt_name.to_string(),
                        code: "malformed_placeholder",
                        severity: LintSeverity::Error,
                        line: Some(line_no),
                        token: Some(token.to_string()),
                        message: "parameter name 'args' is reserved for full argument expansion"
                            .into(),
                    });
                    rest = after;
                } else if let Some((raw_name, _)) = inner.split_once('|') {
                    if !raw_name.contains(':') && !raw_name.contains('=') {
                        let message = if raw_name.trim() == "args" {
                            "parameter name 'args' is reserved for full argument expansion"
                                .to_string()
                        } else {
                            format!(
                                "invalid named parameter '{raw_name}' (must start with an ASCII letter and contain only letters, digits, or '_', max {MAX_PARAM_NAME_LEN} chars)"
                            )
                        };
                        diagnostics.push(LintDiagnostic {
                            prompt: prompt_name.to_string(),
                            code: "malformed_placeholder",
                            severity: LintSeverity::Error,
                            line: Some(line_no),
                            token: Some(token.to_string()),
                            message,
                        });
                    }
                    rest = after;
                } else if let Some(reason) = diagnose_malformed_modifier(inner) {
                    diagnostics.push(LintDiagnostic {
                        prompt: prompt_name.to_string(),
                        code: "malformed_placeholder",
                        severity: LintSeverity::Error,
                        line: Some(line_no),
                        token: Some(token.to_string()),
                        message: reason,
                    });
                    rest = after;
                } else {
                    rest = &rest[2..];
                }
            } else {
                // No matching `}}` before newline/EOF or next `{{`.
                let after_open = &rest[2..];
                let snippet_end = after_open.find("{{").unwrap_or(after_open.len());
                let candidate = &after_open[..snippet_end];
                if looks_like_unclosed_placeholder(candidate) {
                    let display_snippet: String = candidate.chars().take(48).collect();
                    diagnostics.push(LintDiagnostic {
                        prompt: prompt_name.to_string(),
                        code: "malformed_placeholder",
                        severity: LintSeverity::Error,
                        line: Some(line_no),
                        token: Some(format!("{{{{{display_snippet}")),
                        message: "unclosed placeholder missing closing '}}'".into(),
                    });
                }
                rest = &rest[2..];
            }
        }
    }
}

/// Detects common malformed Expander placeholder forms without flagging valid code snippets
/// such as JSX `{{color: "red"}}`, Handlebars `{{#each items}}`, or Jinja `{{ title }}`.
fn diagnose_malformed_modifier(inner: &str) -> Option<String> {
    if inner.is_empty()
        || inner.starts_with(['#', '/', '!', '@', ' '])
        || inner.ends_with(' ')
        || inner.contains('"')
        || inner.contains('\'')
    {
        return None;
    }

    // Check `{{lower=default}}` where a lowercase/mixed param used `=` instead of `|`.
    if let Some((head, default)) = inner.split_once('=') {
        let head = head.trim_end();
        let bare = head.strip_suffix('?').unwrap_or(head);
        if template::is_valid_param_name(bare) && !template::is_blank_name(bare) {
            return Some(format!(
                "lowercase parameter '{bare}' must use '|' for defaults (try '{{{{{bare}|{default}}}}}')"
            ));
        }
        if !bare.is_empty()
            && !bare.contains(char::is_whitespace)
            && bare
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && !template::is_blank_name(bare)
        {
            return Some(format!(
                "invalid blank parameter name '{bare}' (must be UPPER_SNAKE_CASE or use '|' for named defaults)"
            ));
        }
    }

    // Check `{{lower?}}` where a lowercase/mixed param used `?`.
    if let Some(bare) = inner.strip_suffix('?') {
        if template::is_valid_param_name(bare) && !template::is_blank_name(bare) {
            return Some(format!(
                "optional '?' modifier is only supported on UPPER_SNAKE_CASE blanks, not '{bare}'"
            ));
        }
        if !bare.is_empty()
            && !bare.contains(char::is_whitespace)
            && bare
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && !template::is_blank_name(bare)
        {
            return Some(format!(
                "invalid blank parameter name '{bare}' (must be UPPER_SNAKE_CASE)"
            ));
        }
    }

    // Check overlong UPPER_SNAKE_CASE blank name (> MAX_PARAM_NAME_LEN).
    let name_candidate = inner.split([':', '=', '?']).next().unwrap_or(inner).trim();
    if name_candidate.len() > MAX_PARAM_NAME_LEN
        && name_candidate
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Some(format!(
            "parameter name '{name_candidate}' exceeds maximum length of {MAX_PARAM_NAME_LEN} characters"
        ));
    }

    None
}

/// Returns true when the text after an unclosed `{{` clearly starts an Expander directive
/// (`{{> name`, `{{NAME`, `{{NAME=val`, `{{env|dev`, `{{args`).
fn looks_like_unclosed_placeholder(after_open: &str) -> bool {
    if after_open.starts_with('>') {
        return true;
    }
    if let Some((raw_name, _)) = after_open.split_once('|') {
        if template::is_valid_param_name(raw_name) || raw_name == "args" {
            return true;
        }
    }
    let token_end = after_open
        .find(|ch: char| ch.is_whitespace() || matches!(ch, '=' | '?' | ':' | '|'))
        .unwrap_or(after_open.len());
    let head = &after_open[..token_end];
    if head.is_empty() {
        return false;
    }
    if head == "args" {
        return true;
    }
    template::is_blank_name(head)
}

#[allow(clippy::too_many_arguments)]
fn walk_prompt_graph(
    store: &PromptStore,
    root_prompt: &str,
    current_prompt: &str,
    body: &str,
    body_start_line: usize,
    depth: usize,
    stack: &mut Vec<String>,
    seen_cycles: &mut HashSet<String>,
    seen_depth_chains: &mut HashSet<String>,
    seen_transitive_missing: &mut HashSet<String>,
    seen_defaults: &mut HashMap<String, (String, String)>,
    total_bytes: &mut usize,
    reported_size_limit: &mut bool,
    diagnostics: &mut Vec<LintDiagnostic>,
) {
    *total_bytes = total_bytes.saturating_add(body.len());
    if *total_bytes > template::MAX_INCLUDED_BYTES {
        if !*reported_size_limit {
            *reported_size_limit = true;
            diagnostics.push(LintDiagnostic {
                prompt: root_prompt.to_string(),
                code: "include_size_exceeded",
                severity: LintSeverity::Error,
                line: None,
                token: None,
                message: format!(
                    "expanded include size exceeded limit of {} bytes",
                    template::MAX_INCLUDED_BYTES
                ),
            });
        }
        return;
    }

    for (idx, line) in body.lines().enumerate() {
        let line_no = body_start_line + idx;
        let mut rest = line;
        while let Some(pos) = rest.find(['\\', '{']) {
            rest = &rest[pos..];
            if rest.starts_with('\\') {
                let slash_count = rest.bytes().take_while(|&b| b == b'\\').count();
                let after_slashes = &rest[slash_count..];
                if let Some((inner, after)) = template::braces(after_slashes) {
                    if let Some(Ok(target)) = template::parse_include(inner) {
                        if slash_count % 2 == 1 {
                            rest = &after_slashes[2..];
                            continue;
                        }
                        handle_graph_include(
                            store,
                            root_prompt,
                            current_prompt,
                            target,
                            depth,
                            if depth == 0 { Some(line_no) } else { None },
                            &after_slashes[..after_slashes.len() - after.len()],
                            stack,
                            seen_cycles,
                            seen_depth_chains,
                            seen_transitive_missing,
                            seen_defaults,
                            total_bytes,
                            reported_size_limit,
                            diagnostics,
                        );
                        rest = after;
                        continue;
                    }
                }
                if let Some((_, _, after)) = template::scan_escape_run(rest) {
                    rest = after;
                } else {
                    rest = after_slashes;
                }
                continue;
            }

            if let Some((inner, after)) = template::braces(rest) {
                let token = &rest[..rest.len() - after.len()];
                if let Some(include_res) = template::parse_include(inner) {
                    if let Ok(target) = include_res {
                        handle_graph_include(
                            store,
                            root_prompt,
                            current_prompt,
                            target,
                            depth,
                            if depth == 0 { Some(line_no) } else { None },
                            token,
                            stack,
                            seen_cycles,
                            seen_depth_chains,
                            seen_transitive_missing,
                            seen_defaults,
                            total_bytes,
                            reported_size_limit,
                            diagnostics,
                        );
                    }
                    rest = after;
                    continue;
                }

                if let Some(blank) = template::parse(inner) {
                    if let Some(default_value) = blank.default {
                        match seen_defaults.get(&blank.name) {
                            Some((first_default, first_origin))
                                if first_default != &default_value =>
                            {
                                let message = if first_origin == current_prompt
                                    && current_prompt == root_prompt
                                {
                                    format!(
                                        "default '{default_value}' for parameter '{}' is unused because earlier default '{first_default}' takes precedence",
                                        blank.name
                                    )
                                } else {
                                    format!(
                                        "default '{default_value}' for parameter '{}' in '{current_prompt}' is unused because earlier default '{first_default}' from '{first_origin}' takes precedence",
                                        blank.name
                                    )
                                };
                                diagnostics.push(LintDiagnostic {
                                    prompt: root_prompt.to_string(),
                                    code: "unused_default_override",
                                    severity: LintSeverity::Warning,
                                    line: if depth == 0 { Some(line_no) } else { None },
                                    token: Some(token.to_string()),
                                    message,
                                });
                            }
                            None => {
                                seen_defaults.insert(
                                    blank.name,
                                    (default_value, current_prompt.to_string()),
                                );
                            }
                            _ => {}
                        }
                    }
                    rest = after;
                    continue;
                }
            }

            rest = &rest[1..];
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_graph_include(
    store: &PromptStore,
    root_prompt: &str,
    current_prompt: &str,
    target: &str,
    depth: usize,
    root_line: Option<usize>,
    token: &str,
    stack: &mut Vec<String>,
    seen_cycles: &mut HashSet<String>,
    seen_depth_chains: &mut HashSet<String>,
    seen_transitive_missing: &mut HashSet<String>,
    seen_defaults: &mut HashMap<String, (String, String)>,
    total_bytes: &mut usize,
    reported_size_limit: &mut bool,
    diagnostics: &mut Vec<LintDiagnostic>,
) {
    if stack.iter().any(|item| item == target) {
        let mut chain = stack.clone();
        chain.push(target.to_string());
        let chain_text = chain.join(" -> ");
        if seen_cycles.insert(chain_text.clone()) {
            diagnostics.push(LintDiagnostic {
                prompt: root_prompt.to_string(),
                code: "include_cycle",
                severity: LintSeverity::Error,
                line: root_line,
                token: Some(token.to_string()),
                message: format!("include cycle detected: {chain_text}"),
            });
        }
        return;
    }

    if depth >= MAX_INCLUDE_DEPTH {
        let mut chain = stack.clone();
        chain.push(target.to_string());
        let chain_text = chain.join(" -> ");
        if seen_depth_chains.insert(chain_text.clone()) {
            diagnostics.push(LintDiagnostic {
                prompt: root_prompt.to_string(),
                code: "include_depth_exceeded",
                severity: LintSeverity::Error,
                line: root_line,
                token: Some(token.to_string()),
                message: format!(
                    "maximum include depth ({MAX_INCLUDE_DEPTH}) exceeded while including '{target}' ({chain_text})"
                ),
            });
        }
        return;
    }

    let child_doc = match store.get_document(target) {
        Ok(doc) => doc,
        Err(_) => {
            // Direct missing includes (depth == 0) were already emitted with exact line numbers.
            if depth > 0 {
                let key = format!("{current_prompt}->{target}");
                if seen_transitive_missing.insert(key) {
                    diagnostics.push(LintDiagnostic {
                        prompt: root_prompt.to_string(),
                        code: "dangling_include",
                        severity: LintSeverity::Error,
                        line: None,
                        token: Some(token.to_string()),
                        message: format!(
                            "transitive included prompt '{target}' (referenced by '{current_prompt}') does not exist"
                        ),
                    });
                }
            }
            return;
        }
    };

    stack.push(target.to_string());
    walk_prompt_graph(
        store,
        root_prompt,
        target,
        &child_doc.body,
        1,
        depth + 1,
        stack,
        seen_cycles,
        seen_depth_chains,
        seen_transitive_missing,
        seen_defaults,
        total_bytes,
        reported_size_limit,
        diagnostics,
    );
    stack.pop();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::PromptMetadata;
    use std::env;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static LINT_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestStore(PromptStore);

    impl TestStore {
        fn new() -> Self {
            let seq = LINT_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            Self(PromptStore::new(env::temp_dir().join(format!(
                "expander-mcp-lint-test-{}-{seq}",
                std::process::id()
            ))))
        }
    }

    impl Drop for TestStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.root());
        }
    }

    #[test]
    fn clean_prompts_and_valid_includes_pass_with_zero_diagnostics() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set_with_metadata(
                "shared",
                "Audit {{FOCUS=security}} with {{env|staging}} and JSX {{color: \"red\"}}.",
                &PromptMetadata {
                    tags: vec!["rust".into(), "security".into()],
                    description: Some("Shared rules".into()),
                },
                None,
            )
            .unwrap();
        store
            .set(
                "review",
                "Inspect {{FILE: target path}} ($1).\n{{> shared}}\nKeep \\{{bad|x}} and \\{{> missing}} literal.",
            )
            .unwrap();

        let report = lint_store(store, None).unwrap();
        assert_eq!(report.summary.prompts_checked, 2);
        assert_eq!(report.summary.errors, 0);
        assert_eq!(report.summary.warnings, 0);
        assert!(report.summary.passed);
        assert!(report.diagnostics.is_empty());
        assert!(format_human(&report).contains("Linted 2 prompt(s): 0 error(s), 0 warning(s)."));
    }

    #[test]
    fn detects_dangling_includes_and_include_cycles() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set("uses-missing", "Start\n{{> ghost-part}}")
            .unwrap();
        store.set("cyc-a", "A {{> cyc-b}}").unwrap();
        store.set("cyc-b", "B {{> cyc-a}}").unwrap();
        store.set("self-loop", "Loop {{> self-loop}}").unwrap();

        let report = lint_store(store, None).unwrap();
        assert!(!report.summary.passed);

        assert!(report.diagnostics.iter().any(|d| {
            d.prompt == "uses-missing"
                && d.code == "dangling_include"
                && d.severity == LintSeverity::Error
                && d.line == Some(2)
        }));
        assert!(report.diagnostics.iter().any(|d| {
            d.prompt == "cyc-a"
                && d.code == "include_cycle"
                && d.message.contains("cyc-a -> cyc-b -> cyc-a")
        }));
        assert!(report.diagnostics.iter().any(|d| {
            d.prompt == "self-loop"
                && d.code == "include_cycle"
                && d.message.contains("self-loop -> self-loop")
        }));
    }

    #[test]
    fn detects_malformed_placeholders_and_unclosed_braces() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set(
                "bad-syntax",
                "Empty {{}} reserved {{args|x}} badpipe {{123|x}} lower-eq {{env=dev}} lower-opt {{env?}} badinc {{> ../nope}}\nUnclosed {{FILE",
            )
            .unwrap();

        let report = lint_store(store, Some("bad-syntax")).unwrap();
        assert!(!report.summary.passed);
        let malformed: Vec<&LintDiagnostic> = report
            .diagnostics
            .iter()
            .filter(|d| d.code == "malformed_placeholder")
            .collect();
        assert_eq!(malformed.len(), 7);
        assert!(malformed.iter().any(|d| d.token.as_deref() == Some("{{}}")));
        assert!(
            malformed
                .iter()
                .any(|d| d.token.as_deref() == Some("{{args|x}}"))
        );
        assert!(
            malformed
                .iter()
                .any(|d| d.token.as_deref() == Some("{{123|x}}"))
        );
        assert!(
            malformed
                .iter()
                .any(|d| d.token.as_deref() == Some("{{env=dev}}"))
        );
        assert!(
            malformed
                .iter()
                .any(|d| d.token.as_deref() == Some("{{env?}}"))
        );
        assert!(
            malformed
                .iter()
                .any(|d| d.token.as_deref() == Some("{{> ../nope}}"))
        );
        assert!(malformed.iter().any(|d| d.line == Some(2)));
    }

    #[test]
    fn detects_duplicate_and_empty_tags_in_frontmatter() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set(
                "dup-tags",
                "---\ntags: [rust, Rust, , cli]\n---\nReview {{FILE}}.",
            )
            .unwrap();
        store
            .set("empty-tags", "---\ntags: []\n---\nPlain body.")
            .unwrap();

        let dup_report = lint_store(store, Some("dup-tags")).unwrap();
        assert!(dup_report.summary.passed); // warnings only
        assert!(dup_report.diagnostics.iter().any(|d| {
            d.code == "duplicate_tag" && d.severity == LintSeverity::Warning && d.line == Some(2)
        }));
        assert!(dup_report.diagnostics.iter().any(|d| {
            d.code == "empty_tag" && d.severity == LintSeverity::Warning && d.line == Some(2)
        }));

        let empty_report = lint_store(store, Some("empty-tags")).unwrap();
        assert!(
            empty_report
                .diagnostics
                .iter()
                .any(|d| { d.code == "empty_tag" && d.severity == LintSeverity::Warning })
        );
    }

    #[test]
    fn detects_intra_prompt_and_cross_include_unused_default_overrides() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set("intra", "First {{env|staging}} then {{env|prod}}.")
            .unwrap();
        store.set("child", "Child uses {{FOCUS=perf}}.").unwrap();
        store
            .set("parent", "Parent sets {{FOCUS=security}}.\n{{> child}}")
            .unwrap();

        let intra_report = lint_store(store, Some("intra")).unwrap();
        assert!(intra_report.summary.passed);
        assert_eq!(intra_report.summary.warnings, 1);
        assert_eq!(intra_report.diagnostics[0].code, "unused_default_override");
        assert!(intra_report.diagnostics[0].message.contains("prod"));
        assert!(intra_report.diagnostics[0].message.contains("staging"));

        let parent_report = lint_store(store, Some("parent")).unwrap();
        assert!(parent_report.summary.passed);
        assert_eq!(parent_report.summary.warnings, 1);
        assert_eq!(parent_report.diagnostics[0].code, "unused_default_override");
        assert!(parent_report.diagnostics[0].message.contains("perf"));
        assert!(parent_report.diagnostics[0].message.contains("security"));
    }
}
