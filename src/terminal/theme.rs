use super::{Event, KeyCode, KeyEvent, KeyModifiers, Palette, event};
use crossterm::event::MouseEventKind;
use std::{
    collections::VecDeque,
    io,
    time::{Duration, Instant},
};

pub(super) fn setting(value: Option<&str>) -> (Palette, bool) {
    let auto = !matches!(value, Some("dark" | "light"));
    (
        Palette::new(value, std::env::var("COLORFGBG").ok().as_deref()),
        auto,
    )
}

fn background(reply: &str) -> Option<&'static str> {
    let mut parts = reply.strip_prefix("11;rgb:")?.split('/');
    let mut brightness = 0.;
    for weight in [0.2126, 0.7152, 0.0722] {
        let part = parts.next()?;
        if !(1..=4).contains(&part.len()) || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let max = (1u32 << (4 * part.len())) - 1;
        brightness += weight * f64::from(u16::from_str_radix(part, 16).ok()?) / f64::from(max);
    }
    parts
        .next()
        .is_none()
        .then_some(if brightness > 0.5 { "light" } else { "dark" })
}

// On Unix crossterm decodes ESC ] and ESC backslash as Alt key combinations.
// Never read stdin independently: a probe racing a paste could otherwise consume the draft.
#[derive(Default)]
pub(super) struct Probe {
    pending: VecDeque<Event>,
    reply: String,
    started: Option<Instant>,
    auto: bool,
    terminal: Option<Palette>,
}

impl Probe {
    pub fn auto_palette(
        &mut self,
        out: &mut impl io::Write,
        auto: bool,
    ) -> io::Result<Option<Palette>> {
        // Only query on entry to auto mode. The terminal handles palette-indexed colors itself.
        if auto != self.auto {
            self.auto = auto;
            self.terminal = None;
            if auto && cfg!(unix) {
                out.write_all(b"\x1b]11;?\x1b\\")?;
                out.flush()?;
            }
        }
        Ok(self.terminal)
    }

    pub fn poll(&mut self) -> io::Result<Option<(Event, usize)>> {
        self.batch(|| {
            // The Unix tty backend skips buffered keys at zero, but spins for the remainder
            // of a millisecond. Keep this small: the input timer schedules the next poll.
            let deadline = if cfg!(unix) {
                Duration::from_micros(10)
            } else {
                Duration::ZERO
            };
            if event::poll(deadline)? {
                event::read().map(Some)
            } else {
                Ok(None)
            }
        })
    }

    // A touchpad may deliver hundreds of mouse reports before the next frame.
    // Bound the work and stop at direction changes: clamping at the top/bottom is order dependent.
    fn batch(
        &mut self,
        mut read: impl FnMut() -> io::Result<Option<Event>>,
    ) -> io::Result<Option<(Event, usize)>> {
        use MouseEventKind::{Moved, ScrollDown, ScrollUp};
        let mut wheel = None;
        let mut count = 0;
        for _ in 0..256 {
            let Some(input) = self.next(&mut read)? else {
                break;
            };
            if let Event::Mouse(mouse) = &input {
                if mouse.kind == Moved {
                    continue;
                }
                if matches!(mouse.kind, ScrollUp | ScrollDown)
                    && wheel.get_or_insert(*mouse).kind == mouse.kind
                {
                    count += 1;
                    continue;
                }
            }
            if wheel.is_none() {
                return Ok(Some((input, 1)));
            }
            self.pending.push_front(input);
            break;
        }
        Ok(wheel.map(|mouse| (Event::Mouse(mouse), count)))
    }

    fn next(
        &mut self,
        read: &mut impl FnMut() -> io::Result<Option<Event>>,
    ) -> io::Result<Option<Event>> {
        if self
            .started
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(200))
        {
            self.reset();
        }
        while self.pending.is_empty() || self.started.is_some() {
            let Some(input) = read()? else {
                return Ok(None);
            };
            self.accept(input);
        }
        Ok(self.pending.pop_front())
    }

    fn reset(&mut self) {
        self.started = None;
        self.reply.clear();
    }

    fn accept(&mut self, input: Event) {
        let key = match &input {
            Event::Key(KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
                ..
            }) => Some((*c, *modifiers)),
            _ => None,
        };
        self.pending.push_back(input);
        if self.started.is_none() {
            if cfg!(unix) && key == Some((']', KeyModifiers::ALT)) {
                self.started = Some(Instant::now());
            }
            return;
        }
        match key {
            Some(('\\', KeyModifiers::ALT) | ('g', KeyModifiers::CONTROL)) => {
                if let Some(theme) = background(&self.reply) {
                    if self.auto {
                        self.terminal = Some(Palette::new(Some(theme), None));
                    }
                    self.pending.clear();
                }
            }
            Some((c, m)) if (m - KeyModifiers::SHIFT).is_empty() && self.reply.len() < 21 => {
                self.reply.push(c);
                if "11;rgb:".starts_with(&self.reply)
                    || (self.reply.starts_with("11;rgb:") && (c.is_ascii_hexdigit() || c == '/'))
                {
                    return;
                }
            }
            _ => (),
        }
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn only_probe_on_entry_to_auto_mode() {
        let mut probe = Probe::default();
        let mut output = Vec::new();
        for (rgb, mode) in [("0/0/0", "dark"), ("ff/ff/ff", "light")] {
            assert!(probe.auto_palette(&mut output, false).unwrap().is_none());
            assert!(output.is_empty());
            assert!(probe.auto_palette(&mut output, true).unwrap().is_none());
            assert_eq!(output, b"\x1b]11;?\x1b\\");
            output.clear();
            let key = |c, mods| Event::Key(KeyEvent::new(KeyCode::Char(c), mods));
            probe.accept(key(']', KeyModifiers::ALT));
            for c in format!("11;rgb:{rgb}").chars() {
                probe.accept(key(c, KeyModifiers::NONE));
            }
            probe.accept(key('\\', KeyModifiers::ALT));
            assert!(probe.pending.is_empty());
            assert!(
                probe.auto_palette(&mut output, true).unwrap()
                    == Some(Palette::new(Some(mode), None))
            );
            assert!(output.is_empty());
        }
    }

    #[test]
    fn wheel_bursts_skip_hover_and_keep_reversals_clicks_and_keys_in_order() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind::*};
        let mouse = |kind| {
            Event::Mouse(MouseEvent {
                kind,
                column: 1,
                row: 2,
                modifiers: KeyModifiers::NONE,
            })
        };
        let mut probe = Probe::default();
        let key = Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        let mut events = [
            mouse(Moved),
            mouse(ScrollUp),
            mouse(Moved),
            mouse(ScrollUp),
            mouse(ScrollDown),
            key.clone(),
            mouse(ScrollUp),
            mouse(Down(MouseButton::Left)),
        ]
        .into_iter();
        let mut poll = || probe.batch(|| Ok(events.next())).unwrap();
        assert_eq!(poll(), Some((mouse(ScrollUp), 2)));
        assert_eq!(poll(), Some((mouse(ScrollDown), 1)));
        assert_eq!(poll(), Some((key, 1)));
        assert_eq!(poll(), Some((mouse(ScrollUp), 1)));
        assert_eq!(poll(), Some((mouse(Down(MouseButton::Left)), 1)));
        assert_eq!(poll(), None);
        assert_eq!(
            probe.batch(|| Ok(Some(mouse(ScrollUp)))).unwrap(),
            Some((mouse(ScrollUp), 256))
        );
    }

    #[test]
    fn accepts_variable_precision_osc_rgb_only() {
        assert_eq!(background("11;rgb:0/ffff/0"), Some("light"));
        assert_eq!(background("11;rgb:ff/00/fff"), Some("dark"));
        for reply in [
            "11;rgb:0/0",
            "11;rgb:0/0/0/0",
            "11;rgb:+1/0/0",
            "10;rgb:f/f/f",
        ] {
            assert_eq!(background(reply), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn preserves_unrelated_input_when_probing() {
        let mut probe = Probe::default();
        let input = [
            Event::Key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT)),
            Event::Paste("11;rgb:aa/aa/aa".into()),
        ];
        for e in &input {
            probe.accept(e.clone());
        }
        assert!(probe.started.is_none());
        assert_eq!(probe.pending, input);
    }
}
