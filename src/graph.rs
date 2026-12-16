use crate::store::PromptStore;
use crate::template;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_REPORTED_CYCLES: usize = 64;
const MAX_CYCLE_DFS_STEPS: usize = 50_000;

/// One directed include dependency edge (`from` includes `to` via `{{> to}}`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub missing: bool,
}

/// Deterministic prompt include dependency graph and reverse-dependent analysis report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GraphReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    pub nodes: Vec<String>,
    pub edges: Vec<GraphEdge>,
    pub missing_targets: Vec<String>,
    pub reverse_dependents: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transitive_dependents: Option<Vec<String>>,
    pub topological_order: Vec<String>,
    pub has_cycles: bool,
    pub cycles: Vec<Vec<String>>,
    pub unreferenced: Vec<String>,
}

/// Analyzes `{{> prompt_name}}` include dependencies across the prompt library (when `focus` is
/// `None`) or focused on a single saved prompt's dependency subgraph and reverse dependents (when
/// `focus` is `Some`). Never modifies storage.
pub fn analyze_graph(store: &PromptStore, focus: Option<&str>) -> Result<GraphReport, String> {
    if let Some(target) = focus {
        // Validate name and ensure target prompt exists before scanning the corpus.
        let _ = store.get(target)?;
    }

    let entries = store.list_entries()?;
    let mut all_nodes: BTreeSet<String> = BTreeSet::new();
    let mut all_adj: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for entry in entries {
        let name = entry.summary.name;
        all_nodes.insert(name.clone());
        let mut deps = match entry.body.as_deref() {
            Some(body) => template::includes(body),
            None => Vec::new(),
        };
        deps.sort();
        deps.dedup();
        all_adj.insert(name, deps);
    }

    // Build full-store reverse dependents so focused queries report every caller in the library.
    let mut full_reverse: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for node in &all_nodes {
        full_reverse.insert(node.clone(), Vec::new());
    }
    for (from, deps) in &all_adj {
        for to in deps {
            if let Some(callers) = full_reverse.get_mut(to) {
                callers.push(from.clone());
            }
        }
    }
    for callers in full_reverse.values_mut() {
        callers.sort();
        callers.dedup();
    }

    // Determine active node set (full store or forward-reachable subgraph from focus).
    let (selected_nodes, transitive_dependents) = match focus {
        None => (all_nodes.clone(), None),
        Some(target) => {
            let mut reachable = BTreeSet::new();
            let mut queue = VecDeque::new();
            reachable.insert(target.to_string());
            queue.push_back(target.to_string());
            while let Some(current) = queue.pop_front() {
                if let Some(deps) = all_adj.get(&current) {
                    for dep in deps {
                        if all_nodes.contains(dep) && reachable.insert(dep.clone()) {
                            queue.push_back(dep.clone());
                        }
                    }
                }
            }

            let trans_deps = collect_transitive_dependents(target, &full_reverse);
            (reachable, Some(trans_deps))
        }
    };

    let nodes: Vec<String> = selected_nodes.iter().cloned().collect();

    let mut edges = Vec::new();
    let mut missing_set = BTreeSet::new();
    let mut sub_adj: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for from in &nodes {
        let mut existing_deps = Vec::new();
        if let Some(deps) = all_adj.get(from) {
            for to in deps {
                let missing = !all_nodes.contains(to);
                if missing {
                    missing_set.insert(to.clone());
                } else if selected_nodes.contains(to) {
                    existing_deps.push(to.clone());
                }
                edges.push(GraphEdge {
                    from: from.clone(),
                    to: to.clone(),
                    missing,
                });
            }
        }
        sub_adj.insert(from.clone(), existing_deps);
    }
    edges.sort();

    let mut reverse_dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for node in &nodes {
        let callers = full_reverse.get(node).cloned().unwrap_or_default();
        reverse_dependents.insert(node.clone(), callers);
    }

    let unreferenced: Vec<String> = nodes
        .iter()
        .filter(|node| {
            reverse_dependents
                .get(*node)
                .is_none_or(|callers| callers.is_empty())
        })
        .cloned()
        .collect();

    let (has_cycles, cycles) = find_cycles(&nodes, &sub_adj);
    let topological_order = if has_cycles {
        Vec::new()
    } else {
        compute_topological_order(&nodes, &sub_adj)
    };

    Ok(GraphReport {
        focus: focus.map(str::to_string),
        nodes,
        edges,
        missing_targets: missing_set.into_iter().collect(),
        reverse_dependents,
        transitive_dependents,
        topological_order,
        has_cycles,
        cycles,
        unreferenced,
    })
}

/// Formats a deterministic human-readable dependency graph report for terminal output.
pub fn format_human(report: &GraphReport) -> String {
    let mut out = String::new();
    match report.focus.as_deref() {
        Some(target) => out.push_str(&format!(
            "Prompt graph (focus: {target}): {} prompt(s), {} edge(s), {} cycle(s), {} unreferenced\n",
            report.nodes.len(),
            report.edges.len(),
            report.cycles.len(),
            report.unreferenced.len()
        )),
        None => out.push_str(&format!(
            "Prompt graph: {} prompt(s), {} edge(s), {} cycle(s), {} unreferenced\n",
            report.nodes.len(),
            report.edges.len(),
            report.cycles.len(),
            report.unreferenced.len()
        )),
    }

    if report.edges.is_empty() {
        out.push_str("Edges: (none)\n");
    } else {
        out.push_str(&format!("Edges ({}):\n", report.edges.len()));
        for edge in &report.edges {
            if edge.missing {
                out.push_str(&format!("  {} -> {} [missing]\n", edge.from, edge.to));
            } else {
                out.push_str(&format!("  {} -> {}\n", edge.from, edge.to));
            }
        }
    }

    let non_empty_reverse: Vec<(&String, &Vec<String>)> = report
        .reverse_dependents
        .iter()
        .filter(|(_, callers)| !callers.is_empty())
        .collect();
    if non_empty_reverse.is_empty() {
        out.push_str("Reverse dependents: (none)\n");
    } else {
        out.push_str("Reverse dependents:\n");
        for (target, callers) in non_empty_reverse {
            out.push_str(&format!("  {target} <- {}\n", callers.join(", ")));
        }
    }

    if let Some(trans) = report.transitive_dependents.as_ref() {
        if trans.is_empty() {
            out.push_str("Transitive dependents: (none)\n");
        } else {
            out.push_str(&format!("Transitive dependents: {}\n", trans.join(", ")));
        }
    }

    if report.has_cycles {
        out.push_str("Topological order: (unavailable due to cycles)\n");
        out.push_str(&format!("Cycles ({}):\n", report.cycles.len()));
        for cycle in &report.cycles {
            out.push_str(&format!("  {}\n", cycle.join(" -> ")));
        }
    } else if report.topological_order.is_empty() {
        out.push_str("Topological order: (none)\n");
    } else {
        out.push_str(&format!(
            "Topological order (dependencies first): {}\n",
            report.topological_order.join(", ")
        ));
    }

    if report.unreferenced.is_empty() {
        out.push_str("Unreferenced prompts: (none)\n");
    } else {
        out.push_str(&format!(
            "Unreferenced prompts ({}): {}\n",
            report.unreferenced.len(),
            report.unreferenced.join(", ")
        ));
    }

    if !report.missing_targets.is_empty() {
        out.push_str(&format!(
            "Missing include targets ({}): {}\n",
            report.missing_targets.len(),
            report.missing_targets.join(", ")
        ));
    }

    out
}

fn collect_transitive_dependents(
    target: &str,
    full_reverse: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    if let Some(direct) = full_reverse.get(target) {
        for caller in direct {
            if caller != target && visited.insert(caller.clone()) {
                queue.push_back(caller.clone());
            }
        }
    }
    while let Some(current) = queue.pop_front() {
        if let Some(callers) = full_reverse.get(&current) {
            for caller in callers {
                if caller != target && visited.insert(caller.clone()) {
                    queue.push_back(caller.clone());
                }
            }
        }
    }
    visited.into_iter().collect()
}

/// Computes a deterministic dependency-first topological order via Kahn's algorithm with
/// lexicographical tie-breaking: for every edge `from -> to`, `to` appears before `from`.
fn compute_topological_order(nodes: &[String], adj: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut remaining_deps: BTreeMap<&str, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();

    for node in nodes {
        remaining_deps.insert(node.as_str(), 0);
        dependents.insert(node.as_str(), Vec::new());
    }

    for (from, deps) in adj {
        remaining_deps.insert(from.as_str(), deps.len());
        for to in deps {
            if let Some(callers) = dependents.get_mut(to.as_str()) {
                callers.push(from.as_str());
            }
        }
    }

    let mut ready: BTreeSet<&str> = remaining_deps
        .iter()
        .filter_map(|(&node, &count)| (count == 0).then_some(node))
        .collect();

    let mut order = Vec::with_capacity(nodes.len());
    while let Some(node) = ready.pop_first() {
        order.push(node.to_string());
        if let Some(callers) = dependents.get(node) {
            for &caller in callers {
                if let Some(count) = remaining_deps.get_mut(caller) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        ready.insert(caller);
                    }
                }
            }
        }
    }

    order
}

/// Detects cycles via Tarjan's strongly connected components and enumerates canonical
/// minimum-node-first elementary cycle paths deterministically (bounded for dense graphs).
fn find_cycles(nodes: &[String], adj: &BTreeMap<String, Vec<String>>) -> (bool, Vec<Vec<String>>) {
    let index_by_name: BTreeMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, name)| (name.as_str(), idx))
        .collect();

    let n = nodes.len();
    let mut graph: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (u, name) in nodes.iter().enumerate() {
        if let Some(deps) = adj.get(name) {
            for dep in deps {
                if let Some(&v) = index_by_name.get(dep.as_str()) {
                    graph[u].push(v);
                }
            }
            graph[u].sort_unstable();
            graph[u].dedup();
        }
    }

    let sccs = tarjan_scc(&graph);
    let mut has_cycles = false;
    let mut cycles: Vec<Vec<String>> = Vec::new();
    let mut dfs_steps = 0usize;

    for mut scc in sccs {
        scc.sort_unstable();
        let is_cyclic = if scc.len() > 1 {
            true
        } else if let Some(&only) = scc.first() {
            graph[only].binary_search(&only).is_ok()
        } else {
            false
        };

        if !is_cyclic {
            continue;
        }
        has_cycles = true;

        if scc.len() == 1 {
            let only = scc[0];
            if cycles.len() < MAX_REPORTED_CYCLES {
                cycles.push(vec![nodes[only].clone(), nodes[only].clone()]);
            }
            continue;
        }

        let in_scc: Vec<bool> = {
            let mut flags = vec![false; n];
            for &u in &scc {
                flags[u] = true;
            }
            flags
        };

        let before = cycles.len();
        for &start in &scc {
            if cycles.len() >= MAX_REPORTED_CYCLES || dfs_steps >= MAX_CYCLE_DFS_STEPS {
                break;
            }
            let mut path = vec![start];
            let mut visited = vec![false; n];
            visited[start] = true;
            enumerate_cycles_from(
                start,
                start,
                &graph,
                &in_scc,
                nodes,
                &mut visited,
                &mut path,
                &mut cycles,
                &mut dfs_steps,
            );
        }

        // Guarantee at least one witness cycle per cyclic SCC if step budget was exhausted.
        if cycles.len() == before && cycles.len() < MAX_REPORTED_CYCLES {
            if let Some(witness) = find_shortest_cycle_in_scc(&scc, &graph, &in_scc, nodes) {
                cycles.push(witness);
            }
        }
    }

    cycles.sort();
    cycles.dedup();
    (has_cycles, cycles)
}

#[allow(clippy::too_many_arguments)]
fn enumerate_cycles_from(
    start: usize,
    current: usize,
    graph: &[Vec<usize>],
    in_scc: &[bool],
    nodes: &[String],
    visited: &mut [bool],
    path: &mut Vec<usize>,
    cycles: &mut Vec<Vec<String>>,
    dfs_steps: &mut usize,
) {
    if cycles.len() >= MAX_REPORTED_CYCLES || *dfs_steps >= MAX_CYCLE_DFS_STEPS {
        return;
    }
    *dfs_steps += 1;

    for &next in &graph[current] {
        if !in_scc[next] || next < start {
            continue;
        }
        if next == start {
            let mut cycle: Vec<String> = path.iter().map(|&idx| nodes[idx].clone()).collect();
            cycle.push(nodes[start].clone());
            cycles.push(cycle);
            if cycles.len() >= MAX_REPORTED_CYCLES {
                return;
            }
        } else if !visited[next] {
            visited[next] = true;
            path.push(next);
            enumerate_cycles_from(
                start, next, graph, in_scc, nodes, visited, path, cycles, dfs_steps,
            );
            path.pop();
            visited[next] = false;
            if cycles.len() >= MAX_REPORTED_CYCLES || *dfs_steps >= MAX_CYCLE_DFS_STEPS {
                return;
            }
        }
    }
}

fn find_shortest_cycle_in_scc(
    scc: &[usize],
    graph: &[Vec<usize>],
    in_scc: &[bool],
    nodes: &[String],
) -> Option<Vec<String>> {
    let start = *scc.first()?;
    let n = graph.len();
    let mut parent: Vec<Option<usize>> = vec![None; n];
    let mut queue = VecDeque::new();

    for &next in &graph[start] {
        if !in_scc[next] {
            continue;
        }
        if next == start {
            return Some(vec![nodes[start].clone(), nodes[start].clone()]);
        }
        if parent[next].is_none() {
            parent[next] = Some(start);
            queue.push_back(next);
        }
    }

    while let Some(u) = queue.pop_front() {
        for &v in &graph[u] {
            if !in_scc[v] {
                continue;
            }
            if v == start {
                let mut rev = vec![start, u];
                let mut cur = u;
                while let Some(p) = parent[cur] {
                    rev.push(p);
                    if p == start {
                        break;
                    }
                    cur = p;
                }
                rev.reverse();
                return Some(rev.into_iter().map(|idx| nodes[idx].clone()).collect());
            }
            if parent[v].is_none() {
                parent[v] = Some(u);
                queue.push_back(v);
            }
        }
    }

    None
}

fn tarjan_scc(graph: &[Vec<usize>]) -> Vec<Vec<usize>> {
    struct State<'a> {
        graph: &'a [Vec<usize>],
        next_index: usize,
        index: Vec<Option<usize>>,
        lowlink: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        sccs: Vec<Vec<usize>>,
    }

    fn strongconnect(v: usize, state: &mut State<'_>) {
        state.index[v] = Some(state.next_index);
        state.lowlink[v] = state.next_index;
        state.next_index += 1;
        state.stack.push(v);
        state.on_stack[v] = true;

        for &w in &state.graph[v] {
            if state.index[w].is_none() {
                strongconnect(w, state);
                state.lowlink[v] = state.lowlink[v].min(state.lowlink[w]);
            } else if state.on_stack[w] {
                state.lowlink[v] = state.lowlink[v].min(state.index[w].unwrap_or(usize::MAX));
            }
        }

        if Some(state.lowlink[v]) == state.index[v] {
            let mut component = Vec::new();
            while let Some(w) = state.stack.pop() {
                state.on_stack[w] = false;
                component.push(w);
                if w == v {
                    break;
                }
            }
            state.sccs.push(component);
        }
    }

    let n = graph.len();
    let mut state = State {
        graph,
        next_index: 0,
        index: vec![None; n],
        lowlink: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        sccs: Vec::new(),
    };

    for v in 0..n {
        if state.index[v].is_none() {
            strongconnect(v, &mut state);
        }
    }

    state.sccs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static GRAPH_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestStore(PromptStore);

    impl TestStore {
        fn new() -> Self {
            let seq = GRAPH_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            Self(PromptStore::new(env::temp_dir().join(format!(
                "expander-mcp-graph-test-{}-{seq}",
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
    fn analyzes_diamond_dag_topological_order_reverse_dependents_and_unreferenced() {
        let test = TestStore::new();
        let store = &test.0;

        store.set("base", "Base rules.").unwrap();
        store.set("header", "Header {{> base}}").unwrap();
        store.set("footer", "Footer {{> base}}").unwrap();
        store
            .set("app", "App {{> header}} {{> footer}} {{> missing-leaf}}")
            .unwrap();
        store.set("standalone", "Standalone prompt.").unwrap();

        let report = analyze_graph(store, None).unwrap();
        assert_eq!(report.focus, None);
        assert_eq!(
            report.nodes,
            vec!["app", "base", "footer", "header", "standalone"]
        );
        assert!(!report.has_cycles);
        assert!(report.cycles.is_empty());
        assert_eq!(report.missing_targets, vec!["missing-leaf"]);
        assert_eq!(report.unreferenced, vec!["app", "standalone"]);
        assert_eq!(
            report.reverse_dependents.get("base"),
            Some(&vec!["footer".to_string(), "header".to_string()])
        );
        assert_eq!(
            report.reverse_dependents.get("header"),
            Some(&vec!["app".to_string()])
        );
        assert_eq!(
            report.topological_order,
            vec!["base", "footer", "header", "app", "standalone"]
        );

        let human = format_human(&report);
        assert!(human.contains("Prompt graph: 5 prompt(s), 5 edge(s), 0 cycle(s), 2 unreferenced"));
        assert!(human.contains("app -> missing-leaf [missing]"));
        assert!(human.contains("base <- footer, header"));
        assert!(human.contains("Unreferenced prompts (2): app, standalone"));
        assert!(!human.contains('\u{2014}'));
    }

    #[test]
    fn detects_self_loop_and_multi_hop_cycles_in_canonical_order() {
        let test = TestStore::new();
        let store = &test.0;

        store.set("selfie", "Loop {{> selfie}}").unwrap();
        store.set("c", "C {{> a}}").unwrap();
        store.set("a", "A {{> b}}").unwrap();
        store.set("b", "B {{> c}}").unwrap();
        store.set("entry", "Entry {{> c}}").unwrap();

        let report = analyze_graph(store, None).unwrap();
        assert!(report.has_cycles);
        assert!(report.topological_order.is_empty());
        assert_eq!(
            report.cycles,
            vec![
                vec![
                    "a".to_string(),
                    "b".to_string(),
                    "c".to_string(),
                    "a".to_string()
                ],
                vec!["selfie".to_string(), "selfie".to_string()],
            ]
        );
        assert_eq!(report.unreferenced, vec!["entry"]);

        let human = format_human(&report);
        assert!(human.contains("Cycles (2):"));
        assert!(human.contains("a -> b -> c -> a"));
        assert!(human.contains("selfie -> selfie"));
    }

    #[test]
    fn focused_graph_reports_subgraph_and_transitive_reverse_dependents() {
        let test = TestStore::new();
        let store = &test.0;

        store.set("leaf", "Leaf.").unwrap();
        store.set("mid", "Mid {{> leaf}}").unwrap();
        store.set("top", "Top {{> mid}}").unwrap();
        store.set("other", "Other {{> leaf}}").unwrap();
        store.set("cyc-a", "A {{> cyc-b}}").unwrap();
        store.set("cyc-b", "B {{> cyc-a}}").unwrap();

        let focused = analyze_graph(store, Some("mid")).unwrap();
        assert_eq!(focused.focus.as_deref(), Some("mid"));
        assert_eq!(focused.nodes, vec!["leaf", "mid"]);
        assert!(!focused.has_cycles);
        assert_eq!(focused.topological_order, vec!["leaf", "mid"]);
        assert_eq!(
            focused.reverse_dependents.get("leaf"),
            Some(&vec!["mid".to_string(), "other".to_string()])
        );
        assert_eq!(
            focused.reverse_dependents.get("mid"),
            Some(&vec!["top".to_string()])
        );
        assert_eq!(focused.transitive_dependents, Some(vec!["top".to_string()]));

        let leaf_focus = analyze_graph(store, Some("leaf")).unwrap();
        assert_eq!(
            leaf_focus.transitive_dependents,
            Some(vec![
                "mid".to_string(),
                "other".to_string(),
                "top".to_string()
            ])
        );

        assert!(analyze_graph(store, Some("does-not-exist")).is_err());
    }

    #[test]
    fn handles_empty_store_and_escaped_includes_cleanly() {
        let test = TestStore::new();
        let store = &test.0;

        let empty = analyze_graph(store, None).unwrap();
        assert!(empty.nodes.is_empty());
        assert!(empty.edges.is_empty());
        assert!(!empty.has_cycles);
        assert!(empty.cycles.is_empty());
        assert!(empty.topological_order.is_empty());
        assert!(empty.unreferenced.is_empty());

        store
            .set("escaped", r"Literal \{{> ghost}} not an include.")
            .unwrap();
        let single = analyze_graph(store, None).unwrap();
        assert_eq!(single.nodes, vec!["escaped"]);
        assert!(single.edges.is_empty());
        assert!(single.missing_targets.is_empty());
        assert_eq!(single.unreferenced, vec!["escaped"]);
    }
}
