//! Treat terminal controls from tools and model text as data, never as commands to our terminal.
use super::width;

#[derive(Default)]
pub(super) struct Filter {
    parser: Option<Box<vte::Parser>>,
    column: usize,
}

struct Visible<'a> {
    out: &'a mut String,
    column: &'a mut usize,
    tab: usize,
}

impl vte::Perform for Visible<'_> {
    fn print(&mut self, c: char) {
        if !c.is_control() {
            self.out.push(c);
            *self.column += width(c);
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' => {
                self.out.push('\n');
                *self.column = 0;
            }
            b'\t' => {
                let spaces = self.tab - *self.column % self.tab;
                self.out.push_str(&"        "[..spaces]);
                *self.column += spaces;
            }
            _ => (),
        }
    }
}

impl Filter {
    pub fn append(&mut self, out: &mut String, text: &str) {
        self.append_with_tab(out, text, 4);
    }

    fn append_with_tab(&mut self, out: &mut String, text: &str, tab: usize) {
        let mut visible = Visible {
            out,
            column: &mut self.column,
            tab,
        };
        // Keep the parser between deltas: an ESC, its parameters and terminator may all arrive separately.
        if self.parser.is_none() && !text.contains('\x1b') {
            use vte::Perform;
            for c in text.chars() {
                if c.is_ascii_control() {
                    visible.execute(c as u8);
                } else {
                    visible.print(c);
                }
            }
            return;
        }
        self.parser
            .get_or_insert_with(|| Box::new(vte::Parser::new()))
            .advance(&mut visible, text.as_bytes());
    }
}

pub(super) fn clean(text: &str) -> String {
    display(text, 4)
}

// Rich expands user messages at eight cells, but code blocks and command output at four.
pub(super) fn user(text: &str) -> String {
    display(text, 8)
}

fn display(text: &str, tab: usize) -> String {
    if !text.chars().any(|c| c != '\n' && c.is_control()) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    Filter::default().append_with_tab(&mut out, text, tab);
    out
}

// Do not use the display filter here: tab stops and shell syntax are part of the user's source.
pub(super) fn draft(text: &str) -> String {
    let mut text = text.replace("\r\n", "\n").replace('\r', "\n");
    text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_complete_controls_across_deltas_and_expands_tabs_by_cells() {
        let data =
            "한\x1b[1;31m글\x1b[0m\tOK\n\x1b]8;;https://example.org\x1b\\link\x1b]8;;\x07\t!";
        let expected = "한글    OK\nlink    !";
        assert_eq!(clean(data), expected);
        let mut out = String::new();
        let mut filter = Filter::default();
        for c in data.chars() {
            filter.append(&mut out, c.encode_utf8(&mut [0; 4]));
        }
        assert_eq!(out, expected);
        assert_eq!(clean("x\x1b[2Jy\x1b]0;title\x07z\x1b[33"), "xyz");
        assert_eq!(clean("a\u{0080}b\x08\x07c"), "abc");
    }

    #[test]
    fn draft_tabs_are_not_expanded_in_the_model_input() {
        use super::super::composer::Composer;
        let mut input = Composer::default();
        let code = draft("target:\r\n\tmake\x07");
        input.paste(code.clone());
        assert_eq!(
            input.display(15, 2),
            (vec!["target:".into(), "^Imake".into()], 1, 6)
        );
        assert_eq!(input.expanded(), "target:\n\tmake");
        let mut pasted = Composer::default();
        pasted.paste(code.repeat(23));
        assert_eq!(pasted.expanded(), code.repeat(23) + " ");
    }
}
