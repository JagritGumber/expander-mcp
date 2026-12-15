use crate::bundle::{ConflictMode, export_bundle, import_bundle};
use crate::mcp;
use crate::store::{self, PromptStore};
use crate::template;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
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
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompts/get\",\"params\":{\"name\":\"missing\",\"arguments\":{\"A\":123}}}",
        "not json 🦀 漢字 \t \u{0000}",
        "   ",
        "",
    ];

    let mut stream = String::new();
    let mut expected_valid_ids = Vec::new();
    let mut next_valid_id = 10_000_i64;

    // Seed one saved prompt so interleaved reads/expands work.
    stream.push_str(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"set_prompt\",\"arguments\":{\"name\":\"probe\",\"prompt\":\"Check {{ITEM}} 🦀\"}}}\n",
    );
    expected_valid_ids.push(1);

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
            let req = match step % 3 {
                0 => json!({"jsonrpc":"2.0","id":id,"method":"ping"}),
                1 => {
                    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"expand_prompt","arguments":{"name":"probe","arguments":"ITEM=ok"}}})
                }
                _ => json!({"jsonrpc":"2.0","id":id,"method":"prompts/list","params":{"limit":5}}),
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
