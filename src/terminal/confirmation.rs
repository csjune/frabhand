//! A second press is meaningful only in the same input context as the first.
use super::{Duration, Instant, KeyCode, KeyEvent, KeyModifiers, View};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Shortcut {
    Escape,
    Quit,
    StopAndQuit,
}

impl Shortcut {
    fn matches(self, key: KeyEvent) -> bool {
        match self {
            Self::Escape => key.code == KeyCode::Esc,
            Self::Quit => {
                key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)
            }
            Self::StopAndQuit => {
                key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL)
            }
        }
    }
}

impl View {
    pub(super) fn reset_confirmation(&mut self) {
        self.dirty |= self.confirmation.take().is_some();
    }

    pub(super) fn before_key(&mut self, key: KeyEvent) {
        if self
            .confirmation
            .is_some_and(|(shortcut, _)| !shortcut.matches(key))
        {
            self.reset_confirmation();
        }
    }

    pub(super) fn confirming(&self, shortcut: Shortcut, now: Instant) -> bool {
        self.confirmation
            .is_some_and(|(pending, until)| pending == shortcut && now < until)
    }

    pub(super) fn confirm(&mut self, shortcut: Shortcut, now: Instant) -> bool {
        let confirmed = self.confirming(shortcut, now);
        self.dirty = true;
        self.confirmation = (!confirmed).then(|| {
            let timeout = match shortcut {
                Shortcut::Escape if self.turn.is_some() => Duration::from_secs(2),
                Shortcut::Escape => Duration::from_millis(650),
                Shortcut::Quit => Duration::from_millis(1500),
                Shortcut::StopAndQuit => Duration::from_secs(3),
            };
            (shortcut, now + timeout)
        });
        confirmed
    }

    pub(super) fn notice(&self, now: Instant) -> Option<&str> {
        if self.confirming(Shortcut::StopAndQuit, now) {
            Some(
                self.language
                    .label("Esc twice stops the turn; Ctrl+D again stops it and quits"),
            )
        } else if self.confirming(Shortcut::Quit, now) {
            Some(self.language.label("Press Ctrl-C again to quit"))
        } else {
            self.flash
                .filter(|until| now < *until)
                .map(|_| self.status.as_str())
        }
    }

    pub(super) fn expire_notices(&mut self, now: Instant) {
        if self.confirmation.is_some_and(|(_, until)| now >= until) {
            self.reset_confirmation();
        }
        if self.flash.is_some_and(|until| now >= until) {
            self.flash = None;
            self.dirty = true;
        }
    }
}
