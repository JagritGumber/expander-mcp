use crate::store::{self, PromptMetadata, PromptStore};
use serde::Serialize;

/// Formatting result for a single saved prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FmtPromptResult {
    pub name: String,
    pub changed: bool,
    pub bytes_before: usize,
    pub bytes_after: usize,
}

/// Summary report returned by [`format_store`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FmtReport {
    pub check: bool,
    pub prompts_checked: usize,
    pub changed_count: usize,
    pub unchanged_count: usize,
    pub all_formatted: bool,
    pub prompts: Vec<FmtPromptResult>,
}

/// Canonicalizes a prompt file deterministically:
/// - normalizes CRLF and lone CR line endings to LF
/// - sorts frontmatter keys alphabetically (`description`, then `tags`)
/// - normalizes, sorts, and deduplicates frontmatter tags into inline `tags: [...]` syntax
/// - strips trailing ASCII spaces and tabs on every body line while preserving indentation
/// - trims leading and trailing blank lines and ensures a single trailing newline
///
/// Running `canonicalize_prompt` on already-canonical output is strictly idempotent:
/// `canonicalize_prompt(&canonicalize_prompt(x)?)? == canonicalize_prompt(x)?`.
pub fn canonicalize_prompt(raw: &str) -> Result<String, String> {
    let lf = normalize_line_endings(raw);
    let parsed_header = extract_expander_frontmatter(&lf)?;

    match parsed_header {
        Some((metadata, body_slice)) => {
            let normalized_body = normalize_body(body_slice)?;
            if metadata.tags.is_empty() && metadata.description.is_none() {
                // Only omit empty frontmatter when unwrapping cannot expose a leading
                // frontmatter-like block inside the body, preserving body semantics and
                // strict idempotence.
                if extract_expander_frontmatter(&normalized_body)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    Ok(format!("---\ntags: []\n---\n{normalized_body}"))
                } else {
                    Ok(normalized_body)
                }
            } else {
                store::format_document(&normalized_body, &metadata)
            }
        }
        None => normalize_body(&lf),
    }
}

/// Formats one saved prompt (when `name` is `Some`) or every prompt in the store in sorted order
/// (when `name` is `None`). When `check` is true, performs zero filesystem writes.
pub fn format_store(
    store: &PromptStore,
    name: Option<&str>,
    check: bool,
) -> Result<FmtReport, String> {
    struct PlannedFormat {
        name: String,
        bytes_before: usize,
        formatted: String,
        changed: bool,
    }

    let targets: Vec<(String, String)> = match name {
        Some(target) => vec![(target.to_string(), store.get(target)?)],
        None => {
            let entries = store.list_entries()?;
            let mut items = Vec::with_capacity(entries.len());
            for entry in entries {
                let raw = entry.content.ok_or_else(|| {
                    format!(
                        "prompt '{}' is corrupted (not valid UTF-8)",
                        entry.summary.name
                    )
                })?;
                items.push((entry.summary.name, raw));
            }
            items
        }
    };

    // Validate and compute every canonical output before mutating any files.
    let mut plans = Vec::with_capacity(targets.len());
    for (prompt_name, raw) in targets {
        let formatted = canonicalize_prompt(&raw)
            .map_err(|error| format!("could not format prompt '{prompt_name}': {error}"))?;
        let changed = raw != formatted;
        plans.push(PlannedFormat {
            name: prompt_name,
            bytes_before: raw.len(),
            formatted,
            changed,
        });
    }

    let mut results = Vec::with_capacity(plans.len());
    let mut changed_count = 0usize;
    for plan in plans {
        if plan.changed {
            changed_count += 1;
            if !check {
                store.set(&plan.name, &plan.formatted)?;
            }
        }
        results.push(FmtPromptResult {
            name: plan.name,
            changed: plan.changed,
            bytes_before: plan.bytes_before,
            bytes_after: plan.formatted.len(),
        });
    }

    let prompts_checked = results.len();
    let unchanged_count = prompts_checked.saturating_sub(changed_count);

    Ok(FmtReport {
        check,
        prompts_checked,
        changed_count,
        unchanged_count,
        all_formatted: changed_count == 0,
        prompts: results,
    })
}

/// Formats a deterministic human-readable formatting report for terminal output.
pub fn format_human(report: &FmtReport) -> String {
    let mut out = String::new();
    for item in &report.prompts {
        if item.changed {
            let verb = if report.check {
                "would format"
            } else {
                "formatted"
            };
            out.push_str(&format!(
                "  {verb}: {} ({}B -> {}B)\n",
                item.name, item.bytes_before, item.bytes_after
            ));
        }
    }

    if report.prompts_checked == 0 {
        out.push_str("No saved prompts to format.\n");
    } else if report.check {
        if report.all_formatted {
            out.push_str(&format!(
                "All {} prompt(s) are properly formatted.\n",
                report.prompts_checked
            ));
        } else {
            out.push_str(&format!(
                "Checked {} prompt(s): {} need formatting, {} already formatted.\n",
                report.prompts_checked, report.changed_count, report.unchanged_count
            ));
        }
    } else if report.changed_count == 0 {
        out.push_str(&format!(
            "All {} prompt(s) already formatted (0 changed).\n",
            report.prompts_checked
        ));
    } else {
        out.push_str(&format!(
            "Formatted {} of {} prompt(s) ({} unchanged).\n",
            report.changed_count, report.prompts_checked, report.unchanged_count
        ));
    }
    out
}

fn normalize_line_endings(raw: &str) -> String {
    if !raw.contains('\r') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

fn normalize_body(body: &str) -> Result<String, String> {
    let mut lines: Vec<&str> = body
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect();

    while lines.first().is_some_and(|line| line.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }

    if lines.is_empty() {
        return Err("prompt content cannot be empty".into());
    }

    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

/// Parses an LF-normalized Expander frontmatter block (`tags` / `description`), validating tags
/// and description while returning `Ok(None)` when the file has no Expander frontmatter.
fn extract_expander_frontmatter(lf: &str) -> Result<Option<(PromptMetadata, &str)>, String> {
    let Some(after_open) = lf.strip_prefix("---\n") else {
        return Ok(None);
    };

    let mut offset = 0usize;
    let mut close_range: Option<(usize, usize)> = None;
    for chunk in after_open.split_inclusive('\n') {
        let line = chunk.trim_end_matches('\n');
        if line == "---" {
            close_range = Some((offset, offset + chunk.len()));
            break;
        }
        offset += chunk.len();
    }
    let Some((header_end, body_start)) = close_range else {
        return Ok(None);
    };

    let header = &after_open[..header_end];
    let body = &after_open[body_start..];

    // Check whether this `--- ... ---` block is syntactic Expander metadata.
    let mut saw_known_key = false;
    let mut in_tags_block = false;
    for raw_line in header.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_tags_block && trimmed.starts_with('-') {
            continue;
        }
        in_tags_block = false;
        let Some((key, value)) = trimmed.split_once(':') else {
            return Ok(None);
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
            _ => return Ok(None),
        }
    }
    if !saw_known_key {
        return Ok(None);
    }

    // Parse tags and description from the recognized Expander frontmatter block.
    let mut raw_tags = Vec::new();
    let mut description: Option<String> = None;
    let mut in_tags_list = false;

    for raw_line in header.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_tags_list {
            if let Some(item) = trimmed.strip_prefix('-') {
                let value = unquote_frontmatter_value(item.trim());
                if !value.trim().is_empty() {
                    raw_tags.push(value);
                }
                continue;
            }
            in_tags_list = false;
        }

        let Some((key, raw_value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = raw_value.trim();
        match key {
            "tags" => {
                if value.is_empty() {
                    in_tags_list = true;
                } else if let Some(inner) =
                    value.strip_prefix('[').and_then(|v| v.strip_suffix(']'))
                {
                    for item in inner.split(',') {
                        let parsed = unquote_frontmatter_value(item.trim());
                        if !parsed.trim().is_empty() {
                            raw_tags.push(parsed);
                        }
                    }
                } else {
                    for item in value.split(',') {
                        let parsed = unquote_frontmatter_value(item.trim());
                        if !parsed.trim().is_empty() {
                            raw_tags.push(parsed);
                        }
                    }
                }
            }
            "description" => {
                let parsed = unquote_frontmatter_value(value);
                let trimmed_desc = parsed.trim();
                if !trimmed_desc.is_empty() {
                    description = Some(trimmed_desc.to_string());
                }
            }
            _ => {}
        }
    }

    let tags = store::normalize_tags(raw_tags)?;
    Ok(Some((PromptMetadata { tags, description }, body)))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static FMT_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestStore(PromptStore);

    impl TestStore {
        fn new() -> Self {
            let seq = FMT_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            Self(PromptStore::new(env::temp_dir().join(format!(
                "expander-mcp-fmt-test-{}-{seq}",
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
    fn canonicalizes_frontmatter_keys_tags_line_endings_and_trailing_whitespace() {
        let raw = "---\r\n\
tags:\r\n\
  - Security\r\n\
  - rust\r\n\
  - security\r\n\
description:   \"Strict: audit\"   \r\n\
---\r\n\
\r\n\
Review {{FILE}}   \t\r\n\
  - check {{FOCUS=safety}}  \r\n\
\r\n\
\t  indented line\t \r\n\
\r\n\r\n";

        let expected = "---\n\
description: \"Strict: audit\"\n\
tags: [rust, security]\n\
---\n\
Review {{FILE}}\n\
  - check {{FOCUS=safety}}\n\
\n\
\t  indented line\n";

        let formatted = canonicalize_prompt(raw).unwrap();
        assert_eq!(formatted, expected);

        // Strict idempotence: fmt(fmt(x)) == fmt(x).
        let second = canonicalize_prompt(&formatted).unwrap();
        assert_eq!(second, formatted);

        // Semantics preserved under store::parse_document.
        let doc = store::parse_document(&formatted);
        assert_eq!(doc.metadata.description.as_deref(), Some("Strict: audit"));
        assert_eq!(doc.metadata.tags, vec!["rust", "security"]);
        assert!(doc.body.contains("\t  indented line\n"));
    }

    #[test]
    fn drops_empty_frontmatter_and_preserves_nested_frontmatter_semantics() {
        let empty_fm = "---\ntags: []\ndescription:\n---\n\nPlain body   \r\n";
        let formatted = canonicalize_prompt(empty_fm).unwrap();
        assert_eq!(formatted, "Plain body\n");
        assert_eq!(canonicalize_prompt(&formatted).unwrap(), formatted);

        // Body that itself begins with a frontmatter block stays wrapped so semantics and
        // idempotence hold across repeated formatting passes.
        let nested = "---\ntags: []\n---\n---\ntags: [B, a]\n---\nInner body\n";
        let once = canonicalize_prompt(nested).unwrap();
        let twice = canonicalize_prompt(&once).unwrap();
        assert_eq!(once, twice);
        assert_eq!(
            store::parse_document(&once).body,
            "---\ntags: [B, a]\n---\nInner body\n"
        );
    }

    #[test]
    fn preserves_horizontal_rules_and_non_expander_headers_idempotently() {
        let hr = "---\nHorizontal rule body   \n---\nMore text  ";
        let formatted = canonicalize_prompt(hr).unwrap();
        assert_eq!(formatted, "---\nHorizontal rule body\n---\nMore text\n");
        assert_eq!(canonicalize_prompt(&formatted).unwrap(), formatted);

        let custom = "---\nauthor: alice\n---\nBody  \r\n";
        let formatted_custom = canonicalize_prompt(custom).unwrap();
        assert_eq!(formatted_custom, "---\nauthor: alice\n---\nBody\n");
        assert_eq!(
            canonicalize_prompt(&formatted_custom).unwrap(),
            formatted_custom
        );
    }

    #[test]
    fn rejects_invalid_tags_and_empty_bodies() {
        assert!(canonicalize_prompt("   \r\n\t  ").is_err());
        assert!(canonicalize_prompt("---\ntags: [rust]\n---\n   \n").is_err());
        assert!(canonicalize_prompt("---\ntags: [bad tag!]\n---\nBody\n").is_err());
    }

    #[test]
    fn format_store_supports_zero_write_check_mode_and_in_place_formatting() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set(
                "messy",
                "---\r\ntags: [Zebra, alpha, zebra]\r\ndescription: Clean me\r\n---\r\nBody  \r\n",
            )
            .unwrap();
        store.set("clean", "Already clean.\n").unwrap();

        let before_messy = store.get("messy").unwrap();
        let check_report = format_store(store, None, true).unwrap();
        assert!(check_report.check);
        assert_eq!(check_report.prompts_checked, 2);
        assert_eq!(check_report.changed_count, 1);
        assert_eq!(check_report.unchanged_count, 1);
        assert!(!check_report.all_formatted);
        // Zero-write guarantee in --check mode.
        assert_eq!(store.get("messy").unwrap(), before_messy);
        assert!(store.history("messy", None).unwrap().is_empty());

        let human_check = format_human(&check_report);
        assert!(human_check.contains("would format: messy"));
        assert!(!human_check.contains('\u{2014}'));

        // Format in place.
        let write_report = format_store(store, None, false).unwrap();
        assert!(!write_report.check);
        assert_eq!(write_report.changed_count, 1);
        assert_eq!(write_report.unchanged_count, 1);
        assert_eq!(
            store.get("messy").unwrap(),
            "---\ndescription: Clean me\ntags: [alpha, zebra]\n---\nBody\n"
        );
        // Unchanged prompt was not rewritten (no backup created).
        assert!(store.history("clean", None).unwrap().is_empty());
        // Formatted prompt preserved a backup of its previous text.
        assert_eq!(store.history("messy", None).unwrap().len(), 1);

        // Second check passes cleanly.
        let check_after = format_store(store, None, true).unwrap();
        assert!(check_after.all_formatted);
        assert_eq!(check_after.changed_count, 0);
    }
}
