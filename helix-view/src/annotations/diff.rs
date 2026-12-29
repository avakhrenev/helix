use std::ops::Range;

use helix_core::doc_formatter::FormattedGrapheme;
use helix_core::graphemes::prev_grapheme_boundary;
use helix_core::text_annotations::LineAnnotation;
use helix_core::Position;

use crate::Document;

/// A block of deleted/old lines from the diff base to render as virtual lines
/// anchored to a specific character in the current document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffVirtualBlock {
    /// Character index of the final grapheme of the anchor line so virtual lines
    /// are emitted once, after any soft-wrapped visual lines of that line.
    pub anchor_char: usize,
    /// Line range in `diff.diff_base()` to render as removed/previous lines.
    pub before_lines: Range<u32>,
    /// True when the deletion occurred before line 0 of the document and must be
    /// anchored after line 0 because virtual lines can only be inserted below a line.
    pub above_line_zero: bool,
}

/// Collects all virtual diff blocks (sorted by `anchor_char`) for the current diff state
/// of `doc`. Shared between [`InlineDiffAnnotation`] (layout) and the term decoration
/// (rendering) so reserved and drawn virtual line counts always match 1:1.
pub fn collect_diff_virtual_blocks(doc: &Document) -> Vec<DiffVirtualBlock> {
    let Some(diff_handle) = doc.diff_handle() else {
        return Vec::new();
    };
    let text = doc.text().slice(..);
    let len_lines = text.len_lines();
    if len_lines == 0 || text.len_chars() == 0 {
        return Vec::new();
    }

    let diff = diff_handle.load();
    let hunk_count = diff.len();
    let mut blocks = Vec::new();

    for i in 0..hunk_count {
        let hunk = diff.nth_hunk(i);
        if hunk.before.is_empty() {
            continue;
        }

        let (anchor_line, above_line_zero) = if hunk.after.start > 0 {
            ((hunk.after.start as usize).saturating_sub(1), false)
        } else if hunk.is_pure_removal() {
            (0, true)
        } else {
            ((hunk.after.end as usize).saturating_sub(1), false)
        };

        let anchor_line = anchor_line.min(len_lines.saturating_sub(1));
        let line_start = text.line_to_char(anchor_line);
        let line_end = text.line_to_char((anchor_line + 1).min(len_lines));

        let anchor_char = if line_end > line_start {
            prev_grapheme_boundary(text, line_end)
        } else if line_start > 0 {
            prev_grapheme_boundary(text, line_start)
        } else {
            continue;
        };

        blocks.push(DiffVirtualBlock {
            anchor_char,
            before_lines: hunk.before,
            above_line_zero,
        });
    }

    blocks.sort_by_key(|b| b.anchor_char);
    blocks
}

pub(crate) struct InlineDiffAnnotation {
    blocks: Vec<DiffVirtualBlock>,
    idx: usize,
    pending_lines: usize,
}

impl InlineDiffAnnotation {
    #[allow(clippy::new_ret_no_self)]
    pub(crate) fn new(doc: &Document) -> Box<dyn LineAnnotation> {
        Box::new(Self {
            blocks: collect_diff_virtual_blocks(doc),
            idx: 0,
            pending_lines: 0,
        })
    }
}

impl LineAnnotation for InlineDiffAnnotation {
    fn reset_pos(&mut self, char_idx: usize) -> usize {
        self.pending_lines = 0;
        self.idx = self.blocks.partition_point(|b| b.anchor_char < char_idx);
        self.blocks
            .get(self.idx)
            .map_or(usize::MAX, |b| b.anchor_char)
    }

    fn process_anchor(&mut self, grapheme: &FormattedGrapheme) -> usize {
        while let Some(block) = self.blocks.get(self.idx) {
            if block.anchor_char != grapheme.char_idx {
                break;
            }
            self.pending_lines += block.before_lines.len();
            self.idx += 1;
        }
        self.blocks
            .get(self.idx)
            .map_or(usize::MAX, |b| b.anchor_char)
    }

    fn insert_virtual_lines(
        &mut self,
        _line_end_char_idx: usize,
        _line_end_visual_pos: Position,
        _doc_line: usize,
    ) -> Position {
        let lines = std::mem::take(&mut self.pending_lines);
        Position::new(lines, 0)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arc_swap::ArcSwap;
    use helix_core::syntax::Loader;
    use helix_core::Rope;

    use super::*;
    use crate::editor::Config;

    fn doc_with_diff(base: &str, current: &str) -> Document {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let config = Arc::new(ArcSwap::from_pointee(Config::default()));
            let syn_loader = Arc::new(ArcSwap::from_pointee(Loader::default()));
            let mut doc = Document::from(Rope::from_str(current), None, config, syn_loader);
            doc.set_diff_base(base.as_bytes().to_vec());
            for _ in 0..50 {
                if let Some(handle) = doc.diff_handle() {
                    let diff = handle.load();
                    if diff.len() > 0 || base == current {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            doc
        })
    }

    #[test]
    fn inline_diff_blocks_for_insert_modify_delete() {
        let base = "line0\nold1\nold2\nline3\nremoved\nline5\n";
        let current = "line0\nnew1\nline3\nline5\ninserted\n";
        let doc = doc_with_diff(base, current);

        let blocks = collect_diff_virtual_blocks(&doc);
        // Expect 2 blocks: modification of old1..old2 (anchored to line0) and pure removal of
        // `removed` (anchored to line3). The pure insertion `inserted` produces no virtual lines.
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].before_lines, 1..3);
        assert!(!blocks[0].above_line_zero);
        assert_eq!(blocks[0].anchor_char, doc.text().line_to_char(1) - 1);

        assert_eq!(blocks[1].before_lines, 4..5);
        assert!(!blocks[1].above_line_zero);
        assert_eq!(blocks[1].anchor_char, doc.text().line_to_char(3) - 1);
    }

    #[test]
    fn inline_diff_removal_at_line_zero() {
        let base = "deleted_top\nkeep0\nkeep1\n";
        let current = "keep0\nkeep1\n";
        let doc = doc_with_diff(base, current);

        let blocks = collect_diff_virtual_blocks(&doc);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].before_lines, 0..1);
        assert!(blocks[0].above_line_zero);
        assert_eq!(blocks[0].anchor_char, doc.text().line_to_char(1) - 1);
    }
}
