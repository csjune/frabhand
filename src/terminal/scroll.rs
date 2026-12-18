//! Mouse coordinates are terminal cells, not UTF-8 bytes. Keep the selected rows anchored
//! to the transcript even as more text arrives below them.
use super::layout::cells;
use super::{Tone, View};
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use std::{
    ops::Range,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;

type Point = (usize, usize);

#[derive(Default)]
pub(super) struct Pane {
    pub height: usize,
    pub columns: usize,
    previous: Option<usize>,
    press: Option<(Instant, Point)>,
    selection: Option<(Point, Point)>,
    word: bool,
}

impl Pane {
    pub fn reset_anchor(&mut self) {
        self.previous = None;
    }

    pub fn page(&self) -> usize {
        self.height.saturating_sub(2).max(1)
    }

    pub fn tracking(&self) -> bool {
        self.selection.is_some()
    }

    pub fn viewport(
        &mut self,
        total: usize,
        offset: &mut usize,
        height: usize,
        columns: usize,
    ) -> Range<usize> {
        if self.columns != columns {
            self.previous = None;
            self.selection = None;
        }
        self.columns = columns;
        let previous_height = std::mem::replace(&mut self.height, height);
        if *offset > 0 {
            if let Some(before) = self.previous {
                // Keep the top row fixed even when the activity indicator disappears
                // or a personal footer gains a row as the final answer settles.
                *offset = offset
                    .saturating_add(total)
                    .saturating_add(previous_height)
                    .saturating_sub(before.saturating_add(height));
            }
            *offset = (*offset).min(total.saturating_sub(height));
        }
        self.previous = (*offset > 0).then_some(total);
        let end = total.saturating_sub(*offset);
        end.saturating_sub(height)..end
    }

    pub fn highlight(&self, row: usize, text: &str) -> Option<Range<usize>> {
        let (a, b) = self.selection?;
        if a == b && !self.word {
            return None;
        }
        let (start, end) = (a.min(b), a.max(b));
        if !(start.0..=end.0).contains(&row) {
            return None;
        }
        let lo = if row == start.0 { start.1 } else { 0 };
        let hi = if row == end.0 { end.1 + 1 } else { usize::MAX };
        let mut col = 0;
        let mut left = None;
        for (byte, glyph) in text.grapheme_indices(true) {
            let w = cells(glyph);
            if w != 0 && col >= hi {
                return left.map(|i| i..byte);
            }
            if w != 0 && col + w > lo {
                left.get_or_insert(byte);
            }
            col += w;
        }
        left.map(|i| i..text.len())
    }

    fn start(&mut self, at: Point, text: &str) {
        self.selection = Some((at, at));
        self.word = false;
        let last = self.press.replace((Instant::now(), at));
        if last.is_some_and(|(time, p)| p == at && time.elapsed() < Duration::from_millis(400)) {
            let (mut col, mut left) = (0, 0);
            for glyph in text.graphemes(true).chain([" "]) {
                let ch = glyph.chars().next().unwrap();
                if !ch.is_alphanumeric() && !"_./~:@%+=-".contains(ch) {
                    if left <= at.1 && at.1 < col {
                        self.selection = Some(((at.0, left), (at.0, col - 1)));
                        self.word = true;
                        break;
                    }
                    left = col + cells(glyph);
                }
                col += cells(glyph);
            }
        }
    }

    fn take(&mut self, log: &[(String, Tone)]) -> Option<String> {
        let (a, b) = self.selection?;
        let mut selected = String::new();
        let mut first = true;
        for (row, (text, tone)) in log
            .iter()
            .enumerate()
            .take(a.0.max(b.0) + 1)
            .skip(a.0.min(b.0))
        {
            if matches!(tone, Tone::UserTop | Tone::UserBottom) {
                continue;
            }
            if !first && !matches!(tone, Tone::Wrapped { .. }) {
                selected.truncate(selected.trim_end_matches(' ').len());
                selected.push('\n');
            }
            first = false;
            let body = tone.body_range(text);
            if let Some(range) = self.highlight(row, text)
                && let Some(piece) = text.get(range.start.max(body.start)..range.end.min(body.end))
            {
                selected.push_str(piece);
            }
        }
        self.selection = None;
        let text = selected.trim_end().to_owned();
        (!text.trim().is_empty()).then_some(text)
    }
}

type Row = (String, Tone);

// Retain only the neighbourhood of the viewport, not a second styled transcript.
// Offsets into the completed history are independent of the live answer below it.
pub(super) struct Window {
    width: usize,
    total: usize,
    complete: bool,
    start: usize,
    rows: Vec<Row>,
}

impl View {
    pub(super) fn page_rows(&mut self, width: usize, height: usize) -> (usize, Vec<Row>) {
        let search = self.find.as_ref().filter(|f| f.indexed(width));
        if self.pane.tracking() || (search.is_none() && self.scroll == 0) {
            self.window = None;
            let limit = if self.pane.tracking() {
                usize::MAX
            } else {
                height.max(1)
            };
            let mut rows = self.scroll_rows(width, limit);
            let page = self
                .pane
                .viewport(rows.len(), &mut self.scroll, height, width);
            rows.truncate(page.end);
            rows.drain(..page.start);
            return (page.start, rows);
        }

        const MARGIN: usize = 128;
        let live = self.live_rows(width, usize::MAX);
        // While streaming, count completed rows once so we can keep the viewport
        // anchored when more output arrives. Idle browsing only needs a suffix.
        let exact = search.is_some() || self.turn.is_some() || self.pane.previous.is_some();
        let need = self.scroll.saturating_add(height);
        let cached = self
            .window
            .as_ref()
            .filter(|w| w.width == width && (w.complete || (!exact && w.total >= need)))
            .filter(|w| search.is_none_or(|hits| hits.history_height() == w.total));
        let mut fresh = None;
        let (total, complete) = if let Some(hits) = search {
            (hits.history_height(), true)
        } else if let Some(window) = cached {
            (window.total, window.complete)
        } else {
            let limit = if exact {
                usize::MAX
            } else {
                need.saturating_add(MARGIN)
            };
            let rows = self.history_rows(width, limit);
            let len = rows.len();
            fresh = Some(rows);
            (len, len < limit)
        };
        let page = self
            .pane
            .viewport(total + live.len(), &mut self.scroll, height, width);
        // Growing a partial window is not new output.
        if !complete {
            self.pane.previous = None;
        }
        let start = page.start.min(total);
        let end = page.end.min(total);
        if !cached.is_some_and(|w| w.start <= start && end <= w.start + w.rows.len()) {
            let from = start.saturating_sub(MARGIN);
            let to = (end + MARGIN).min(total);
            let rows = if let Some(hits) = search {
                hits.window(self, from..to)
            } else {
                let mut rows = fresh.unwrap_or_else(|| self.history_rows(width, total - from));
                let base = total - rows.len();
                (base <= from).then(|| rows.drain(from - base..to - base).collect())
            };
            let Some(rows) = rows else {
                // Retry without stale offsets if an expanded on-disk command log has changed.
                self.invalidate_history();
                self.dirty = true;
                return self.page_rows(width, height);
            };
            self.window = Some(Window {
                width,
                total,
                complete,
                start: from,
                rows,
            });
        }
        let window = self.window.as_ref().unwrap();
        let mut result = window.rows[start - window.start..end - window.start].to_vec();
        if page.end > total {
            result.extend_from_slice(&live[page.start.saturating_sub(total)..page.end - total]);
        }
        (page.start, result)
    }

    pub(super) fn mouse_event(&mut self, event: MouseEvent, repeats: usize) -> Option<String> {
        use MouseEventKind::*;
        let y = usize::from(event.row);
        let x = usize::from(event.column);
        match event.kind {
            ScrollUp | ScrollDown => {
                let delta = 3 * repeats;
                let next = if event.kind == ScrollUp {
                    self.scroll.saturating_add(delta)
                } else {
                    self.scroll.saturating_sub(delta)
                };
                self.dirty |= next != self.scroll;
                self.scroll = next;
                return None;
            }
            Down(MouseButton::Left) if y < self.pane.height => {
                let log = self.scroll_rows(self.pane.columns, usize::MAX);
                let row = log.len().saturating_sub(self.scroll + self.pane.height) + y;
                if let Some((text, _)) = log.get(row) {
                    self.pane.start((row, x), text);
                }
            }
            Drag(MouseButton::Left) if self.pane.tracking() => {
                let total = self.scroll_rows(self.pane.columns, usize::MAX).len();
                if y == 0 {
                    self.scroll = (self.scroll + 1).min(total.saturating_sub(self.pane.height));
                } else if y + 1 >= self.pane.height {
                    self.scroll = self.scroll.saturating_sub(1);
                }
                let top = total.saturating_sub(self.scroll + self.pane.height);
                let row = top + y.min(self.pane.height.saturating_sub(1));
                if let Some((_, end)) = &mut self.pane.selection {
                    *end = (row, x);
                }
            }
            Up(MouseButton::Left) if self.pane.tracking() => {
                let log = self.scroll_rows(self.pane.columns, usize::MAX);
                self.dirty = true;
                return self.pane.take(&log);
            }
            _ => return None,
        }
        self.dirty = true;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_joins_wrapped_code_but_keeps_real_newlines_and_indentation() {
        let reply = crate::terminal::markdown::markdown(
            "```
  foo bar baz
  한글입니다.
```",
        );
        let rows = reply.rows(10, 100);
        let mut pane = Pane {
            selection: Some(((0, 0), (rows.len() - 1, 99))),
            ..Default::default()
        };
        assert_eq!(pane.take(&rows).unwrap(), "  foo bar baz\n  한글입니다.");
        assert_eq!(
            crate::terminal::wrap("한글입니다.", 10),
            ["한글입니", "다."]
        );
    }
    #[test]
    fn hanging_list_and_quote_prefixes_are_not_copied_or_searched_twice() {
        use crate::terminal::{find::Find, markdown::markdown};
        let reply = markdown("> 9. **first word** 한글\n> 10. another line of plain words");
        let text = "▌ 9.  first word 한글\n▌ 10. another line of plain words";
        assert_eq!(reply.plain(), text);
        for width in 12..=54 {
            let rows = reply.rows(width, 99);
            for (line, tone) in &rows {
                if matches!(tone, Tone::Wrapped { .. }) {
                    assert!(line.starts_with(" │  ▌     "), "{width}: {line}");
                }
            }
            let mut pane = Pane {
                selection: Some(((0, 0), (rows.len() - 1, 99))),
                ..Default::default()
            };
            assert_eq!(pane.take(&rows).as_deref(), Some(text), "{width}");
            assert_eq!(Find::new(&rows, "first word 한글", 0).total, 1);
            assert_eq!(Find::new(&rows, "▌", 0).total, 2);
        }
    }

    #[test]
    fn space_at_the_right_edge_is_searchable_and_copied_once() {
        let reply = crate::terminal::markdown::markdown("**first word**");
        let rows = reply.rows(9, 10);
        assert_eq!(rows[0].0, " ╭─ first");
        assert_eq!(rows[1].0, " │  word");
        let mut pane = Pane {
            selection: Some(((0, 0), (1, 8))),
            ..Default::default()
        };
        assert_eq!(pane.take(&rows).as_deref(), Some("first word"));
        assert_eq!(
            crate::terminal::find::Find::new(&rows, "first word", 0).total,
            1
        );
    }

    #[test]
    fn viewport_tracks_new_output_only_at_the_bottom() {
        let mut pane = Pane::default();
        let mut offset = 3;
        assert_eq!(pane.viewport(40, &mut offset, 12, 80), 25..37);
        assert_eq!(pane.viewport(45, &mut offset, 12, 80), 25..37);
        assert_eq!(pane.page(), 10);
        offset = 999;
        assert_eq!(pane.viewport(45, &mut offset, 12, 80), 0..12);
        offset = 0;
        assert_eq!(pane.viewport(48, &mut offset, 12, 80), 36..48);
    }
    #[test]
    fn select_and_wrap_whole_grapheme_clusters() {
        let family = "👨‍👩‍👧‍👦";
        let text = format!("A{family}B🇰🇷C");
        let mut pane = Pane::default();
        pane.start((0, 1), &text);
        pane.selection = Some(((0, 1), (0, 2)));
        assert_eq!(&text[pane.highlight(0, &text).unwrap()], family);
        assert_eq!(crate::terminal::layout::cells(&text), 7);
        assert_eq!(
            crate::terminal::wrap(&text, 3),
            [format!("A{family}"), "B🇰🇷".into(), "C".into()]
        );
    }

    #[test]
    fn boxed_message_selection_and_search_ignore_only_drawn_borders_and_padding() {
        use crate::terminal::{find::Find, layout::user_rows};
        let text = "한글🙂 길게 쓴 문장\n\n  │ indented text";
        for width in 8..=64 {
            let rows = user_rows(text, width, usize::MAX);
            assert!(rows.iter().all(|(line, _)| cells(line) == width));
            let mut pane = Pane {
                selection: Some(((0, 0), (rows.len() - 1, width - 1))),
                ..Default::default()
            };
            assert_eq!(pane.take(&rows).as_deref(), Some(text), "{width}");
            assert_eq!(Find::new(&rows, "│", 0).total, 1);
            assert_eq!(Find::new(&rows, "─", 0).total, 0);
            assert_eq!(Find::new(&rows, "  │ indented text", 0).total, 1);
            assert_eq!(Find::new(&rows, "한글🙂 길게 쓴 문장", 0).total, 1);
        }
    }

    #[test]
    fn select_wide_cells_in_reverse_and_double_click_paths() {
        let mut pane = Pane::default();
        let mut log = crate::terminal::layout::user_rows("한글 a", 14, 99);
        log.push((" ╭─ src/lib.rs".into(), Tone::Reply(Vec::new())));
        pane.start((3, 6), &log[3].0);
        pane.selection.as_mut().unwrap().1 = (1, 7);
        assert_eq!(pane.take(&log).as_deref(), Some("한글 a\nsrc"));
        pane.start((3, 7), &log[3].0);
        assert_eq!(pane.take(&log), None);
        pane.start((3, 7), &log[3].0);
        assert_eq!(pane.take(&log).as_deref(), Some("src/lib.rs"));
    }
}
