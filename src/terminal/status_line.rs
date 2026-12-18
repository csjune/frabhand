//! User-only output lives outside scrollback, exports and the model's transcript.
use super::{CellStyle, Color, Duration, Instant, Row, layout, truncate, width};
use frabhand::{StatusCommand, session::Session};
use ratatui_core::{buffer::Buffer, style::Modifier};
use tokio::task::JoinSet;

#[derive(Default)]
pub(super) struct StatusLine {
    // One child at a time. Coalesce changes while a slow command is running;
    // dropping the view on a session switch also cancels its worker.
    worker: JoinSet<Option<String>>,
    pending: Option<StatusCommand>,
    refresh: Option<Duration>,
    next: Option<Instant>,
    line: Styled,
}

impl StatusLine {
    pub fn trigger(&mut self, session: &Session) {
        let Some(command) = StatusCommand::for_session(session) else {
            *self = Self::default();
            return;
        };
        self.next = None;
        if self.worker.is_empty() {
            self.start(command);
        } else {
            self.pending = Some(command);
        }
    }

    fn start(&mut self, command: StatusCommand) {
        self.refresh = command.refresh;
        self.worker.spawn(command.run());
    }

    pub fn poll(&mut self, idle: Option<&Session>) -> bool {
        if let Some(result) = self.worker.try_join_next() {
            if let Some(command) = self.pending.take() {
                self.start(command);
                return false;
            }
            self.next = self
                .refresh
                .and_then(|period| Instant::now().checked_add(period));
            let line = result
                .ok()
                .flatten()
                .map(|text| Styled::parse(&text))
                .unwrap_or_default();
            let changed = self.line.parts != line.parts;
            self.line = line;
            return changed;
        }
        if let Some(session) = idle
            && self.next.is_some_and(|deadline| Instant::now() >= deadline)
        {
            let visible = self.visible();
            self.trigger(session);
            return visible != self.visible();
        }
        false
    }

    pub fn running(&self) -> bool {
        !self.worker.is_empty() || self.pending.is_some()
    }

    pub fn visible(&self) -> bool {
        !self.line.parts.is_empty()
    }

    pub fn draw(&self, buffer: &mut Buffer) {
        let mut remaining = usize::from(buffer.area.width);
        let mut row = Row::new(buffer);
        for (style, text) in &self.line.parts {
            let clipped = truncate(text, remaining);
            row.put(&clipped, *style);
            if clipped.len() < text.len() {
                break;
            }
            remaining = remaining.saturating_sub(layout::cells(&clipped));
            if remaining == 0 {
                break;
            }
        }
    }
}

// Parse SGR into cell styles. Never forward raw escapes, links, titles or cursor controls.
#[derive(Default)]
struct Styled {
    style: CellStyle,
    column: usize,
    parts: Vec<(CellStyle, String)>,
}

impl Styled {
    fn parse(text: &str) -> Self {
        let mut line = Self::default();
        vte::Parser::new().advance(&mut line, text.as_bytes());
        if line.parts.iter().all(|(_, text)| text.trim().is_empty()) {
            line.parts.clear();
        }
        line
    }
}

impl vte::Perform for Styled {
    fn print(&mut self, c: char) {
        if c.is_control() {
            return;
        }
        if self
            .parts
            .last()
            .is_none_or(|(style, _)| *style != self.style)
        {
            self.parts.push((self.style, String::new()));
        }
        self.parts.last_mut().unwrap().1.push(c);
        self.column += width(c);
    }

    fn execute(&mut self, byte: u8) {
        if byte == b'\t' {
            for _ in 0..4 - self.column % 4 {
                self.print(' ');
            }
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        if action != 'm' || ignore || !intermediates.is_empty() {
            return;
        }
        let mut codes = params.iter().flatten().copied();
        while let Some(code) = codes.next() {
            self.style = match code {
                0 => CellStyle::new(),
                1 => self.style.bold(),
                2 => self.style.dim(),
                3 => self.style.italic(),
                4 => self.style.underlined(),
                7 => self.style.reversed(),
                9 => self.style.crossed_out(),
                22 => self.style.remove_modifier(Modifier::BOLD | Modifier::DIM),
                23 => self.style.not_italic(),
                24 => self.style.not_underlined(),
                27 => self.style.not_reversed(),
                29 => self.style.not_crossed_out(),
                30..=37 | 90..=97 => self.style.fg(basic(code)),
                40..=47 | 100..=107 => self.style.bg(basic(code - 10)),
                39 => self.style.fg(Color::Reset),
                49 => self.style.bg(Color::Reset),
                38 | 48 => {
                    let mut byte = || codes.next().and_then(|n| u8::try_from(n).ok());
                    let color = match byte() {
                        Some(5) => byte().map(Color::Indexed),
                        Some(2) => match (byte(), byte(), byte()) {
                            (Some(r), Some(g), Some(b)) => Some(Color::Rgb(r, g, b)),
                            _ => None,
                        },
                        _ => None,
                    };
                    let Some(color) = color else { break };
                    if code == 38 {
                        self.style.fg(color)
                    } else {
                        self.style.bg(color)
                    }
                }
                _ => continue,
            };
        }
    }
}

fn basic(code: u16) -> Color {
    Color::Indexed(if code >= 90 { code - 90 + 8 } else { code - 30 } as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui_core::layout::Rect;

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_is_idle_only_coalesces_events_and_clears_on_failure() {
        use frabhand::{config::Config, session::write_json};
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let session = Session::create(
            home,
            home.into(),
            Config::new(Default::default(), Default::default(), false).unwrap(),
        )
        .unwrap();
        let configure = |cmd: &str| {
            write_json(
                &home.join("config.json"),
                &serde_json::json!({"footer_command":{"command":cmd,"refresh_s":0.1}}),
            )
            .unwrap();
        };
        async fn finish(status: &mut StatusLine) {
            tokio::time::timeout(Duration::from_secs(4), async {
                while !status.worker.is_empty() {
                    status.poll(None);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }
        let mut status = StatusLine::default();
        configure("echo first");
        status.trigger(&session);
        configure("echo skipped > unexpected");
        status.trigger(&session);
        configure("echo current");
        status.trigger(&session);
        finish(&mut status).await;
        assert!(!home.join("unexpected").exists());
        assert_eq!(status.line.parts[0].1, "current");
        assert_eq!(status.refresh, Some(Duration::from_secs(1)));
        status.next = Some(Instant::now());
        configure("echo wrong; exit 3");
        status.poll(None);
        assert!(status.worker.is_empty() && status.visible());
        status.poll(Some(&session));
        assert!(!status.worker.is_empty());
        finish(&mut status).await;
        assert!(!status.visible());
    }

    #[test]
    fn status_styles_expand_tabs_by_cells_and_discard_non_sgr_sequences() {
        let row = Styled::parse("한\t\x1b[38;5;42mOK\x1b[39m\x07\x1b[2J!");
        assert_eq!(row.parts.len(), 3);
        assert_eq!(row.parts[0].1, "한  ");
        assert_eq!(
            row.parts[1],
            (CellStyle::new().fg(Color::Indexed(42)), "OK".into())
        );
        assert_eq!(
            row.parts[2],
            (CellStyle::new().fg(Color::Reset), "!".into())
        );
    }

    #[test]
    fn clipped_row_retains_sgr_but_not_osc_or_cursor_controls() {
        let text = "\x1b]8;;https://example.org\x07link\x1b]8;;\x07\x07 \x1b[1;34m한글\x1b[0m\x1b[2J extra";
        let line = StatusLine {
            line: Styled::parse(text),
            ..Default::default()
        };
        let mut buffer = Buffer::empty(Rect::new(0, 0, 11, 1));
        line.draw(&mut buffer);
        assert_eq!(buffer[(5, 0)].symbol(), "한");
        assert!(buffer[(5, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(5, 0)].fg, Color::Indexed(4));
        assert_eq!(buffer[(10, 0)].symbol(), "e");
        assert_eq!(buffer[(10, 0)].fg, Color::Reset);
        let mut narrow = Buffer::empty(Rect::new(0, 0, 6, 1));
        line.draw(&mut narrow);
        assert_eq!(narrow[(5, 0)].symbol(), " ");
        assert!(Styled::parse("\x1b[2J\x1b]0;title\x07").parts.is_empty());
    }
}
