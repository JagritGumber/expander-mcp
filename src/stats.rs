use crate::graph;
use crate::store::{self, PromptStore};
use crate::template::{self, MAX_INCLUDE_DEPTH};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

const MAX_CYCLIC_DEPTH_STEPS: usize = 20_000;

/// Frequency count of a normalized prompt tag across the corpus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TagFrequency {
    pub tag: String,
    pub count: usize,
}

/// Aggregated template parameter counts across readable prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParameterMetrics {
    pub prompts_with_parameters: usize,
    pub prompts_with_positional_args: usize,
    pub total_named_parameters: usize,
    pub required_named_parameters: usize,
    pub optional_named_parameters: usize,
    pub defaulted_named_parameters: usize,
    pub max_parameters_per_prompt: usize,
}

/// Offline backup storage metrics across `.history/` snapshots and legacy `.bak` files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupStorageMetrics {
    pub prompts_with_backups: usize,
    pub history_revision_count: usize,
    pub history_bytes: u64,
    pub legacy_backup_count: usize,
    pub legacy_backup_bytes: u64,
    pub total_backup_files: usize,
    pub total_backup_bytes: u64,
    pub max_revisions_per_prompt: usize,
}

/// Deterministic offline corpus statistics report for a prompt store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatsReport {
    pub prompt_count: usize,
    pub readable_prompt_count: usize,
    pub unreadable_prompt_count: usize,
    pub tagged_prompt_count: usize,
    pub described_prompt_count: usize,
    pub total_prompt_bytes: u64,
    pub total_prompt_lines: usize,
    pub unique_tag_count: usize,
    pub total_tag_assignments: usize,
    pub tag_frequencies: Vec<TagFrequency>,
    pub prompts_with_includes: usize,
    pub total_include_edges: usize,
    pub dangling_include_count: usize,
    pub max_include_depth: usize,
    pub has_include_cycles: bool,
    pub parameters: ParameterMetrics,
    pub backups: BackupStorageMetrics,
}

/// Computes deterministic offline corpus statistics without creating or mutating any files.
pub fn collect_stats(store: &PromptStore) -> Result<StatsReport, String> {
    let entries = store.list_entries()?;
    let prompt_count = entries.len();
    let mut readable_prompt_count = 0usize;
    let mut unreadable_prompt_count = 0usize;
    let mut tagged_prompt_count = 0usize;
    let mut described_prompt_count = 0usize;
    let mut total_prompt_bytes = 0u64;
    let mut total_prompt_lines = 0usize;

    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_tag_assignments = 0usize;

    let mut prompts_with_includes = 0usize;
    let mut prompts_with_parameters = 0usize;
    let mut prompts_with_positional_args = 0usize;
    let mut total_named_parameters = 0usize;
    let mut required_named_parameters = 0usize;
    let mut optional_named_parameters = 0usize;
    let mut defaulted_named_parameters = 0usize;
    let mut max_parameters_per_prompt = 0usize;

    for entry in &entries {
        match entry.content.as_deref() {
            Some(raw) => {
                readable_prompt_count += 1;
                total_prompt_bytes = total_prompt_bytes.saturating_add(raw.len() as u64);
                let doc = store::parse_document(raw);
                total_prompt_lines += doc.body.lines().count();

                if !doc.metadata.tags.is_empty() {
                    tagged_prompt_count += 1;
                    for tag in &doc.metadata.tags {
                        *tag_counts.entry(tag.clone()).or_insert(0) += 1;
                        total_tag_assignments += 1;
                    }
                }
                if doc.metadata.description.is_some() {
                    described_prompt_count += 1;
                }

                let direct_includes = template::includes(&doc.body);
                if !direct_includes.is_empty() {
                    prompts_with_includes += 1;
                }

                let placeholders = template::placeholders(&doc.body);
                let bare_named = template::bare_named_parameters(&doc.body);
                let positional = template::positional(&doc.body);

                let prompt_named_count = placeholders.len() + bare_named.len();
                let prompt_total_params = prompt_named_count + positional.len();
                if prompt_total_params > 0 {
                    prompts_with_parameters += 1;
                }
                if !positional.is_empty() {
                    prompts_with_positional_args += 1;
                }

                total_named_parameters += prompt_named_count;
                for ph in &placeholders {
                    if ph.default.is_some() {
                        defaulted_named_parameters += 1;
                    } else if ph.required {
                        required_named_parameters += 1;
                    } else {
                        optional_named_parameters += 1;
                    }
                }
                // Bare lowercase {{name}} parameters are optional substitutions without defaults.
                optional_named_parameters += bare_named.len();
                max_parameters_per_prompt = max_parameters_per_prompt.max(prompt_total_params);
            }
            None => {
                unreadable_prompt_count += 1;
                let path = store.root().join(format!("{}.md", entry.summary.name));
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    if meta.is_file() {
                        total_prompt_bytes = total_prompt_bytes.saturating_add(meta.len());
                    }
                }
            }
        }
    }

    let mut tag_frequencies: Vec<TagFrequency> = tag_counts
        .into_iter()
        .map(|(tag, count)| TagFrequency { tag, count })
        .collect();
    tag_frequencies.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.tag.cmp(&right.tag))
    });
    let unique_tag_count = tag_frequencies.len();

    let graph_report = graph::analyze_graph(store, None)?;
    let total_include_edges = graph_report.edges.len();
    let dangling_include_count = graph_report.edges.iter().filter(|e| e.missing).count();
    let max_include_depth = compute_max_include_depth(&graph_report);
    let backups = collect_backup_metrics(store.root())?;

    Ok(StatsReport {
        prompt_count,
        readable_prompt_count,
        unreadable_prompt_count,
        tagged_prompt_count,
        described_prompt_count,
        total_prompt_bytes,
        total_prompt_lines,
        unique_tag_count,
        total_tag_assignments,
        tag_frequencies,
        prompts_with_includes,
        total_include_edges,
        dangling_include_count,
        max_include_depth,
        has_include_cycles: graph_report.has_cycles,
        parameters: ParameterMetrics {
            prompts_with_parameters,
            prompts_with_positional_args,
            total_named_parameters,
            required_named_parameters,
            optional_named_parameters,
            defaulted_named_parameters,
            max_parameters_per_prompt,
        },
        backups,
    })
}

/// Formats a deterministic human-readable corpus statistics report for terminal output.
pub fn format_human(report: &StatsReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Prompts: {} total ({} readable, {} unreadable), {} tagged, {} with description\n",
        report.prompt_count,
        report.readable_prompt_count,
        report.unreadable_prompt_count,
        report.tagged_prompt_count,
        report.described_prompt_count
    ));
    out.push_str(&format!(
        "Content: {} line(s), {} byte(s)\n",
        report.total_prompt_lines, report.total_prompt_bytes
    ));
    out.push_str(&format!(
        "Includes: {} prompt(s) with includes, {} edge(s) ({} dangling), max depth {}, cycles: {}\n",
        report.prompts_with_includes,
        report.total_include_edges,
        report.dangling_include_count,
        report.max_include_depth,
        if report.has_include_cycles {
            "yes"
        } else {
            "no"
        }
    ));
    out.push_str(&format!(
        "Parameters: {} prompt(s) parameterized ({} positional), {} named ({} required, {} optional, {} defaulted), max {} per prompt\n",
        report.parameters.prompts_with_parameters,
        report.parameters.prompts_with_positional_args,
        report.parameters.total_named_parameters,
        report.parameters.required_named_parameters,
        report.parameters.optional_named_parameters,
        report.parameters.defaulted_named_parameters,
        report.parameters.max_parameters_per_prompt
    ));
    out.push_str(&format!(
        "Backups: {} prompt(s) with backups, {} history revision(s) ({}B), {} legacy .bak ({}B), total {} file(s) ({}B)\n",
        report.backups.prompts_with_backups,
        report.backups.history_revision_count,
        report.backups.history_bytes,
        report.backups.legacy_backup_count,
        report.backups.legacy_backup_bytes,
        report.backups.total_backup_files,
        report.backups.total_backup_bytes
    ));

    if report.tag_frequencies.is_empty() {
        out.push_str("Tags: (none)\n");
    } else {
        out.push_str(&format!(
            "Tags ({} unique, {} assignment(s)):\n",
            report.unique_tag_count, report.total_tag_assignments
        ));
        for entry in &report.tag_frequencies {
            out.push_str(&format!("  {}: {}\n", entry.tag, entry.count));
        }
    }

    out
}

fn compute_max_include_depth(report: &graph::GraphReport) -> usize {
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for node in &report.nodes {
        adj.insert(node.as_str(), Vec::new());
    }
    for edge in &report.edges {
        if !edge.missing {
            if let Some(deps) = adj.get_mut(edge.from.as_str()) {
                deps.push(edge.to.as_str());
            }
        }
    }

    if !report.has_cycles {
        // Topological order is dependencies-first, so DP computes exact max depth in O(V + E).
        let mut depth: HashMap<&str, usize> = HashMap::with_capacity(report.nodes.len());
        let mut best = 0usize;
        for node in &report.topological_order {
            let d = adj
                .get(node.as_str())
                .into_iter()
                .flat_map(|deps| deps.iter())
                .map(|dep| depth.get(dep).copied().unwrap_or(0).saturating_add(1))
                .max()
                .unwrap_or(0);
            depth.insert(node.as_str(), d);
            best = best.max(d);
        }
        return best;
    }

    // Cyclic graph fallback: bounded simple-path DFS per node (capped at MAX_INCLUDE_DEPTH).
    let mut best = 0usize;
    let mut steps = 0usize;
    for node in &report.nodes {
        let mut stack = vec![node.as_str()];
        let d = bounded_simple_path_depth(node.as_str(), &adj, &mut stack, &mut steps);
        best = best.max(d);
        if steps >= MAX_CYCLIC_DEPTH_STEPS {
            break;
        }
    }
    best
}

fn bounded_simple_path_depth<'a>(
    node: &'a str,
    adj: &HashMap<&'a str, Vec<&'a str>>,
    stack: &mut Vec<&'a str>,
    steps: &mut usize,
) -> usize {
    if *steps >= MAX_CYCLIC_DEPTH_STEPS || stack.len() > MAX_INCLUDE_DEPTH {
        return 0;
    }
    *steps += 1;

    let mut best = 0usize;
    if let Some(deps) = adj.get(node) {
        for &next in deps {
            if stack.contains(&next) {
                continue;
            }
            stack.push(next);
            let child_depth = bounded_simple_path_depth(next, adj, stack, steps);
            stack.pop();
            best = best.max(1 + child_depth);
            if *steps >= MAX_CYCLIC_DEPTH_STEPS {
                break;
            }
        }
    }
    best
}

fn collect_backup_metrics(root: &Path) -> Result<BackupStorageMetrics, String> {
    if !root.exists() {
        return Ok(BackupStorageMetrics {
            prompts_with_backups: 0,
            history_revision_count: 0,
            history_bytes: 0,
            legacy_backup_count: 0,
            legacy_backup_bytes: 0,
            total_backup_files: 0,
            total_backup_bytes: 0,
            max_revisions_per_prompt: 0,
        });
    }

    let mut prompts_with_backups: BTreeSet<String> = BTreeSet::new();
    let mut legacy_backup_count = 0usize;
    let mut legacy_backup_bytes = 0u64;

    let root_entries = fs::read_dir(root)
        .map_err(|error| format!("could not read {}: {error}", root.display()))?;
    for entry in root_entries {
        let entry = entry.map_err(|error| format!("could not read store entry: {error}"))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if let Some(prompt_name) = file_name
            .strip_prefix('.')
            .and_then(|rest| rest.strip_suffix(".md.bak"))
        {
            if store::validate_name(prompt_name).is_ok() {
                let bytes = fs::symlink_metadata(&path)
                    .map(|meta| meta.len())
                    .unwrap_or(0);
                legacy_backup_count += 1;
                legacy_backup_bytes = legacy_backup_bytes.saturating_add(bytes);
                prompts_with_backups.insert(prompt_name.to_string());
            }
        }
    }

    let mut history_revision_count = 0usize;
    let mut history_bytes = 0u64;
    let mut max_revisions_per_prompt = 0usize;

    let history_root = root.join(".history");
    if let Ok(meta) = fs::symlink_metadata(&history_root) {
        if !meta.file_type().is_symlink() && meta.is_dir() {
            let prompt_dirs = fs::read_dir(&history_root)
                .map_err(|error| format!("could not read {}: {error}", history_root.display()))?;
            for dir_entry in prompt_dirs {
                let dir_entry = dir_entry
                    .map_err(|error| format!("could not read history directory entry: {error}"))?;
                let dir_path = dir_entry.path();
                let dir_type = dir_entry.file_type().map_err(|error| {
                    format!("could not inspect {}: {error}", dir_path.display())
                })?;
                if dir_type.is_symlink() || !dir_type.is_dir() {
                    continue;
                }
                let Some(prompt_name) = dir_path.file_name().and_then(|value| value.to_str())
                else {
                    continue;
                };
                if store::validate_name(prompt_name).is_err() {
                    continue;
                }

                let mut per_prompt = 0usize;
                let revisions = fs::read_dir(&dir_path)
                    .map_err(|error| format!("could not read {}: {error}", dir_path.display()))?;
                for rev_entry in revisions {
                    let rev_entry = rev_entry
                        .map_err(|error| format!("could not read history entry: {error}"))?;
                    let rev_path = rev_entry.path();
                    let rev_type = rev_entry.file_type().map_err(|error| {
                        format!("could not inspect {}: {error}", rev_path.display())
                    })?;
                    if rev_type.is_symlink() || !rev_type.is_file() {
                        continue;
                    }
                    if rev_path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                        continue;
                    }
                    let bytes = fs::symlink_metadata(&rev_path)
                        .map(|m| m.len())
                        .unwrap_or(0);
                    per_prompt += 1;
                    history_revision_count += 1;
                    history_bytes = history_bytes.saturating_add(bytes);
                }
                if per_prompt > 0 {
                    prompts_with_backups.insert(prompt_name.to_string());
                    max_revisions_per_prompt = max_revisions_per_prompt.max(per_prompt);
                }
            }
        }
    }

    Ok(BackupStorageMetrics {
        prompts_with_backups: prompts_with_backups.len(),
        history_revision_count,
        history_bytes,
        legacy_backup_count,
        legacy_backup_bytes,
        total_backup_files: history_revision_count + legacy_backup_count,
        total_backup_bytes: history_bytes.saturating_add(legacy_backup_bytes),
        max_revisions_per_prompt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::PromptMetadata;
    use std::env;
    use std::sync::atomic::{AtomicU64, Ordering};

    static STATS_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestStore(PromptStore);

    impl TestStore {
        fn new() -> Self {
            let seq = STATS_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            Self(PromptStore::new(env::temp_dir().join(format!(
                "expander-mcp-stats-test-{}-{seq}",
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
    fn empty_uninitialized_store_returns_zero_stats_without_creating_directory() {
        let test = TestStore::new();
        let store = &test.0;
        assert!(!store.root().exists());

        let report = collect_stats(store).unwrap();
        assert!(!store.root().exists());
        assert_eq!(report.prompt_count, 0);
        assert_eq!(report.max_include_depth, 0);
        assert_eq!(report.unique_tag_count, 0);
        assert_eq!(report.backups.total_backup_files, 0);
        assert_eq!(report.backups.total_backup_bytes, 0);
    }

    #[test]
    fn computes_prompt_tag_include_depth_parameter_and_backup_metrics() {
        let test = TestStore::new();
        let store = &test.0;

        let rust_sec = PromptMetadata {
            tags: vec!["rust".into(), "security".into()],
            description: Some("Security checklist".into()),
        };
        let rust_only = PromptMetadata {
            tags: vec!["rust".into()],
            description: None,
        };

        // Leaf -> mid -> top gives max include depth 2.
        store
            .set_with_metadata("leaf", "Check {{ENV=prod}}.", &rust_only, None)
            .unwrap();
        store
            .set_with_metadata("mid", "Run {{> leaf}} on {{FILE}}.", &rust_sec, None)
            .unwrap();
        store
            .set_with_metadata("top", "Start {{> mid}} with $1 {{NOTES?}}", &rust_sec, None)
            .unwrap();
        // Overwrite `top` twice to create 2 history revisions + 1 legacy .bak file.
        store
            .set_with_metadata(
                "top",
                "Start v2 {{> mid}} with $1 {{NOTES?}} {{> missing-frag}}",
                &rust_sec,
                None,
            )
            .unwrap();
        store
            .set_with_metadata(
                "top",
                "Start v3 {{> mid}} with $1 {{NOTES?}} {{> missing-frag}}",
                &rust_sec,
                None,
            )
            .unwrap();

        let report = collect_stats(store).unwrap();
        assert_eq!(report.prompt_count, 3);
        assert_eq!(report.readable_prompt_count, 3);
        assert_eq!(report.unreadable_prompt_count, 0);
        assert_eq!(report.tagged_prompt_count, 3);
        assert_eq!(report.described_prompt_count, 2);
        assert_eq!(report.unique_tag_count, 2);
        assert_eq!(report.total_tag_assignments, 5);
        assert_eq!(
            report.tag_frequencies,
            vec![
                TagFrequency {
                    tag: "rust".into(),
                    count: 3
                },
                TagFrequency {
                    tag: "security".into(),
                    count: 2
                },
            ]
        );
        assert_eq!(report.prompts_with_includes, 2);
        assert_eq!(report.total_include_edges, 3);
        assert_eq!(report.dangling_include_count, 1);
        assert_eq!(report.max_include_depth, 2);
        assert!(!report.has_include_cycles);

        assert_eq!(report.parameters.prompts_with_parameters, 3);
        assert_eq!(report.parameters.prompts_with_positional_args, 1);
        assert_eq!(report.parameters.total_named_parameters, 3);
        assert_eq!(report.parameters.required_named_parameters, 1);
        assert_eq!(report.parameters.optional_named_parameters, 1);
        assert_eq!(report.parameters.defaulted_named_parameters, 1);
        assert_eq!(report.parameters.max_parameters_per_prompt, 2);

        assert_eq!(report.backups.prompts_with_backups, 1);
        assert_eq!(report.backups.history_revision_count, 2);
        assert_eq!(report.backups.legacy_backup_count, 1);
        assert_eq!(report.backups.total_backup_files, 3);
        assert!(report.backups.history_bytes > 0);
        assert!(report.backups.legacy_backup_bytes > 0);
        assert_eq!(
            report.backups.total_backup_bytes,
            report.backups.history_bytes + report.backups.legacy_backup_bytes
        );
        assert_eq!(report.backups.max_revisions_per_prompt, 2);

        let human = format_human(&report);
        assert!(human.contains("Prompts: 3 total"));
        assert!(human.contains("max depth 2"));
        assert!(human.contains("rust: 3"));
        assert!(human.contains("security: 2"));
        assert!(!human.contains('\u{2014}'));
    }

    #[test]
    fn handles_cyclic_includes_and_corrupt_files_without_panicking() {
        let test = TestStore::new();
        let store = &test.0;

        store.set("a", "A {{> b}}").unwrap();
        store.set("b", "B {{> a}}").unwrap();
        store.set("lead", "Lead {{> a}}").unwrap();
        fs::write(store.root().join("corrupt.md"), [0xff, 0xfe, 0x00]).unwrap();

        let report = collect_stats(store).unwrap();
        assert_eq!(report.prompt_count, 4);
        assert_eq!(report.readable_prompt_count, 3);
        assert_eq!(report.unreadable_prompt_count, 1);
        assert!(report.has_include_cycles);
        assert_eq!(report.max_include_depth, 2);
    }
}
