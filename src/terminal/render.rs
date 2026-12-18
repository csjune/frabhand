//! Paint directly into the visible Ratatui buffers. History and selections remain plain UTF-8.
use super::{
    Palette, REPLY_BRANCH, REPLY_RAIL, REPLY_START, Scrollback, Tone, View, fit, layout,
    markdown::{Ink, Span},
};
use ratatui_core::{
    buffer::{Buffer, Cell, CellDiffOption},
    style::{Color, Modifier, Style},
};
use std::collections::VecDeque;
use unicode_segmentation::UnicodeSegmentation;

pub(super) fn blend(a: Color, b: Color, t: f64) -> Color {
    let t = t.clamp(0., 1.);
    let (Color::Rgb(r, g, b), Color::Rgb(x, y, z)) = (a, b) else {
        return a;
    };
    let f = |lo: u8, hi: u8| (f64::from(lo) * (1. - t) + f64::from(hi) * t).round_ties_even() as u8;
    Color::Rgb(f(r, x), f(g, y), f(b, z))
}

fn branch(text: &str) -> (&str, &str) {
    for prefix in [REPLY_START, REPLY_BRANCH, " │  ", REPLY_RAIL] {
        if let Some(rest) = text.strip_prefix(prefix) {
            return (prefix, rest);
        }
    }
    ("", text)
}

// Advance by the cells actually written, not the number of bytes or scalar values in a span.
pub(super) struct Row<'a> {
    buffer: &'a mut Buffer,
    x: u16,
}

impl<'a> Row<'a> {
    pub fn new(buffer: &'a mut Buffer) -> Self {
        Self { buffer, x: 0 }
    }

    pub fn put(&mut self, text: &str, style: impl Into<Style>) {
        let area = self.buffer.area;
        if text.is_empty() {
            return;
        }
        // Printable ASCII has no combining or double-width cells. Avoid running the
        // grapheme segmenter on a whole page of compiler output at every wheel tick.
        if text.as_bytes().iter().all(|b| matches!(b, b' '..=b'~')) {
            let style = style.into();
            let cells = &mut self.buffer.content[usize::from(self.x)..];
            for (cell, byte) in cells.iter_mut().zip(text.bytes()) {
                cell.set_char(char::from(byte)).set_style(style);
            }
            self.x += text.len().min(cells.len()) as u16;
            return;
        }
        if layout::split_emoji(text) {
            let style = style.into();
            for glyph in text.graphemes(true) {
                let width = layout::cells(glyph) as u16;
                if width > area.width - self.x {
                    break;
                }
                let Some(advance) = std::num::NonZeroU16::new(width) else {
                    continue;
                };
                if glyph.contains(char::is_control) {
                    continue;
                }
                self.buffer[(self.x, area.y)]
                    .set_symbol(glyph)
                    .set_style(style)
                    .set_diff_option(CellDiffOption::ForcedWidth(advance));
                self.x += width;
            }
            return;
        }
        self.x = self
            .buffer
            .set_stringn(self.x, area.y, text, usize::from(area.width), style)
            .0;
    }
}

pub(super) fn divider(row: &mut Buffer, color: Color) {
    let mut rule = Cell::default();
    rule.set_char('─').set_fg(color);
    row.content.fill(rule);
}

impl Palette {
    fn rich(&self, out: &mut Row<'_>, text: &str, spans: &[Span]) {
        let (lead, _) = branch(text);
        out.put(lead, self.rule);
        // Quoted code and tables inherit the block quote style, including unstyled syntax gaps.
        let quoted = spans
            .first()
            .is_some_and(|s| s.style.ink == Ink::Marker && s.style.italic);
        let base = if quoted {
            Style::new().fg(self.dim).italic()
        } else {
            Style::new()
        };
        let mut at = lead.len();
        for span in spans {
            // A wrapped separator may already have been painted as part of the gutter.
            let start = span.range.start.max(at);
            let Some(piece) = text.get(start..span.range.end) else {
                continue;
            };
            let style = span.style;
            out.put(&text[at..start], base);
            let color = match style.ink {
                Ink::Marker if quoted => self.dim,
                Ink::Text | Ink::Marker => Color::Reset,
                Ink::Key => self.accent,
                Ink::Keycap => Color::Rgb(255, 255, 0),
                Ink::Added => self.add,
                Ink::Removed => self.remove,
                Ink::Error => self.error,
                Ink::Code => self.code,
                Ink::String => self.string,
                Ink::Number => self.number,
                Ink::Rule => self.rule,
                Ink::Comment => self.dim,
            };
            let mut attributes = Modifier::empty();
            attributes.set(Modifier::BOLD, style.bold);
            attributes.set(Modifier::ITALIC, style.italic || quoted);
            attributes.set(Modifier::CROSSED_OUT, style.strike);
            attributes.set(Modifier::UNDERLINED, style.underline);
            out.put(piece, Style::new().fg(color).add_modifier(attributes));
            at = span.range.end;
        }
        out.put(&text[at..], base);
    }

    pub(super) fn row(&self, buffer: &mut Buffer, text: &str, tone: &Tone) {
        let mut out = Row::new(buffer);
        match tone.base() {
            Tone::Wrapped { .. } => unreachable!(),
            Tone::Report { labels } => {
                let split = if *labels && !matches!(tone, Tone::Wrapped { .. }) {
                    text.char_indices().nth(17).map_or(text.len(), |(i, _)| i)
                } else {
                    0
                };
                let (title, value) = text.split_at(split);
                out.put(title, self.dim);
                out.put(value, Color::Reset);
            }
            Tone::Banner { row, label } => {
                let (mark, line) = text.split_at(usize::from(*label));
                out.put(mark, self.logo[usize::from(*row)]);
                match (*row, line.strip_prefix(crate::APP_NAME)) {
                    (1, Some(version)) => {
                        out.put(crate::APP_NAME, Style::new().bold());
                        out.put(version, self.dim);
                    }
                    (2, _) => out.put(line, Style::new().fg(self.dim).italic()),
                    _ => out.put(line, self.dim),
                }
            }
            Tone::UserTop | Tone::UserBottom => out.put(text, Color::DarkGray),
            Tone::User(body) => {
                out.put(&text[..body.start], Color::DarkGray);
                out.put(&text[body.clone()], Color::Reset);
                out.put(&text[body.end..], Color::DarkGray);
            }
            Tone::Question => {
                if text.starts_with(" ● ") {
                    out.put(text, Style::new().fg(self.accent).bold());
                } else {
                    let (lead, body) = branch(text);
                    out.put(lead, self.rule);
                    out.put(body, Style::new().fg(self.text).bold());
                }
            }
            Tone::Gap => out.put(text, self.rule),
            Tone::Reply(spans) => self.rich(&mut out, text, spans),
            Tone::Receipt | Tone::Failed => {
                let body = if let Some(body) = text.strip_prefix(" ╰─ ") {
                    out.put(" ╰─ ", self.rule);
                    body
                } else {
                    text
                };
                if let Some(done) = body.strip_prefix("✓ ") {
                    out.put("✓ ", self.ok);
                    out.put(done, self.dim);
                } else {
                    out.put(body, self.error);
                }
            }
            Tone::Summary { active, .. } => {
                let (lead, body) = branch(text);
                out.put(lead, self.rule);
                let (action, error) = body.split_at(body.find(" · ").unwrap_or(body.len()));
                let style = Style::new().fg(if *active { Color::Reset } else { self.dim });
                for word in action.split_inclusive(' ') {
                    out.put(
                        word,
                        if word.trim().parse::<usize>().is_ok() {
                            style.bold()
                        } else {
                            style
                        },
                    );
                }
                out.put(error, self.error);
            }
            Tone::Tool(failed) => {
                if let Some((lead, body)) = text.split_once("$ ") {
                    let (cmd, status) = body.rsplit_once("  ").unwrap_or((body, ""));
                    let (command, note) =
                        cmd.split_at(cmd.rfind(" · timeout ").unwrap_or(cmd.len()));
                    out.put(lead, self.rule);
                    out.put("$ ", self.shell);
                    out.put(command, Color::Reset);
                    out.put(note, self.dim);
                    if !status.is_empty() {
                        out.put("  ", self.dim);
                        out.put(status, if *failed { self.error } else { self.dim });
                    }
                } else {
                    out.put(text, self.error);
                }
            }
            Tone::Info | Tone::ToolOutput => {
                if let Some(body) = text.strip_prefix(" │") {
                    out.put(" │", self.rule);
                    out.put(body, self.dim);
                } else {
                    out.put(text, self.dim);
                }
            }
            Tone::Edit => {
                if let Some(body) = text.strip_prefix(super::meter::EDIT_LEAD) {
                    let (title, detail) = body.split_once(" · ").unwrap_or((body, ""));
                    out.put(super::meter::EDIT_LEAD, self.text);
                    out.put(title, Style::new().fg(self.text).bold());
                    if !detail.is_empty() {
                        out.put(" · ", self.dim);
                        out.put(detail, self.text);
                    }
                } else {
                    let (lead, body) = branch(text);
                    out.put(lead, self.rule);
                    out.put(body, self.text);
                }
            }
            Tone::Plain => out.put(text, Color::Reset),
        }
    }

    pub(super) fn shortcuts(&self, buffer: &mut Buffer, text: &str, ui: super::Language) {
        let (key, what) = layout::shortcut_widths(ui);
        let mut out = Row::new(buffer);
        for glyph in text.graphemes(true) {
            let offset = usize::from(out.x) % (2 + key + what);
            out.put(
                glyph,
                if offset < 2 + key {
                    self.accent
                } else {
                    self.dim
                },
            );
        }
    }

    pub(super) fn panel(
        &self,
        buffer: &mut Buffer,
        text: &str,
        bar: Option<&std::ops::Range<usize>>,
        heat: f64,
    ) {
        let mut out = Row::new(buffer);
        if let Some(range) = bar {
            let bar = &text[range.clone()];
            let (fill, track) = bar.split_at(bar.find(['─', ' ']).unwrap_or(bar.len()));
            out.put(&text[..range.start], self.dim);
            let length = fill.chars().count().max(1) as f64;
            for (i, glyph) in fill.graphemes(true).enumerate() {
                let lit = heat * (i + 1) as f64 / length;
                out.put(glyph, blend(self.accent, self.shell, lit));
            }
            out.put(&track.replace('─', "━"), self.rule);
            out.put(&text[range.end..], self.dim);
        } else if text.starts_with(" ❯ ") {
            out.put(text, Style::new().fg(self.accent).bold());
        } else {
            out.put(text, self.dim);
        }
    }
}

pub(super) enum Activity {
    Gap,
    Label(String, String),
    Command(String),
    Tail(String),
    Dialogue(String, Tone),
}

impl View {
    pub(super) fn activity(
        &self,
        cols: usize,
        room: usize,
        queued: &VecDeque<super::Queued>,
    ) -> Vec<Activity> {
        let Some(start) = self.turn else {
            return Vec::new();
        };
        if room == 0 {
            return Vec::new();
        }
        let ui = self.language;
        let tool = self.running();
        let title = self
            .summary
            .trim_start()
            .strip_prefix("**")
            .and_then(|s| s.split_once("**"));
        let confirming = self.confirming(super::Shortcut::Escape, std::time::Instant::now());
        let label = if confirming {
            ui.label("Press Esc again to stop").to_owned()
        } else if self.cancelling {
            ui.label("Stopping…").to_owned()
        } else if let Some(retry) = &self.retry {
            retry.label(frabhand::session::now())
        } else if self.compacting {
            "Compacting the conversation…".into()
        } else if tool.is_some() {
            ui.label("Running…").to_owned()
        } else if !self.live.is_empty() {
            ui.label("Writing…").to_owned()
        } else if self.titles
            && let Some((title, _)) = title
        {
            format!("{}…", title.trim().replace('\n', " "))
        } else if self.summary.is_empty() && self.phase_start.elapsed().as_secs() >= 5 {
            format!("Waiting for {} to answer…", self.footer.host)
        } else {
            ui.label("Thinking…").into()
        };
        let mut tail = format!("  {}", layout::duration(start.elapsed().as_secs()));
        let tokens = (self.stream_chars as f64 / 4.).round_ties_even() as u64;
        let usage = if tokens > 0 {
            format!(
                " · ↓ {} tokens",
                layout::token_count(tokens).to_ascii_lowercase()
            )
        } else {
            String::new()
        };
        for s in [usage, format!(" · {}", ui.label("esc esc to interrupt"))] {
            if confirming
                || layout::cells(&label) + layout::cells(&tail) + layout::cells(&s) + 5 > cols
            {
                break;
            }
            tail.push_str(&s);
        }
        let mut rows = Vec::new();
        if room > 1 {
            rows.push(Activity::Gap);
        }
        let label = fit(&label, cols.saturating_sub(3 + layout::cells(&tail)));
        rows.push(Activity::Label(label, tail));
        if let Some(call) = tool
            && let Some(group) = self.running_group()
        {
            rows.push(Activity::Command(call.activity(cols, group.indent())));
            let output = group.output_indent();
            if !self.output_expanded {
                let lines = call
                    .output
                    .lines()
                    .rev()
                    .filter(|s| !s.trim().is_empty())
                    .take(4)
                    .collect::<Vec<_>>();
                for s in lines.into_iter().rev() {
                    rows.push(Activity::Tail(format!(
                        "{output}{}",
                        fit(s, cols.saturating_sub(8))
                    )));
                }
            }
        }
        let available = 3usize.saturating_sub(queued.len());
        for text in self.steering.iter().rev().take(available).rev().flatten() {
            let line = super::ansi::user(text.lines().next().unwrap_or_default());
            rows.push(Activity::Tail(fit(&format!(" │  ↳ {line}"), cols)));
        }
        let folded = queued.len() > 1 && queued.back().is_some_and(|last| last.answer.is_none());
        if folded {
            rows.push(Activity::Tail(fit(
                &format!(
                    " │  +{} · {}",
                    queued.len() - 1,
                    ui.label("Queued · ↑ to edit")
                ),
                cols,
            )));
        }
        for (i, text) in queued
            .iter()
            .take(if folded { 1 } else { queued.len() })
            .rev()
            .take(3)
            .enumerate()
            .rev()
        {
            if i == 0
                && let Some(answer) = &text.answer
                && let Some(preview) = answer.rows(ui, cols, room.saturating_sub(rows.len() + 1))
            {
                rows.extend(
                    preview
                        .into_iter()
                        .map(|(s, tone)| Activity::Dialogue(s, tone)),
                );
                let hint = fit(ui.label("Queued · ↑ to edit"), cols);
                rows.push(Activity::Tail(format!(
                    "{}{hint}",
                    " ".repeat(cols - layout::cells(&hint))
                )));
                continue;
            }
            let preview = text.answer.as_ref().map_or(&text.draft, |a| &a.summary);
            let first = super::ansi::user(preview.lines().next().unwrap_or_default());
            let mut line = format!(" │  ↳ {first} · {}", ui.label("at the next step"));
            let undo = ui.label("↑ takes it back");
            if !folded && i == 0 && layout::cells(&line) + 3 + layout::cells(undo) <= cols {
                line.push_str(" · ");
                line.push_str(undo);
            }
            rows.push(Activity::Tail(fit(&line, cols)));
        }
        if let Some(answer) = self.submitted_answer() {
            rows.push(Activity::Tail(fit(&format!(" │  ✓ {answer}"), cols)));
        }
        // Keep the newest answer visible even if command output fills a short screen.
        if rows.len() > room
            && room > 1
            && (self.submitted_answer().is_some()
                || queued.back().is_some_and(|q| q.answer.is_some()))
        {
            rows.remove(0); // gap before the activity label
            if rows.len() > room {
                rows.drain(1..=rows.len() - room);
            }
        }
        rows.truncate(room);
        rows
    }

    pub(super) fn draw_activity(&self, buffer: &mut Buffer, line: &Activity) {
        let p = &self.palette;
        let mut out = Row::new(buffer);
        match line {
            Activity::Gap => {
                if self.in_reply() || !self.live.is_empty() {
                    out.put(REPLY_RAIL, p.rule);
                } else if self.running().is_none()
                    && !matches!(self.lines.back(), Some(Scrollback::Commands(_)))
                {
                    out.put(" ┆", p.rule);
                }
            }
            Activity::Label(label, tail) => {
                let t = self.turn.map_or(0., |t| t.elapsed().as_secs_f64());
                let pulse = 0.675 + 0.325 * (t * std::f64::consts::PI).sin();
                out.put(" ● ", blend(p.dim, p.accent, pulse));
                let n = label.chars().count() as f64 + 8.;
                let center = t % (n / 9.).max(2.4) / (n / 9.).max(2.4) * n - 4.;
                for (i, glyph) in label.graphemes(true).enumerate() {
                    let lit = (1. - (i as f64 - center).abs() / 5.).max(0.).powf(1.2);
                    out.put(glyph, blend(p.dim, p.text, 0.9 * lit));
                }
                out.put(tail, p.dim);
            }
            Activity::Command(cmd) => {
                let (first, time) = cmd.rsplit_once(" · ").unwrap_or((cmd, ""));
                if let Some((lead, command)) = first.split_once("$ ") {
                    out.put(lead, p.rule);
                    out.put("$ ", p.shell);
                    out.put(command, Color::Reset);
                } else {
                    out.put(first, Color::Reset);
                }
                out.put(" · ", p.dim);
                out.put(time, p.dim);
            }
            Activity::Tail(text) => self.palette.row(buffer, text, &Tone::ToolOutput),
            Activity::Dialogue(text, tone) => self.palette.row(buffer, text, tone),
        }
    }
}

#[test]
fn row_fast_path_matches_the_buffer_with_mixed_text_clipping_and_styles() {
    use ratatui_core::layout::Rect;
    for width in 1..48 {
        let mut actual = Buffer::empty(Rect::new(0, 3, width, 1));
        let mut expected = actual.clone();
        let mut row = Row::new(&mut actual);
        let mut x = 0;
        for text in [
            "ab",
            "한글",
            "cargo test --locked",
            " ",
            "\x1b[2J",
            "👨‍👩‍👧‍👦",
            "end",
        ] {
            let style = Style::new().fg(Color::Blue).bold();
            x = expected.set_stringn(x, 3, text, width.into(), style).0;
            row.put(text, style);
            assert_eq!(row.x, x);
        }
        assert_eq!(actual, expected);
    }
}
