//! The agent keeps working while a full context edit owns the display. Only presentation events wait.
mod slam;
use super::{Palette, Scrollback, Tone, Value, View, layout};
use frabhand::session::ContextChange;
use ratatui_core::buffer::Buffer;
use std::time::Instant;

pub(super) const ROWS: usize = slam::ROWS;
pub(super) const EDIT_LEAD: &str = " ◆ ";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Mode {
    #[default]
    Original,
    Fast,
    Minimal,
    Off,
}

impl Mode {
    pub fn setting(prefs: &Value) -> Self {
        match prefs["context_animation"].as_str() {
            Some("fast") => Self::Fast,
            Some("minimal") => Self::Minimal,
            Some("off") => Self::Off,
            _ => Self::Original,
        }
    }
}

// Retain both captions so an animation, its final row and replay can all reflow after a resize.
#[derive(Clone)]
pub(super) struct Notice {
    doing: &'static str,
    full: String,
    brief: String,
}

impl Notice {
    fn new(kind: &str, detail: &str) -> Self {
        let (doing, title, short) = match kind {
            "model_edit" => (
                "The model is editing its own context",
                "The model edited its own context",
                "Model edit",
            ),
            "compaction" => ("Compacting context", "Context compacted", "Compacted"),
            _ => (
                "Loading your edited context",
                "You edited the context",
                "Your edit",
            ),
        };
        Self {
            doing,
            full: format!("{EDIT_LEAD}{title} · {detail}"),
            brief: format!("{EDIT_LEAD}{short} · {detail}"),
        }
    }

    pub(super) fn body(&self, width: usize) -> &str {
        &self.line(width)[EDIT_LEAD.len()..]
    }

    pub(super) fn line(&self, width: usize) -> &str {
        if layout::cells(&self.full) <= width {
            &self.full
        } else {
            &self.brief
        }
    }
}

pub(super) struct Transition {
    start: Instant,
    seconds: f64,
    from: f64,
    to: f64,
    stage: Option<slam::Slam>,
    held: Vec<Value>,
}

impl Transition {
    fn new(mode: Mode, from: f64, to: f64, notice: &Notice) -> Option<Self> {
        if mode == Mode::Off || (from - to).abs() <= 0.5 {
            return None;
        }
        let seconds = match mode {
            Mode::Fast => 2.5,
            Mode::Minimal => 1.6,
            _ => slam::SECONDS,
        };
        Some(Self {
            start: Instant::now(),
            seconds,
            from,
            to,
            stage: (mode != Mode::Minimal).then(|| slam::Slam::new(from, to, notice.clone())),
            held: Vec::new(),
        })
    }

    fn progress(&self) -> f64 {
        self.start.elapsed().as_secs_f64() / self.seconds
    }

    pub fn sample(&self) -> Option<(usize, f64)> {
        let t = self.progress();
        if self.stage.is_some() || t >= 1. {
            return None;
        }
        let p = ((t - 0.1) * 2.).clamp(0., 1.);
        let pct = self.from + (self.to - self.from) * (1. - (1. - p).powi(3));
        Some((pct.round_ties_even().clamp(0., 100.) as usize, 1. - t))
    }

    pub fn draw(
        &self,
        rows: &mut [Buffer],
        width: usize,
        origin: (usize, usize),
        block: bool,
        p: Palette,
    ) {
        if let Some(stage) = &self.stage {
            stage.draw(rows, width, origin, block, p, self.progress());
        }
    }
}

fn detail(change: &ContextChange) -> String {
    let (before, after) = (change.before, change.after);
    let mut text = if change.tokens && before > 0 {
        let pct = 100. * (after as f64 - before as f64) / before as f64;
        format!(
            "{} → ≈{} tokens ({pct:+.0}%)",
            layout::token_count(before),
            layout::token_count(after)
        )
    } else {
        format!("{before} → {after} items")
    };
    let n = change.image_delta;
    if n != 0 {
        let suffix = if n.abs() == 1 { "" } else { "s" };
        text.push_str(&format!(" · {n:+} image{suffix}"));
    }
    text
}

impl View {
    pub(super) fn staging(&self) -> bool {
        self.transition
            .as_ref()
            .is_some_and(|motion| motion.stage.is_some())
    }

    pub(super) fn tick_motion(&mut self) {
        if let Some(motion) = &self.transition {
            self.dirty |= motion.stage.is_none();
            if motion.progress() >= 1. {
                self.end_motion();
            }
        }
    }

    fn push_context(&mut self, notice: Notice) {
        if !self.lines.is_empty() {
            self.gap(self.in_reply());
        }
        self.push(Scrollback::Context(notice));
    }

    pub(super) fn end_motion(&mut self) {
        if let Some(motion) = self.transition.take() {
            self.dirty = true;
            if let Some(stage) = motion.stage {
                self.push_context(stage.notice);
                for event in motion.held {
                    // A second edit during a slam updates the meter but cannot start another wait.
                    self.render_event(event, false);
                }
            }
        }
    }

    pub(super) fn on_event(&mut self, event: Value) {
        // Storage acknowledges the input before network I/O, even if rendering is suspended.
        if event["type"] == "session" {
            self.sending = None;
        }
        if let Some(motion) = &mut self.transition
            && motion.stage.is_some()
        {
            motion.held.push(event);
        } else {
            self.render_event(event, true);
        }
    }

    pub(super) fn context_change(&mut self, change: &ContextChange, live: bool, play: bool) {
        if change.kind == "failed" {
            self.styled(" ◆ Context compaction failed", Tone::Plain);
            return;
        }
        if change.kind == "recovery" {
            self.styled(
                " ◆ Recovered the context after a provider error",
                Tone::Plain,
            );
            self.styled(&detail(change), Tone::Info);
            return;
        }
        let notice = Notice::new(&change.kind, &detail(change));
        if live
            && change.tokens
            && let (_, Some(window)) = self.footer.context_usage()
            && window > 0
        {
            self.footer.set_context(change.after, window as u64);
            if play && change.viewed == 0 {
                let pct = |n: u64| 100. * n.min(window as u64) as f64 / window as f64;
                self.transition = Transition::new(
                    self.animation,
                    pct(change.before),
                    pct(change.after),
                    &notice,
                );
                self.dirty = true;
                if self.staging() {
                    return;
                }
            }
        }
        if change.viewed > 0 {
            let suffix = if change.viewed == 1 { "" } else { "s" };
            self.styled(
                &format!(" ◆ The model viewed {} image{suffix}", change.viewed),
                Tone::Plain,
            );
        } else {
            self.push_context(notice);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_and_fast_share_the_stage_minimal_and_off_never_block() {
        let notice = Notice::new("model_edit", "result");
        let new = |mode| Transition::new(mode, 90., 20., &notice);
        assert_eq!(Mode::setting(&Value::Null), Mode::Original);
        let original = new(Mode::Original).unwrap();
        let fast = new(Mode::Fast).unwrap();
        assert_eq!(original.seconds, 215. / 30.);
        assert_eq!(fast.seconds, 2.5);
        assert!(original.stage.is_some() && fast.stage.is_some());
        assert!(new(Mode::Off).is_none());
        let mut minimal = new(Mode::Minimal).unwrap();
        assert!(minimal.stage.is_none());
        assert_eq!(minimal.sample().unwrap().0, 90);
        minimal.start -= std::time::Duration::from_secs_f64(1.2);
        assert_eq!(minimal.sample().unwrap().0, 20);
        minimal.start -= std::time::Duration::from_secs(1);
        assert!(minimal.sample().is_none());
        assert!(Transition::new(Mode::Original, 33., 32.5, &notice).is_none());
        assert!(Transition::new(Mode::Original, 33., 32.49, &notice).is_some());
    }
}
