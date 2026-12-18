//! Match logical lines without treating soft wraps or display gutters as part of the text.
use super::{Tone, View, picker_panel::Panel};
use std::ops::Range;

// Rust's str::to_lowercase uses the surrounding word to choose the final Greek sigma.
// Fold both sides one character at a time so different search substrings agree across wraps.
fn fold(c: char) -> impl Iterator<Item = char> + Clone {
    c.to_lowercase().map(|ch| if ch == 'ς' { 'σ' } else { ch })
}

#[derive(Default)]
struct Prefix {
    ends: Vec<usize>,
    marks: usize,
    matches: usize,
}

#[derive(Default)]
pub(super) struct Find {
    pub marks: Vec<(usize, Range<usize>, usize)>,
    pub total: usize,
    pub selected: usize,
    query: String,
    width: usize,
    rows: usize,
    live_changed: bool,
    // Streaming Markdown can reflow the entire unfinished answer, but not earlier replies.
    prefix: Prefix,
}

impl Find {
    #[cfg(test)]
    pub fn new(log: &[(String, Tone)], query: &str, index: usize) -> Self {
        let mut hits = Self {
            query: query.chars().flat_map(fold).collect(),
            ..Self::default()
        };
        hits.append(log);
        hits.select(index);
        hits
    }

    pub fn invalidate(&mut self) {
        self.width = 0;
    }

    pub fn indexed(&self, width: usize) -> bool {
        self.width == width && !self.query.is_empty()
    }

    pub fn history_height(&self) -> usize {
        self.prefix.ends.last().copied().unwrap_or(0)
    }

    // A jump between distant results should only render the blocks overlapping the new window.
    pub fn window(&self, view: &View, range: Range<usize>) -> Option<Vec<(String, Tone)>> {
        let ends = &self.prefix.ends;
        let first = ends.partition_point(|&end| end <= range.start);
        let mut rows = Vec::with_capacity(range.len());
        for index in first..ends.len() {
            let start = if index == 0 { 0 } else { ends[index - 1] };
            if start >= range.end {
                break;
            }
            let block = view.block_rows(index, self.width, usize::MAX);
            // Saved command output may disappear after indexing.
            if block.len() != ends[index] - start {
                return None;
            }
            rows.extend(
                block
                    .into_iter()
                    .skip(range.start.saturating_sub(start))
                    .take(range.len() - rows.len()),
            );
        }
        Some(rows)
    }

    fn select(&mut self, index: usize) {
        if self.total > 0 {
            self.selected = self.total - 1 - index % self.total;
        }
    }

    pub fn invalidate_live(&mut self) {
        self.live_changed = true;
    }

    pub fn reverse_index(&self) -> usize {
        self.total.saturating_sub(self.selected + 1)
    }

    fn append(&mut self, log: &[(String, Tone)]) {
        if self.query.is_empty() {
            return;
        }
        let mut text = String::new();
        let lines = log.chunk_by(|_, next| matches!(next.1, Tone::Wrapped { .. }));
        for line in lines {
            let first = self.rows;
            self.rows += line.len();
            let chars = line.iter().enumerate().flat_map(|(row, (s, tone))| {
                let body = tone.body_range(s);
                s[body.clone()].char_indices().flat_map(move |(pos, ch)| {
                    let start = pos + body.start;
                    fold(ch).map(move |lower| (lower, first + row, start, start + ch.len_utf8()))
                })
            });
            text.clear();
            text.extend(chars.clone().map(|(ch, ..)| ch));
            // Replay offsets only up to the last match; don't allocate three words per UTF-8 byte.
            let mut positions = chars.flat_map(|(ch, row, start, end)| {
                std::iter::repeat_n((row, start, end), ch.len_utf8())
            });
            let mut consumed = 0;
            for (at, matched) in text.match_indices(&self.query) {
                for (row, start, end) in positions.by_ref().skip(at - consumed).take(matched.len())
                {
                    if let Some((last, range, n)) = self.marks.last_mut()
                        && *last == row
                        && *n == self.total
                    {
                        range.end = end;
                    } else {
                        self.marks.push((row, start..end, self.total));
                    }
                }
                consumed = at + matched.len();
                self.total += 1;
            }
        }
    }

    fn refresh(&mut self, view: &View, width: usize) -> bool {
        if self.query.is_empty() {
            return false;
        }
        if self.width != width {
            self.prefix = Prefix::default();
            self.width = width;
        } else if self.prefix.ends.len() == view.lines.len() + 1 && !self.live_changed {
            return false;
        }
        self.marks.truncate(self.prefix.marks);
        self.total = self.prefix.matches;
        self.rows = self.history_height();
        for index in self.prefix.ends.len()..=view.lines.len() {
            self.append(&view.block_rows(index, width, usize::MAX));
            self.prefix.ends.push(self.rows);
        }
        self.prefix.marks = self.marks.len();
        self.prefix.matches = self.total;
        self.live_changed = false;
        if !view.live.is_empty() {
            self.append(&view.live_rows(width, usize::MAX));
        }
        self.selected = self.selected.min(self.total.saturating_sub(1));
        true
    }
}

impl View {
    pub(super) fn find_query(&mut self, query: &str, index: usize) {
        self.show_earlier();
        let query = query.chars().flat_map(fold).collect::<String>();
        if self.find.as_ref().is_none_or(|f| f.query != query) {
            self.find = Some(Find {
                query,
                ..Find::default()
            });
        }
        self.refresh_find(self.pane.columns.max(8), Some(index));
        self.dirty = true;
    }

    pub(super) fn refresh_find(&mut self, width: usize, index: Option<usize>) {
        let Some(mut hits) = self.find.take() else {
            return;
        };
        let reflow = hits.width != 0 && hits.width != width;
        let changed = hits.refresh(self, width);
        if let Some(index) = index {
            hits.select(index);
        }
        if index.is_some() || reflow {
            let from = hits.marks.partition_point(|(_, _, n)| *n < hits.selected);
            if let Some((row, _, _)) = hits.marks.get(from) {
                self.pane.reset_anchor();
                self.scroll = hits
                    .rows
                    .saturating_sub(row + (self.pane.height / 2).max(1));
            }
        }
        if changed || index.is_some() {
            let ui = self.language;
            let hint = if hits.query.is_empty() {
                ui.label("Find conversation · Esc close").to_owned()
            } else if hits.total == 0 {
                ui.label("No matches · Esc close").to_owned()
            } else {
                format!(
                    "{}/{} · {}",
                    hits.selected + 1,
                    hits.total,
                    ui.label("Enter select · n/N move · Esc close")
                )
            };
            self.modal = Some(Panel::find(hint));
            self.menu_index = 0;
        }
        self.find = Some(hits);
    }
}

#[test]
fn search_finds_every_occurrence_including_across_soft_wraps() {
    let log = super::layout::user_rows("가AB가ab\n가\nab", 8, 40);
    let hits = Find::new(&log, "가ab", 0);
    assert_eq!((hits.total, hits.selected), (2, 1));
    assert_eq!(Find::new(&log, "가ab", 1).selected, 0);
    let mut text = String::new();
    for (r, range, _) in hits.marks {
        text.push_str(&log[r].0[range]);
    }
    assert_eq!(text, "가AB가ab");
    assert_eq!(
        Find::new(&[("İx".into(), Tone::Plain)], "x", 0).marks[0].1,
        2..3
    );
}

#[test]
fn case_insensitive_search_is_consistent_at_word_ends_and_across_wraps() {
    let log = super::layout::user_rows("ΟΣ ος οσ\n가İ🙂끝", 8, 99);
    for query in ["ΟΣ", "ος", "οσ"] {
        let hits = Find::new(&log, query, 0);
        assert_eq!(hits.total, 3, "{query}");
        let text: String = hits
            .marks
            .into_iter()
            .map(|(row, span, _)| &log[row].0[span])
            .collect();
        assert_eq!(text, "ΟΣοςοσ");
    }
    let hits = Find::new(&log, "가i\u{307}🙂끝", 0);
    assert_eq!(hits.total, 1);
    let text: String = hits
        .marks
        .into_iter()
        .map(|(row, span, _)| &log[row].0[span])
        .collect();
    assert_eq!(text, "가İ🙂끝");
}
