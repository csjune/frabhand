//! Box width depends on the entire message, even when only the last few lines are visible.
use super::{Tone, gutter, layout, wrap};
use std::{cell::RefCell, ops::Range};

pub(super) struct Message {
    text: String,
    cache: RefCell<Option<Layout>>,
}

struct Line {
    bytes: Range<usize>,
    cells: usize,
    wrapped: bool,
}

struct Layout {
    width: usize,
    longest: usize,
    lines: Vec<Line>,
}

impl Layout {
    fn measure(text: &str, width: usize) -> Self {
        let room = width.saturating_sub(width / 5 + 4).max(4);
        let mut lines = Vec::new();
        let mut longest = 1;
        let mut offset = 0;
        for part in text.split('\n') {
            for (i, line) in wrap(part, room).into_iter().enumerate() {
                let cells = layout::cells(&line);
                longest = longest.max(cells);
                let end = offset + line.len();
                debug_assert_eq!(text.get(offset..end), Some(line.as_str()));
                lines.push(Line {
                    bytes: offset..end,
                    cells,
                    wrapped: i > 0,
                });
                offset = end;
            }
            offset += 1;
        }
        Self {
            width,
            longest,
            lines,
        }
    }
}

impl Message {
    pub fn new(text: String) -> Self {
        Self {
            text,
            cache: RefCell::default(),
        }
    }

    #[cfg(test)]
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn rows(&self, width: usize, limit: usize) -> Vec<(String, Tone)> {
        self.box_rows(width, limit, false)
    }

    pub(super) fn box_rows(
        &self,
        width: usize,
        limit: usize,
        threaded: bool,
    ) -> Vec<(String, Tone)> {
        if limit == 0 {
            return Vec::new();
        }
        if width < 8 {
            return gutter(&self.text, &Tone::Plain, width, limit);
        }
        let mut cache = self.cache.borrow_mut();
        if cache.as_ref().is_some_and(|layout| layout.width != width) {
            *cache = None;
        }
        let layout = cache.get_or_insert_with(|| Layout::measure(&self.text, width));
        let longest = layout.longest;
        let mut indent = " ".repeat(width - longest - 4);
        // Use only spare padding so narrow screens never cut into the box. Compute
        // the UTF-8 body range below after inserting the multibyte rail.
        if threaded && indent.len() >= 3 {
            indent.replace_range(..2, super::REPLY_RAIL);
        }
        let rule = "─".repeat(longest + 2);
        let lines = &layout.lines;
        let mut rows = Vec::with_capacity(limit.min(lines.len() + 2));
        if lines.len() + 2 <= limit {
            rows.push((format!("{indent}╭{rule}╮"), Tone::UserTop));
        }
        let skip = lines.len().saturating_sub(limit - 1);
        let start = indent.len() + "│ ".len();
        for line in &lines[skip..] {
            let text = &self.text[line.bytes.clone()];
            let tone = Tone::User(start..start + text.len()).wrapped(line.wrapped);
            let pad = longest - line.cells;
            rows.push((format!("{indent}│ {text}{:pad$} │", ""), tone));
        }
        rows.push((format!("{indent}╰{rule}╯"), Tone::UserBottom));
        rows
    }
}

#[test]
fn box_reuses_wrapping_across_partial_views_and_reflows_on_resize() {
    let msg = Message::new("A long word 한글🙂\n\nmore words!\n".repeat(100));
    for width in [42, 8, 96, 42] {
        let full = msg.rows(width, usize::MAX);
        let lines = msg.cache.borrow().as_ref().unwrap().lines.as_ptr();
        for limit in [0, 1, 3, 20] {
            assert!(msg.rows(width, limit) == full[full.len() - limit..]);
            assert_eq!(msg.cache.borrow().as_ref().unwrap().lines.as_ptr(), lines);
        }
        assert!(full.iter().all(|(s, _)| layout::cells(s) == width));
    }
}
