//! Turn-local progress reminders. Time and silence thresholds avoid sending another reminder
//! on every model call during a long-running task.

use tokio::time::{Duration, Instant};

pub(crate) const PROMPT: &str = "
## Progress updates
Before your first tool call, state in one sentence what you are about to do. While working, give short updates at
key moments: when you find something, change direction, or hit a blocker. Brief is good; silent is not. One sentence
per update is almost always enough. Use the person's language.
Share useful findings, decisions and next steps, not your internal deliberation. Group related operations into one
update rather than narrating each tool call. Do not invent progress or repeat an update when nothing has changed.
Before a lengthy operation, briefly say what you are doing and why. If work remains, include your update with the
next tool call in the same response: a reply without a tool call ends your turn. Finish with the result, not a promise
to keep working.
";

const REMINDER: &str = concat!(
    "[harness] The user hasn't heard from you in a while. As you continue, keep them updated when there's ",
    "something to tell: a finding, a change of plan, or a blocker. One short sentence is enough; don't ",
    "narrate internal deliberation or invent progress. If work remains, include the update with your next ",
    "tool call in the same response.",
);

pub(crate) struct Reminder {
    since: Instant,
    silent: usize,
    sent: usize,
}

impl Reminder {
    pub fn new() -> Self {
        Self {
            since: Instant::now(),
            silent: 0,
            sent: 0,
        }
    }

    pub fn observe(&mut self, text: &str) {
        if text.trim().is_empty() {
            self.silent += 1;
        } else {
            *self = Self::new();
        }
    }

    pub fn note(&mut self) -> Option<&'static str> {
        if self.silent == 0
            || self.sent >= 3
            || (self.silent < 5 && self.since.elapsed() < Duration::from_secs(60))
        {
            return None;
        }
        self.sent += 1;
        self.silent = 0;
        self.since = Instant::now();
        Some(REMINDER)
    }
}
