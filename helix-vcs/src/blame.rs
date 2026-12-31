use std::ops::Range;

use helix_core::{Rope, RopeSlice};
use imara_diff::{Algorithm, Diff, Hunk, IndentHeuristic, IndentLevel, InternedInput, Interner};

/// Metadata for a single commit referenced by blame lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameCommit {
    /// Full hex commit hash.
    pub id: String,
    /// Abbreviated commit hash (8 chars).
    pub short_id: String,
    /// Author display name.
    pub author: String,
    /// Author email.
    pub author_email: String,
    /// Author Unix timestamp in seconds.
    pub timestamp: i64,
    /// Short date `YYYY-MM-DD`.
    pub date: String,
    /// First line (title) of the commit message.
    pub summary: String,
    /// First parent commit full hex hash (if not a root commit).
    pub parent_id: Option<String>,
}

/// Blame attribution for a single 0-indexed line in the blamed file revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameLine {
    /// Index into [`BlameInfo::commits`].
    pub commit_idx: usize,
    /// 0-indexed line number in the introducing commit's file.
    pub orig_line: u32,
    /// Repo-relative path of the file in the introducing commit (tracks renames).
    pub source_path: String,
}

/// Complete blame data for a file at a specific revision (default: `HEAD`).
#[derive(Debug, Clone)]
pub struct BlameInfo {
    /// Full hex hash of the revision that was blamed.
    pub revision: String,
    /// Abbreviated hash of the blamed revision.
    pub short_revision: String,
    /// Repo-relative path of the blamed file at `revision`.
    pub repo_path: String,
    /// True if `revision` equals the repository's `HEAD`.
    pub is_head: bool,
    /// Unique commits referenced by [`Self::lines`].
    pub commits: Vec<BlameCommit>,
    /// One entry per 0-indexed line of the blamed file.
    pub lines: Vec<BlameLine>,
    /// File contents at `revision`, used to map current dirty buffer lines onto `lines`.
    pub base_text: Rope,
    /// Minimum author timestamp across `commits` (for age shading).
    pub min_timestamp: i64,
    /// Maximum author timestamp across `commits` (for age shading).
    pub max_timestamp: i64,
}

impl BlameInfo {
    pub fn line_commit(&self, base_line: usize) -> Option<(&BlameLine, &BlameCommit)> {
        let blame_line = self.lines.get(base_line)?;
        let commit = self.commits.get(blame_line.commit_idx)?;
        Some((blame_line, commit))
    }
}

/// Maps 0-indexed line numbers in a (possibly edited) document buffer onto
/// 0-indexed line numbers in [`BlameInfo::lines`].
#[derive(Debug, Clone, Default)]
pub struct BlameLineMap {
    hunks: Vec<Hunk>,
    /// `deltas[i]` is the cumulative `before.len() - after.len()` for `hunks[..i]`.
    deltas: Vec<i64>,
}

impl BlameLineMap {
    /// Computes the line mapping from `current` buffer lines back to `base` blamed lines
    /// directly over [`RopeSlice`] lines without copying either rope into a `String`.
    pub fn compute(base: &Rope, current: &Rope) -> Self {
        if base.len_bytes() == current.len_bytes() && base == current {
            return Self::default();
        }

        let mut input: InternedInput<RopeSlice<'_>> = InternedInput {
            before: Vec::with_capacity(base.len_lines()),
            after: Vec::with_capacity(current.len_lines()),
            interner: Interner::new(base.len_lines() + current.len_lines()),
        };
        input.update_before(base.lines());
        input.update_after(current.lines());

        let mut diff = Diff::compute(Algorithm::Histogram, &input);
        diff.postprocess_with(
            &input.before,
            &input.after,
            IndentHeuristic::new(|token| {
                IndentLevel::for_ascii_line(input.interner[token].bytes(), 4)
            }),
        );

        let hunks: Vec<Hunk> = diff.hunks().collect();
        let mut deltas = Vec::with_capacity(hunks.len() + 1);
        let mut acc = 0i64;
        deltas.push(0);
        for hunk in &hunks {
            acc += hunk.before.len() as i64 - hunk.after.len() as i64;
            deltas.push(acc);
        }

        Self { hunks, deltas }
    }

    /// Returns `Some(base_line)` if `doc_line` is unchanged from the blamed revision,
    /// or `None` if `doc_line` was inserted or modified relative to the blamed revision.
    pub fn map_doc_line(&self, doc_line: usize) -> Option<usize> {
        let line_u32 = u32::try_from(doc_line).ok()?;
        let idx = self.hunks.partition_point(|h| h.after.end <= line_u32);
        if let Some(hunk) = self.hunks.get(idx) {
            if hunk.after.start <= line_u32 {
                // `doc_line` lies inside `hunk.after.start..hunk.after.end`
                return None;
            }
        }
        let delta = self.deltas.get(idx).copied().unwrap_or(0);
        usize::try_from(doc_line as i64 + delta).ok()
    }
}

/// File change status inside a single commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed { from: String },
}

/// Per-file summary line for a commit (`--stat` equivalent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitFileStat {
    pub path: String,
    pub status: CommitFileStatus,
    pub insertions: usize,
    pub deletions: usize,
}

/// Full details of a commit for `:blame-show` (and future log/diff views).
#[derive(Debug, Clone)]
pub struct CommitDetails {
    pub id: String,
    pub short_id: String,
    pub author: String,
    pub author_email: String,
    pub date: String,
    pub timestamp: i64,
    pub parents: Vec<String>,
    pub message: String,
    pub files: Vec<CommitFileStat>,
    /// Repo-relative path of the inspected file inside this commit (if found).
    pub file_path: Option<String>,
    /// Unified diff (with context lines) for the inspected file in this commit.
    pub file_diff: Option<String>,
}

/// Formats a unified diff between `before` and `after` with `context` lines around each hunk.
///
/// If `focus_line` (0-indexed line in `after`) is given and the full diff exceeds `max_lines`,
/// hunks containing or nearest to `focus_line` are prioritized so the relevant change stays visible.
pub fn format_unified_diff(
    before: &str,
    after: &str,
    context: usize,
    focus_line: Option<u32>,
    max_lines: usize,
) -> Option<String> {
    let input = InternedInput::new(before, after);
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    let hunks: Vec<Hunk> = diff.hunks().collect();
    if hunks.is_empty() {
        return None;
    }

    let before_lines: Vec<&str> = before.lines().collect();
    let after_lines: Vec<&str> = after.lines().collect();

    // Group hunks whose context windows overlap.
    let mut groups: Vec<Range<usize>> = Vec::new();
    let mut g_start = 0usize;
    for i in 1..hunks.len() {
        let prev = &hunks[i - 1];
        let curr = &hunks[i];
        let gap_before = curr.before.start.saturating_sub(prev.before.end) as usize;
        let gap_after = curr.after.start.saturating_sub(prev.after.end) as usize;
        if gap_before > context * 2 && gap_after > context * 2 {
            groups.push(g_start..i);
            g_start = i;
        }
    }
    groups.push(g_start..hunks.len());

    // Render each group into lines.
    let render_group = |group: Range<usize>| -> (Vec<String>, Range<u32>) {
        let first = &hunks[group.start];
        let last = &hunks[group.end - 1];

        let b_start = (first.before.start as usize).saturating_sub(context);
        let b_end = ((last.before.end as usize) + context).min(before_lines.len());
        let a_start = (first.after.start as usize).saturating_sub(context);
        let a_end = ((last.after.end as usize) + context).min(after_lines.len());

        let b_count = b_end.saturating_sub(b_start);
        let a_count = a_end.saturating_sub(a_start);
        let b_hdr_start = if b_count == 0 { b_start } else { b_start + 1 };
        let a_hdr_start = if a_count == 0 { a_start } else { a_start + 1 };

        let mut lines = Vec::new();
        lines.push(format!(
            "@@ -{b_hdr_start},{b_count} +{a_hdr_start},{a_count} @@"
        ));

        let mut cur_b = b_start;
        let mut cur_a = a_start;
        for h in &hunks[group] {
            let ctx_b_end = (h.before.start as usize).min(before_lines.len());
            while cur_b < ctx_b_end {
                lines.push(format!(" {}", before_lines[cur_b]));
                cur_b += 1;
                cur_a += 1;
            }
            for idx in h.before.clone() {
                if let Some(l) = before_lines.get(idx as usize) {
                    lines.push(format!("-{l}"));
                }
            }
            cur_b = h.before.end as usize;
            for idx in h.after.clone() {
                if let Some(l) = after_lines.get(idx as usize) {
                    lines.push(format!("+{l}"));
                }
            }
            cur_a = h.after.end as usize;
        }
        while cur_b < b_end && cur_a < a_end {
            if let Some(l) = after_lines.get(cur_a) {
                lines.push(format!(" {l}"));
            }
            cur_b += 1;
            cur_a += 1;
        }

        (lines, a_start as u32..a_end as u32)
    };

    let rendered: Vec<(Vec<String>, Range<u32>)> = groups.into_iter().map(render_group).collect();
    let total_lines: usize = rendered.iter().map(|(l, _)| l.len()).sum();

    let mut out = String::new();
    if total_lines <= max_lines {
        for (lines, _) in rendered {
            for l in lines {
                out.push_str(&l);
                out.push('\n');
            }
        }
        return Some(out);
    }

    // If diff is large and a focus_line was given, prioritize the group closest to focus_line.
    let mut order: Vec<usize> = (0..rendered.len()).collect();
    if let Some(focus) = focus_line {
        order.sort_by_key(|&idx| {
            let range = &rendered[idx].1;
            if range.contains(&focus) {
                0
            } else if focus < range.start {
                range.start - focus
            } else {
                focus.saturating_sub(range.end)
            }
        });
    }

    let mut written = 0usize;
    let mut truncated = 0usize;
    for idx in order {
        let lines = &rendered[idx].0;
        for l in lines {
            if written >= max_lines {
                truncated += 1;
                continue;
            }
            out.push_str(l);
            out.push('\n');
            written += 1;
        }
    }
    if truncated > 0 {
        out.push_str(&format!("... ({truncated} more diff lines truncated)\n"));
    }

    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blame_line_map_tracks_insert_modify_delete() {
        let base = Rope::from_str("a\nb\nc\nd\ne\n");
        let current = Rope::from_str("new0\na\nx\ny\nc\ne\n");
        let map = BlameLineMap::compute(&base, &current);

        // line 0: "new0" (inserted)
        assert_eq!(map.map_doc_line(0), None);
        // line 1: "a" -> base 0
        assert_eq!(map.map_doc_line(1), Some(0));
        // lines 2..4: "x", "y" (replaced "b")
        assert_eq!(map.map_doc_line(2), None);
        assert_eq!(map.map_doc_line(3), None);
        // line 4: "c" -> base 2
        assert_eq!(map.map_doc_line(4), Some(2));
        // line 5: "e" -> base 4 ("d" deleted)
        assert_eq!(map.map_doc_line(5), Some(4));
    }

    #[test]
    fn blame_line_map_identity_for_unmodified() {
        let base = Rope::from_str("one\ntwo\nthree\n");
        let map = BlameLineMap::compute(&base, &base);
        assert_eq!(map.map_doc_line(0), Some(0));
        assert_eq!(map.map_doc_line(1), Some(1));
        assert_eq!(map.map_doc_line(2), Some(2));
    }

    #[test]
    fn unified_diff_formats_context_and_focus() {
        let before = "l0\nl1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\n";
        let after = "l0\nL1\nl2\nl3\nl4\nl5\nl6\nl7\nL8\nl9\n";
        let diff = format_unified_diff(before, after, 1, Some(8), 6).unwrap();
        assert!(diff.contains("+L8"), "expected focused hunk L8 in:\n{diff}");
        assert!(
            diff.contains("truncated"),
            "expected truncation note in:\n{diff}"
        );
    }
}
