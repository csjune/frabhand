//! Keep one event reader for theme replies, pastes, mouse and keyboard input.
use super::Event;
use std::io;

#[cfg(not(unix))]
#[derive(Default)]
pub(super) struct Reader;

#[cfg(not(unix))]
impl Reader {
    pub fn next(&mut self) -> io::Result<Option<Event>> {
        use crossterm::event;
        event::poll(std::time::Duration::ZERO)?
            .then(event::read)
            .transpose()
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
