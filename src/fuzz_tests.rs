use crate::bundle::{ConflictMode, export_bundle, import_bundle};
use crate::completions::{self, Shell};
use crate::diff::{self, DiffOp};
use crate::fmt;
use crate::graph;
use crate::inspect;
use crate::lint::{self, LintSeverity};
use crate::mcp;
use crate::search::{self, SearchOptions};
use crate::stats;
use crate::store::{self, PromptMetadata, PromptStore};
use crate::template::{self, IncludeError, VarSource};
use crate::validate::{self, ParamType, ValidateOptions, ValidationSeverity};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};

/// Deterministic SplitMix64 PRNG using only std, keeping Cargo.lock minimal.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }

    fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        &slice[self.range(slice.len())]
    }
}

const TEMPLATE_ATOMS: &[&str] = &[
    "{{",
    "}}",
    "{",
    "}",
    ":",
    "=",
    "?",
    "$",
    "$0",
    "$1",
    "$2",
    "$9",
    "$10",
    "$100",
    "$ARGUMENTS",
    "$ARGUMENTS_EXTRA",
    "{{args}}",
    "{{FILE}}",
    "{{FILE?}}",
    "{{FILE=src/main.rs}}",
    "{{FILE=a=b: hint text}}",
    "{{FOCUS: security or perf}}",
    "{{EMPTY=}}",
    "{{env|staging}}",
    "{{url|http://localhost:8080}}",
    "{{opt|}}",
    "{{pat|a|b}}",
    "\\{{FILE}}",
    "\\{{env|staging}}",
    "\\\\{{env|staging}}",
    "\\$1",
    "\\$ARGUMENTS",
    "{{123|bad}}",
    "{{args|bad}}",
    "{{> shared}}",
    "\\{{> shared}}",
    "\\\\{{> shared}}",
    "{{> }}",
    "{{> ../bad}}",
    "{{lower}}",
    "{{ spaced }}",
    "{{#each items}}",
    " ",
    "\t",
    "\n",
    "\r\n",
    "\"",
    "'",
    "\\",
    "é",
    "Ω",
    "漢字",
    "🦀",
    "e\u{0301}",
    "\u{200D}",
    "\u{00A0}",
    "\u{3000}",
    "A_1",
    "B2",
];

const ARG_ATOMS: &[&str] = &[
    " ",
    "\t",
    "\u{00A0}",
    "\u{3000}",
    "\"",
    "'",
    "\\",
    "\\\"",
    "\\\\",
    "\\'",
    "=",
    "FILE=",
    "FOCUS=",
    "A_1=",
    "lower=",
    "bad-key=",
    "alpha",
    "don't",
    "src/my file.rs",
    "{{OTHER}}",
    "$1",
    "$ARGUMENTS",
    "{{args}}",
    "émoji🦀",
    "漢字",
    "a\"b'c",
    "",
];

fn random_prompt(rng: &mut Rng, max_atoms: usize) -> String {
    let count = rng.range(max_atoms) + 1;
    let mut out = String::new();
    for _ in 0..count {
        out.push_str(rng.pick(TEMPLATE_ATOMS));
    }
    out
}

fn random_args(rng: &mut Rng, max_atoms: usize) -> String {
    let count = rng.range(max_atoms);
    let mut out = String::new();
    for _ in 0..count {
        out.push_str(rng.pick(ARG_ATOMS));
    }
    out
}

#[test]
fn fuzz_template_parsing_escaping_utf8_and_single_pass_invariants() {
    let mut rng = Rng::new(0x5eed_cafe_1234_5678);

    for _ in 0..2_500 {
        let prompt = random_prompt(&mut rng, 28);
        let args = random_args(&mut rng, 20);

        let blanks = template::placeholders(&prompt);
        let _positional = template::positional(&prompt);
        let _issues = template::validate_template(&prompt);
        let expansion = template::expand(&prompt, &args);

        // Invariant 1: Placeholder names are unique.
        let mut known_names = HashSet::new();
        for blank in &blanks {
            assert!(
                known_names.insert(blank.name.as_str()),
                "duplicate placeholder '{}' in prompt: {:?}",
                blank.name,
                prompt
            );
        }

        // Invariant 2: Every unresolved blank belongs to placeholders, has no duplicates,
        // and has no default value.
        let mut seen_unresolved = HashSet::new();
        for item in &expansion.unresolved {
            assert!(
                known_names.contains(item.name.as_str()),
                "unresolved '{}' not in placeholders for prompt: {:?}",
                item.name,
                prompt
            );
            assert!(
                seen_unresolved.insert(item.name.as_str()),
                "duplicate unresolved '{}' for prompt: {:?}",
                item.name,
                prompt
            );
            assert!(
                item.default.is_none(),
                "placeholder '{}' with default should never be unresolved",
                item.name
            );
        }

        // Invariant 3: Supplying all placeholders via named map leaves zero unresolved blanks,
        // and substituted sentinel tokens are never re-expanded.
        let sentinel = "{{FILE}} $1 $ARGUMENTS {{args}} 🦀";
        let named: HashMap<String, String> = blanks
            .iter()
            .map(|blank| (blank.name.clone(), sentinel.to_string()))
            .collect();
        let filled = template::expand_with(&prompt, "", &named);
        assert!(
            filled.unresolved.is_empty(),
            "expected all blanks resolved for prompt: {:?}",
            prompt
        );
    }
}

#[test]
fn fuzz_nested_quotes_escapes_and_utf8_boundaries() {
    let mut rng = Rng::new(0xdead_beef_9876_5432);

    // Exhaustive structured quote/escape edge cases.
    let cases = [
        (r#"KEY="a \"b\" \\ c""#, "KEY", r#"a "b" \ c"#),
        (r#"KEY='a "b" \ c'"#, "KEY", r#"a "b" \ c"#),
        (r#"KEY="🦀 \"漢字\" é""#, "KEY", r#"🦀 "漢字" é"#),
        (r#"KEY="""#, "KEY", ""),
        (r#"KEY=''"#, "KEY", ""),
        (r#"KEY="\\""#, "KEY", r"\"),
        (r#"KEY="a\"b""#, "KEY", r#"a"b"#),
        (r#"KEY="spaces   inside""#, "KEY", "spaces   inside"),
    ];
    for (arg_str, key, expected) in cases {
        let prompt = format!("val={{{{{key}}}}}");
        let expanded = template::expand(&prompt, arg_str);
        assert_eq!(
            expanded.text,
            format!("val={expected}"),
            "arg_str={arg_str}"
        );
        assert!(expanded.unresolved.is_empty());
    }

    // Randomized nested quote / escape / UTF-8 stress corpus.
    let quote_parts = [
        "\"", "'", "\\", "\\\"", "\\\\", " ", "\t", "\u{3000}", "A=", "B=", "🦀", "é", "漢字", "x",
        "don't",
    ];
    for _ in 0..1_500 {
        let len = rng.range(24) + 1;
        let mut arg_str = String::new();
        for _ in 0..len {
            arg_str.push_str(rng.pick(&quote_parts));
        }
        let expanded = template::expand("A={{A?}} B={{B?}} P1=$1 P2=$2 RAW={{args}}", &arg_str);
        assert!(expanded.text.contains(&format!("RAW={arg_str}")));
    }

    // Multi-byte UTF-8 boundary slicing stress: place multi-byte chars around every syntax token.
    let multi = ["é", "Ω", "漢字", "🦀", "e\u{0301}", "\u{200D}"];
    let markers = [
        "{{NAME}}",
        "{{NAME?}}",
        "{{NAME=é🦀: hint 漢字}}",
        "$1",
        "$9",
        "$10",
        "$ARGUMENTS",
        "{{args}}",
        "{{",
        "}}",
    ];
    for left in multi {
        for right in multi {
            for marker in markers {
                let prompt = format!("{left}{marker}{right}");
                let _ = template::placeholders(&prompt);
                let _ = template::positional(&prompt);
                let out = template::expand(&prompt, "é🦀 NAME=\"漢字 \\\"🦀\\\"\"");
                assert!(out.text.starts_with(left));
                assert!(out.text.ends_with(right));
            }
        }
    }
}

static FUZZ_STORE_COUNTER: AtomicU64 = AtomicU64::new(0);

struct FuzzStore(PromptStore);

impl FuzzStore {
    fn new() -> Self {
        let seq = FUZZ_STORE_COUNTER.fetch_add(1, Ordering::Relaxed);
        Self(PromptStore::new(env::temp_dir().join(format!(
            "expander-mcp-fuzz-store-{}-{seq}",
            std::process::id()
        ))))
    }
}

impl Drop for FuzzStore {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.root());
    }
}

#[test]
fn fuzz_jsonrpc_framing_and_malformed_input_recovery() {
    let store = FuzzStore::new();
    let mut rng = Rng::new(0x1337_babe_0000_c0de);

    let malformed_pool = [
        "{",
        "}",
        "{{{",
        "[]",
        "null",
        "true",
        "42",
        "\"just a string\"",
        "{\"jsonrpc\":\"2.0\"",
        "{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"ping\"}",
        "{\"jsonrpc\":\"2.0\",\"id\":true,\"method\":\"ping\"}",
        "{\"jsonrpc\":\"2.0\",\"id\":[],\"method\":\"ping\"}",
        "{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"ping\"}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"\"}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":123}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":[]}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":\"bad\"}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"unknown/method\"}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"set_prompt\",\"arguments\":\"nope\"}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"prompt_history\",\"arguments\":{\"name\":\"x\",\"limit\":0}}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompts/list\",\"params\":{\"cursor\":\"../evil\"}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompts/list\",\"params\":{\"limit\":-5}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompts/list\",\"params\":{\"tags\":\"bad\"}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompts/list\",\"params\":{\"tag\":\"bad tag\"}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"prompt_diff\",\"arguments\":{\"name\":\"probe\",\"context\":-1}}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"prompt_diff\",\"arguments\":{\"name\":\"probe\",\"revision\":\"../evil\"}}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"rename_prompt\",\"arguments\":{\"from\":\"probe\",\"to\":\"dest\",\"overwrite\":\"yes\"}}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"copy_prompt\",\"arguments\":{\"from\":\"probe\",\"to\":\"../bad\"}}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"prompt_inspect\",\"arguments\":{\"name\":123}}}",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompts/get\",\"params\":{\"name\":\"missing\",\"arguments\":{\"A\":123}}}",
        "not json 🦀 漢字 \t \u{0000}",
        "   ",
        "",
    ];

    let mut stream = String::new();
    let mut expected_valid_ids = Vec::new();
    let mut next_valid_id = 10_000_i64;

    // Seed one saved prompt with a backup revision and tags so reads, diffs, and tag filters work.
    stream.push_str(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"set_prompt\",\"arguments\":{\"name\":\"probe\",\"prompt\":\"Check {{ITEM}} v1 🦀\",\"tags\":[\"rust\",\"fuzz\"]}}}\n",
    );
    expected_valid_ids.push(1);
    stream.push_str(
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"set_prompt\",\"arguments\":{\"name\":\"probe\",\"prompt\":\"Check {{ITEM}} {{env|prod}} 🦀\",\"tags\":[\"rust\",\"fuzz\"]}}}\n",
    );
    expected_valid_ids.push(2);

    for step in 0..800 {
        let mode = rng.range(10);
        if mode < 6 {
            // Malformed line from pool or randomly mutated JSON snippet.
            let sample = *rng.pick(&malformed_pool);
            stream.push_str(sample);
            if rng.range(2) == 0 {
                stream.push_str("\r\n");
            } else {
                stream.push('\n');
            }
        } else if mode < 8 {
            // Randomly truncated or corrupted JSON object.
            let base = "{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"tools/call\",\"params\":{\"name\":\"list_prompts\",\"arguments\":{\"prefix\":\"p\",\"limit\":2}}}";
            let cut = rng.range(base.len());
            stream.push_str(&base[..cut]);
            stream.push('\n');
        } else if mode == 8 {
            // Valid notification (must produce no output line).
            stream.push_str("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n");
        } else {
            // Valid interleaved request to prove recovery after arbitrary garbage.
            let id = next_valid_id;
            next_valid_id += 1;
            expected_valid_ids.push(id);
            let req = match step % 5 {
                0 => json!({"jsonrpc":"2.0","id":id,"method":"ping"}),
                1 => {
                    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"expand_prompt","arguments":{"name":"probe","arguments":"ITEM=ok"}}})
                }
                2 => {
                    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"prompt_diff","arguments":{"name":"probe"}}})
                }
                3 => {
                    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"prompt_inspect","arguments":{"name":"probe"}}})
                }
                _ => {
                    json!({"jsonrpc":"2.0","id":id,"method":"prompts/list","params":{"tag":"rust","limit":5}})
                }
            };
            stream.push_str(&req.to_string());
            stream.push('\n');
        }
    }

    // Final health check after the entire storm.
    let final_id = next_valid_id;
    expected_valid_ids.push(final_id);
    stream.push_str(&format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{final_id},\"method\":\"ping\"}}\n"
    ));

    let mut output = Vec::new();
    mcp::serve_io(&store.0, Cursor::new(stream.as_bytes()), &mut output).unwrap();
    let output_str = String::from_utf8(output).unwrap();

    let mut seen_valid_results = HashSet::new();
    for line in output_str.lines() {
        let parsed: Value = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("invalid JSON response line '{line}': {err}"));
        assert_eq!(parsed["jsonrpc"], "2.0");
        let has_result = parsed.get("result").is_some();
        let has_error = parsed.get("error").is_some();
        assert_ne!(
            has_result, has_error,
            "response must have exactly one of result or error: {parsed}"
        );
        if has_error {
            assert!(parsed["error"]["code"].is_i64());
            assert!(parsed["error"]["message"].is_string());
        }
        if let Some(id) = parsed["id"].as_i64() {
            if has_result {
                seen_valid_results.insert(id);
            }
        }
    }

    for id in expected_valid_ids {
        assert!(
            seen_valid_results.contains(&id),
            "valid request id {id} did not succeed after malformed frames"
        );
    }
}

#[test]
fn fuzz_bundle_roundtrip_and_malformed_bundle_safety() {
    let source = FuzzStore::new();
    let target = FuzzStore::new();
    let mut rng = Rng::new(0xfeed_face_4242_1111);

    let mut expected = HashMap::new();
    for idx in 0..40 {
        let name = format!("p-{idx:02}");
        let mut content = random_prompt(&mut rng, 18);
        content.push_str(" non-empty");
        source.0.set(&name, &content).unwrap();
        expected.insert(name, content);
    }

    let exported = export_bundle(&source.0, None, None, &[]).unwrap();
    let raw = serde_json::to_string(&exported).unwrap();
    let report = import_bundle(&target.0, &raw, ConflictMode::Fail, false).unwrap();
    assert_eq!(report.imported, 40);

    for (name, content) in &expected {
        let actual = target.0.get(name).unwrap();
        assert_eq!(&actual, content);
        assert_eq!(store::version(&actual), store::version(content));
    }

    // Feed 200 fuzzed/corrupted JSON strings into import_bundle and ensure target store is untouched.
    for _ in 0..200 {
        let mut cut = rng.range(raw.len());
        while !raw.is_char_boundary(cut) {
            cut -= 1;
        }
        let mutated = format!("{}garbage🦀", &raw[..cut]);
        assert!(import_bundle(&target.0, &mutated, ConflictMode::Overwrite, false).is_err());
    }
    assert_eq!(target.0.list().unwrap().len(), 40);
    for (name, content) in &expected {
        assert_eq!(&target.0.get(name).unwrap(), content);
    }
}

#[test]
fn fuzz_frontmatter_tags_metadata_roundtrip() {
    let mut rng = Rng::new(0x1234_abcd_5678_ef90);
    let tag_pool = [
        "rust",
        "RUST",
        "Security",
        "code-review",
        "team/backend",
        "team/infra",
        "v2_beta",
        "0day",
        "ops",
        "docs",
        "perf",
        "qa",
    ];
    let desc_pool = [
        None,
        Some("Simple summary"),
        Some("Summary: with colon and #hash"),
        Some("Quotes \"double\" and 'single' 🦀"),
        Some("- leading dash summary"),
        Some("[bracketed] summary"),
    ];
    let body_prefixes = [
        "",
        "---\nHorizontal rule first\n---\n",
        "\n\nLeading newlines\n",
        "Check {{file|src/main.rs}} and \\{{escaped}}.\n",
    ];

    for _ in 0..400 {
        let tag_count = rng.range(7);
        let mut tags = Vec::with_capacity(tag_count);
        for _ in 0..tag_count {
            tags.push((*rng.pick(&tag_pool)).to_string());
        }
        let description = (*rng.pick(&desc_pool)).map(str::to_string);
        let mut body = (*rng.pick(&body_prefixes)).to_string();
        body.push_str(&random_prompt(&mut rng, 10));
        body.push_str(" body-end");

        let meta = PromptMetadata {
            tags: tags.clone(),
            description: description.clone(),
        };
        let formatted = store::format_document(&body, &meta).unwrap();
        let parsed = store::parse_document(&formatted);

        let expected_tags = store::normalize_tags(&tags).unwrap();
        assert_eq!(
            parsed.body, body,
            "body mismatch for formatted={formatted:?}"
        );
        assert_eq!(parsed.metadata.tags, expected_tags);
        assert_eq!(parsed.metadata.description, description);

        // Re-formatting parsed output is idempotent.
        let reformatted = store::format_document(&parsed.body, &parsed.metadata).unwrap();
        assert_eq!(reformatted, formatted);
    }
}

#[test]
fn fuzz_diff_myers_reconstruction_and_symmetry_invariants() {
    let mut rng = Rng::new(0xcafe_babe_7777_3333);
    let line_vocab = [
        "alpha",
        "beta",
        "gamma",
        "delta",
        "Review {{file|src/lib.rs}}",
        "🦀 rust line",
        "漢字 line",
        "",
        "  indented line",
        "--- separator",
        "+++ header-like",
        "@@ fake hunk @@",
    ];

    for _ in 0..600 {
        let len_a = rng.range(36);
        let len_b = rng.range(36);
        let mut a_lines = Vec::with_capacity(len_a);
        for _ in 0..len_a {
            a_lines.push(*rng.pick(&line_vocab));
        }
        let mut b_lines = Vec::with_capacity(len_b);
        for _ in 0..len_b {
            b_lines.push(*rng.pick(&line_vocab));
        }

        // Invariant 1: Diff edit script reconstructs both old and new line sequences exactly.
        let ops = diff::diff_lines(&a_lines, &b_lines);
        let reconstructed_a: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                DiffOp::Equal(l) | DiffOp::Delete(l) => Some(*l),
                DiffOp::Insert(_) => None,
            })
            .collect();
        let reconstructed_b: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                DiffOp::Equal(l) | DiffOp::Insert(l) => Some(*l),
                DiffOp::Delete(_) => None,
            })
            .collect();
        assert_eq!(reconstructed_a, a_lines);
        assert_eq!(reconstructed_b, b_lines);

        // Invariant 2: Forward and reverse unified diffs have symmetric stats and valid hunk headers.
        let text_a = a_lines.join("\n");
        let text_b = b_lines.join("\n");
        let ctx = rng.range(5);
        let forward = diff::unified_diff("old", &text_a, "new", &text_b, ctx);
        let reverse = diff::unified_diff("new", &text_b, "old", &text_a, ctx);

        assert_eq!(forward.identical, text_a == text_b);
        assert_eq!(reverse.identical, text_a == text_b);
        assert_eq!(forward.stats.additions, reverse.stats.deletions);
        assert_eq!(forward.stats.deletions, reverse.stats.additions);
        assert_eq!(forward.stats.unchanged, reverse.stats.unchanged);

        if forward.identical {
            assert!(forward.unified.is_empty());
        } else {
            assert!(forward.unified.starts_with("--- old\n+++ new\n"));
            // Verify every hunk header's line counts match the lines in that hunk.
            let lines: Vec<&str> = forward.unified.lines().collect();
            let mut idx = 2;
            while idx < lines.len() {
                let header = lines[idx];
                assert!(header.starts_with("@@ -"), "unexpected header: {header}");
                let inner = header
                    .strip_prefix("@@ ")
                    .and_then(|s| s.strip_suffix(" @@"))
                    .unwrap();
                let (old_part, new_part) = inner.split_once(' ').unwrap();
                let expected_old: usize = old_part.split_once(',').unwrap().1.parse().unwrap();
                let expected_new: usize = new_part.split_once(',').unwrap().1.parse().unwrap();
                idx += 1;
                let mut seen_old = 0usize;
                let mut seen_new = 0usize;
                while idx < lines.len() && !lines[idx].starts_with("@@ ") {
                    let line = lines[idx];
                    if line.starts_with(' ') {
                        seen_old += 1;
                        seen_new += 1;
                    } else if line.starts_with('-') {
                        seen_old += 1;
                    } else if line.starts_with('+') {
                        seen_new += 1;
                    } else if !line.starts_with('\\') {
                        panic!("unexpected unified diff line: {line}");
                    }
                    idx += 1;
                }
                assert_eq!(seen_old, expected_old, "hunk old count mismatch: {header}");
                assert_eq!(seen_new, expected_new, "hunk new count mismatch: {header}");
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphExpectation {
    Cycle,
    MaxDepth,
    Ok,
}

fn oracle_graph_outcome(
    edges: &[Vec<usize>],
    node: usize,
    depth: usize,
    max_depth: usize,
    stack: &mut Vec<usize>,
) -> GraphExpectation {
    for &next in &edges[node] {
        if stack.contains(&next) {
            return GraphExpectation::Cycle;
        }
        if depth >= max_depth {
            return GraphExpectation::MaxDepth;
        }
        stack.push(next);
        let outcome = oracle_graph_outcome(edges, next, depth + 1, max_depth, stack);
        stack.pop();
        if outcome != GraphExpectation::Ok {
            return outcome;
        }
    }
    GraphExpectation::Ok
}

#[test]
fn fuzz_prompt_include_graphs_cycles_depth_and_single_pass_invariants() {
    let mut rng = Rng::new(0x4a5b_6c7d_8e9f_0123);
    let node_names = ["n0", "n1", "n2", "n3", "n4", "n5", "n6"];

    for _ in 0..500 {
        let count = rng.range(5) + 2; // 2..=6 nodes
        let max_depth = rng.range(4) + 1; // 1..=4
        let mut edges = vec![Vec::new(); count];
        let mut bodies: HashMap<String, String> = HashMap::new();

        for (idx, edge_list) in edges.iter_mut().enumerate() {
            let out_degree = rng.range(3); // 0..=2 outgoing includes
            let mut body = format!("[{idx}:{{{{ARG|ok}}}}]");
            for _ in 0..out_degree {
                let target = rng.range(count);
                edge_list.push(target);
                body.push_str(&format!("{{{{> {}}}}}", node_names[target]));
            }
            if rng.range(3) == 0 {
                // Escaped include must never affect graph reachability or cycles.
                body.push_str(&format!(r"\{{{{> {}}}}}", node_names[idx]));
            }
            bodies.insert(node_names[idx].to_string(), body);
        }

        let mut stack = vec![0usize];
        let expected = oracle_graph_outcome(&edges, 0, 0, max_depth, &mut stack);
        let loader = |name: &str| {
            bodies
                .get(name)
                .cloned()
                .ok_or_else(|| format!("missing '{name}'"))
        };

        let result = template::expand_with_includes(
            Some(node_names[0]),
            &bodies[node_names[0]],
            "",
            &HashMap::from([("ARG".to_string(), "{{> n0}}".to_string())]),
            max_depth,
            loader,
        );

        match (expected, result) {
            (GraphExpectation::Cycle, Err(IncludeError::Cycle { chain })) => {
                assert_eq!(chain.first().map(String::as_str), Some("n0"));
                let repeated = chain.last().unwrap();
                assert!(chain[..chain.len() - 1].iter().any(|item| item == repeated));
            }
            (
                GraphExpectation::MaxDepth,
                Err(IncludeError::MaxDepthExceeded { max_depth: d, .. }),
            ) => {
                assert_eq!(d, max_depth);
            }
            (GraphExpectation::Ok, Ok(expansion)) => {
                assert!(expansion.unresolved.is_empty());
                assert!(expansion.text.contains("{{> n0}}"));
            }
            (exp, got) => {
                panic!(
                    "graph mismatch: expected {exp:?}, got {got:?} for edges={edges:?}, max_depth={max_depth}"
                );
            }
        }
    }
}

#[test]
fn fuzz_rename_copy_and_inspect_state_machine_invariants() {
    let store = FuzzStore::new();
    let mut rng = Rng::new(0x900d_f00d_cafe_4321);
    let names = ["alpha", "beta", "gamma", "delta", "epsilon"];
    let tag_sets: &[&[&str]] = &[&[], &["rust"], &["rust", "security"], &["ops", "docs"]];
    let body_templates = [
        "Check {{FILE}} and $1.",
        "Deploy {{env|staging}} with {{FOCUS=safety}} ($1 $2).",
        "Compose {{> alpha}} with {{NOTES?}} and $ARGUMENTS.",
        "Plain prompt body without variables.",
    ];

    let mut oracle: HashMap<String, String> = HashMap::new();

    for step in 0..300 {
        let op = rng.range(6);
        let src = (*rng.pick(&names)).to_string();
        let dst = (*rng.pick(&names)).to_string();

        match op {
            0 | 1 => {
                // Save with optional tags/description.
                let tags: Vec<String> = rng
                    .pick(tag_sets)
                    .iter()
                    .map(|t| (*t).to_string())
                    .collect();
                let body = format!("{} (step {step})", rng.pick(&body_templates));
                let meta = PromptMetadata {
                    tags,
                    description: if step % 3 == 0 {
                        Some(format!("Summary {step}"))
                    } else {
                        None
                    },
                };
                let formatted = store::format_document(&body, &meta).unwrap();
                store.0.set_with_metadata(&src, &body, &meta, None).unwrap();
                oracle.insert(src, formatted);
            }
            2 => {
                // Copy with random force flag.
                let force = rng.range(2) == 0;
                let res = store.0.copy(&src, &dst, force);
                if src == dst || !oracle.contains_key(&src) || (!force && oracle.contains_key(&dst))
                {
                    assert!(res.is_err(), "expected copy({src}, {dst}, {force}) to fail");
                } else {
                    let outcome = res.unwrap();
                    assert_eq!(outcome.overwritten, oracle.contains_key(&dst));
                    let content = oracle[&src].clone();
                    oracle.insert(dst.clone(), content);
                }
            }
            3 => {
                // Rename with random force flag.
                let force = rng.range(2) == 0;
                let res = store.0.rename(&src, &dst, force);
                if src == dst || !oracle.contains_key(&src) || (!force && oracle.contains_key(&dst))
                {
                    assert!(
                        res.is_err(),
                        "expected rename({src}, {dst}, {force}) to fail"
                    );
                } else {
                    let outcome = res.unwrap();
                    assert_eq!(outcome.overwritten, oracle.contains_key(&dst));
                    let content = oracle.remove(&src).unwrap();
                    oracle.insert(dst.clone(), content);
                }
            }
            4 => {
                // Delete existing or missing prompt.
                let res = store.0.delete(&src);
                if oracle.remove(&src).is_some() {
                    assert!(res.is_ok());
                } else {
                    assert!(res.is_err());
                }
            }
            _ => {
                // Inspect every live prompt and verify exact structural invariants.
                for (name, expected_raw) in &oracle {
                    let actual_raw = store.0.get(name).unwrap();
                    assert_eq!(&actual_raw, expected_raw);
                    let report = inspect::inspect_prompt(&store.0, name).unwrap();
                    let parsed = store::parse_document(expected_raw);
                    assert_eq!(report.name, *name);
                    assert_eq!(report.version, store::version(expected_raw));
                    assert_eq!(report.tags, parsed.metadata.tags);
                    assert_eq!(report.description, parsed.metadata.description);
                    assert_eq!(
                        report.backup_history_count,
                        store.0.history(name, None).unwrap().len()
                    );
                    assert!(report.positional_arg_count <= 9);
                    let expected_defaults: BTreeMap<String, String> = report
                        .named_variables
                        .iter()
                        .filter_map(|v| v.default.as_ref().map(|d| (v.name.clone(), d.clone())))
                        .collect();
                    assert_eq!(report.defaults, expected_defaults);
                }
            }
        }
    }

    // Final exact equivalence check between store and oracle.
    let listed: HashSet<String> = store
        .0
        .list()
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    let expected_names: HashSet<String> = oracle.keys().cloned().collect();
    assert_eq!(listed, expected_names);
}

#[test]
fn fuzz_completions_shell_parser_and_determinism() {
    let mut rng = Rng::new(0x0102_0304_0506_0708);
    let fragments = [
        "bash", "zsh", "fish", "sh", " ", "\t", "-", "🦀", "BASH", "x", "",
    ];

    for _ in 0..300 {
        let len = rng.range(4) + 1;
        let mut raw = String::new();
        for _ in 0..len {
            raw.push_str(rng.pick(&fragments));
        }
        let expected_ok = matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "bash" | "zsh" | "fish"
        );
        assert_eq!(Shell::parse(&raw).is_ok(), expected_ok, "raw={raw:?}");
    }

    for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
        let script = completions::generate(shell);
        assert_eq!(script, completions::generate(shell));
        assert!(!script.contains('\u{2014}'));
    }
}

#[test]
fn fuzz_prompt_linter_invariants() {
    let mut rng = Rng::new(0x5A17_11A7_C0DE_0005);

    // 1. Arbitrary fuzz templates and malformed frontmatter never panic and are deterministic.
    let frontmatter_atoms = [
        "---\n",
        "tags: [rust, RUST, ]\n",
        "tags: []\n",
        "tags:\n  - alpha\n  - \n  - ALPHA\n",
        "tags: [bad tag!]\n",
        "description: Demo\n",
        "",
    ];
    for iter in 0..40 {
        let store = FuzzStore::new();
        for p in 0..4 {
            let name = format!("p{p}");
            let mut body = String::new();
            if rng.range(2) == 0 {
                body.push_str(rng.pick(&frontmatter_atoms));
                body.push_str(rng.pick(&frontmatter_atoms));
                body.push_str("---\n");
            }
            body.push_str(&random_prompt(&mut rng, 14));
            if rng.range(3) == 0 {
                let target = format!("p{}", rng.range(6));
                body.push_str(&format!(" {{{{> {target}}}}}"));
            }
            if body.trim().is_empty() {
                body.push_str("ok");
            }
            store.0.set(&name, &body).unwrap();
        }
        let first = lint::lint_store(&store.0, None).unwrap();
        let second = lint::lint_store(&store.0, None).unwrap();
        assert_eq!(first, second, "non-deterministic lint on iter {iter}");
        assert_eq!(
            first.summary.errors,
            first
                .diagnostics
                .iter()
                .filter(|d| d.severity == LintSeverity::Error)
                .count()
        );
        assert_eq!(
            first.summary.warnings,
            first
                .diagnostics
                .iter()
                .filter(|d| d.severity == LintSeverity::Warning)
                .count()
        );
        assert_eq!(first.summary.passed, first.summary.errors == 0);
        let _ = lint::format_human(&first);
    }

    // 2. Targeted structural invariants across generated graphs.
    for iter in 0..30 {
        let store = FuzzStore::new();
        let hops = 2 + rng.range(3);
        for i in 0..hops {
            let next = (i + 1) % hops;
            store
                .0
                .set(&format!("c{i}"), &format!("Hop {i} {{{{> c{next}}}}}"))
                .unwrap();
        }
        store
            .0
            .set(
                "dangling",
                &format!("Missing {{{{> nope-{iter}}}}} and {{{{env|a}}}} {{{{env|b}}}}"),
            )
            .unwrap();
        store
            .0
            .set(
                "dup-tag",
                "---\ntags: [cli, CLI, ]\n---\nValid body {{FILE}}.",
            )
            .unwrap();

        let report = lint::lint_store(&store.0, None).unwrap();
        assert!(!report.summary.passed);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.prompt == "c0" && d.code == "include_cycle"),
            "iter {iter} missed cycle"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.prompt == "dangling" && d.code == "dangling_include"),
            "iter {iter} missed dangling include"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.prompt == "dangling" && d.code == "unused_default_override"),
            "iter {iter} missed unused default override"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.prompt == "dup-tag" && d.code == "duplicate_tag")
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.prompt == "dup-tag" && d.code == "empty_tag")
        );
    }
}

#[test]
fn fuzz_render_trace_parity_and_stats_invariants() {
    let mut rng = Rng::new(0x74AC_E000_55AA_1234);

    for iter in 0..80 {
        let store = FuzzStore::new();
        let node_count = 3 + rng.range(4);
        // Acyclic DAG: node i can only include node j where j > i.
        for i in (0..node_count).rev() {
            let mut body = random_prompt(&mut rng, 10);
            // Strip any malformed/random `{{> ...}}` so we test valid include DAGs cleanly.
            body = body.replace("{{>", "\\{{>");
            for j in (i + 1)..node_count {
                if rng.range(3) == 0 {
                    body.push_str(&format!("\n{{{{> n{j}}}}}"));
                }
            }
            if body.trim().is_empty() {
                body.push_str("body");
            }
            store.0.set(&format!("n{i}"), &body).unwrap();
        }

        let arguments = random_args(&mut rng, 8);
        let mut named = HashMap::new();
        if rng.range(2) == 0 {
            named.insert("FILE".to_string(), "src/main.rs".to_string());
        }
        if rng.range(2) == 0 {
            named.insert("env".to_string(), "prod".to_string());
        }

        let plain = store.0.expand_prompt("n0", &arguments, &named);
        let traced = store.0.render_traced("n0", &arguments, &named);
        match (plain, traced) {
            (Ok(exp), Ok(trace)) => {
                assert_eq!(trace.rendered, exp.text, "rendered mismatch on iter {iter}");
                assert_eq!(
                    trace.unresolved, exp.unresolved,
                    "unresolved mismatch on iter {iter}"
                );
                assert_eq!(trace.stats.bytes, trace.rendered.len());
                assert_eq!(trace.stats.chars, trace.rendered.chars().count());
                assert_eq!(trace.stats.lines, trace.rendered.lines().count());
                assert_eq!(trace.stats.include_count, trace.include_chain.len());
                let expected_max_depth = trace
                    .include_chain
                    .iter()
                    .map(|s| s.depth)
                    .max()
                    .unwrap_or(0);
                assert_eq!(trace.stats.max_include_depth, expected_max_depth);

                let default_vars_from_named: Vec<(&str, &str, usize)> = trace
                    .resolved_named
                    .iter()
                    .filter(|v| v.source == VarSource::Default)
                    .map(|v| (v.name.as_str(), v.value.as_str(), v.occurrences))
                    .collect();
                let defaults_used: Vec<(&str, &str, usize)> = trace
                    .defaults_used
                    .iter()
                    .map(|d| (d.name.as_str(), d.value.as_str(), d.occurrences))
                    .collect();
                assert_eq!(defaults_used, default_vars_from_named);

                let second = store.0.render_traced("n0", &arguments, &named).unwrap();
                assert_eq!(trace, second, "non-deterministic trace on iter {iter}");
                let _ = template::format_render_trace_human(&trace);
            }
            (Err(_), Err(_)) => {}
            (p, t) => panic!("parity mismatch on iter {iter}: plain={p:?}, traced={t:?}"),
        }
    }
}

#[test]
fn fuzz_ranked_search_determinism_utf8_and_ranking_invariants() {
    let mut rng = Rng::new(0x5EA8_C400_DEAD_BEEF);
    let words = [
        "rust",
        "security",
        "audit",
        "parser",
        "async",
        "İstanbul",
        "straße",
        "漢字",
        "🦀",
        "performance",
        "review",
        "cli",
    ];
    let tag_pool = ["rust", "security", "audit", "cli", "docs", "perf"];

    let store = FuzzStore::new();
    for i in 0..24 {
        let name = format!("{}-{i:02}", rng.pick(&words[..5]));
        let mut tags = Vec::new();
        for _ in 0..(rng.range(3)) {
            tags.push((*rng.pick(&tag_pool)).to_string());
        }
        let body_len = 6 + rng.range(30);
        let mut body = String::new();
        for k in 0..body_len {
            if k > 0 {
                body.push(if k % 9 == 0 { '\n' } else { ' ' });
            }
            body.push_str(rng.pick(&words));
        }
        let meta = PromptMetadata {
            tags,
            description: Some(format!("Summary {} {}", rng.pick(&words), i)),
        };
        store
            .0
            .set_with_metadata(&name, &body, &meta, None)
            .unwrap();
    }

    for iter in 0..120 {
        let q_len = 1 + rng.range(3);
        let mut query = String::new();
        for k in 0..q_len {
            if k > 0 {
                query.push(' ');
            }
            query.push_str(rng.pick(&words));
        }
        let limit = if rng.range(2) == 0 {
            Some(1 + rng.range(10))
        } else {
            None
        };
        let filter_tags: Vec<String> = if rng.range(3) == 0 {
            vec![(*rng.pick(&tag_pool)).to_string()]
        } else {
            Vec::new()
        };

        let opts = SearchOptions {
            query: &query,
            tags: &filter_tags,
            limit,
        };
        let first = search::search_prompts(&store.0, &opts).unwrap();
        let second = search::search_prompts(&store.0, &opts).unwrap();
        assert_eq!(first, second, "non-deterministic search on iter {iter}");
        assert!(first.total >= first.results.len());
        if let Some(lim) = limit {
            assert!(first.results.len() <= lim);
        }

        // Strict ordering: score DESC, name ASC.
        for pair in first.results.windows(2) {
            let left = &pair[0];
            let right = &pair[1];
            assert!(
                left.score > right.score || (left.score == right.score && left.name < right.name),
                "ordering violated on iter {iter}: {left:?} before {right:?}"
            );
        }
        let _ = search::format_human(&first);
    }

    // Controlled ranking hierarchy check across 25 random keywords.
    for iter in 0..25 {
        let s = FuzzStore::new();
        let kw = format!("tok{iter}");
        s.0.set(&kw, "Unrelated plain body.").unwrap();
        s.0.set(&format!("{kw}-suffix"), "Unrelated plain body.")
            .unwrap();
        s.0.set_with_metadata(
            "tagged-entry",
            "Unrelated plain body.",
            &PromptMetadata {
                tags: vec![kw.clone()],
                description: Some("Unrelated summary".into()),
            },
            None,
        )
        .unwrap();
        s.0.set("body-entry", &format!("Mentions {kw} in body text."))
            .unwrap();

        let report = search::search_prompts(
            &s.0,
            &SearchOptions {
                query: &kw,
                tags: &[],
                limit: None,
            },
        )
        .unwrap();
        let ordered: Vec<&str> = report.results.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            ordered,
            vec![
                kw.as_str(),
                &format!("{kw}-suffix"),
                "tagged-entry",
                "body-entry",
            ]
        );
    }
}

#[test]
fn fuzz_backup_pruning_state_machine_invariants() {
    let mut rng = Rng::new(0xBACE_0099_1234_5678);
    let store = FuzzStore::new();
    let names = ["p-alpha", "p-beta", "p-gamma", "p-delta"];
    let mut active_oracle: BTreeMap<String, String> = BTreeMap::new();

    for step in 0..160 {
        let name = *rng.pick(&names);
        match rng.range(10) {
            0..=4 => {
                // Save / update a prompt (generating a backup when replacing an existing prompt).
                let content = format!("Prompt {name} step {step} payload {}", rng.next_u64());
                store.0.set(name, &content).unwrap();
                active_oracle.insert(name.to_string(), content);
            }
            5 => {
                // Delete a prompt if active (preserving backup snapshot).
                let res = store.0.delete(name);
                if active_oracle.remove(name).is_some() {
                    assert!(res.is_ok());
                } else {
                    assert!(res.is_err());
                }
            }
            6 => {
                // Restore latest revision if history exists.
                let hist = store.0.history(name, None).unwrap();
                let res = store.0.restore_checked(name, None, None);
                if hist.is_empty() {
                    assert!(res.is_err());
                } else {
                    assert!(res.is_ok());
                    let restored = store.0.get(name).unwrap();
                    active_oracle.insert(name.to_string(), restored);
                }
            }
            _ => {
                // Always reject keep == 0 without mutating anything.
                assert!(store.0.prune_backups(None, 0, false).is_err());

                let keep = 1 + rng.range(5);
                let target = if rng.range(2) == 0 { Some(name) } else { None };

                // Snapshot history before prune.
                let before_hist: BTreeMap<&str, Vec<_>> = names
                    .iter()
                    .map(|&n| (n, store.0.history(n, None).unwrap()))
                    .collect();

                // Dry run must leave every active prompt and every history snapshot untouched.
                let dry = store.0.prune_backups(target, keep, true).unwrap();
                assert!(dry.dry_run);
                for &n in &names {
                    assert_eq!(store.0.history(n, None).unwrap(), before_hist[n]);
                }

                // Real prune must match dry-run plan exactly.
                let applied = store.0.prune_backups(target, keep, false).unwrap();
                assert!(!applied.dry_run);
                assert_eq!(applied.total_pruned, dry.total_pruned);
                assert_eq!(applied.total_kept, dry.total_kept);
                assert_eq!(applied.reclaimed_bytes, dry.reclaimed_bytes);
                assert_eq!(applied.prompts, dry.prompts);

                // Every pruned prompt retains its exact newest `min(before, keep)` history entries
                // (counting `.history` revisions; note legacy `.bak` is only inserted if absent from history).
                for entry in &applied.prompts {
                    assert!(entry.kept <= keep);
                    assert_eq!(entry.kept + entry.pruned, entry.total_before);
                    if entry.total_before > 0 {
                        assert!(entry.kept >= 1);
                    }
                    let after = store.0.history(&entry.name, None).unwrap();
                    assert_eq!(after.len(), entry.kept);
                    assert_eq!(after, before_hist[entry.name.as_str()][..entry.kept]);
                }

                // Active prompts must NEVER be altered or deleted by pruning.
                for (active_name, expected_body) in &active_oracle {
                    assert_eq!(&store.0.get(active_name).unwrap(), expected_body);
                }
            }
        }
    }
}

#[test]
fn fuzz_include_graph_cycles_diamonds_and_reverse_dependents() {
    let mut rng = Rng::new(0x68A9_F001_2026_0001);

    // Part 1: Deterministic multi-layer diamond DAGs must never falsely report cycles
    // and must always yield a valid dependency-first topological order.
    for layers in 2..=6 {
        let store = FuzzStore::new();
        store.0.set("sink", "Sink node.").unwrap();
        let mut prev_layer = vec!["sink".to_string()];
        for layer in 0..layers {
            let left = format!("l{layer}-a");
            let right = format!("l{layer}-b");
            let body: String = prev_layer
                .iter()
                .map(|target| format!("{{{{> {target}}}}}"))
                .collect::<Vec<_>>()
                .join(" ");
            store
                .0
                .set(&left, &format!("Left {layer}: {body}"))
                .unwrap();
            store
                .0
                .set(&right, &format!("Right {layer}: {body}"))
                .unwrap();
            prev_layer = vec![left, right];
        }
        let root_body: String = prev_layer
            .iter()
            .map(|target| format!("{{{{> {target}}}}}"))
            .collect::<Vec<_>>()
            .join(" ");
        store.0.set("root", &format!("Root: {root_body}")).unwrap();

        let report = graph::analyze_graph(&store.0, None).unwrap();
        assert!(!report.has_cycles, "diamond DAG falsely reported a cycle");
        assert!(report.cycles.is_empty());
        assert_eq!(report.unreferenced, vec!["root".to_string()]);
        assert_eq!(report.topological_order.len(), report.nodes.len());

        let pos: HashMap<&str, usize> = report
            .topological_order
            .iter()
            .enumerate()
            .map(|(idx, n)| (n.as_str(), idx))
            .collect();
        for edge in &report.edges {
            assert!(!edge.missing);
            assert!(
                pos[edge.to.as_str()] < pos[edge.from.as_str()],
                "topological violation: {} -> {}",
                edge.from,
                edge.to
            );
        }

        let stats_report = stats::collect_stats(&store.0).unwrap();
        assert_eq!(stats_report.max_include_depth, layers + 1);
        assert!(!stats_report.has_include_cycles);
    }

    // Part 2: Randomized directed graphs (DAGs, self-loops, multi-hop cycles, missing targets).
    let node_pool = ["n0", "n1", "n2", "n3", "n4", "n5", "n6", "n7"];
    let missing_pool = ["ghost-a", "ghost-b"];

    for trial in 0..60 {
        let store = FuzzStore::new();
        let node_count = 2 + rng.range(node_pool.len() - 1);
        let active_nodes = &node_pool[..node_count];
        let allow_cycles = trial % 2 == 1;

        let mut oracle_edges: BTreeSet<(String, String, bool)> = BTreeSet::new();
        for (i, &from) in active_nodes.iter().enumerate() {
            let mut parts = vec![format!("Prompt {from}")];
            for (j, &to) in active_nodes.iter().enumerate() {
                if !allow_cycles && j >= i {
                    continue;
                }
                if rng.range(10) < 3 {
                    parts.push(format!("{{{{> {to}}}}}"));
                    oracle_edges.insert((from.to_string(), to.to_string(), false));
                }
            }
            if rng.range(5) == 0 {
                let ghost = *rng.pick(&missing_pool);
                parts.push(format!("{{{{> {ghost}}}}}"));
                oracle_edges.insert((from.to_string(), ghost.to_string(), true));
            }
            // Add escaped include that must never appear as an edge.
            if rng.range(3) == 0 {
                parts.push(r"\{{> escaped-ghost}}".to_string());
            }
            store.0.set(from, &parts.join(" ")).unwrap();
        }

        let first = graph::analyze_graph(&store.0, None).unwrap();
        let second = graph::analyze_graph(&store.0, None).unwrap();
        assert_eq!(first, second, "graph analysis must be deterministic");

        // Exact edge set parity.
        let reported_edges: BTreeSet<(String, String, bool)> = first
            .edges
            .iter()
            .map(|e| (e.from.clone(), e.to.clone(), e.missing))
            .collect();
        assert_eq!(reported_edges, oracle_edges);

        // Reverse-dependent symmetry and unreferenced exactness.
        for &node in active_nodes {
            let expected_callers: Vec<String> = oracle_edges
                .iter()
                .filter(|(_, to, missing)| !missing && to == node)
                .map(|(from, _, _)| from.clone())
                .collect();
            assert_eq!(
                first
                    .reverse_dependents
                    .get(node)
                    .cloned()
                    .unwrap_or_default(),
                expected_callers
            );
            assert_eq!(
                first.unreferenced.iter().any(|u| u == node),
                expected_callers.is_empty()
            );
        }

        // Cycle soundness and topological order soundness.
        if first.has_cycles {
            assert!(!first.cycles.is_empty());
            assert!(first.topological_order.is_empty());
            for cycle in &first.cycles {
                assert!(cycle.len() >= 2);
                assert_eq!(cycle.first(), cycle.last());
                let min_node = cycle.iter().min().unwrap();
                assert_eq!(
                    cycle.first().unwrap(),
                    min_node,
                    "cycle not canonicalized to minimum node: {cycle:?}"
                );
                let interior: HashSet<&String> = cycle[..cycle.len() - 1].iter().collect();
                assert_eq!(
                    interior.len(),
                    cycle.len() - 1,
                    "cycle is not elementary: {cycle:?}"
                );
                for pair in cycle.windows(2) {
                    assert!(
                        oracle_edges.contains(&(pair[0].clone(), pair[1].clone(), false)),
                        "cycle edge {} -> {} missing from graph",
                        pair[0],
                        pair[1]
                    );
                }
            }
        } else {
            assert!(first.cycles.is_empty());
            assert_eq!(first.topological_order.len(), active_nodes.len());
            let pos: HashMap<&str, usize> = first
                .topological_order
                .iter()
                .enumerate()
                .map(|(idx, n)| (n.as_str(), idx))
                .collect();
            for (from, to, missing) in &oracle_edges {
                if !missing {
                    assert!(pos[to.as_str()] < pos[from.as_str()]);
                }
            }
        }

        // Focused query agrees with full-store reverse dependents.
        let focus = *rng.pick(active_nodes);
        let focused = graph::analyze_graph(&store.0, Some(focus)).unwrap();
        assert_eq!(focused.focus.as_deref(), Some(focus));
        assert_eq!(
            focused.reverse_dependents.get(focus),
            first.reverse_dependents.get(focus)
        );
        assert!(focused.transitive_dependents.is_some());
    }
}

#[test]
fn fuzz_fmt_idempotence_and_body_semantics_invariants() {
    let mut rng = Rng::new(0xF007_1DE0_9988_7766);

    let tag_pool = [
        "Rust",
        "rust",
        "SECURITY",
        "security",
        "ops/prod",
        "code_review",
        "alpha-1",
        "beta",
        "zeta",
    ];
    let desc_pool = [
        "Simple description",
        "Strict: review #1",
        "  Leading and trailing spaces  ",
        "- dash prefixed",
        "[bracketed] note",
        "Unicode café 🦀",
        "",
    ];
    let body_lines_pool = [
        "Review {{FILE}} carefully.",
        "  - indented {{FOCUS=security}} item",
        "\t\ttabbed code {{env|staging}}",
        r"Escaped \{{FILE}} and \\{{> shared}}",
        "Include {{> base-rules}} here.",
        "---",
        "Positional $1 and $ARGUMENTS",
        "Unicode Ω 漢字 🦀 line",
        "",
    ];
    let line_endings = ["\n", "\r\n", "\r"];
    let trailing_ws = ["", " ", "   ", "\t", " \t "];

    for _ in 0..220 {
        let eol = *rng.pick(&line_endings);
        let mut raw = String::new();

        let header_kind = rng.range(6);
        let mut expected_tags: Vec<String> = Vec::new();
        let mut expected_desc: Option<String> = None;

        match header_kind {
            0..=3 => {
                // Expander frontmatter in varied key order and tag formatting styles.
                raw.push_str("---");
                raw.push_str(eol);
                let tags_first = rng.range(2) == 0;
                let tag_count = rng.range(5);
                let mut chosen_tags: Vec<&str> = Vec::new();
                for _ in 0..tag_count {
                    chosen_tags.push(*rng.pick(&tag_pool));
                }
                let desc = *rng.pick(&desc_pool);
                if !desc.trim().is_empty() {
                    expected_desc = Some(desc.trim().to_string());
                }
                for &t in &chosen_tags {
                    expected_tags.push(store::normalize_tag(t).unwrap());
                }
                expected_tags.sort();
                expected_tags.dedup();

                let write_tags = |out: &mut String, style: usize| {
                    if chosen_tags.is_empty() {
                        out.push_str("tags: []");
                        out.push_str(eol);
                        return;
                    }
                    match style {
                        0 => {
                            out.push_str("tags: [");
                            out.push_str(&chosen_tags.join(", "));
                            out.push(']');
                            out.push_str(eol);
                        }
                        1 => {
                            out.push_str("tags:");
                            out.push_str(eol);
                            for t in &chosen_tags {
                                out.push_str("  - ");
                                out.push_str(t);
                                out.push_str(eol);
                            }
                        }
                        _ => {
                            out.push_str("tags: ");
                            out.push_str(&chosen_tags.join(", "));
                            out.push_str(eol);
                        }
                    }
                };
                let write_desc = |out: &mut String| {
                    out.push_str("description: ");
                    out.push_str(&serde_json::to_string(desc).unwrap());
                    out.push_str(eol);
                };

                let tag_style = rng.range(3);
                if tags_first {
                    write_tags(&mut raw, tag_style);
                    if rng.range(2) == 0 {
                        write_desc(&mut raw);
                    } else {
                        expected_desc = None;
                    }
                } else {
                    write_desc(&mut raw);
                    if rng.range(2) == 0 {
                        write_tags(&mut raw, tag_style);
                    } else {
                        expected_tags.clear();
                    }
                }
                raw.push_str("---");
                raw.push_str(eol);
            }
            4 => {
                // Non-Expander horizontal rule or unknown frontmatter key.
                raw.push_str("---");
                raw.push_str(eol);
                raw.push_str("author: someone");
                raw.push_str(eol);
                raw.push_str("---");
                raw.push_str(eol);
            }
            _ => {
                // Plain Markdown with optional leading blank lines.
                for _ in 0..rng.range(3) {
                    raw.push_str(rng.pick(&trailing_ws));
                    raw.push_str(eol);
                }
            }
        }

        // Body lines (guarantee at least one non-empty line).
        let line_count = 1 + rng.range(6);
        let mut has_non_empty = false;
        for _ in 0..line_count {
            let line = *rng.pick(&body_lines_pool);
            if !line.trim().is_empty() {
                has_non_empty = true;
            }
            raw.push_str(line);
            raw.push_str(rng.pick(&trailing_ws));
            raw.push_str(eol);
        }
        if !has_non_empty {
            raw.push_str("Anchor {{TARGET}}");
            raw.push_str(rng.pick(&trailing_ws));
            raw.push_str(eol);
        }

        let once = fmt::canonicalize_prompt(&raw).unwrap_or_else(|err| {
            panic!("canonicalize_prompt failed on valid prompt:\n{raw:?}\nerr: {err}")
        });
        let twice = fmt::canonicalize_prompt(&once).unwrap();

        // Strict idempotence: fmt(fmt(x)) == fmt(x).
        assert_eq!(once, twice, "formatter not idempotent on:\n{raw:?}");

        // Canonical line endings and whitespace invariants.
        assert!(!once.contains('\r'), "CR remained in formatted output");
        assert!(once.ends_with('\n'), "missing trailing LF");
        assert!(
            !once.ends_with("\n\n"),
            "extra trailing blank line in output"
        );
        for line in once.lines() {
            assert!(
                !line.ends_with(' ') && !line.ends_with('\t'),
                "trailing whitespace remained on line: {line:?}"
            );
        }

        // Semantic preservation: placeholders, includes, and metadata survive intact.
        let before_doc = store::parse_document(&raw);
        let after_doc = store::parse_document(&once);
        if header_kind <= 3 {
            assert_eq!(after_doc.metadata.tags, expected_tags);
            assert_eq!(after_doc.metadata.description, expected_desc);
            assert_eq!(
                template::placeholders(&after_doc.body),
                template::placeholders(&before_doc.body)
            );
            assert_eq!(
                template::includes(&after_doc.body),
                template::includes(&before_doc.body)
            );
        }
    }

    // Verify store-level --check zero-write and idempotent formatting roundtrip.
    let store = FuzzStore::new();
    store
        .0
        .set(
            "dirty",
            "---\r\ntags: [B, a, b]\r\ndescription: Demo\r\n---\r\nLine 1  \r\n\r\n",
        )
        .unwrap();
    let raw_before = store.0.get("dirty").unwrap();
    let check1 = fmt::format_store(&store.0, None, true).unwrap();
    assert!(!check1.all_formatted);
    assert_eq!(store.0.get("dirty").unwrap(), raw_before);

    let applied = fmt::format_store(&store.0, None, false).unwrap();
    assert_eq!(applied.changed_count, 1);
    let check2 = fmt::format_store(&store.0, None, true).unwrap();
    assert!(check2.all_formatted);
    assert_eq!(check2.changed_count, 0);
}

#[test]
fn fuzz_validate_argument_edge_cases_and_type_constraints() {
    let mut rng = Rng::new(0xFA11_DA7E_4242_1337);

    let type_specs = [
        "string",
        "non_empty",
        "int",
        "uint",
        "positive_int",
        "float",
        "bool",
        "json",
        "url",
        "enum(dev,staging,prod)",
    ];
    let sample_values = [
        "",
        "   ",
        "0",
        "-42",
        "7",
        "3.14",
        "NaN",
        "true",
        "FALSE",
        "yes",
        "maybe",
        "dev",
        "prod",
        "qa",
        "https://example.com/path",
        "http://localhost:8080",
        "ftp://invalid",
        "{\"k\":1}",
        "{broken",
        "hello world",
        "🦀",
    ];

    // Part 1: Verify ParamType::parse and Display roundtrip determinism.
    for spec in type_specs {
        let parsed = ParamType::parse(spec).unwrap();
        let reparsed = ParamType::parse(&parsed.to_string()).unwrap();
        assert_eq!(parsed, reparsed);
    }

    // Part 2: Randomized prompt templates, arguments, named maps, and explicit types.
    for trial in 0..120 {
        let store = FuzzStore::new();
        let has_missing_include = rng.range(5) == 0;
        let has_valid_include = rng.range(3) == 0;
        if has_valid_include {
            store.0.set("inc-frag", "Frag {{INC_REQ}}").unwrap();
        }

        let mut body = String::from(
            "Task {{REQ_A}} {{OPT_B?}} {{DEF_C=dev: enum(dev,staging,prod)}} {{lower_var}}",
        );
        if rng.range(2) == 0 {
            body.push_str(" pos=$1");
        }
        if rng.range(3) == 0 {
            body.push_str(" all=$ARGUMENTS");
        }
        if has_valid_include {
            body.push_str(" {{> inc-frag}}");
        }
        if has_missing_include {
            body.push_str(" {{> missing-target}}");
        }
        store.0.set("target", &body).unwrap();

        let mut arg_tokens: Vec<String> = Vec::new();
        let mut named: HashMap<String, String> = HashMap::new();
        let mut types: BTreeMap<String, String> = BTreeMap::new();

        if rng.range(3) != 0 {
            arg_tokens.push("pos_val".to_string());
        }
        if rng.range(3) == 0 {
            arg_tokens.push("extra_pos".to_string());
        }
        if rng.range(3) != 0 {
            let v = *rng.pick(&sample_values);
            named.insert("REQ_A".to_string(), v.to_string());
        }
        if has_valid_include && rng.range(2) == 0 {
            named.insert(
                "INC_REQ".to_string(),
                (*rng.pick(&sample_values)).to_string(),
            );
        }
        if rng.range(2) == 0 {
            named.insert("OPT_B".to_string(), (*rng.pick(&sample_values)).to_string());
        }
        if rng.range(2) == 0 {
            named.insert("DEF_C".to_string(), (*rng.pick(&sample_values)).to_string());
        }
        if rng.range(2) == 0 {
            named.insert("lower_var".to_string(), "ok".to_string());
        }
        if rng.range(3) == 0 {
            named.insert("UNKNOWN_EXTRA".to_string(), "123".to_string());
        }
        if rng.range(2) == 0 {
            let chosen_spec = *rng.pick(&type_specs);
            types.insert("REQ_A".to_string(), chosen_spec.to_string());
        }

        let arguments = arg_tokens.join(" ");
        let strict = trial % 2 == 1;
        let opts = ValidateOptions {
            name: "target",
            arguments: &arguments,
            named: &named,
            types: &types,
            strict,
        };

        let first = validate::validate_prompt(&store.0, &opts).unwrap();
        let second = validate::validate_prompt(&store.0, &opts).unwrap();
        assert_eq!(first, second, "validate_prompt must be deterministic");

        // Exact severity count and validity invariants.
        let err_count = first
            .issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Error)
            .count();
        let warn_count = first
            .issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Warning)
            .count();
        assert_eq!(first.errors, err_count);
        assert_eq!(first.warnings, warn_count);
        assert_eq!(first.valid, err_count == 0 && (!strict || warn_count == 0));

        // Missing include invariant.
        assert_eq!(
            first.missing_includes.iter().any(|m| m == "missing-target"),
            has_missing_include
        );
        if has_missing_include {
            assert!(!first.valid);
            assert!(first.dry_run_rendered.is_none());
        } else {
            let expanded = store.0.expand_prompt("target", &arguments, &named).unwrap();
            assert_eq!(
                first.dry_run_rendered.as_deref(),
                Some(expanded.text.as_str())
            );
        }

        // Unused argument invariant for UNKNOWN_EXTRA.
        assert_eq!(
            first.unused_arguments.iter().any(|u| u == "UNKNOWN_EXTRA"),
            named.contains_key("UNKNOWN_EXTRA")
        );
    }
}

#[test]
fn fuzz_stats_offline_metrics_and_determinism() {
    let mut rng = Rng::new(0x57A7_5000_ABCD_EF01);
    let tags = ["rust", "security", "ops", "cli", "mcp"];

    for trial in 0..30 {
        let store = FuzzStore::new();
        let count = 1 + rng.range(7);
        let names: Vec<String> = (0..count).map(|i| format!("p{i}")).collect();

        for (i, name) in names.iter().enumerate() {
            let mut prompt_tags = Vec::new();
            for &tag in &tags {
                if rng.range(3) == 0 {
                    prompt_tags.push(tag.to_string());
                }
            }
            let meta = PromptMetadata {
                tags: prompt_tags,
                description: (rng.range(2) == 0).then(|| format!("Desc for {name}")),
            };
            let mut body = format!("Prompt {name} {{{{REQ_{i}}}}} {{{{DEF_{i}=ok}}}}");
            if i > 0 && rng.range(2) == 0 {
                let target = &names[rng.range(i)];
                body.push_str(&format!(" {{{{> {target}}}}}"));
            }
            // Occasionally introduce a cycle on odd trials.
            if trial % 2 == 1 && i + 1 < count && rng.range(4) == 0 {
                let next = &names[i + 1];
                body.push_str(&format!(" {{{{> {next}}}}}"));
            }
            let writes = 1 + rng.range(3);
            for w in 0..writes {
                store
                    .0
                    .set_with_metadata(name, &format!("{body} v{w}"), &meta, None)
                    .unwrap();
            }
        }

        if trial % 3 == 0 {
            fs::write(store.0.root().join("corrupt.md"), [0xff, 0xfe]).unwrap();
        }

        let first = stats::collect_stats(&store.0).unwrap();
        let second = stats::collect_stats(&store.0).unwrap();
        assert_eq!(first, second, "stats must be deterministic and read-only");
        assert_eq!(
            first.readable_prompt_count + first.unreadable_prompt_count,
            first.prompt_count
        );
        assert_eq!(
            first.backups.history_revision_count + first.backups.legacy_backup_count,
            first.backups.total_backup_files
        );
        assert_eq!(
            first.backups.history_bytes + first.backups.legacy_backup_bytes,
            first.backups.total_backup_bytes
        );

        // Tag frequencies must be strictly ordered by count DESC, tag ASC.
        for pair in first.tag_frequencies.windows(2) {
            assert!(
                pair[0].count > pair[1].count
                    || (pair[0].count == pair[1].count && pair[0].tag < pair[1].tag),
                "tag_frequencies not canonically sorted: {:?}",
                first.tag_frequencies
            );
        }
    }
}
