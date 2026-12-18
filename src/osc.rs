//! OSC commands shared by the CLI and full-screen terminal. Keep each frame in one write.
use crossterm::{Command, clipboard::CopyToClipboard};
use std::io::{self, Write};

pub(crate) enum Osc<'a> {
    Title(&'a str),
    QueryBackground,
    Clipboard(&'a str),
    ProgramStatus(&'a str),
}

impl Osc<'_> {
    pub(crate) fn send(self, out: &mut impl Write) -> io::Result<()> {
        let frame = match self {
            // Crossterm's SetTitle sends OSC 0, which also sets the icon name.
            Self::Title(name) => frame(2, name)?,
            Self::QueryBackground => frame(11, "?")?,
            Self::Clipboard(text) => clipboard(text)?,
            Self::ProgramStatus(fields) => frame(7501, fields)?,
        };
        out.write_all(frame.as_bytes())?;
        out.flush()
    }
}

fn frame(code: u16, payload: &str) -> io::Result<String> {
    if payload.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control in OSC payload",
        ));
    }
    // Isolate Crossterm's hidden framing macro here; only the wire format is part of our contract.
    Ok(format!(crossterm::osc!("{};{}"), code, payload))
}

fn clipboard(text: &str) -> io::Result<String> {
    // Render ANSI even over SSH from Windows; the local WinAPI clipboard is not the destination.
    let mut frame = String::new();
    CopyToClipboard::to_clipboard_from(text)
        .write_ansi(&mut frame)
        .map_err(io::Error::other)?;
    // Preserve the BEL terminator used by the existing clipboard fallback.
    if let Some(body) = frame.strip_suffix("\x1b\\") {
        frame.truncate(body.len());
        frame.push('\x07');
    }
    Ok(frame)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    #[derive(Default)]
    struct Terminal(Vec<(String, bool)>);

    impl vte::Perform for Terminal {
        fn osc_dispatch(&mut self, params: &[&[u8]], bell: bool) {
            let body = String::from_utf8(params.join(&b';')).unwrap();
            self.0.push((body, bell));
        }

        fn print(&mut self, c: char) {
            panic!("unexpected visible text outside an OSC: {c:?}");
        }
    }

    // Independently decode the stream as a terminal would, including split UTF-8 and ST.
    pub(crate) fn decode(wire: &[u8]) -> Vec<(String, bool)> {
        let mut parser = vte::Parser::new();
        let mut terminal = Terminal::default();
        for byte in wire.chunks(1) {
            parser.advance(&mut terminal, byte);
        }
        terminal.0
    }

    #[test]
    fn terminal_receives_distinct_title_background_status_and_clipboard_commands() {
        let mut wire = Vec::new();
        let text = "한글\n\x1b]2;not a title\x07";
        for command in [
            Osc::Title("frabhand · 한글; 제목"),
            Osc::QueryBackground,
            Osc::ProgramStatus("?"),
            Osc::Clipboard(text),
            Osc::ProgramStatus("state=clear"),
            Osc::Title(""),
        ] {
            command.send(&mut wire).unwrap();
        }
        assert_eq!(
            decode(&wire),
            [
                ("2;frabhand · 한글; 제목".into(), false),
                ("11;?".into(), false),
                ("7501;?".into(), false),
                (format!("52;c;{}", STANDARD.encode(text)), true),
                ("7501;state=clear".into(), false),
                ("2;".into(), false),
            ]
        );
    }

    #[test]
    fn large_clipboard_is_not_limited_by_the_control_parser_buffer() {
        let text = "한글 🦀\n".repeat(1024);
        let mut wire = Vec::new();
        Osc::Clipboard(&text).send(&mut wire).unwrap();
        assert_eq!(
            wire,
            format!("\x1b]52;c;{}\x07", STANDARD.encode(text)).as_bytes()
        );
    }

    #[test]
    fn controls_in_unencoded_payloads_are_rejected_before_writing() {
        let mut wire = Vec::new();
        for command in [Osc::Title("unsafe\x07"), Osc::ProgramStatus("bad\x1b\\")] {
            assert_eq!(
                command.send(&mut wire).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(wire.is_empty());
    }
}
