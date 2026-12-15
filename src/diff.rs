use serde::Serialize;
use std::fmt::Write as _;

pub const DEFAULT_CONTEXT_LINES: usize = 3;
const MAX_MYERS_EDIT_DISTANCE: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffStats {
    pub additions: usize,
    pub deletions: usize,
    pub unchanged: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnifiedDiff {
    pub identical: bool,
    pub stats: DiffStats,
    pub unified: String,
}

/// Computes a line-level Myers O(ND) edit script between `old_lines` and `new_lines`.
pub fn diff_lines<'a>(old_lines: &[&'a str], new_lines: &[&'a str]) -> Vec<DiffOp<'a>> {
    let prefix = old_lines
        .iter()
        .zip(new_lines.iter())
        .take_while(|(left, right)| left == right)
        .count();

    let old_rem = &old_lines[prefix..];
    let new_rem = &new_lines[prefix..];

    let suffix = old_rem
        .iter()
        .rev()
        .zip(new_rem.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();

    let a = &old_rem[..old_rem.len() - suffix];
    let b = &new_rem[..new_rem.len() - suffix];

    let mut ops = Vec::with_capacity(old_lines.len().max(new_lines.len()));
    for &line in &old_lines[..prefix] {
        ops.push(DiffOp::Equal(line));
    }
    ops.extend(myers_diff(a, b));
    for &line in &old_rem[old_rem.len() - suffix..] {
        ops.push(DiffOp::Equal(line));
    }
    ops
}

/// Computes a unified diff between `old_text` and `new_text` with `context_lines` of surrounding context.
pub fn unified_diff(
    old_label: &str,
    old_text: &str,
    new_label: &str,
    new_text: &str,
    context_lines: usize,
) -> UnifiedDiff {
    let old_lines = split_lines(old_text);
    let new_lines = split_lines(new_text);

    if old_text == new_text {
        return UnifiedDiff {
            identical: true,
            stats: DiffStats {
                additions: 0,
                deletions: 0,
                unchanged: old_lines.len(),
            },
            unified: String::new(),
        };
    }

    let ops = diff_lines(&old_lines, &new_lines);
    let mut additions = 0;
    let mut deletions = 0;
    let mut unchanged = 0;
    for op in &ops {
        match op {
            DiffOp::Equal(_) => unchanged += 1,
            DiffOp::Delete(_) => deletions += 1,
            DiffOp::Insert(_) => additions += 1,
        }
    }

    // Track 1-based line numbers for each op so hunk headers are exact.
    let mut indexed: Vec<(usize, usize, DiffOp<'_>)> = Vec::with_capacity(ops.len());
    let mut old_line = 1usize;
    let mut new_line = 1usize;
    for op in ops {
        indexed.push((old_line, new_line, op));
        match op {
            DiffOp::Equal(_) => {
                old_line += 1;
                new_line += 1;
            }
            DiffOp::Delete(_) => old_line += 1,
            DiffOp::Insert(_) => new_line += 1,
        }
    }

    let change_indices: Vec<usize> = indexed
        .iter()
        .enumerate()
        .filter_map(|(idx, (_, _, op))| (!matches!(op, DiffOp::Equal(_))).then_some(idx))
        .collect();

    let mut unified = String::new();
    let _ = writeln!(unified, "--- {old_label}");
    let _ = writeln!(unified, "+++ {new_label}");

    if change_indices.is_empty() {
        // Line content matched, but line endings or trailing newline differed.
        let _ = writeln!(
            unified,
            "@@ -1,{} +1,{} @@",
            old_lines.len(),
            new_lines.len()
        );
        for line in &old_lines {
            let _ = writeln!(unified, " {line}");
        }
        let _ = writeln!(unified, "\\ Line endings or trailing newline differ");
        return UnifiedDiff {
            identical: false,
            stats: DiffStats {
                additions,
                deletions,
                unchanged,
            },
            unified,
        };
    }

    // Group adjacent changes whose context windows overlap into unified hunks.
    let mut hunk_ranges: Vec<(usize, usize)> = Vec::new();
    for change_idx in change_indices {
        let start = change_idx.saturating_sub(context_lines);
        let end = (change_idx + context_lines + 1).min(indexed.len());
        if let Some(last) = hunk_ranges.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        hunk_ranges.push((start, end));
    }

    for (start, end) in hunk_ranges {
        let slice = &indexed[start..end];
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        for (_, _, op) in slice {
            match op {
                DiffOp::Equal(_) => {
                    old_count += 1;
                    new_count += 1;
                }
                DiffOp::Delete(_) => old_count += 1,
                DiffOp::Insert(_) => new_count += 1,
            }
        }
        let raw_old_start = slice[0].0;
        let raw_new_start = slice[0].1;
        let old_start = if old_count == 0 {
            raw_old_start.saturating_sub(1)
        } else {
            raw_old_start
        };
        let new_start = if new_count == 0 {
            raw_new_start.saturating_sub(1)
        } else {
            raw_new_start
        };

        let _ = writeln!(
            unified,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        for (_, _, op) in slice {
            match op {
                DiffOp::Equal(line) => {
                    let _ = writeln!(unified, " {line}");
                }
                DiffOp::Delete(line) => {
                    let _ = writeln!(unified, "-{line}");
                }
                DiffOp::Insert(line) => {
                    let _ = writeln!(unified, "+{line}");
                }
            }
        }
    }

    UnifiedDiff {
        identical: false,
        stats: DiffStats {
            additions,
            deletions,
            unchanged,
        },
        unified,
    }
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.lines().collect()
    }
}

fn myers_diff<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<DiffOp<'a>> {
    let n = a.len();
    let m = b.len();
    if n == 0 {
        return b.iter().map(|&line| DiffOp::Insert(line)).collect();
    }
    if m == 0 {
        return a.iter().map(|&line| DiffOp::Delete(line)).collect();
    }

    let max_d = (n + m).min(MAX_MYERS_EDIT_DISTANCE);
    let offset = max_d as isize;
    let mut v = vec![0usize; 2 * max_d + 1];
    let mut trace: Vec<Vec<usize>> = Vec::new();

    for d in 0..=max_d {
        trace.push(v.clone());
        let d_isize = d as isize;
        let mut k = -d_isize;
        while k <= d_isize {
            let idx = (k + offset) as usize;
            let mut x = if k == -d_isize || (k != d_isize && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = (x as isize - k) as usize;
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x == n && y == m {
                return backtrack(&trace, a, b, offset);
            }
            k += 2;
        }
    }

    // Fallback when edit distance exceeds MAX_MYERS_EDIT_DISTANCE.
    let mut ops = Vec::with_capacity(n + m);
    for &line in a {
        ops.push(DiffOp::Delete(line));
    }
    for &line in b {
        ops.push(DiffOp::Insert(line));
    }
    ops
}

fn backtrack<'a>(
    trace: &[Vec<usize>],
    a: &[&'a str],
    b: &[&'a str],
    offset: isize,
) -> Vec<DiffOp<'a>> {
    let mut x = a.len();
    let mut y = b.len();
    let mut ops = Vec::new();

    for d in (0..trace.len()).rev() {
        let v = &trace[d];
        let k = x as isize - y as isize;
        let d_isize = d as isize;
        if d == 0 {
            while x > 0 && y > 0 {
                x -= 1;
                y -= 1;
                ops.push(DiffOp::Equal(a[x]));
            }
            break;
        }

        let prev_k = if k == -d_isize
            || (k != d_isize && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize])
        {
            k + 1
        } else {
            k - 1
        };
        let prev_x = v[(prev_k + offset) as usize];
        let prev_y = (prev_x as isize - prev_k) as usize;

        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            ops.push(DiffOp::Equal(a[x]));
        }

        if x == prev_x {
            y -= 1;
            ops.push(DiffOp::Insert(b[y]));
        } else {
            x -= 1;
            ops.push(DiffOp::Delete(a[x]));
        }
        x = prev_x;
        y = prev_y;
    }

    ops.reverse();
    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_texts_produce_empty_diff() {
        let result = unified_diff("old", "line 1\nline 2\n", "new", "line 1\nline 2\n", 3);
        assert!(result.identical);
        assert_eq!(
            result.stats,
            DiffStats {
                additions: 0,
                deletions: 0,
                unchanged: 2
            }
        );
        assert!(result.unified.is_empty());
    }

    #[test]
    fn computes_minimal_unified_diff_with_multiple_hunks() {
        let old = (1..=12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = [
            "line 1",
            "line 2 changed",
            "line 3",
            "line 4",
            "line 5",
            "line 6",
            "line 7",
            "line 8",
            "line 9",
            "line 10",
            "line 11",
            "line 11.5 inserted",
            "line 12",
        ]
        .join("\n");

        let diff = unified_diff("review (v1)", &old, "review (current)", &new, 1);
        assert!(!diff.identical);
        assert_eq!(diff.stats.additions, 2);
        assert_eq!(diff.stats.deletions, 1);
        assert_eq!(diff.stats.unchanged, 11);
        assert!(
            diff.unified
                .contains("--- review (v1)\n+++ review (current)\n")
        );
        assert!(diff.unified.contains("-line 2\n+line 2 changed\n"));
        assert!(diff.unified.contains("+line 11.5 inserted\n"));
        // Two separate hunks when context is 1 and changes are far apart.
        assert_eq!(diff.unified.matches("@@ ").count(), 2);
    }

    #[test]
    fn handles_zero_context_insertions_deletions_and_trailing_newline_changes() {
        let zero_ctx = unified_diff("a", "alpha\nbeta\ngamma", "b", "alpha\nBETA\ngamma", 0);
        assert_eq!(zero_ctx.stats.additions, 1);
        assert_eq!(zero_ctx.stats.deletions, 1);
        assert!(zero_ctx.unified.contains("@@ -2,1 +2,1 @@\n-beta\n+BETA\n"));

        let pure_insert = unified_diff("a", "", "b", "first\nsecond", 3);
        assert_eq!(pure_insert.stats.additions, 2);
        assert_eq!(pure_insert.stats.deletions, 0);
        assert!(
            pure_insert
                .unified
                .contains("@@ -0,0 +1,2 @@\n+first\n+second\n")
        );

        let pure_delete = unified_diff("a", "gone", "b", "", 3);
        assert_eq!(pure_delete.stats.additions, 0);
        assert_eq!(pure_delete.stats.deletions, 1);
        assert!(pure_delete.unified.contains("@@ -1,1 +0,0 @@\n-gone\n"));

        let newline_only = unified_diff("a", "hello", "b", "hello\n", 3);
        assert!(!newline_only.identical);
        assert!(newline_only.unified.contains("trailing newline"));
    }
}
