use std::sync::Arc;

use helix_core::unicode::segmentation::UnicodeSegmentation;
use helix_core::unicode::width::UnicodeWidthStr;
use helix_vcs::{BlameInfo, BlameLineMap};
use helix_view::blame::BLAME_GUTTER_WIDTH_FULL;
use helix_view::graphics::{Color, Modifier, Rect, Style};
use helix_view::{Document, Theme, View};

use crate::ui::document::{LinePos, TextRenderer};
use crate::ui::text_decorations::Decoration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlameGroup {
    Commit(usize),
    Uncommitted,
}

fn blend_rgb(base: Color, tint: Color, alpha_num: u16, alpha_den: u16) -> Option<Color> {
    let (Color::Rgb(br, bg, bb), Color::Rgb(tr, tg, tb)) = (base, tint) else {
        return None;
    };
    let mix = |b: u8, t: u8| -> u8 {
        ((b as u16 * (alpha_den - alpha_num) + t as u16 * alpha_num) / alpha_den) as u8
    };
    Some(Color::Rgb(mix(br, tr), mix(bg, tg), mix(bb, tb)))
}

/// Truncates `text` to at most `max_cols` display columns (adding `…` if truncated)
/// and pads with trailing spaces to exactly `max_cols` display columns.
fn fit_display_cols(text: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let total_width = text.width();
    if total_width <= max_cols {
        let mut out = String::with_capacity(text.len() + (max_cols - total_width));
        out.push_str(text);
        for _ in 0..(max_cols - total_width) {
            out.push(' ');
        }
        return out;
    }

    let limit = max_cols.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for g in text.graphemes(true) {
        let w = g.width();
        if used + w > limit {
            break;
        }
        out.push_str(g);
        used += w;
    }
    out.push('…');
    used += 1;
    while used < max_cols {
        out.push(' ');
        used += 1;
    }
    out
}

pub struct BlameGutter {
    x: u16,
    width: u16,
    info: Option<Arc<BlameInfo>>,
    line_map: Option<Arc<BlameLineMap>>,
    loading: bool,
    cursor_commit_idx: Option<usize>,
    base_bg: Option<Color>,
    gutter_style: Style,
    date_style: Style,
    author_style: Style,
    same_commit_bg: Style,
    same_commit_date_style: Style,
    same_commit_author_style: Style,
    uncommitted_style: Style,
    modified_hist_style: Style,
    age_old_fg: Option<Color>,
    age_mid_fg: Option<Color>,
    age_new_fg: Option<Color>,
    bar_old_style: Style,
    bar_mid_style: Style,
    bar_new_style: Style,
    last_doc_line: Option<usize>,
    last_group: Option<BlameGroup>,
    rendered_any: bool,
}

impl BlameGutter {
    pub fn new(
        doc: &Document,
        view: &View,
        theme: &Theme,
        x: u16,
        width: u16,
        is_focused: bool,
    ) -> Self {
        let blame = doc.blame();
        let info = blame.info().cloned();
        let line_map = blame.line_map(doc.version(), doc.text());
        let loading = blame.is_loading();

        let cursor_line = doc.text().char_to_line(
            doc.selection(view.id)
                .primary()
                .cursor(doc.text().slice(..)),
        );

        let cursor_commit_idx = if is_focused {
            info.as_ref()
                .zip(line_map.as_ref())
                .and_then(|(info, map)| {
                    let base_line = map.map_doc_line(cursor_line)?;
                    info.lines.get(base_line).map(|l| l.commit_idx)
                })
        } else {
            None
        };

        let base_bg = theme.get("ui.background").bg;
        let gutter_style = theme.get("ui.gutter");
        let gutter_selected_style = theme.get("ui.gutter.selected");
        let text_style = theme.get("ui.text");
        let linenr_style = theme.get("ui.linenr");
        let linenr_selected_style = theme.get("ui.linenr.selected");
        let comment_style = theme.get("comment");
        let diff_plus = theme.get("diff.plus");
        let diff_delta = theme.get("diff.delta");
        let info_style = theme.get("info");

        let same_commit_bg = theme
            .try_get("ui.cursorline.primary")
            .filter(|s| s.bg.is_some())
            .map(|s| Style::default().bg(s.bg.unwrap()))
            .or_else(|| {
                let tint = diff_delta.fg.or(text_style.fg)?;
                let bg = base_bg?;
                blend_rgb(bg, tint, 14, 100).map(|c| Style::default().bg(c))
            })
            .unwrap_or(gutter_selected_style);

        let date_style = linenr_style;
        let author_style = if comment_style.fg.is_some() {
            Style::default().fg(comment_style.fg.unwrap())
        } else {
            text_style
        };

        let same_commit_date_style = linenr_selected_style.patch(same_commit_bg);
        let same_commit_author_style = text_style
            .add_modifier(Modifier::BOLD)
            .patch(same_commit_bg);

        let uncommitted_style = Style::default()
            .fg(diff_plus.fg.unwrap_or(Color::Green))
            .add_modifier(Modifier::ITALIC);
        let modified_hist_style = comment_style.add_modifier(Modifier::ITALIC);

        let age_old_fg = linenr_style.fg;
        let age_mid_fg = info_style.fg.or(diff_delta.fg);
        let age_new_fg = diff_plus.fg.or(diff_delta.fg);

        let bar_old_style = Style::default().fg(age_old_fg.unwrap_or(Color::Gray));
        let bar_mid_style = Style::default().fg(age_mid_fg.unwrap_or(Color::Yellow));
        let bar_new_style = Style::default().fg(age_new_fg.unwrap_or(Color::Green));

        Self {
            x,
            width,
            info,
            line_map,
            loading,
            cursor_commit_idx,
            base_bg,
            gutter_style,
            date_style,
            author_style,
            same_commit_bg,
            same_commit_date_style,
            same_commit_author_style,
            uncommitted_style,
            modified_hist_style,
            age_old_fg,
            age_mid_fg,
            age_new_fg,
            bar_old_style,
            bar_mid_style,
            bar_new_style,
            last_doc_line: None,
            last_group: None,
            rendered_any: false,
        }
    }

    /// Computes normalized age in `0..=100` (0 = oldest, 100 = newest).
    fn age_percent(info: &BlameInfo, timestamp: i64) -> u16 {
        let span = info.max_timestamp.saturating_sub(info.min_timestamp);
        if span <= 0 {
            return 100;
        }
        let rel = timestamp.saturating_sub(info.min_timestamp).clamp(0, span);
        ((rel as i128 * 100) / span as i128) as u16
    }

    fn age_bar_style(&self, pct: u16, same_commit: bool, row_bg: Style) -> Style {
        let fg_style = match (self.age_old_fg, self.age_mid_fg, self.age_new_fg) {
            (Some(old), Some(mid), Some(new)) => {
                let color = if pct <= 50 {
                    blend_rgb(old, mid, pct * 2, 100)
                } else {
                    blend_rgb(mid, new, (pct - 50) * 2, 100)
                };
                match color {
                    Some(c) => Style::default().fg(c),
                    None => self.discrete_bar_style(pct),
                }
            }
            _ => self.discrete_bar_style(pct),
        };
        let mut style = row_bg.patch(fg_style);
        if same_commit {
            style = style.add_modifier(Modifier::BOLD);
        }
        style
    }

    fn discrete_bar_style(&self, pct: u16) -> Style {
        if pct >= 70 {
            self.bar_new_style
        } else if pct >= 30 {
            self.bar_mid_style
        } else {
            self.bar_old_style
        }
    }

    fn age_row_bg(&self, pct: u16) -> Style {
        // Gentle age tint on true-color terminals (2%..9% blend over ui.background).
        if let (Some(base), Some(tint)) = (self.base_bg, self.age_mid_fg.or(self.age_new_fg)) {
            let alpha = 2 + (pct * 7) / 100;
            if let Some(bg) = blend_rgb(base, tint, alpha, 100) {
                return self.gutter_style.patch(Style::default().bg(bg));
            }
        }
        self.gutter_style
    }
}

impl Decoration for BlameGutter {
    fn decorate_line(&mut self, renderer: &mut TextRenderer, pos: LinePos) {
        if self.width == 0 {
            return;
        }

        let x = self.x;
        let y = pos.visual_line;
        let w = self.width as usize;
        let is_full = self.width >= BLAME_GUTTER_WIDTH_FULL;

        let Some((info, line_map)) = self.info.as_ref().zip(self.line_map.as_ref()) else {
            let bg = self.gutter_style;
            renderer.set_style(
                Rect {
                    x,
                    y,
                    width: self.width,
                    height: 1,
                },
                bg,
            );
            if self.loading && !self.rendered_any && pos.first_visual_line {
                let msg = fit_display_cols("Loading blame…", w.saturating_sub(1));
                renderer.set_stringn(x, y, &msg, w.saturating_sub(1), bg.patch(self.date_style));
                renderer.set_stringn(x + self.width - 1, y, "▏", 1, bg.patch(self.bar_old_style));
            } else {
                renderer.set_stringn(x + self.width - 1, y, "▏", 1, bg.patch(self.bar_old_style));
            }
            self.rendered_any = true;
            return;
        };

        let resolved = line_map.map_doc_line(pos.doc_line).and_then(|base_line| {
            info.line_commit(base_line)
                .map(|(bl, c)| (bl.commit_idx, c))
        });

        let group = match resolved {
            Some((commit_idx, _)) => BlameGroup::Commit(commit_idx),
            None => BlameGroup::Uncommitted,
        };

        let show_label = pos.first_visual_line
            && (self.last_doc_line.is_none()
                || self.last_doc_line != Some(pos.doc_line.saturating_sub(1))
                || pos.doc_line == 0
                || self.last_group != Some(group));

        if pos.first_visual_line {
            self.last_doc_line = Some(pos.doc_line);
            self.last_group = Some(group);
        }
        self.rendered_any = true;

        match resolved {
            Some((commit_idx, commit)) => {
                let same_commit = self.cursor_commit_idx == Some(commit_idx);
                let age_pct = Self::age_percent(info, commit.timestamp);
                let row_bg = if same_commit {
                    self.gutter_style.patch(self.same_commit_bg)
                } else {
                    self.age_row_bg(age_pct)
                };

                // Paint the full blame gutter cell background.
                renderer.set_style(
                    Rect {
                        x,
                        y,
                        width: self.width,
                        height: 1,
                    },
                    row_bg,
                );

                if show_label {
                    let (date_str, date_cols, author_cols) = if is_full {
                        let d = if commit.date.len() >= 10 {
                            &commit.date[..10]
                        } else {
                            commit.date.as_str()
                        };
                        (d, 10usize, w.saturating_sub(13)) // 10 date + 1 space + author + 1 space + 1 bar
                    } else {
                        let d = if commit.date.len() >= 10 {
                            &commit.date[2..10]
                        } else {
                            commit.date.as_str()
                        };
                        (d, 8usize, w.saturating_sub(10)) // 8 date + 1 space + author + 1 bar
                    };

                    let d_style = if same_commit {
                        row_bg.patch(self.same_commit_date_style)
                    } else {
                        row_bg.patch(self.date_style)
                    };
                    let a_style = if same_commit {
                        row_bg.patch(self.same_commit_author_style)
                    } else {
                        row_bg.patch(self.author_style)
                    };

                    let fitted_date = fit_display_cols(date_str, date_cols);
                    renderer.set_stringn(x, y, &fitted_date, date_cols, d_style);

                    let author_x = x + date_cols as u16 + 1;
                    let fitted_author = fit_display_cols(&commit.author, author_cols);
                    renderer.set_stringn(author_x, y, &fitted_author, author_cols, a_style);
                }

                let bar_style = self.age_bar_style(age_pct, same_commit, row_bg);
                renderer.set_stringn(x + self.width - 1, y, "▏", 1, bar_style);
            }
            None => {
                let row_bg = self.gutter_style;
                renderer.set_style(
                    Rect {
                        x,
                        y,
                        width: self.width,
                        height: 1,
                    },
                    row_bg,
                );

                let (label, label_style, bar_style) = if info.is_head {
                    (
                        if is_full { "* uncommitted" } else { "* dirty" },
                        row_bg.patch(self.uncommitted_style),
                        row_bg.patch(self.bar_new_style),
                    )
                } else {
                    (
                        if is_full { "~ modified" } else { "~ mod" },
                        row_bg.patch(self.modified_hist_style),
                        row_bg.patch(self.bar_old_style),
                    )
                };

                if show_label {
                    let text_cols = w.saturating_sub(1);
                    let fitted = fit_display_cols(label, text_cols);
                    renderer.set_stringn(x, y, &fitted, text_cols, label_style);
                }
                renderer.set_stringn(x + self.width - 1, y, "▏", 1, bar_style);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_display_cols_handles_short_exact_long_and_unicode() {
        assert_eq!(fit_display_cols("Alex", 6), "Alex  ");
        assert_eq!(fit_display_cols("Alexey", 6), "Alexey");
        assert_eq!(fit_display_cols("Alexey Vakhrenev", 8), "Alexey …");
        assert_eq!(fit_display_cols("Alexey Vakhrenev", 8).width(), 8);
        // Wide CJK characters (2 cols each) never exceed max_cols.
        let cjk = fit_display_cols("山田太郎花子", 5);
        assert_eq!(cjk.width(), 5);
        assert!(cjk.contains('…'));
    }
}
