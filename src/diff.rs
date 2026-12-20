//! Hand-rolled line-granularity unified diff.
//!
//! ## Why hand-rolled
//!
//! This stays in-tree to avoid pulling extra dependencies for a tiny amount of
//! output. For this workload (typically tens to low thousands of lines) the
//! in-tree implementation is cheap and predictable.
//!
//! ## Implementer choice — Myers
//!
//! Myers is a good fit here: it performs well for small-ish snapshots and stays
//! easy enough to audit in this repo.
//!
//! ## Output format
//!
//! GNU-compatible unified diff:
//!
//! ```text
//! --- expected
//! +++ actual
//! @@ -<a>,<b> +<c>,<d> @@
//! -removed line
//! +added line
//!  context line
//! ```
//!
//! Three lines of context around each hunk (the GNU diff `-U3` default).
//!
//! ## Size guardrails
//!
//! - Soft ceiling (10K lines per side): run full diff, no warning.
//! - Between soft and hard: run full diff and emit a warning so callers can
//!   mark snapshots as large.
//! - Above hard (100K lines): return [`DiffResult::TooLarge`] without running
//!   the full algorithm.
//!
//! The worker applies the same ceilings to a fixture's output before it
//! decides anything about the snapshot, so they hold for a missing or an
//! equal snapshot too (see [`line_count`]).
//!
//! ## Bounded memory
//!
//! The search for the shortest edit script stops after an edit budget and
//! keeps only the positions each round can reach, so memory is bounded by
//! the budget rather than by the input size; two sides further apart than
//! the budget are shown as one replaced block (see [`unified_diff`]).

/// Soft input ceiling.
pub const SOFT_LINE_CEILING: usize = 10_000;

/// Hard input ceiling.
pub const HARD_LINE_CEILING: usize = 100_000;

/// Diff outcome. The caller turns it into a verdict: `NoChange` means
/// the snapshot matched (`OK`), `Diff` a `SNAPSHOT_DIFF`, and `TooLarge`
/// a `SNAPSHOT_DIFF_TOO_LARGE`. Whether the sides are large enough for a
/// `LARGE_SNAPSHOT` warning is the caller's to decide from the line
/// counts ([`line_count`]), so it applies equally when nothing differs or
/// the snapshot is missing.
#[derive(Debug, Clone)]
pub enum DiffResult {
    /// The two inputs are byte-identical (after the splitter normalized
    /// line endings via the caller's normalizer).
    NoChange,
    /// Inputs differ. Carries the rendered unified diff.
    Diff {
        /// The unified diff as a string. Always ends with `\n`.
        diff: String,
    },
    /// Inputs exceed the hard ceiling. Carries the head of each side.
    TooLarge {
        /// Actual line count.
        actual_lines: usize,
        /// Expected line count.
        expected_lines: usize,
        /// First 100 lines of actual (or fewer if shorter), joined with
        /// `\n`.
        actual_head: String,
        /// First 100 lines of expected (or fewer if shorter).
        expected_head: String,
    },
}

/// Compute a unified diff between `expected` and `actual`. Both inputs
/// are line-split internally; trailing-newline differences do not count
/// as a diff after splitting.
///
/// The shortest edit script is searched for up to [`EDIT_BUDGET`] edits;
/// two sides that differ by more are reported as one replaced block
/// between their common first and last lines — still a correct unified
/// diff, just not a minimal one. Time and memory therefore stay bounded
/// however different the two sides are: the search keeps
/// O([`EDIT_BUDGET`]²) positions and compares lines as small integers.
pub fn unified_diff(expected: &str, actual: &str) -> DiffResult {
    if let Some(too_large) = past_hard_ceiling(expected, actual) {
        return too_large;
    }
    let expected_lines: Vec<&str> = split_lines(expected);
    let actual_lines: Vec<&str> = split_lines(actual);

    if expected_lines == actual_lines {
        return DiffResult::NoChange;
    }

    let diff = render_unified_diff(&expected_lines, &actual_lines);
    DiffResult::Diff { diff }
}

/// The number of lines of `s` as the diff counts them (see
/// [`split_lines`]): the count the size ceilings apply to.
pub fn line_count(s: &str) -> usize {
    s.lines().count()
}

/// [`DiffResult::TooLarge`] for `expected` and `actual` when either is
/// past [`HARD_LINE_CEILING`] — without diffing them — and `None`
/// otherwise. An empty `expected` stands for a snapshot that does not
/// exist.
pub fn past_hard_ceiling(expected: &str, actual: &str) -> Option<DiffResult> {
    let (expected_lines, actual_lines) = (line_count(expected), line_count(actual));
    (expected_lines.max(actual_lines) > HARD_LINE_CEILING).then(|| DiffResult::TooLarge {
        actual_lines,
        expected_lines,
        actual_head: head(&split_lines(actual), 100),
        expected_head: head(&split_lines(expected), 100),
    })
}

/// The most edits [`unified_diff`] searches the shortest script for.
/// Snapshot changes are typically a handful of lines; two sides further
/// apart than this are shown as one replaced block.
const EDIT_BUDGET: usize = 2_000;

/// Split a string into lines without trailing-newline ambiguity.
/// `lines()` is used and a trailing empty produced by a trailing
/// newline is dropped so `"a\nb\n".split_lines() == ["a", "b"]`.
fn split_lines(s: &str) -> Vec<&str> {
    s.lines().collect()
}

fn head(lines: &[&str], n: usize) -> String {
    lines.iter().take(n).copied().collect::<Vec<_>>().join("\n")
}

/// Compute the edit script and render it as a unified diff with 3 lines
/// of context.
fn render_unified_diff(a: &[&str], b: &[&str]) -> String {
    let ops = edit_script(a, b, EDIT_BUDGET);
    let hunks = ops_to_hunks(&ops, a, b, 3);
    let mut out = String::new();
    out.push_str("--- expected\n+++ actual\n");
    for hunk in hunks {
        out.push_str(&hunk.render());
    }
    out
}

/// Each distinct line of `a` and `b` as a small integer, so the search
/// compares integers rather than strings.
fn interned<'a>(a: &[&'a str], b: &[&'a str]) -> (Vec<u32>, Vec<u32>) {
    let mut ids: std::collections::HashMap<&'a str, u32> = std::collections::HashMap::new();
    let mut id_of = |line: &'a str| {
        let next = ids.len() as u32;
        *ids.entry(line).or_insert(next)
    };
    let a = a.iter().map(|line| id_of(line)).collect();
    let b = b.iter().map(|line| id_of(line)).collect();
    (a, b)
}

/// The edit script from `a` to `b`: the shortest one when it needs at
/// most `budget` edits, otherwise the lines between the common first and
/// last lines deleted and inserted as one block.
fn edit_script(a: &[&str], b: &[&str], budget: usize) -> Vec<Op> {
    let (a_ids, b_ids) = interned(a, b);
    if let Some(ops) = myers_diff(&a_ids, &b_ids, budget) {
        return ops;
    }
    let prefix = a_ids.iter().zip(&b_ids).take_while(|(x, y)| x == y).count();
    let suffix = a_ids[prefix..]
        .iter()
        .rev()
        .zip(b_ids[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let mut ops = Vec::with_capacity(a.len() + b.len());
    ops.extend((0..prefix).map(|i| Op::Equal { a: i, b: i }));
    ops.extend((prefix..a.len() - suffix).map(|i| Op::Delete { a: i }));
    ops.extend((prefix..b.len() - suffix).map(|j| Op::Insert { b: j }));
    ops.extend((0..suffix).map(|k| Op::Equal {
        a: a.len() - suffix + k,
        b: b.len() - suffix + k,
    }));
    ops
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    /// Line at (a_idx, b_idx) is unchanged.
    Equal { a: usize, b: usize },
    /// Line at a_idx in `a` was deleted.
    Delete { a: usize },
    /// Line at b_idx in `b` was inserted.
    Insert { b: usize },
}

/// The furthest-reaching positions of one round `d` of the search: for
/// each diagonal `k` in `-d..=d` of the same parity as `d` (a diagonal
/// is `x - y`), the furthest `x` reached with `d` edits. Only those
/// `d + 1` diagonals are reachable in round `d`, so the round keeps
/// exactly them.
struct Round(Vec<u32>);

impl Round {
    fn at(&self, d: isize, k: isize) -> isize {
        self.0[((k + d) / 2) as usize] as isize
    }
}

/// Myers' O(ND) shortest edit script (Eugene W. Myers, 1986): the edit
/// script as `Equal` / `Delete` / `Insert` operations in order, or `None`
/// when it needs more than `budget` edits. The rounds kept for the
/// backtrack hold `d + 1` positions each, so memory is
/// O(min(D, `budget`)²), never O((N + M)²).
fn myers_diff(a: &[u32], b: &[u32], budget: usize) -> Option<Vec<Op>> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let max = n + m;
    let mut trace: Vec<Round> = Vec::new();
    for d in 0..=max.min(budget as isize) {
        let mut round = Round(vec![0; (d + 1) as usize]);
        for k in (-d..=d).step_by(2) {
            let mut x = if d == 0 {
                0
            } else {
                let previous = &trace[(d - 1) as usize];
                if k == -d || (k != d && previous.at(d - 1, k - 1) < previous.at(d - 1, k + 1)) {
                    previous.at(d - 1, k + 1)
                } else {
                    previous.at(d - 1, k - 1) + 1
                }
            };
            let mut y = x - k;
            // Snake.
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            round.0[((k + d) / 2) as usize] = x as u32;
            if x >= n && y >= m {
                trace.push(round);
                return Some(backtrack(&trace, n, m));
            }
        }
        trace.push(round);
    }
    None
}

/// Walk the rounds of [`myers_diff`] back from `(n, m)` to `(0, 0)`.
fn backtrack(trace: &[Round], n: isize, m: isize) -> Vec<Op> {
    let mut x = n;
    let mut y = m;
    let mut ops: Vec<Op> = Vec::new();
    for d in (0..trace.len() as isize).rev() {
        let k = x - y;
        let (prev_x, prev_y, down) = if d == 0 {
            (0, 0, false)
        } else {
            let previous = &trace[(d - 1) as usize];
            let down = k == -d || (k != d && previous.at(d - 1, k - 1) < previous.at(d - 1, k + 1));
            let prev_k = if down { k + 1 } else { k - 1 };
            let prev_x = previous.at(d - 1, prev_k);
            (prev_x, prev_x - prev_k, down)
        };
        // Snake portion: emit Equal ops back to where this round's edit
        // ended.
        let (edit_x, edit_y) = if d == 0 {
            (0, 0)
        } else if down {
            (prev_x, prev_y + 1)
        } else {
            (prev_x + 1, prev_y)
        };
        while x > edit_x && y > edit_y {
            ops.push(Op::Equal {
                a: (x - 1) as usize,
                b: (y - 1) as usize,
            });
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if down {
                ops.push(Op::Insert {
                    b: (y - 1) as usize,
                });
            } else {
                ops.push(Op::Delete {
                    a: (x - 1) as usize,
                });
            }
        }
        x = prev_x;
        y = prev_y;
    }
    ops.reverse();
    ops
}

#[derive(Debug)]
struct Hunk<'a> {
    a_start: usize, // 1-based
    a_count: usize,
    b_start: usize, // 1-based
    b_count: usize,
    lines: Vec<HunkLine<'a>>,
}

#[derive(Debug)]
enum HunkLine<'a> {
    Context(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

impl<'a> Hunk<'a> {
    fn render(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            self.a_start, self.a_count, self.b_start, self.b_count
        ));
        for line in &self.lines {
            match line {
                HunkLine::Context(t) => {
                    s.push(' ');
                    s.push_str(t);
                    s.push('\n');
                }
                HunkLine::Delete(t) => {
                    s.push('-');
                    s.push_str(t);
                    s.push('\n');
                }
                HunkLine::Insert(t) => {
                    s.push('+');
                    s.push_str(t);
                    s.push('\n');
                }
            }
        }
        s
    }
}

/// Group an op script into unified-diff hunks with `context` lines of
/// surrounding equal context (GNU `-U` default is 3).
fn ops_to_hunks<'a>(
    ops: &[Op],
    a: &'a [&'a str],
    b: &'a [&'a str],
    context: usize,
) -> Vec<Hunk<'a>> {
    if ops.is_empty() {
        return Vec::new();
    }
    // Group consecutive non-Equal ops into "change runs," extend each
    // by `context` Equal ops on either side, and merge runs that
    // overlap after extension.
    let mut runs: Vec<(usize, usize)> = Vec::new(); // (start, end) op indices, inclusive
    let mut i = 0;
    while i < ops.len() {
        if matches!(ops[i], Op::Equal { .. }) {
            i += 1;
            continue;
        }
        let start = i;
        while i < ops.len() && !matches!(ops[i], Op::Equal { .. }) {
            i += 1;
        }
        let end = i - 1;
        runs.push((start, end));
    }
    if runs.is_empty() {
        return Vec::new();
    }
    let mut extended: Vec<(usize, usize)> = Vec::new();
    for (s, e) in &runs {
        let new_s = s.saturating_sub(context);
        let new_e = (*e + context).min(ops.len() - 1);
        if let Some(last) = extended.last_mut()
            && new_s <= last.1 + 1
        {
            last.1 = last.1.max(new_e);
            continue;
        }
        extended.push((new_s, new_e));
    }

    let mut hunks: Vec<Hunk<'a>> = Vec::new();
    for (start, end) in extended {
        // Find first a-index and b-index covered by this hunk.
        let mut a_start: Option<usize> = None;
        let mut b_start: Option<usize> = None;
        for op in &ops[start..=end] {
            match op {
                Op::Equal { a: ai, b: bi } => {
                    a_start.get_or_insert(*ai);
                    b_start.get_or_insert(*bi);
                }
                Op::Delete { a: ai } => {
                    a_start.get_or_insert(*ai);
                    // b advances 0; keep current b_start or next-equal's
                }
                Op::Insert { b: bi } => {
                    b_start.get_or_insert(*bi);
                }
            }
            if a_start.is_some() && b_start.is_some() {
                break;
            }
        }
        let a_start_idx = a_start.unwrap_or(0);
        let b_start_idx = b_start.unwrap_or(0);

        let mut lines: Vec<HunkLine<'a>> = Vec::new();
        let mut a_count = 0usize;
        let mut b_count = 0usize;
        for op in &ops[start..=end] {
            match op {
                Op::Equal { a: ai, b: _ } => {
                    lines.push(HunkLine::Context(a[*ai]));
                    a_count += 1;
                    b_count += 1;
                }
                Op::Delete { a: ai } => {
                    lines.push(HunkLine::Delete(a[*ai]));
                    a_count += 1;
                }
                Op::Insert { b: bi } => {
                    lines.push(HunkLine::Insert(b[*bi]));
                    b_count += 1;
                }
            }
        }
        hunks.push(Hunk {
            a_start: a_start_idx + 1,
            a_count,
            b_start: b_start_idx + 1,
            b_count,
            lines,
        });
    }
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_inputs_no_change() {
        match unified_diff("a\nb\nc", "a\nb\nc") {
            DiffResult::NoChange => {}
            other => panic!("expected NoChange, got {other:?}"),
        }
    }

    #[test]
    fn single_line_change_renders_unified_diff() {
        let a = "alpha\nbeta\ngamma";
        let b = "alpha\nBETA\ngamma";
        match unified_diff(a, b) {
            DiffResult::Diff { diff } => {
                assert!(diff.starts_with("--- expected\n+++ actual\n"));
                assert!(diff.contains("-beta"));
                assert!(diff.contains("+BETA"));
                assert!(diff.contains("@@"));
            }
            other => panic!("expected Diff, got {other:?}"),
        }
    }

    #[test]
    fn pure_insertion_renders() {
        let a = "alpha\ngamma";
        let b = "alpha\nbeta\ngamma";
        match unified_diff(a, b) {
            DiffResult::Diff { diff, .. } => {
                assert!(diff.contains("+beta"));
            }
            other => panic!("expected Diff, got {other:?}"),
        }
    }

    #[test]
    fn pure_deletion_renders() {
        let a = "alpha\nbeta\ngamma";
        let b = "alpha\ngamma";
        match unified_diff(a, b) {
            DiffResult::Diff { diff, .. } => {
                assert!(diff.contains("-beta"));
            }
            other => panic!("expected Diff, got {other:?}"),
        }
    }

    #[test]
    fn over_hard_ceiling_returns_too_large() {
        let large_a: String = (0..(HARD_LINE_CEILING + 1))
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let large_b = format!("changed\n{large_a}");
        match unified_diff(&large_a, &large_b) {
            DiffResult::TooLarge {
                actual_lines,
                expected_lines,
                actual_head,
                expected_head,
            } => {
                assert!(actual_lines >= HARD_LINE_CEILING);
                assert!(expected_lines >= HARD_LINE_CEILING);
                assert!(actual_head.lines().count() <= 100);
                assert!(expected_head.lines().count() <= 100);
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[test]
    fn between_soft_and_hard_still_diffs() {
        let a: String = (0..(SOFT_LINE_CEILING + 1000))
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut b = a.clone();
        b.push_str("\nextra");
        match unified_diff(&a, &b) {
            DiffResult::Diff { diff } => assert!(diff.ends_with("+extra\n"), "{diff}"),
            other => panic!("expected Diff, got {other:?}"),
        }
    }

    /// The shortest-script search as it ran before its memory was
    /// bounded: one full `V` array per round. The bounded search must find
    /// exactly its script, so diffs within the budget read as they did.
    fn reference_myers(a: &[u32], b: &[u32]) -> Vec<Op> {
        let n = a.len();
        let m = b.len();
        let max = n + m;
        if max == 0 {
            return Vec::new();
        }
        let mut v: Vec<isize> = vec![0; 2 * max + 1];
        let mut trace: Vec<Vec<isize>> = Vec::new();
        let offset = max as isize;
        'outer: for d in 0..=max as isize {
            for k in (-d..=d).step_by(2) {
                let k_idx = (k + offset) as usize;
                let mut x = if k == -d
                    || (k != d && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize])
                {
                    v[(k + 1 + offset) as usize]
                } else {
                    v[(k - 1 + offset) as usize] + 1
                };
                let mut y = x - k;
                while x < n as isize && y < m as isize && a[x as usize] == b[y as usize] {
                    x += 1;
                    y += 1;
                }
                v[k_idx] = x;
                if x >= n as isize && y >= m as isize {
                    trace.push(v.clone());
                    break 'outer;
                }
            }
            trace.push(v.clone());
        }
        let mut x = n as isize;
        let mut y = m as isize;
        let mut ops: Vec<Op> = Vec::new();
        for d in (0..trace.len() as isize).rev() {
            let v = &trace[d as usize];
            let k = x - y;
            let prev_k = if k == -d
                || (k != d && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize])
            {
                k + 1
            } else {
                k - 1
            };
            let prev_x = v[(prev_k + offset) as usize];
            let prev_y = prev_x - prev_k;
            while x > prev_x && y > prev_y {
                ops.push(Op::Equal {
                    a: (x - 1) as usize,
                    b: (y - 1) as usize,
                });
                x -= 1;
                y -= 1;
            }
            if d > 0 {
                if x == prev_x {
                    ops.push(Op::Insert {
                        b: (y - 1) as usize,
                    });
                } else {
                    ops.push(Op::Delete {
                        a: (x - 1) as usize,
                    });
                }
            }
            x = prev_x;
            y = prev_y;
        }
        ops.reverse();
        ops
    }

    /// A deterministic pseudo-random sequence (xorshift), so the cases
    /// below are the same on every run.
    fn sequence(seed: u64, len: usize, alphabet: u32) -> Vec<u32> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % u64::from(alphabet)) as u32
            })
            .collect()
    }

    /// The `b` side an edit script rebuilds from `a`, checking that it
    /// visits every line of both sides once, in order.
    fn apply(ops: &[Op], a: &[u32], b: &[u32]) -> Vec<u32> {
        let (mut next_a, mut next_b) = (0, 0);
        let mut out = Vec::new();
        for op in ops {
            match *op {
                Op::Equal { a: i, b: j } => {
                    assert_eq!((i, j), (next_a, next_b));
                    assert_eq!(a[i], b[j]);
                    out.push(a[i]);
                    next_a += 1;
                    next_b += 1;
                }
                Op::Delete { a: i } => {
                    assert_eq!(i, next_a);
                    next_a += 1;
                }
                Op::Insert { b: j } => {
                    assert_eq!(j, next_b);
                    out.push(b[j]);
                    next_b += 1;
                }
            }
        }
        assert_eq!((next_a, next_b), (a.len(), b.len()));
        out
    }

    #[test]
    fn the_bounded_search_finds_the_scripts_the_full_search_found() {
        for seed in 0..400 {
            let a = sequence(seed, (seed % 23) as usize, 3);
            let b = sequence(seed + 1_000, (seed % 17) as usize, 3);
            let ops = myers_diff(&a, &b, EDIT_BUDGET).expect("within the budget");
            assert_eq!(ops, reference_myers(&a, &b), "seed {seed}");
            assert_eq!(apply(&ops, &a, &b), b, "seed {seed}");
        }
    }

    /// Past the budget, the lines between the common first and last lines
    /// are one replaced block — still a script that rebuilds the actual
    /// side.
    #[test]
    fn sides_past_the_edit_budget_are_one_replaced_block() {
        fn lines(text: &str) -> Vec<&str> {
            text.split(',').collect()
        }
        let (a, b) = (lines("keep,x1,x2,x3,tail"), lines("keep,y1,y2,y3,tail"));
        let ops = edit_script(&a, &b, 2);
        assert_eq!(
            ops,
            [
                Op::Equal { a: 0, b: 0 },
                Op::Delete { a: 1 },
                Op::Delete { a: 2 },
                Op::Delete { a: 3 },
                Op::Insert { b: 1 },
                Op::Insert { b: 2 },
                Op::Insert { b: 3 },
                Op::Equal { a: 4, b: 4 },
            ]
        );
        for seed in 0..200 {
            let a = sequence(seed, 40, 4);
            let b = sequence(seed + 7, 35, 4);
            let a_text: Vec<String> = a.iter().map(|id| id.to_string()).collect();
            let b_text: Vec<String> = b.iter().map(|id| id.to_string()).collect();
            let a_lines: Vec<&str> = a_text.iter().map(String::as_str).collect();
            let b_lines: Vec<&str> = b_text.iter().map(String::as_str).collect();
            let (a_ids, b_ids) = interned(&a_lines, &b_lines);
            for budget in [0, 3, EDIT_BUDGET] {
                let ops = edit_script(&a_lines, &b_lines, budget);
                assert_eq!(
                    apply(&ops, &a_ids, &b_ids),
                    b_ids,
                    "seed {seed}, budget {budget}"
                );
            }
        }
    }

    /// Two large sides that differ everywhere: the search stops at its
    /// budget and the diff is one replaced block, quickly and in bounded
    /// memory (the unbounded search kept a `V` array of every line of both
    /// sides for every round — gigabytes here).
    #[test]
    fn large_sides_that_differ_everywhere_diff_in_bounded_memory() {
        let a: String = (0..50_000).map(|i| format!("old {i}\n")).collect();
        let b: String = (0..50_000).map(|i| format!("new {i}\n")).collect();
        let started = std::time::Instant::now();
        match unified_diff(&a, &b) {
            DiffResult::Diff { diff } => {
                assert!(
                    diff.starts_with("--- expected\n+++ actual\n@@ -1,50000 +1,50000 @@\n-old 0\n")
                );
                assert_eq!(diff.lines().count(), 3 + 100_000);
            }
            other => panic!("expected Diff, got {other:?}"),
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn line_counts_follow_the_diffs_split() {
        assert_eq!(line_count(""), 0);
        assert_eq!(line_count("a"), 1);
        assert_eq!(line_count("a\nb\n"), 2);
        assert_eq!(line_count("a\r\nb"), 2);
        assert_eq!(line_count("\n\n"), 2);
    }

    #[test]
    fn diff_format_has_gnu_compatible_header() {
        let a = "x\ny";
        let b = "x\nY";
        match unified_diff(a, b) {
            DiffResult::Diff { diff, .. } => {
                assert!(diff.starts_with("--- expected\n+++ actual\n"));
                let header_line = diff
                    .lines()
                    .find(|l| l.starts_with("@@"))
                    .expect("hunk header present");
                // Shape: `@@ -A,B +C,D @@`
                assert!(header_line.starts_with("@@ -"));
                assert!(header_line.ends_with("@@"));
            }
            other => panic!("expected Diff, got {other:?}"),
        }
    }
}
