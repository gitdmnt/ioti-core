//! Line diffs for the hashline edit tool (omp `pi-diff` runs, `diff_string.rs`): the numbered
//! diff of an edit and the compact preview the model gets back.

use std::collections::HashMap;

/// A maximal run of equal, added or removed lines (jsdiff shape: removals precede additions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub added: bool,
    pub removed: bool,
    pub count: u32,
}

/// Edit distance up to which the exact Myers diff runs (omp `CARRY_MAX_EDITS`).
pub const MAX_EDITS: usize = 1024;

fn intern<'a>(old: &[&'a str], new: &[&'a str]) -> (Vec<u32>, Vec<u32>) {
    let mut ids: HashMap<&'a str, u32> = HashMap::new();
    let mut id = |line: &'a str| {
        let next = ids.len() as u32;
        *ids.entry(line).or_insert(next)
    };
    (
        old.iter().map(|l| id(l)).collect(),
        new.iter().map(|l| id(l)).collect(),
    )
}

fn push(runs: &mut Vec<Run>, added: bool, removed: bool, count: usize) {
    if count == 0 {
        return;
    }
    if let Some(last) = runs.last_mut()
        && last.added == added
        && last.removed == removed
    {
        last.count += count as u32;
        return;
    }
    runs.push(Run {
        added,
        removed,
        count: count as u32,
    });
}

/// Myers O(ND) over the differing middle; `None` past `MAX_EDITS`.
fn myers(a: &[u32], b: &[u32]) -> Option<Vec<Run>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = (n + m) as usize;
    let off = max as isize;
    let mut v = vec![0isize; 2 * max + 2];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'outer: for d in 0..=max.min(MAX_EDITS) as isize {
        trace.push(v[(off - d) as usize..=(off + d) as usize].to_vec());
        let mut k = -d;
        while k <= d {
            let mut x =
                if k == -d || (k != d && v[(off + k - 1) as usize] < v[(off + k + 1) as usize]) {
                    v[(off + k + 1) as usize]
                } else {
                    v[(off + k - 1) as usize] + 1
                };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[(off + k) as usize] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }
    let d_end = found?;
    // Walk back; ops are collected in reverse: 0 equal, 1 added, 2 removed.
    let mut ops: Vec<u8> = Vec::with_capacity((n + m) as usize);
    let (mut x, mut y) = (n, m);
    for d in (1..=d_end).rev() {
        let snap = &trace[d as usize];
        let at = |k: isize| snap[(k + d) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && at(k - 1) < at(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = at(prev_k);
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            ops.push(0);
            x -= 1;
            y -= 1;
        }
        if x == prev_x {
            ops.push(1);
            y -= 1;
        } else {
            ops.push(2);
            x -= 1;
        }
    }
    while x > 0 && y > 0 {
        ops.push(0);
        x -= 1;
        y -= 1;
    }
    ops.reverse();
    let mut runs = Vec::new();
    let mut i = 0;
    while i < ops.len() {
        if ops[i] == 0 {
            let start = i;
            while i < ops.len() && ops[i] == 0 {
                i += 1;
            }
            push(&mut runs, false, false, i - start);
        } else {
            let (mut removed, mut added) = (0, 0);
            while i < ops.len() && ops[i] != 0 {
                if ops[i] == 2 {
                    removed += 1;
                } else {
                    added += 1;
                }
                i += 1;
            }
            push(&mut runs, false, true, removed);
            push(&mut runs, true, false, added);
        }
    }
    Some(runs)
}

/// Runs turning `old` into `new`; `None` when the edit distance exceeds `MAX_EDITS`.
pub fn line_runs_within(old: &[&str], new: &[&str]) -> Option<Vec<Run>> {
    let (a, b) = intern(old, new);
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let middle = myers(&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix])?;
    let mut runs = Vec::new();
    push(&mut runs, false, false, prefix);
    for run in middle {
        push(&mut runs, run.added, run.removed, run.count as usize);
    }
    push(&mut runs, false, false, suffix);
    Some(runs)
}

/// Runs turning `old` into `new`.
pub fn line_runs(old: &[&str], new: &[&str]) -> Vec<Run> {
    if let Some(runs) = line_runs_within(old, new) {
        return runs;
    }
    // ponytail: past MAX_EDITS the middle is one removed block and one added block instead of a
    // minimal diff. Rewrites that large only cost a coarser preview and fewer carried seen lines.
    let prefix = old.iter().zip(new).take_while(|(x, y)| x == y).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let mut runs = Vec::new();
    push(&mut runs, false, false, prefix);
    push(&mut runs, false, true, old.len() - prefix - suffix);
    push(&mut runs, true, false, new.len() - prefix - suffix);
    push(&mut runs, false, false, suffix);
    runs
}

/// Runs between two texts split on `\n` (the trailing empty piece included).
pub fn line_runs_str(old: &str, new: &str) -> Vec<Run> {
    let a: Vec<&str> = old.split('\n').collect();
    let b: Vec<&str> = new.split('\n').collect();
    line_runs(&a, &b)
}

/// Lines with their terminator, so a changed final newline shows as a changed line.
fn tokens(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// omp `generate_diff_string`: a numbered diff with `context` unchanged lines around each
/// change. Rows are `+N|text` (new numbering), `-N|text` and ` N|text` (old numbering), with
/// an empty row between hunks.
pub fn generate_diff(old: &str, new: &str, context: usize) -> String {
    let (old_tokens, new_tokens) = (tokens(old), tokens(new));
    let runs = line_runs(&old_tokens, &new_tokens);
    let strip = |t: &[&str]| -> Vec<String> {
        t.iter()
            .map(|l| l.strip_suffix('\n').unwrap_or(l).to_string())
            .collect()
    };
    let (old_rows, new_rows) = (strip(&old_tokens), strip(&new_tokens));
    let mut out: Vec<String> = Vec::new();
    let (mut old_no, mut new_no) = (1u32, 1u32);
    let (mut old_pos, mut new_pos) = (0usize, 0usize);
    let mut last_change = false;
    let mut gap = false;
    let row = |out: &mut Vec<String>, gap: &mut bool, text: String| {
        if *gap && !out.is_empty() {
            out.push(String::new());
        }
        *gap = false;
        out.push(text);
    };
    for (index, run) in runs.iter().enumerate() {
        let count = run.count as usize;
        if run.removed {
            for line in &old_rows[old_pos..old_pos + count] {
                row(&mut out, &mut gap, format!("-{old_no}|{line}"));
                old_no += 1;
            }
            old_pos += count;
            last_change = true;
        } else if run.added {
            for line in &new_rows[new_pos..new_pos + count] {
                row(&mut out, &mut gap, format!("+{new_no}|{line}"));
                new_no += 1;
            }
            new_pos += count;
            last_change = true;
        } else {
            let next_change = runs.get(index + 1).is_some_and(|r| r.added || r.removed);
            let raw = &new_rows[new_pos..new_pos + count];
            let head = if last_change { context.min(count) } else { 0 };
            let tail = if next_change {
                context.min(count - head)
            } else {
                0
            };
            for (i, line) in raw.iter().enumerate() {
                if i < head || i >= count - tail {
                    row(&mut out, &mut gap, format!(" {}|{line}", old_no + i as u32));
                } else {
                    gap = true;
                }
            }
            old_no += count as u32;
            new_no += count as u32;
            old_pos += count;
            new_pos += count;
            last_change = false;
        }
    }
    out.join("\n")
}

const ELISION: &str = "…";

fn append_preview_line(out: &mut Vec<String>, line: &str) {
    let line = if matches!(line, "" | "..." | "…" | "+…") {
        ELISION
    } else {
        line
    };
    if line == ELISION && out.last().is_none_or(|l| l == ELISION) {
        return;
    }
    out.push(line.to_string());
}

fn append_added_run(out: &mut Vec<String>, run: &[String], edge: usize) {
    if run.len() <= edge * 2 + 1 {
        for line in run {
            append_preview_line(out, line);
        }
        return;
    }
    for line in &run[..edge] {
        append_preview_line(out, line);
    }
    append_preview_line(out, ELISION);
    for line in &run[run.len() - edge..] {
        append_preview_line(out, line);
    }
}

/// omp `build_compact_diff_preview`: the post-edit view of a numbered diff as `N:text` rows in
/// the new numbering (added and context lines; removed lines are dropped, gaps become `…`).
/// Added runs longer than `2 * edge + 1` keep `edge` rows at each end.
pub fn compact_preview(diff: &str, edge: usize) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut added_run: Vec<String> = Vec::new();
    let (mut added, mut removed) = (0i64, 0i64);
    let lines: Vec<&str> = if diff.is_empty() {
        Vec::new()
    } else {
        diff.split('\n').collect()
    };
    for line in lines {
        let parsed = line.split_at_checked(1).and_then(|(prefix, body)| {
            let (number, content) = body.split_once('|')?;
            Some((prefix, number.parse::<i64>().ok()?, content))
        });
        match parsed {
            Some(("+", number, content)) => {
                added += 1;
                added_run.push(format!("{number}:{content}"));
            }
            Some(("-", ..)) => {
                append_added_run(&mut out, &added_run, edge);
                added_run.clear();
                removed += 1;
            }
            Some((" ", number, content)) => {
                append_added_run(&mut out, &added_run, edge);
                added_run.clear();
                append_preview_line(&mut out, &format!("{}:{content}", number + added - removed));
            }
            _ => {
                append_added_run(&mut out, &added_run, edge);
                added_run.clear();
                append_preview_line(&mut out, line);
            }
        }
    }
    append_added_run(&mut out, &added_run, edge);
    while out.last().is_some_and(|l| l == ELISION) {
        out.pop();
    }
    out.join("\n")
}
