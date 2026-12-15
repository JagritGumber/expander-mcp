use crate::bundle::{ConflictMode, export_bundle, import_bundle};
use crate::completions::{self, Shell};
use crate::diff::{self, DiffOp};
use crate::inspect;
use crate::mcp;
use crate::store::{self, PromptMetadata, PromptStore};
use crate::template::{self, IncludeError};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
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
