use super::{Event, KeyCode, KeyEvent, KeyModifiers, Palette, program_status::QUERY_TIMEOUT};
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

#[derive(Default)]
enum StatusProbe {
    #[default]
    Off,
    Waiting(Instant),
    Answered,
}

// Only ASCII text and OSC delimiters can belong to a capability reply. In particular,
// a concurrent paste is one input event, even if the pasted text resembles an OSC.
#[derive(PartialEq, Eq)]
enum OscKey {
    Start,
    End,
    Esc,
    Text(char),
    Other,
}

fn osc_key(event: &Event) -> OscKey {
    let Event::Key(KeyEvent {
        code, modifiers, ..
    }) = event
    else {
        return OscKey::Other;
    };
    match (*code, *modifiers) {
        (KeyCode::Char(']'), KeyModifiers::ALT) => OscKey::Start,
        (KeyCode::Char('\\'), KeyModifiers::ALT) | (KeyCode::Char('g'), KeyModifiers::CONTROL) => {
            OscKey::End
        }
        (KeyCode::Esc, KeyModifiers::NONE) => OscKey::Esc,
        (KeyCode::Char(c), m) if c.is_ascii() && (m - KeyModifiers::SHIFT).is_empty() => {
            OscKey::Text(c)
        }
        _ => OscKey::Other,
    }
}

fn escape(event: &Event) -> bool {
    osc_key(event) == OscKey::Esc
}

// On Unix crossterm decodes ESC ] and ESC backslash as Alt key combinations.
// Never read stdin independently: a probe racing a paste could otherwise consume the draft.
#[derive(Default)]
pub(super) struct Probe {
    status: StatusProbe,
    last_escape: Option<Instant>,
    pub(super) status_reply: Option<String>,
    deferred: Option<Event>,
    pending: VecDeque<Event>,
    reply: String,
    started: Option<Instant>,
    auto: bool,
    terminal: Option<Palette>,
}

impl Probe {
    pub(super) fn new(status_query: bool) -> Self {
        Self {
            status: if status_query {
                StatusProbe::Waiting(Instant::now())
            } else {
                StatusProbe::Off
            },
            ..Self::default()
        }
    }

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
                crate::osc::Osc::QueryBackground.send(out)?;
            }
        }
        Ok(self.terminal)
    }

    // A touchpad may deliver hundreds of mouse reports before the next frame.
    // Bound the work and stop at direction changes: clamping at the top/bottom is order dependent.
    pub(super) fn batch(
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
            self.deferred = Some(input);
            break;
        }
        Ok(wheel.map(|mouse| (Event::Mouse(mouse), count)))
    }

    pub(super) fn incomplete(&self) -> bool {
        self.deferred.is_some() || !self.pending.is_empty()
    }

    fn next(
        &mut self,
        read: &mut impl FnMut() -> io::Result<Option<Event>>,
    ) -> io::Result<Option<Event>> {
        if let Some(event) = self.deferred.take() {
            return Ok(Some(event));
        }
        if let Some(started) = self.started {
            // A naked Esc is ambiguous briefly at startup. Once OSC has begun, allow
            // fragmented status replies the full negotiation interval, not the theme timeout.
            let timeout = if self.awaiting_bracket() {
                Duration::from_millis(100)
            } else if self.status_enabled()
                && (self.reply.is_empty() || self.reply.starts_with('7'))
            {
                QUERY_TIMEOUT
            } else {
                Duration::from_millis(200)
            };
            if started.elapsed() >= timeout {
                if self.is_status_reply() {
                    self.pending.clear();
                }
                self.reset();
            }
        }
        while self.pending.is_empty() || self.started.is_some() {
            let Some(input) = read()? else {
                return Ok(None);
            };
            if matches!(input, Event::Resize(..))
                || (self.reply.starts_with('7') && osc_key(&input) == OscKey::Other)
            {
                return Ok(Some(input));
            }
            if self.awaiting_bracket() && osc_key(&input) != OscKey::Text(']') {
                // A real Esc can be followed immediately by a separate OSC or an Alt shortcut.
                let esc = self.pending.pop_front();
                self.reset();
                self.accept(input);
                return Ok(esc);
            }
            self.accept(input);
        }
        let event = self.pending.pop_front();
        // A late reply may start after the key deadline. Recognize its continuation
        // without delaying ordinary Escape keys after the initial query.
        if event.as_ref().is_some_and(escape) && self.status_enabled() {
            self.last_escape = Some(Instant::now());
        }
        Ok(event)
    }

    fn negotiating(&self) -> bool {
        matches!(self.status, StatusProbe::Waiting(at) if at.elapsed() < QUERY_TIMEOUT)
    }

    fn awaiting_bracket(&self) -> bool {
        self.pending.len() == 1 && self.pending.front().is_some_and(escape)
    }

    fn status_enabled(&self) -> bool {
        !matches!(self.status, StatusProbe::Off)
    }

    fn reset(&mut self) {
        self.started = None;
        self.reply.clear();
    }

    fn is_status_reply(&self) -> bool {
        self.reply == "7501;?" || self.reply.starts_with("7501;?:")
    }

    fn accept(&mut self, input: Event) {
        let key = osc_key(&input);
        let split = self.pending.back().is_some_and(escape);
        self.pending.push_back(input);
        if self.started.is_none() {
            let late = self
                .last_escape
                .take()
                .is_some_and(|at| at.elapsed() < QUERY_TIMEOUT);
            if (cfg!(unix) || self.status_enabled()) && key == OscKey::Start
                || (key == OscKey::Esc && self.negotiating())
                || (key == OscKey::Text(']') && late)
            {
                self.started = Some(Instant::now());
            }
            return;
        }
        match (split, key) {
            (true, OscKey::Text(']')) if self.reply.is_empty() => return,
            (false, OscKey::Esc) if self.is_status_reply() => return,
            (false, OscKey::End) | (true, OscKey::Text('\\')) => {
                if self.is_status_reply() {
                    // Consume duplicates even after the first reply has been taken by the reporter.
                    if self.negotiating() {
                        self.status_reply = Some(std::mem::take(&mut self.reply));
                        self.status = StatusProbe::Answered;
                    }
                    self.pending.clear();
                } else if let Some(theme) = background(&self.reply) {
                    if self.auto {
                        self.terminal = Some(Palette::new(Some(theme), None));
                    }
                    self.pending.clear();
                }
            }
            (false, OscKey::Text(c)) if self.reply.len() < 4092 => {
                self.reply.push(c);
                let status = self.status_enabled()
                    && ("7501;?:".starts_with(&self.reply) || self.reply.starts_with("7501;?:"));
                if status
                    || "11;rgb:".starts_with(&self.reply)
                    || (self.reply.len() <= 21
                        && self.reply.starts_with("11;rgb:")
                        && (c.is_ascii_hexdigit() || c == '/'))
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

    #[test]
    fn status_replies_do_not_become_input_or_consume_pastes() {
        let key = |c, mods| Event::Key(KeyEvent::new(KeyCode::Char(c), mods));
        for end in [
            key('\\', KeyModifiers::ALT),
            key('g', KeyModifiers::CONTROL),
        ] {
            let mut probe = Probe::new(true);
            let reply =
                "7501;?:states=idle,working,done,blocked,error:kinds=question,permission,auth";
            let pasted = Event::Paste(format!("\x1b]{reply}\x07"));
            let next = key('a', KeyModifiers::NONE);
            let mut events = [pasted.clone(), key(']', KeyModifiers::ALT)]
                .into_iter()
                .chain(reply.chars().map(|c| key(c, KeyModifiers::NONE)))
                .chain([end, next.clone()]);
            assert_eq!(
                probe.batch(|| Ok(events.next())).unwrap(),
                Some((pasted, 1))
            );
            assert_eq!(probe.batch(|| Ok(events.next())).unwrap(), Some((next, 1)));
            assert_eq!(probe.status_reply.as_deref(), Some(reply));
        }
    }

    #[test]
    fn slow_status_reply_is_not_replayed_as_keys_after_the_theme_timeout() {
        let key = |c, mods| Event::Key(KeyEvent::new(KeyCode::Char(c), mods));
        let mut probe = Probe::new(true);
        probe.accept(key(']', KeyModifiers::ALT));
        for c in "7501;?:states=idle,".chars() {
            probe.accept(key(c, KeyModifiers::NONE));
        }
        *probe.started.as_mut().unwrap() -= Duration::from_millis(350);
        assert_eq!(probe.batch(|| Ok(None)).unwrap(), None);
        assert!(probe.incomplete());
        for event in [
            Event::Resize(80, 30),
            Event::Paste("한글 7501;?".into()),
            key('가', KeyModifiers::NONE),
            Event::Key(KeyCode::Left.into()),
            key('f', KeyModifiers::ALT),
        ] {
            let mut events = std::iter::once(event.clone());
            assert_eq!(probe.batch(|| Ok(events.next())).unwrap(), Some((event, 1)));
        }
        let mut rest = "working"
            .chars()
            .map(|c| key(c, KeyModifiers::NONE))
            .chain([key('\\', KeyModifiers::ALT)]);
        assert_eq!(probe.batch(|| Ok(rest.next())).unwrap(), None);
        assert_eq!(
            probe.status_reply.as_deref(),
            Some("7501;?:states=idle,working")
        );
        assert!(!probe.incomplete());
    }

    #[test]
    fn repeated_status_replies_never_override_negotiation_or_reach_the_draft() {
        let mut probe = Probe::new(true);
        let key = |c, mods| Event::Key(KeyEvent::new(KeyCode::Char(c), mods));
        for reply in ["7501;?:states=idle", "7501;?", "7501;?:states=done"] {
            let mut events = std::iter::once(key(']', KeyModifiers::ALT))
                .chain(reply.chars().map(|c| key(c, KeyModifiers::NONE)))
                .chain([key('g', KeyModifiers::CONTROL)]);
            assert_eq!(probe.batch(|| Ok(events.next())).unwrap(), None);
            if reply == "7501;?" {
                assert_eq!(
                    probe.status_reply.take().as_deref(),
                    Some("7501;?:states=idle")
                );
            }
        }
        assert!(probe.status_reply.is_none());
    }

    #[test]
    fn standalone_escape_and_alt_keys_survive_a_separate_status_reply() {
        let mut probe = Probe::new(true);
        let esc = Event::Key(KeyCode::Esc.into());
        let alt = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
        let mut events = [esc.clone(), alt(']')]
            .into_iter()
            .chain(
                "7501;?"
                    .chars()
                    .map(|c| Event::Key(KeyCode::Char(c).into())),
            )
            .chain([alt('\\'), alt('f'), esc.clone()]);
        for event in [esc.clone(), alt('f'), esc] {
            assert_eq!(probe.batch(|| Ok(events.next())).unwrap(), Some((event, 1)));
        }
        assert_eq!(probe.status_reply.as_deref(), Some("7501;?"));
        assert!(!probe.incomplete());
    }

    #[test]
    fn late_split_reply_is_consumed_without_holding_escape_or_reopening_negotiation() {
        let mut probe = Probe::new(true);
        let esc = Event::Key(KeyCode::Esc.into());
        probe.accept(esc.clone());
        *probe.started.as_mut().unwrap() -= Duration::from_millis(150);
        assert_eq!(probe.batch(|| Ok(None)).unwrap(), Some((esc.clone(), 1)));
        probe.status = StatusProbe::Waiting(Instant::now() - Duration::from_secs(3));
        let mut events = "]7501;?"
            .chars()
            .map(|c| Event::Key(KeyCode::Char(c).into()))
            .chain([
                Event::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
                esc.clone(),
            ]);
        assert_eq!(probe.batch(|| Ok(events.next())).unwrap(), Some((esc, 1)));
        assert!(!probe.incomplete());
        assert!(probe.status_reply.is_none());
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
