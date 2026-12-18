//! Keep one event reader for theme replies, pastes, mouse and keyboard input.
use super::Event;
use std::io;

#[cfg(not(unix))]
pub(super) use portable::Reader;

#[cfg(not(unix))]
mod portable {
    use super::*;
    use crossterm::event::{self, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use std::collections::VecDeque;

    impl Reader {
        pub fn incomplete(&self) -> bool {
            !self.queued.is_empty()
        }
    }

    // Crossterm's Win32 input reader does not synthesize Event::Paste. Group synchronous bursts
    // of pasted characters so multi-line pastes insert newlines instead of submitting immediately.
    const PASTE_BURST_CHARS: usize = 16;
    const MAX_DRAIN: usize = 65_536;

    #[derive(Default)]
    pub(crate) struct Reader {
        queued: VecDeque<Event>,
    }

    impl Reader {
        pub fn next(&mut self) -> io::Result<Option<Event>> {
            if let Some(event) = self.queued.pop_front() {
                return Ok(Some(event));
            }
            if !event::poll(std::time::Duration::ZERO)? {
                return Ok(None);
            }
            let mut batch = vec![event::read()?];
            while batch.len() < MAX_DRAIN && event::poll(std::time::Duration::ZERO)? {
                batch.push(event::read()?);
            }
            self.ingest(batch);
            Ok(self.queued.pop_front())
        }

        fn ingest(&mut self, events: Vec<Event>) {
            let mut run_events = Vec::new();
            let mut run_text = String::new();
            let mut text_after_newline = false;
            let mut newlines = 0usize;

            let flush = |queued: &mut VecDeque<Event>,
                         run_events: &mut Vec<Event>,
                         run_text: &mut String,
                         text_after_newline: &mut bool,
                         newlines: &mut usize| {
                if run_events.is_empty() {
                    return;
                }
                let is_paste = *text_after_newline
                    || *newlines >= 2
                    || run_text.chars().count() >= PASTE_BURST_CHARS;
                if is_paste {
                    queued.push_back(Event::Paste(std::mem::take(run_text)));
                    run_events.clear();
                } else {
                    run_text.clear();
                    queued.extend(run_events.drain(..));
                }
                *text_after_newline = false;
                *newlines = 0;
            };

            for item in events {
                if let Event::Key(key) = &item {
                    if key.kind == KeyEventKind::Release {
                        if run_events.is_empty() {
                            self.queued.push_back(item);
                        }
                        continue;
                    }
                    if let Some(ch) = pasteable_char(key) {
                        if newlines > 0 {
                            text_after_newline = true;
                        }
                        if ch == '\n' {
                            newlines += 1;
                        }
                        run_text.push(ch);
                        run_events.push(item);
                        continue;
                    }
                }
                flush(
                    &mut self.queued,
                    &mut run_events,
                    &mut run_text,
                    &mut text_after_newline,
                    &mut newlines,
                );
                self.queued.push_back(item);
            }
            flush(
                &mut self.queued,
                &mut run_events,
                &mut run_text,
                &mut text_after_newline,
                &mut newlines,
            );
        }
    }

    fn pasteable_char(key: &KeyEvent) -> Option<char> {
        let non_shift = key.modifiers - KeyModifiers::SHIFT;
        if !non_shift.is_empty() {
            return None;
        }
        match key.code {
            KeyCode::Char(c) if !c.is_control() => Some(c),
            KeyCode::Enter if key.modifiers.is_empty() => Some('\n'),
            KeyCode::Tab if key.modifiers.is_empty() => Some('\t'),
            _ => None,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn press(code: KeyCode) -> Event {
            Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
        }

        fn release(code: KeyCode) -> Event {
            Event::Key(KeyEvent::new_with_kind(
                code,
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ))
        }

        #[test]
        fn short_typed_line_with_trailing_enter_stays_individual_keys() {
            let mut reader = Reader::default();
            reader.ingest(vec![
                press(KeyCode::Char('h')),
                release(KeyCode::Char('h')),
                press(KeyCode::Char('i')),
                release(KeyCode::Char('i')),
                press(KeyCode::Enter),
                release(KeyCode::Enter),
            ]);
            assert_eq!(
                reader.queued,
                [
                    press(KeyCode::Char('h')),
                    press(KeyCode::Char('i')),
                    press(KeyCode::Enter),
                ]
            );
        }

        #[test]
        fn multiline_and_long_bursts_become_paste_events() {
            let mut reader = Reader::default();
            reader.ingest(vec![
                press(KeyCode::Char('a')),
                release(KeyCode::Char('a')),
                press(KeyCode::Enter),
                release(KeyCode::Enter),
                press(KeyCode::Char('b')),
                release(KeyCode::Char('b')),
                press(KeyCode::Esc),
            ]);
            assert_eq!(
                reader.queued,
                [Event::Paste("a\nb".into()), press(KeyCode::Esc)]
            );

            reader.queued.clear();
            let long: String = "x".repeat(PASTE_BURST_CHARS);
            reader.ingest(long.chars().map(|c| press(KeyCode::Char(c))).collect());
            assert_eq!(reader.queued, [Event::Paste(long)]);
        }
    }
}

#[cfg(unix)]
pub(super) use unix::Reader;

#[cfg(unix)]
mod unix {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent};
    use std::{
        collections::VecDeque,
        time::{Duration, Instant},
    };

    // A bare Esc and the prefix of an arrow/Alt key are indistinguishable across reads.
    const ESC_DELAY: Duration = Duration::from_millis(25);
    const PASTE: &[u8] = b"\x1b[200~";
    const END: &[u8] = b"\x1b[201~";

    #[derive(Default)]
    pub(crate) struct Reader {
        queued: VecDeque<Event>,
        partial: Vec<u8>,
        escape: Option<Instant>,
        size: Option<(u16, u16)>,
    }

    impl Reader {
        pub fn incomplete(&self) -> bool {
            !self.partial.is_empty() || !self.queued.is_empty()
        }

        pub fn next(&mut self) -> io::Result<Option<Event>> {
            if let Some(event) = self.queued.pop_front() {
                return Ok(Some(event));
            }
            let size = crossterm::terminal::size()?;
            if self.size.replace(size).is_some_and(|old| old != size) {
                return Ok(Some(Event::Resize(size.0, size.1)));
            }
            let mut fd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd is one initialized pollfd and stdin is the sole terminal input source.
            if unsafe { libc::poll(&mut fd, 1, 0) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            let now = Instant::now();
            if fd.revents & libc::POLLIN != 0 {
                let mut bytes = [0u8; 8192];
                // SAFETY: read is bounded by the writable buffer; no buffered reader owns this fd.
                let n = unsafe { libc::read(fd.fd, bytes.as_mut_ptr().cast(), bytes.len()) };
                if n < 0 {
                    let error = io::Error::last_os_error();
                    if !matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) {
                        return Err(error);
                    }
                } else {
                    self.push(&bytes[..n as usize], now);
                }
            } else if fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "terminal disconnected",
                ));
            } else if self
                .escape
                .is_some_and(|at| now.duration_since(at) >= ESC_DELAY)
            {
                self.flush_escape();
            }
            Ok(self.queued.pop_front())
        }

        fn flush_escape(&mut self) {
            self.queued
                .push_back(Event::Key(KeyEvent::from(KeyCode::Esc)));
            self.escape = None;
            self.partial.clear();
        }

        fn push(&mut self, bytes: &[u8], now: Instant) {
            for &byte in bytes {
                // A second Esc starts its own event, not Alt+Esc. It can still prefix a CSI key.
                if self.escape.take().is_some() && byte == 0x1b {
                    self.flush_escape();
                }
                self.partial.push(byte);
                if self.partial == b"\x1b" {
                    self.escape = Some(now);
                    continue;
                }
                if self.partial.starts_with(PASTE) && !self.partial.ends_with(END) {
                    continue;
                }
                match terminput::Event::parse_from(&self.partial) {
                    Ok(Some(input)) => {
                        if let Ok(event) = terminput_crossterm::to_crossterm(input) {
                            self.queued.push_back(event);
                        }
                    }
                    Ok(None) if self.partial.len() < 256 => continue,
                    _ => (),
                }
                self.partial.clear();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crossterm::event::KeyModifiers;

        #[test]
        fn adjacent_escapes_and_extended_keys_are_separate_presses() {
            let esc = Event::Key(KeyCode::Esc.into());
            for bytes in [&b"\x1b\x1b"[..], b"\x1b[27u\x1b[27u"] {
                let mut reader = Reader::default();
                reader.push(bytes, Instant::now());
                if reader.escape.is_some() {
                    reader.flush_escape();
                }
                assert_eq!(reader.queued, [esc.clone(), esc.clone()]);
            }
        }

        #[test]
        fn empty_bracketed_paste_reaches_the_image_handler() {
            let mut reader = Reader::default();
            reader.push(b"\x1b[200~\x1b[201~", Instant::now());
            assert_eq!(reader.queued.pop_front(), Some(Event::Paste(String::new())));
        }

        #[test]
        fn incomplete_paste_and_unread_input_prevent_reload() {
            let mut reader = Reader::default();
            reader.push(b"\x1b[200~typing", Instant::now());
            assert!(reader.incomplete());
            reader.push(b"\x1b[201~", Instant::now());
            assert!(reader.incomplete());
            assert_eq!(reader.next().unwrap(), Some(Event::Paste("typing".into())));
            assert!(!reader.incomplete());
        }

        #[test]
        fn split_program_status_reply_and_paste_share_one_reader() {
            let mut reader = Reader::default();
            let mut probe = crate::terminal::theme::Probe::new(true);
            let now = Instant::now();
            for b in b"\x1b]7501;?:states=idle,working\x1b\\" {
                reader.push(&[*b], now);
                assert!(
                    probe
                        .batch(|| Ok(reader.queued.pop_front()))
                        .unwrap()
                        .is_none()
                );
            }
            assert_eq!(
                probe.status_reply.as_deref(),
                Some("7501;?:states=idle,working")
            );
            reader.push(b"\x1b[200~7501;?\x1b[201~", now);
            assert_eq!(
                probe.batch(|| Ok(reader.queued.pop_front())).unwrap(),
                Some((Event::Paste("7501;?".into()), 1))
            );
        }

        #[test]
        fn delayed_and_duplicate_status_replies_preserve_only_the_typed_keys() {
            let mut reader = Reader::default();
            let mut probe = crate::terminal::theme::Probe::new(true);
            let mut input = Vec::new();
            let mut drain = |reader: &mut Reader, probe: &mut crate::terminal::theme::Probe| {
                while let Some((event, _)) = probe.batch(|| Ok(reader.queued.pop_front())).unwrap()
                {
                    input.push(event);
                }
            };
            let now = Instant::now();
            reader.push(b"a\x1b", now);
            reader.flush_escape();
            drain(&mut reader, &mut probe);
            reader.push(b"]7501;?:states=idle,working\x1b", now);
            reader.flush_escape();
            drain(&mut reader, &mut probe);
            reader.push(b"\\\x1b]7501;?\x07\x1bf", now);
            drain(&mut reader, &mut probe);
            assert_eq!(
                probe.status_reply.as_deref(),
                Some("7501;?:states=idle,working")
            );
            assert_eq!(
                input,
                [
                    Event::Key(KeyCode::Char('a').into()),
                    Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT)),
                ]
            );
        }

        #[test]
        fn split_sequences_do_not_trigger_extra_escapes() {
            let mut reader = Reader::default();
            let seq = "\x1b\x1b[A\x1bf한\x1b[200~a\x1b\x1b\n한\x1b[201~";
            for b in seq.bytes() {
                reader.push(&[b], Instant::now());
            }
            assert_eq!(
                reader.queued,
                [
                    Event::Key(KeyCode::Esc.into()),
                    Event::Key(KeyCode::Up.into()),
                    Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT)),
                    Event::Key(KeyCode::Char('한').into()),
                    Event::Paste("a\x1b\x1b\n한".into()),
                ]
            );
        }
    }
}
