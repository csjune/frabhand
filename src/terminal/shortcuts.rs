//! Handle shortcuts before editing the draft. Enter can accept a completion and still submit it.
use super::{KeyCode, KeyEvent, KeyModifiers, View, jump_message};

impl View {
    pub(super) fn shortcut(&mut self, key: KeyEvent, normal: bool) -> bool {
        let KeyEvent {
            code, modifiers, ..
        } = key;
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);
        let alt = modifiers.contains(KeyModifiers::ALT);
        if let Some(page) = self.shortcuts {
            match code {
                KeyCode::Esc | KeyCode::Char('?') => self.shortcuts = None,
                KeyCode::Down | KeyCode::PageDown => {
                    self.shortcuts = Some((page + 1).min(self.shortcut_pages.saturating_sub(1)))
                }
                KeyCode::Up | KeyCode::PageUp => self.shortcuts = Some(page.saturating_sub(1)),
                KeyCode::Char('l') if ctrl => (),
                _ => {
                    self.shortcuts = None;
                    self.dirty = true;
                }
            }
            if self.shortcuts.is_some() || matches!(code, KeyCode::Esc | KeyCode::Char('?')) {
                self.dirty = true;
                return true;
            }
        }
        if code == KeyCode::Char('?') && !ctrl && !alt && self.input.chars.is_empty() {
            self.shortcuts = Some(0);
            self.dirty = true;
            return true;
        }
        if matches!(code, KeyCode::Up | KeyCode::Down) && (alt || ctrl) {
            jump_message(self, code == KeyCode::Up);
            return true;
        }
        let menu_count = self.menu().len();
        if menu_count > 0 {
            match code {
                KeyCode::Esc => {
                    self.menu_closed = true;
                    self.dirty = true;
                    return true;
                }
                KeyCode::Up => {
                    self.menu_index = (self.menu_index + menu_count - 1) % menu_count;
                    self.dirty = true;
                    return true;
                }
                KeyCode::Down => {
                    self.menu_index = (self.menu_index + 1) % menu_count;
                    self.dirty = true;
                    return true;
                }
                KeyCode::Tab | KeyCode::Enter
                    if !ctrl && !alt && !modifiers.contains(KeyModifiers::SHIFT) =>
                {
                    let menu = self.menu();
                    let chosen = menu[self.menu_index.min(menu.len() - 1)].0.to_owned();
                    if let Some((start, _)) = self.file_token() {
                        self.input.remove(start, self.input.cursor);
                        self.input.insert(chosen.chars().chain([' ']));
                        self.menu_closed = true;
                        self.dirty = true;
                        return true;
                    }
                    let start = self.word_start();
                    if start > 0 {
                        // An inline skill completes the current word, never the whole message.
                        self.input.remove(start, self.input.cursor);
                        self.input.insert(chosen.chars());
                        if !self
                            .input
                            .chars
                            .get(self.input.cursor)
                            .is_some_and(|c| c.is_whitespace())
                        {
                            self.input.insert([' ']);
                        }
                        self.menu_closed = true;
                        self.dirty = true;
                        return true;
                    }
                    self.input.set(&chosen);
                    self.menu_closed = true;
                    self.dirty = true;
                    if code == KeyCode::Tab || chosen == "/rename" {
                        self.input.insert([' ']);
                        return true;
                    }
                }
                _ => (),
            }
        }
        if matches!(
            code,
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
        ) && !ctrl
            && !alt
        {
            self.menu_closed = false;
            self.menu_index = 0;
        }
        let undo = ctrl && matches!(code, KeyCode::Char('_' | 'z' | '7'))
            || normal && !ctrl && code == KeyCode::Char('u');
        let redo = ctrl && (code == KeyCode::Char('y') || normal && code == KeyCode::Char('r'));
        if undo || redo {
            self.dirty |= self.input.history(redo);
            return true;
        }
        false
    }
}
