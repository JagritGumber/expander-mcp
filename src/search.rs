use crate::store::{self, PromptEntry, PromptStore};
use serde::Serialize;

const SCORE_EXACT_NAME: u32 = 1000;
const SCORE_PREFIX_NAME: u32 = 600;
const SCORE_EXACT_TAG: u32 = 400;
const SCORE_NAME_CONTAINS: u32 = 300;
const SCORE_TAG_CONTAINS: u32 = 200;
const SCORE_DESCRIPTION: u32 = 150;
const SCORE_BODY_BASE: u32 = 100;
const SCORE_BODY_EXTRA_PER_HIT: u32 = 10;
const MAX_BODY_EXTRA_HITS: usize = 4;
const SCORE_PHRASE_BONUS: u32 = 180;
const MAX_SNIPPET_CHARS: usize = 120;

#[derive(Debug, Clone, Default)]
pub struct SearchOptions<'a> {
    pub query: &'a str,
    pub tags: &'a [String],
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    pub name: String,
    pub score: u32,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub matched_fields: Vec<&'static str>,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchReport {
    pub query: String,
    pub total: usize,
    pub results: Vec<SearchHit>,
}

/// Performs deterministic ranked search across saved prompts, scoring exact name,
/// prefix name, tag, description, and body matches with snippet extraction and
/// lexicographical tie-breaking by prompt name.
pub fn search_prompts(
    store: &PromptStore,
    options: &SearchOptions<'_>,
) -> Result<SearchReport, String> {
    let trimmed = options.query.trim();
    if trimmed.is_empty() {
        return Err("search query cannot be empty".into());
    }
    if options.limit == Some(0) {
        return Err("limit must be at least 1".into());
    }
    let required_tags = store::normalize_tags(options.tags)?;
    let query_lower = trimmed.to_lowercase();
    let tokens: Vec<&str> = query_lower.split_whitespace().collect();

    let mut results = Vec::new();
    for entry in store.list_entries()? {
        if !required_tags.is_empty()
            && !required_tags
                .iter()
                .all(|tag| entry.summary.tags.binary_search(tag).is_ok())
        {
            continue;
        }
        if let Some(hit) = score_entry(&entry, &query_lower, &tokens) {
            results.push(hit);
        }
    }

    results.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.name.cmp(&right.name))
    });

    let total = results.len();
    if let Some(limit) = options.limit {
        results.truncate(limit);
    }

    Ok(SearchReport {
        query: trimmed.to_string(),
        total,
        results,
    })
}

/// Formats a deterministic human-readable ranked search report for terminal output.
pub fn format_human(report: &SearchReport) -> String {
    if report.results.is_empty() {
        return format!("No prompts matched {:?}.\n", report.query);
    }
    let mut out = String::new();
    for (idx, hit) in report.results.iter().enumerate() {
        let rank = idx + 1;
        let tags_part = if hit.tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", hit.tags.join(", "))
        };
        out.push_str(&format!(
            "{rank}. {} (score {}, matched: {}){tags_part}\n",
            hit.name,
            hit.score,
            hit.matched_fields.join(", ")
        ));
        if !hit.snippet.is_empty() {
            out.push_str(&format!("   {}\n", hit.snippet));
        }
    }
    if report.total > report.results.len() {
        out.push_str(&format!(
            "Showing {} of {} matching prompt(s).\n",
            report.results.len(),
            report.total
        ));
    }
    out
}

fn score_entry(entry: &PromptEntry, query_lower: &str, tokens: &[&str]) -> Option<SearchHit> {
    let name_lower = entry.summary.name.to_lowercase();
    let desc_lower = entry.summary.description.to_lowercase();
    let body_raw = entry
        .body
        .as_deref()
        .or(entry.content.as_deref())
        .unwrap_or_default();
    let body_lower = body_raw.to_lowercase();

    let mut score = 0u32;
    let mut fields: Vec<&'static str> = Vec::new();
    let mut body_matched = false;
    let mut desc_matched = false;

    if tokens.len() <= 1 {
        let needle = tokens.first().copied().unwrap_or(query_lower);
        let token_score = score_single_token(
            needle,
            &name_lower,
            &entry.summary.tags,
            &desc_lower,
            &body_lower,
            &mut fields,
            &mut desc_matched,
            &mut body_matched,
        );
        if token_score == 0 {
            return None;
        }
        score = token_score;
    } else {
        // Multi-token query: every token must match at least one field.
        for &tok in tokens {
            let token_score = score_single_token(
                tok,
                &name_lower,
                &entry.summary.tags,
                &desc_lower,
                &body_lower,
                &mut fields,
                &mut desc_matched,
                &mut body_matched,
            );
            if token_score == 0 {
                return None;
            }
            score = score.saturating_add(token_score);
        }

        // Exact phrase bonuses for multi-token queries.
        if name_lower == query_lower {
            score = score.saturating_add(SCORE_EXACT_NAME);
            push_unique(&mut fields, "exact_name");
        } else if name_lower.starts_with(query_lower) {
            score = score.saturating_add(SCORE_PREFIX_NAME);
            push_unique(&mut fields, "prefix_name");
        } else if name_lower.contains(query_lower)
            || desc_lower.contains(query_lower)
            || body_lower.contains(query_lower)
        {
            score = score.saturating_add(SCORE_PHRASE_BONUS);
        }
    }

    let snippet = build_snippet(
        body_raw,
        &entry.summary.description,
        query_lower,
        tokens,
        body_matched,
        desc_matched,
    );

    Some(SearchHit {
        name: entry.summary.name.clone(),
        score,
        description: entry.summary.description.clone(),
        tags: entry.summary.tags.clone(),
        matched_fields: fields,
        snippet,
    })
}

#[allow(clippy::too_many_arguments)]
fn score_single_token(
    needle: &str,
    name_lower: &str,
    tags: &[String],
    desc_lower: &str,
    body_lower: &str,
    fields: &mut Vec<&'static str>,
    desc_matched: &mut bool,
    body_matched: &mut bool,
) -> u32 {
    let mut score = 0u32;

    if name_lower == needle {
        score = score.saturating_add(SCORE_EXACT_NAME);
        push_unique(fields, "exact_name");
    } else if name_lower.starts_with(needle) {
        score = score.saturating_add(SCORE_PREFIX_NAME);
        push_unique(fields, "prefix_name");
    } else if name_lower.contains(needle) {
        score = score.saturating_add(SCORE_NAME_CONTAINS);
        push_unique(fields, "name");
    }

    if tags.iter().any(|tag| tag == needle) {
        score = score.saturating_add(SCORE_EXACT_TAG);
        push_unique(fields, "tag");
    } else if tags.iter().any(|tag| tag.contains(needle)) {
        score = score.saturating_add(SCORE_TAG_CONTAINS);
        push_unique(fields, "tag");
    }

    if desc_lower.contains(needle) {
        score = score.saturating_add(SCORE_DESCRIPTION);
        *desc_matched = true;
        push_unique(fields, "description");
    }

    let body_hits = count_non_overlapping(body_lower, needle);
    if body_hits > 0 {
        let extra = body_hits.saturating_sub(1).min(MAX_BODY_EXTRA_HITS) as u32;
        score = score.saturating_add(SCORE_BODY_BASE + extra * SCORE_BODY_EXTRA_PER_HIT);
        *body_matched = true;
        push_unique(fields, "body");
    }

    score
}

fn push_unique(fields: &mut Vec<&'static str>, field: &'static str) {
    if !fields.contains(&field) {
        fields.push(field);
    }
}

fn count_non_overlapping(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    haystack.matches(needle).count()
}

fn build_snippet(
    body: &str,
    description: &str,
    query_lower: &str,
    tokens: &[&str],
    body_matched: bool,
    desc_matched: bool,
) -> String {
    if body_matched {
        if let Some(snippet) = extract_snippet_from_text(body, query_lower, tokens) {
            return snippet;
        }
    }
    if desc_matched {
        if let Some(snippet) = extract_snippet_from_text(description, query_lower, tokens) {
            return snippet;
        }
    }
    let fallback_source = if !body.trim().is_empty() {
        body
    } else {
        description
    };
    truncate_collapsed(fallback_source, MAX_SNIPPET_CHARS)
}

fn extract_snippet_from_text(text: &str, query_lower: &str, tokens: &[&str]) -> Option<String> {
    let collapsed = collapse_whitespace(text);
    if collapsed.is_empty() {
        return None;
    }
    let chars: Vec<char> = collapsed.chars().collect();

    let match_span = find_case_insensitive_char_span(&chars, query_lower).or_else(|| {
        tokens
            .iter()
            .filter_map(|tok| find_case_insensitive_char_span(&chars, tok))
            .min_by_key(|&(start, _)| start)
    })?;

    let (match_start, match_end) = match_span;
    if chars.len() <= MAX_SNIPPET_CHARS {
        return Some(collapsed);
    }

    let match_len = match_end.saturating_sub(match_start);
    let context = MAX_SNIPPET_CHARS.saturating_sub(match_len) / 2;
    let mut win_start = match_start.saturating_sub(context);
    let mut win_end = (win_start + MAX_SNIPPET_CHARS).min(chars.len());
    if win_end - win_start < MAX_SNIPPET_CHARS {
        win_start = win_end.saturating_sub(MAX_SNIPPET_CHARS);
    }

    // Snap left edge forward to a word boundary when trimming mid-word (if room permits).
    if win_start > 0 && win_start < match_start {
        if let Some(space_rel) = chars[win_start..match_start].iter().position(|&c| c == ' ') {
            if win_start + space_rel < match_start {
                win_start += space_rel + 1;
            }
        }
    }
    // Snap right edge backward to a word boundary when trimming mid-word.
    if win_end < chars.len() && win_end > match_end {
        if let Some(space_rel) = chars[match_end..win_end].iter().rposition(|&c| c == ' ') {
            if match_end + space_rel > match_end {
                win_end = match_end + space_rel;
            }
        }
    }

    let mut out = String::new();
    if win_start > 0 {
        out.push_str("...");
    }
    for &ch in &chars[win_start..win_end] {
        out.push(ch);
    }
    if win_end < chars.len() {
        out.push_str("...");
    }
    Some(out)
}

/// UTF-8-safe case-insensitive search returning `(start_char_idx, end_char_idx)` in `chars`.
fn find_case_insensitive_char_span(chars: &[char], needle_lower: &str) -> Option<(usize, usize)> {
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    if needle_chars.is_empty() || chars.is_empty() {
        return None;
    }

    // Build flattened lowercased char stream mapping each lowercased char back to its source index.
    let mut lowered: Vec<(char, usize)> = Vec::with_capacity(chars.len());
    for (src_idx, &ch) in chars.iter().enumerate() {
        for lc in ch.to_lowercase() {
            lowered.push((lc, src_idx));
        }
    }

    if needle_chars.len() > lowered.len() {
        return None;
    }

    for start in 0..=lowered.len() - needle_chars.len() {
        if lowered[start..start + needle_chars.len()]
            .iter()
            .zip(&needle_chars)
            .all(|(&(a, _), &b)| a == b)
        {
            let src_start = lowered[start].1;
            let src_end = lowered[start + needle_chars.len() - 1].1 + 1;
            return Some((src_start, src_end));
        }
    }
    None
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(512));
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn truncate_collapsed(text: &str, max_chars: usize) -> String {
    let collapsed = collapse_whitespace(text);
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() <= max_chars {
        return collapsed;
    }
    let mut cut = max_chars;
    if let Some(space_pos) = chars[..cut].iter().rposition(|&c| c == ' ') {
        if space_pos >= max_chars / 2 {
            cut = space_pos;
        }
    }
    let mut out: String = chars[..cut].iter().collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::PromptMetadata;
    use std::env;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEARCH_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestStore(PromptStore);

    impl TestStore {
        fn new() -> Self {
            let seq = SEARCH_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            Self(PromptStore::new(env::temp_dir().join(format!(
                "expander-mcp-search-test-{}-{seq}",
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
    fn ranks_exact_name_prefix_tag_and_body_with_deterministic_tie_breaking() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set("security", "General checklist for engineering teams.")
            .unwrap();
        store
            .set(
                "security-audit",
                "Walk through authentication and authorization boundaries.",
            )
            .unwrap();
        store
            .set_with_metadata(
                "code-review",
                "Check edge cases and error handling.",
                &PromptMetadata {
                    tags: vec!["security".into(), "rust".into()],
                    description: Some("Rust review guide".into()),
                },
                None,
            )
            .unwrap();
        store
            .set(
                "api-security-notes",
                "Review REST endpoints and rate limits.",
            )
            .unwrap();
        store
            .set(
                "zeta-body",
                "Always verify security assumptions in parsers.",
            )
            .unwrap();
        store
            .set(
                "alpha-body",
                "Always verify security assumptions in parsers.",
            )
            .unwrap();

        let report = search_prompts(
            store,
            &SearchOptions {
                query: "security",
                tags: &[],
                limit: None,
            },
        )
        .unwrap();

        let names: Vec<&str> = report.results.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "security",           // exact_name (1000)
                "security-audit",     // prefix_name (600)
                "code-review",        // exact tag (400)
                "api-security-notes", // name contains (300)
                "alpha-body",         // body + desc tie, 'alpha-body' < 'zeta-body'
                "zeta-body",          // body + desc tie
            ]
        );
        assert!(report.results[0].score > report.results[1].score);
        assert!(report.results[1].score > report.results[2].score);
        assert!(report.results[2].score > report.results[3].score);
        assert!(report.results[3].score > report.results[4].score);
        assert_eq!(report.results[4].score, report.results[5].score);
        assert_eq!(report.results[0].matched_fields, vec!["exact_name"]);
        assert_eq!(report.results[1].matched_fields, vec!["prefix_name"]);
        assert_eq!(report.results[2].matched_fields, vec!["tag"]);
        assert!(report.results[4].matched_fields.contains(&"body"));
    }

    #[test]
    fn extracts_utf8_safe_snippets_supports_tag_filters_limits_and_multi_token_queries() {
        let test = TestStore::new();
        let store = &test.0;

        let long_body = format!(
            "{} İstanbul 🦀 critical memory safety audit for unsafe Rust blocks {}",
            "prefix context words ".repeat(12),
            "trailing notes ".repeat(12)
        );
        store
            .set_with_metadata(
                "unsafe-audit",
                &long_body,
                &PromptMetadata {
                    tags: vec!["rust".into(), "audit".into()],
                    description: Some("Unsafe Rust checklist".into()),
                },
                None,
            )
            .unwrap();
        store
            .set_with_metadata(
                "other-audit",
                "Check memory safety in C++ bindings.",
                &PromptMetadata {
                    tags: vec!["cpp".into(), "audit".into()],
                    description: Some("C++ checklist".into()),
                },
                None,
            )
            .unwrap();

        let filtered = search_prompts(
            store,
            &SearchOptions {
                query: "memory safety",
                tags: &["rust".to_string()],
                limit: Some(1),
            },
        )
        .unwrap();
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.results.len(), 1);
        assert_eq!(filtered.results[0].name, "unsafe-audit");
        assert!(filtered.results[0].snippet.contains("memory safety"));
        assert!(filtered.results[0].snippet.starts_with("..."));
        assert!(filtered.results[0].snippet.ends_with("..."));

        let human = format_human(&filtered);
        assert!(human.contains("1. unsafe-audit"));
        assert!(human.contains("memory safety"));

        // Validation errors.
        assert!(
            search_prompts(
                store,
                &SearchOptions {
                    query: "   ",
                    tags: &[],
                    limit: None
                }
            )
            .is_err()
        );
        assert!(
            search_prompts(
                store,
                &SearchOptions {
                    query: "memory",
                    tags: &[],
                    limit: Some(0)
                }
            )
            .is_err()
        );
    }
}
