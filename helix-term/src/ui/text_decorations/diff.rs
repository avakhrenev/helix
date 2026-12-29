use helix_core::doc_formatter::FormattedGrapheme;
use helix_core::unicode::segmentation::UnicodeSegmentation;
use helix_core::unicode::width::UnicodeWidthStr;
use helix_core::Position;
use helix_view::annotations::diff::{collect_diff_virtual_blocks, DiffVirtualBlock};
use helix_view::graphics::{Color, Modifier, Rect, Style};
use helix_view::{Document, Theme};

use crate::ui::document::{LinePos, TextRenderer};
use crate::ui::text_decorations::Decoration;

fn blend_rgb(base: Color, tint: Color, alpha_num: u16, alpha_den: u16) -> Option<Color> {
    let (Color::Rgb(br, bg, bb), Color::Rgb(tr, tg, tb)) = (base, tint) else {
        return None;
    };
    let mix = |b: u8, t: u8| -> u8 {
        ((b as u16 * (alpha_den - alpha_num) + t as u16 * alpha_num) / alpha_den) as u8
    };
    Some(Color::Rgb(mix(br, tr), mix(bg, tg), mix(bb, tb)))
}

fn diff_line_bg(theme: &Theme, bg_scope: &str, fg_scope: &str, alpha_num: u16) -> Option<Style> {
    if let Some(style) = theme.try_get(bg_scope) {
        return Some(style);
    }
    let fg_style = theme.get(fg_scope);
    if let Some(bg) = fg_style.bg {
        return Some(Style::default().bg(bg));
    }
    let base_bg = theme.get("ui.background").bg?;
    let tint_fg = fg_style.fg?;
    blend_rgb(base_bg, tint_fg, alpha_num, 100).map(|bg| Style::default().bg(bg))
}

fn expand_tabs(line: &str, tab_width: usize) -> String {
    if !line.contains('\t') {
        return line.to_owned();
    }
    let mut out = String::with_capacity(line.len());
    let mut col = 0usize;
    for g in line.graphemes(true) {
        if g == "\t" {
            let spaces = tab_width - (col % tab_width);
            for _ in 0..spaces {
                out.push(' ');
            }
            col += spaces;
        } else {
            out.push_str(g);
            col += g.width();
        }
    }
    out
}

fn skip_display_cols(text: &str, skip: usize) -> &str {
    if skip == 0 {
        return text;
    }
    let mut col = 0usize;
    for (byte_idx, g) in text.grapheme_indices(true) {
        if col >= skip {
            return &text[byte_idx..];
        }
        col += g.width();
    }
    ""
}

pub struct InlineDiff<'a> {
    doc: &'a Document,
    blocks: Vec<DiffVirtualBlock>,
    idx: usize,
    pending: Vec<DiffVirtualBlock>,
    added_bg: Option<Style>,
    modified_bg: Option<Style>,
    removed_style: Style,
    removed_prefix_style: Style,
    tab_width: usize,
}

impl<'a> InlineDiff<'a> {
    pub fn new(doc: &'a Document, theme: &Theme) -> Self {
        let added_bg = diff_line_bg(theme, "diff.plus.bg", "diff.plus", 14);
        let modified_bg = diff_line_bg(theme, "diff.delta.bg", "diff.delta", 12);
        let removed_bg = diff_line_bg(theme, "diff.minus.bg", "diff.minus", 16);

        let mut removed_style = theme.get("diff.minus");
        if removed_style.bg.is_none() {
            if let Some(bg_style) = removed_bg {
                removed_style = removed_style.patch(bg_style);
            }
        }
        let removed_prefix_style = removed_style.add_modifier(Modifier::BOLD);

        Self {
            doc,
            blocks: collect_diff_virtual_blocks(doc),
            idx: 0,
            pending: Vec::new(),
            added_bg,
            modified_bg,
            removed_style,
            removed_prefix_style,
            tab_width: doc.tab_width().max(1),
        }
    }
}

impl Decoration for InlineDiff<'_> {
    fn reset_pos(&mut self, pos: usize) -> usize {
        self.pending.clear();
        self.idx = self.blocks.partition_point(|b| b.anchor_char < pos);
        self.blocks
            .get(self.idx)
            .map_or(usize::MAX, |b| b.anchor_char)
    }

    fn decorate_grapheme(
        &mut self,
        _renderer: &mut TextRenderer,
        grapheme: &FormattedGrapheme,
    ) -> usize {
        while let Some(block) = self.blocks.get(self.idx) {
            if block.anchor_char != grapheme.char_idx {
                break;
            }
            self.pending.push(block.clone());
            self.idx += 1;
        }
        self.blocks
            .get(self.idx)
            .map_or(usize::MAX, |b| b.anchor_char)
    }

    fn decorate_line(&mut self, renderer: &mut TextRenderer, pos: LinePos) {
        let Some(diff_handle) = self.doc.diff_handle() else {
            return;
        };
        let diff = diff_handle.load();
        let Some(hunk_idx) = diff.hunk_at(pos.doc_line as u32, false) else {
            return;
        };
        let hunk = diff.nth_hunk(hunk_idx);
        let style = if hunk.is_pure_insertion() {
            self.added_bg
        } else {
            self.modified_bg
        };
        if let Some(style) = style {
            renderer.set_style(
                Rect::new(renderer.viewport.x, pos.visual_line, renderer.viewport.width, 1),
                style,
            );
        }
    }

    fn render_virt_lines(
        &mut self,
        renderer: &mut TextRenderer,
        pos: LinePos,
        virt_off: Position,
    ) -> Position {
        if self.pending.is_empty() {
            return Position::new(0, 0);
        }
        let Some(diff_handle) = self.doc.diff_handle() else {
            self.pending.clear();
            return Position::new(0, 0);
        };

        let diff = diff_handle.load();
        let diff_base = diff.diff_base();
        let base_len_lines = diff_base.len_lines();

        let base_row = pos.visual_line as usize + virt_off.row;
        let max_row = renderer.offset.row + renderer.viewport.height as usize;
        let viewport_x = renderer.viewport.x;
        let viewport_width = renderer.viewport.width as usize;

        let mut rendered_rows = 0usize;

        for block in self.pending.drain(..) {
            let prefix = if block.above_line_zero { "↑- " } else { "- " };
            let prefix_width = prefix.width();

            for line_idx in block.before_lines {
                let row_usize = base_row + rendered_rows;
                rendered_rows += 1;

                if row_usize < renderer.offset.row || row_usize >= max_row || viewport_width == 0 {
                    continue;
                }
                let row = row_usize as u16;

                // Fill the full virtual line width with the removal background tint.
                renderer.set_style(
                    Rect::new(viewport_x, row, renderer.viewport.width, 1),
                    self.removed_style,
                );

                let raw_line = if (line_idx as usize) < base_len_lines {
                    let s = diff_base.line(line_idx as usize).to_string();
                    s.trim_end_matches(['\r', '\n']).to_owned()
                } else {
                    String::new()
                };
                let expanded = expand_tabs(&raw_line, self.tab_width);

                if renderer.offset.col == 0 {
                    renderer.set_stringn(
                        viewport_x,
                        row,
                        prefix,
                        viewport_width,
                        self.removed_prefix_style,
                    );
                    if viewport_width > prefix_width {
                        renderer.set_stringn(
                            viewport_x + prefix_width as u16,
                            row,
                            &expanded,
                            viewport_width - prefix_width,
                            self.removed_style,
                        );
                    }
                } else {
                    let visible = skip_display_cols(&expanded, renderer.offset.col);
                    renderer.set_stringn(
                        viewport_x,
                        row,
                        visible,
                        viewport_width,
                        self.removed_style,
                    );
                }
            }
        }

        Position::new(rendered_rows, 0)
    }
}
