//! Character-based input editing and mapping to terminal cells.
use super::layout::cells;
use crossterm::event::KeyCode;
use std::collections::VecDeque;
use unicode_segmentation::UnicodeSegmentation;

use std::{ops::Range, path::PathBuf};
use tempfile::NamedTempFile;

struct Block {
    span: Range<usize>,
    content: Content,
}

enum Content {
    Paste(String),
    Image(PathBuf, Option<NamedTempFile>),
}

// A pasted tab stays a single editable character, including in recalled and folded drafts.
fn visible_glyph(glyph: &str) -> &str {
    match glyph {
        "\t" => "^I",
        "\n" => glyph,
        _ if glyph.chars().any(char::is_control) => "",
        _ => glyph,
    }
}

impl Composer {
    pub fn paste(&mut self, text: String) {
        let lines = text.trim_end_matches('\n').matches('\n').count() + 1;
        if text.chars().count() <= 1500 && lines <= 20 {
            self.insert(text.chars());
        } else {
            self.pastes += 1;
            let label = format!("[Pasted text #{} +{lines} lines]", self.pastes);
            self.block(label, Content::Paste(text));
        }
    }
    pub fn attach(&mut self, path: PathBuf, file: Option<NamedTempFile>) {
        self.images += 1;
        self.block(
            format!("[Image #{}]", self.images),
            Content::Image(path, file),
        );
    }
    fn block(&mut self, label: String, content: Content) {
        let start = self.insertion_point();
        self.insert_at(
            start,
            label.chars().chain([' ']).collect(),
            vec![Block {
                span: start..start + label.len(),
                content,
            }],
            false,
        );
    }
    pub fn image_count(&self) -> usize {
        self.blocks
            .iter()
            .filter(|b| matches!(b.content, Content::Image(..)))
            .count()
    }
    // Bind data to positions, never to a typed or recalled lookalike marker.
    pub fn expanded(&self) -> String {
        let mut result = String::new();
        let mut at = 0;
        for block in &self.blocks {
            result.extend(&self.chars[at..block.span.start]);
            at = block.span.end;
            match &block.content {
                Content::Paste(text) => result.push_str(text),
                Content::Image(..) => at += usize::from(self.chars.get(at) == Some(&' ')),
            }
        }
        result.extend(&self.chars[at..]);
        result
    }
    pub fn image_paths(&self) -> Vec<PathBuf> {
        self.blocks
            .iter()
            .filter_map(|block| match &block.content {
                Content::Image(path, file) => Some(
                    file.as_ref()
                        .map_or_else(|| path.clone(), |f| f.path().to_owned()),
                ),
                _ => None,
            })
            .collect()
    }
    pub(super) fn prepend(&mut self, mut draft: Self) {
        if draft.chars.is_empty() {
            return;
        }
        if self.chars.is_empty() {
            *self = draft;
            return;
        }
        draft.chars.push('\n');
        self.images = self.images.max(draft.images);
        self.pastes = self.pastes.max(draft.pastes);
        self.insert_at(0, draft.chars, draft.blocks, false);
    }
}

// An inverse edit owns only the removed data. Moving a folded paste through undo
// doesn't duplicate its contents, and deleting an image is a privacy boundary.
struct Change {
    range: Range<usize>,
    chars: Vec<char>,
    blocks: Vec<Block>,
    cursor: usize,
}

impl Change {
    fn cost(&self) -> usize {
        self.chars.len() * 4
            + self
                .blocks
                .iter()
                .map(|b| match &b.content {
                    Content::Paste(s) => s.len(),
                    Content::Image(..) => 0,
                })
                .sum::<usize>()
    }
}

#[derive(Default)]
struct History {
    edits: VecDeque<Change>,
    bytes: usize,
}

impl History {
    fn push(&mut self, change: Change) {
        if change
            .blocks
            .iter()
            .any(|b| matches!(b.content, Content::Image(..)))
        {
            *self = Self::default();
            return;
        }
        self.bytes += change.cost();
        self.edits.push_back(change);
        while self.edits.len() > 128 || self.bytes > 4 * 1024 * 1024 {
            self.bytes -= self.edits.pop_front().unwrap().cost();
        }
    }
    fn pop(&mut self) -> Option<Change> {
        let edit = self.edits.pop_back()?;
        self.bytes -= edit.cost();
        Some(edit)
    }
}

#[derive(Default)]
pub(super) struct Composer {
    blocks: Vec<Block>,
    undo: History,
    redo: History,
    typing: bool,
    preferred: Option<(usize, usize)>,
    images: usize,
    pastes: usize,
    pub(super) chars: Vec<char>,
    pub(super) cursor: usize,
}

impl Composer {
    fn replace(&mut self, edit: Change) -> Change {
        let Change {
            range,
            chars,
            blocks,
            cursor,
        } = edit;
        let start = range.start;
        let end = start + chars.len();
        let first = self.blocks.partition_point(|b| b.span.end <= start);
        let last = self.blocks.partition_point(|b| b.span.start < range.end);
        for block in &mut self.blocks[last..] {
            block.span = (block.span.start - range.end + end)..(block.span.end - range.end + end);
        }
        self.preferred = None;
        Change {
            range: start..end,
            chars: self.chars.splice(range, chars).collect(),
            blocks: self.blocks.splice(first..last, blocks).collect(),
            cursor: std::mem::replace(&mut self.cursor, cursor),
        }
    }
    pub(super) fn history(&mut self, redo: bool) -> bool {
        let from = if redo { &mut self.redo } else { &mut self.undo };
        let Some(change) = from.pop() else {
            return false;
        };
        self.typing = false;
        let inverse = self.replace(change);
        if redo {
            self.undo.push(inverse);
        } else {
            self.redo.push(inverse);
        }
        true
    }
    fn insertion_point(&self) -> usize {
        self.blocks
            .iter()
            .find(|b| b.span.contains(&self.cursor) && self.cursor > b.span.start)
            .map_or(self.cursor, |b| b.span.end)
    }
    fn insert_at(&mut self, start: usize, chars: Vec<char>, blocks: Vec<Block>, typed: bool) {
        if chars.is_empty() {
            return;
        }
        let cursor = start + chars.len();
        let inverse = self.replace(Change {
            range: start..start,
            chars,
            blocks,
            cursor,
        });
        self.redo = History::default();
        if typed
            && self.typing
            && let Some(change) = self.undo.edits.back_mut()
            && change.range.end == start
            && change.chars.is_empty()
        {
            change.range.end = cursor;
        } else {
            self.undo.push(inverse);
        }
        self.typing = typed;
    }
    pub(super) fn insert(&mut self, text: impl IntoIterator<Item = char>) {
        self.insert_at(
            self.insertion_point(),
            text.into_iter().collect(),
            vec![],
            false,
        );
    }
    fn boundary(&self, right: bool) -> usize {
        let pos = self.cursor;
        for b in &self.blocks {
            if right && b.span.contains(&pos) {
                return b.span.end;
            }
            if !right && pos > b.span.start && pos <= b.span.end {
                return b.span.start;
            }
        }
        if right {
            let end = self.line_end().max((pos + 1).min(self.chars.len()));
            let tail: String = self.chars[pos..end].iter().collect();
            pos + tail.graphemes(true).next().map_or(0, |s| s.chars().count())
        } else {
            let start = self.line_start().min(pos.saturating_sub(1));
            let head: String = self.chars[start..pos].iter().collect();
            pos - head
                .graphemes(true)
                .next_back()
                .map_or(0, |s| s.chars().count())
        }
    }
    fn line_start(&self) -> usize {
        self.chars[..self.cursor]
            .iter()
            .rposition(|&c| c == '\n')
            .map_or(0, |i| i + 1)
    }
    pub(super) fn line_end(&self) -> usize {
        self.cursor
            + self.chars[self.cursor..]
                .iter()
                .position(|&c| c == '\n')
                .unwrap_or(self.chars.len() - self.cursor)
    }
    pub(super) fn edit(&mut self, key: KeyCode) -> bool {
        self.preferred = None;
        if let KeyCode::Char(c) = key
            && !c.is_control()
        {
            self.insert_at(self.insertion_point(), vec![c], vec![], true);
            return true;
        }
        self.typing = false;
        match key {
            KeyCode::Left => self.cursor = self.boundary(false),
            KeyCode::Right => self.cursor = self.boundary(true),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Backspace if self.cursor > 0 => {
                self.remove(self.boundary(false), self.cursor);
            }
            KeyCode::Delete if self.cursor < self.chars.len() => {
                self.remove(self.cursor, self.boundary(true));
            }
            _ => return false,
        }
        true
    }
    pub(super) fn take(&mut self) -> String {
        std::mem::take(self).chars.into_iter().collect()
    }
    pub(super) fn set(&mut self, text: &str) {
        *self = Self::default();
        self.chars.extend(text.chars());
        self.cursor = self.chars.len();
    }
    pub(super) fn text(&self) -> String {
        self.chars.iter().collect()
    }

    // Use terminal cell widths for layout; byte or character counts can put the cursor inside a wide glyph.
    pub(super) fn display(&self, columns: usize, height: usize) -> (Vec<String>, usize, usize) {
        let columns = columns.max(1);
        let height = height.max(1);
        if self.chars.len() < columns
            && self.chars.iter().all(|c| c.is_ascii_graphic() || *c == ' ')
        {
            return (vec![self.text()], 0, self.cursor);
        }
        // Lines ending before this point cannot be visible, even if every line fits without wrapping.
        let first = self.chars[..self.cursor]
            .iter()
            .rev()
            .enumerate()
            .filter(|(_, c)| **c == '\n')
            .nth(height - 1)
            .map_or(0, |(distance, _)| self.cursor - distance);
        let mut rows = VecDeque::from([String::new()]);
        let mut col = 0;
        let mut caret = None;
        let end = self.chars[self.cursor..]
            .iter()
            .enumerate()
            .filter(|(_, c)| **c == '\n')
            .nth(height - 1)
            .map_or(self.chars.len(), |(i, _)| self.cursor + i);
        let visible: String = self.chars[first..end].iter().collect();
        let mut at = first;
        for glyph in visible.graphemes(true).chain([""]) {
            let drawn = visible_glyph(glyph);
            let w = cells(drawn);
            let wrap =
                (col + w > columns || (at == self.cursor && col == columns)) && glyph != "\n";
            let next = at + glyph.chars().count();
            let here = at == self.cursor || (at..next).contains(&self.cursor);
            if here && !wrap {
                caret = Some((rows.len() - 1, col.min(columns - 1)));
            }
            if wrap || glyph == "\n" {
                if rows.len() == height {
                    if caret.is_some() {
                        break;
                    }
                    let mut row = rows.pop_front().unwrap();
                    row.clear();
                    rows.push_back(row);
                } else {
                    rows.push_back(String::new());
                }
                col = 0;
                if here && wrap {
                    caret = Some((rows.len() - 1, 0));
                }
            }
            if glyph != "\n" && w <= columns {
                rows.back_mut().unwrap().push_str(drawn);
                col += w;
            }
            at = next;
        }
        let (row, column) = caret.expect("cursor is inside the draft");
        (rows.into(), row, column)
    }

    pub(super) fn vertical(&mut self, up: bool, columns: usize) -> bool {
        let columns = columns.max(1);
        let mut positions = Vec::new();
        let (mut row, mut col, mut at) = (0usize, 0, 0);
        let mut here = (0, 0);
        for glyph in self.text().graphemes(true).chain([""]) {
            let width = cells(visible_glyph(glyph));
            if glyph != "\n" && (col + width > columns || col == columns) {
                row += 1;
                col = 0;
            }
            if at <= self.cursor {
                here = (row, col);
            }
            positions.push((row, col, at));
            if glyph == "\n" {
                row += 1;
                col = 0;
            } else {
                col += width;
            }
            at += glyph.chars().count();
        }
        let Some(target) = here.0.checked_add_signed(if up { -1 } else { 1 }) else {
            return false;
        };
        let column = self
            .preferred
            .filter(|(cursor, _)| *cursor == self.cursor)
            .map_or(here.1, |(_, col)| col);
        let Some((_, _, pos)) = positions
            .into_iter()
            .rev()
            .find(|&(r, c, _)| r == target && c <= column)
        else {
            return false;
        };
        self.cursor = pos;
        self.preferred = Some((pos, column));
        self.typing = false;
        true
    }
    pub(super) fn word_end(&self) -> usize {
        let mut i = self.cursor;
        while i < self.chars.len() && self.chars[i].is_whitespace() {
            i += 1;
        }
        while i < self.chars.len() && !self.chars[i].is_whitespace() {
            i += 1;
        }
        i
    }
    pub(super) fn word(&mut self, forward: bool, delete: bool, vim: bool) {
        let pos = if !forward {
            self.previous_word()
        } else if vim {
            self.next_word()
        } else {
            self.word_end()
        };
        self.typing = false;
        self.preferred = None;
        if delete {
            self.remove(self.cursor.min(pos), self.cursor.max(pos));
        } else {
            self.cursor = self
                .blocks
                .iter()
                .find(|b| b.span.start < pos && pos < b.span.end)
                .map_or(pos, |b| if forward { b.span.end } else { b.span.start });
        }
    }
    pub(super) fn kill_line(&mut self, before: bool) {
        if before {
            self.remove(self.line_start(), self.cursor);
        } else {
            let end = self.line_end();
            self.remove(
                self.cursor,
                end + usize::from(end == self.cursor && end < self.chars.len()),
            );
        }
    }
    pub(super) fn next_word(&self) -> usize {
        let mut index = self.cursor;
        while index < self.chars.len() && !self.chars[index].is_whitespace() {
            index += 1;
        }
        while index < self.chars.len() && self.chars[index].is_whitespace() {
            index += 1;
        }
        index
    }

    pub(super) fn previous_word(&self) -> usize {
        let mut index = self.cursor;
        while index > 0 && self.chars[index - 1].is_whitespace() {
            index -= 1;
        }
        while index > 0 && !self.chars[index - 1].is_whitespace() {
            index -= 1;
        }
        index
    }

    pub(super) fn remove(&mut self, start: usize, end: usize) {
        if start == end {
            return;
        }
        let (mut start, mut end) = (start, end);
        for block in &self.blocks {
            if block.span.end > start && block.span.start < end {
                start = start.min(block.span.start);
                end = end.max(block.span.end);
            }
        }
        self.redo = History::default();
        self.typing = false;
        let inverse = self.replace(Change {
            range: start..end,
            chars: vec![],
            blocks: vec![],
            cursor: start,
        });
        self.undo.push(inverse);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_reverses_grouped_typing_and_folded_text_not_deleted_images() {
        let mut c = Composer::default();
        for ch in "한글".chars() {
            c.edit(KeyCode::Char(ch));
        }
        let pasted = "한".repeat(1600);
        c.paste(pasted.clone());
        assert!(c.history(false));
        assert_eq!(c.expanded(), "한글");
        assert!(c.history(false));
        assert_eq!(c.expanded(), "");
        assert!(c.history(true) && c.history(true));
        assert_eq!(c.expanded(), format!("한글{pasted} "));
        c.edit(KeyCode::Backspace);
        c.edit(KeyCode::Backspace);
        assert!(c.history(false));
        assert_eq!(c.expanded(), format!("한글{pasted}"));
        c.edit(KeyCode::Char('x'));
        assert!(!c.history(true));
        let file = NamedTempFile::new().unwrap();
        let path = file.path().to_owned();
        c.attach(path.clone(), Some(file));
        c.edit(KeyCode::Backspace);
        c.edit(KeyCode::Backspace);
        assert!(!path.exists() && !c.history(false));
        assert_eq!(c.image_count(), 0);
    }
    #[test]
    fn cursor_and_deletion_preserve_graphemes_and_screen_columns() {
        let mut c = Composer::default();
        c.set("가e\u{301}👨‍👩‍👧‍👦");
        assert_eq!(c.display(6, 2).2, 5);
        c.edit(KeyCode::Left);
        c.edit(KeyCode::Backspace);
        assert_eq!(c.text(), "가👨‍👩‍👧‍👦");
        c.edit(KeyCode::Delete);
        assert_eq!(c.text(), "가");
        c.set("한글abc\nx\n12345");
        assert!(c.vertical(true, 10) && c.vertical(true, 10));
        assert_eq!(c.cursor, 3);
        c.set("abcd한글xyz");
        assert!(c.vertical(true, 4));
        assert_eq!(c.cursor, 5);
        assert!(c.vertical(false, 4));
        assert_eq!(c.cursor, 9);
    }
    #[test]
    fn word_and_line_commands_are_local_to_the_draft() {
        let mut c = Composer::default();
        c.set("first\n두 번째 단어");
        c.word(false, false, false);
        c.kill_line(true);
        assert_eq!(c.text(), "first\n단어");
        c.word(true, true, false);
        assert_eq!(c.text(), "first\n");
        assert!(c.history(false));
        c.edit(KeyCode::Home);
        c.kill_line(false);
        assert_eq!(c.text(), "first\n");
    }
    #[test]
    fn placeholders_are_atomic_and_never_resolved_by_name() {
        let mut draft = Composer::default();
        draft.paste("한".repeat(1500));
        assert_eq!(draft.cursor, 1500);
        draft.take();
        let text = "한\n".repeat(21);
        draft.paste(text.clone());
        assert_eq!(draft.text(), "[Pasted text #1 +21 lines] ");
        assert_eq!(draft.expanded(), format!("{text} "));
        draft.attach("first".into(), None);
        draft.attach("second".into(), None);
        draft.cursor = 5;
        draft.edit(KeyCode::Delete);
        assert_eq!(draft.text(), " [Image #1] [Image #2] ");
        draft.edit(KeyCode::End);
        draft.edit(KeyCode::Backspace);
        draft.edit(KeyCode::Backspace);
        draft.insert("[Image #2]".chars());
        assert_eq!(draft.expanded(), " [Image #2]");
        assert_eq!(draft.image_paths(), vec![PathBuf::from("first")]);
    }
}
