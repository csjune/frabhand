//! Keep two buffers per visible row. Slam can then diff four rows without walking the transcript.
use super::{Hide, MoveTo, Palette, Show, Tone, meter};
use crossterm::{
    queue,
    style::{Attribute, Print, SetAttribute, SetStyle},
    terminal::{Clear, ClearType},
};
use ratatui_core::{
    backend::Backend,
    buffer::{Buffer, Cell, CellWidth},
    layout::Rect,
};
use ratatui_crossterm::{CrosstermBackend, IntoCrossterm};
use std::io::{self, Write};

#[derive(Clone, Copy)]
pub(super) struct Stage {
    pub row: usize,
    pub origin: (usize, usize),
    pub caret: Option<MoveTo>,
}

#[derive(Default)]
pub(super) struct Frame {
    pub stage: Option<Stage>,
    activity: Option<(usize, Option<MoveTo>)>,
    area: Rect,
    full: bool,
    stable: usize,
    start: usize,
    palette: Option<Palette>,
    pub page: Vec<(String, Tone)>,
    previous: Vec<Buffer>,
    pub rows: Vec<Buffer>,
}

fn changes<'a>(
    previous: &[Buffer],
    rows: &'a [Buffer],
) -> impl Iterator<Item = (u16, u16, &'a Cell)> {
    previous
        .iter()
        .zip(rows)
        .flat_map(|(old, new)| old.diff_iter(new))
}

// Some terminals (including tmux 3.4) advance by more cells than Unicode width for
// joined emoji. Positioning the next glyph absolutely would overwrite part of the cluster.
fn joined(row: &Buffer) -> bool {
    row.content.iter().any(|cell| {
        let s = cell.symbol();
        s.len() > 4 && s.contains(['\u{200d}', '\u{fe0f}'])
    })
}

fn continuous(out: &mut impl Write, row: &Buffer) -> io::Result<()> {
    queue!(out, MoveTo(0, row.area.y), Clear(ClearType::CurrentLine))?;
    let mut x = 0;
    let mut style = None;
    while x < row.content.len() {
        let cell = &row.content[x];
        if style != Some(cell.style()) {
            style = Some(cell.style());
            queue!(
                out,
                SetAttribute(Attribute::Reset),
                SetStyle(cell.style().into_crossterm())
            )?;
        }
        queue!(out, Print(cell.symbol()))?;
        x += usize::from(cell.cell_width().max(1));
    }
    queue!(out, SetAttribute(Attribute::Reset))
}

fn paint(
    out: &mut impl Write,
    previous: &mut [Buffer],
    rows: &mut [Buffer],
    full: bool,
    caret: Option<MoveTo>,
    animation: bool,
) -> io::Result<()> {
    let mut diff = changes(previous, rows).peekable();
    if animation && diff.peek().is_none() {
        return Ok(());
    }
    use crossterm::SynchronizedUpdate;
    out.sync_update(|out| -> io::Result<()> {
        queue!(out, Hide, SetAttribute(Attribute::Reset))?;
        if full {
            queue!(out, Clear(ClearType::All))?;
        }
        let mut sequential = Vec::new();
        let mut last = None;
        let ordinary = diff.filter(|&(_, y, _)| {
            if last != Some(y) {
                last = Some(y);
                let i = usize::from(y - rows[0].area.y);
                if joined(&rows[i]) || joined(&previous[i]) {
                    sequential.push(&rows[i]);
                }
            }
            sequential.last().is_none_or(|row| row.area.y != y)
        });
        CrosstermBackend::new(&mut *out).draw(ordinary)?;
        for row in sequential {
            continuous(out, row)?;
        }
        if let Some(caret) = caret {
            queue!(out, caret, Show)?;
        }
        Ok(())
    })??;
    previous.swap_with_slice(rows);
    Ok(())
}

impl Frame {
    pub fn invalidate(&mut self) {
        self.full = true;
        self.stage = None;
        self.activity = None;
    }

    pub fn begin(
        &mut self,
        area: Rect,
        page: Vec<(String, Tone)>,
        palette: Option<Palette>,
        start: usize,
    ) -> std::ops::Range<usize> {
        // A scroll moves most rows without changing their contents. Offsets are hints:
        // expanding history, a new theme, highlights or a resize can invalidate them.
        let old = start.saturating_sub(self.start).min(self.page.len());
        let new = self.start.saturating_sub(start).min(page.len());
        let count =
            if self.area == area && !self.full && palette.is_some() && self.palette == palette {
                self.page[old..]
                    .iter()
                    .zip(&page[new..])
                    .take_while(|(a, b)| a == b)
                    .count()
            } else {
                0
            };
        let reused = new..new + count;
        // Only a stationary prefix can skip both rasterization and the backend diff.
        self.stable = if start == self.start { count } else { 0 };
        self.start = start;
        self.palette = palette;
        self.page = page;
        self.stage = None;
        self.activity = None;
        if self.area != area {
            self.full = true;
            self.area = area;
            self.rows = area.rows().map(Buffer::empty).collect();
            self.previous = area.rows().map(Buffer::empty).collect();
        } else {
            for (y, row) in self.rows.iter_mut().enumerate().skip(self.stable) {
                if reused.contains(&y) {
                    row.content
                        .clone_from(&self.previous[old + y - new].content);
                } else {
                    row.reset();
                }
            }
            if self.full {
                self.previous.iter_mut().for_each(Buffer::reset);
            }
        }
        reused
    }

    pub fn track_activity(&mut self, count: usize, caret: Option<MoveTo>) {
        self.activity = (count > 0).then_some((count, caret));
    }

    pub fn redraw_activity(
        &mut self,
        out: &mut impl Write,
        draw: impl FnOnce(&mut [Buffer], usize),
    ) -> io::Result<()> {
        let Some((count, caret)) = self.activity else {
            return Ok(());
        };
        let range = self.page.len()..self.page.len() + count;
        let rows = &mut self.rows[range.clone()];
        rows.iter_mut().for_each(Buffer::reset);
        draw(rows, self.area.width.into());
        paint(out, &mut self.previous[range], rows, false, caret, true)
    }

    // No layout, scrollback or completion work between animation frames.
    pub fn redraw_stage(
        &mut self,
        out: &mut impl Write,
        draw: impl FnOnce(&mut [Buffer], usize, (usize, usize)),
    ) -> io::Result<()> {
        let Some(stage) = self.stage else {
            return Ok(());
        };
        let range = stage.row..stage.row + meter::ROWS;
        let rows = &mut self.rows[range.clone()];
        rows.iter_mut().for_each(Buffer::reset);
        draw(rows, self.area.width.into(), stage.origin);
        paint(
            out,
            &mut self.previous[range],
            rows,
            false,
            stage.caret,
            true,
        )
    }

    pub fn flush(&mut self, out: &mut impl Write, caret: Option<MoveTo>) -> io::Result<()> {
        paint(
            out,
            &mut self.previous[self.stable..],
            &mut self.rows[self.stable..],
            self.full,
            caret,
            false,
        )?;
        self.full = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui_core::{
        backend::TestBackend,
        style::{Color, Modifier, Style},
    };

    #[test]
    fn synchronized_frame_includes_the_caret_and_ends_before_the_next_update() {
        let mut frame = Frame::default();
        let mut out = Vec::new();
        frame.begin(Rect::new(0, 0, 12, 1), vec![], None, 0);
        frame.rows[0].set_string(0, 0, "테스트", Color::Reset);
        frame.flush(&mut out, Some(MoveTo(7, 0))).unwrap();
        let frame = String::from_utf8(out).unwrap();
        assert!(frame.starts_with("\x1b[?2026h") && frame.ends_with("\x1b[?2026l"));
        assert!(
            super::super::ansi::clean(&frame).contains("테스트") && frame.contains("\x1b[?25h")
        );
    }

    #[test]
    fn joined_emoji_cannot_be_overwritten_by_the_next_cursor_move() {
        let mut frame = Frame::default();
        let mut draw = |text: &str| {
            frame.begin(Rect::new(0, 0, 18, 1), vec![], None, 0);
            frame.rows[0].set_string(0, 0, text, Color::Reset);
            let mut out = Vec::new();
            frame.flush(&mut out, Some(MoveTo(0, 0))).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert!(draw("A👨‍👩‍👧‍👦Z").contains("A👨‍👩‍👧‍👦Z"));
        assert!(draw("A👨‍👩‍👧‍👦K").contains("A👨‍👩‍👧‍👦K"));
        assert!(draw("abc").contains("\x1b[2K"));
        assert!(!draw("abd").contains("\x1b[2K"));
    }

    #[test]
    fn sent_messages_keep_the_terminal_background_and_text_color_in_every_theme() {
        for mode in ["auto", "light", "dark"] {
            let palette = Palette::new(Some(mode), None);
            let rows = crate::terminal::layout::user_rows("한글\nnext", 24, 99);
            for (text, tone) in rows {
                let mut row = Buffer::empty(Rect::new(0, 0, 24, 1));
                palette.row(&mut row, &text, &tone);
                for cell in &row.content {
                    assert_eq!(cell.bg, Color::Reset);
                    assert!(!cell.modifier.contains(Modifier::REVERSED));
                }
                assert_eq!(row[(23, 0)].fg, Color::DarkGray);
                if matches!(tone, Tone::User(_)) {
                    assert_eq!(row[(18, 0)].fg, Color::Reset);
                }
            }
        }
    }

    #[test]
    fn only_identical_styled_transcript_prefixes_are_reused() {
        let mut frame = Frame::default();
        let area = Rect::new(0, 0, 20, 3);
        let dark = Some(Palette::new(Some("dark"), None));
        let light = Some(Palette::new(Some("light"), None));
        let mut paint = |tone: Tone, palette: Option<Palette>| {
            let page = vec![("same".into(), Tone::Plain), ("text".into(), tone)];
            let reused = frame.begin(area, page, palette, 0).len();
            frame.flush(&mut Vec::new(), Some(MoveTo(0, 2))).unwrap();
            reused
        };
        assert_eq!(paint(Tone::Plain, dark), 0);
        assert_eq!(paint(Tone::Plain, dark), 2);
        assert_eq!(paint(Tone::Info, dark), 1);
        assert_eq!(paint(Tone::Info, light), 0);
        assert_eq!(paint(Tone::Info, None), 0);
        assert_eq!(paint(Tone::Info, light), 0);
    }

    #[test]
    fn scrolling_reuses_rasterized_cells_only_after_comparing_text_and_style() {
        let mut frame = Frame::default();
        let area = Rect::new(0, 0, 8, 4);
        let palette = Some(Palette::new(Some("dark"), None));
        let rows = |s: &str| s.chars().map(|c| (c.to_string(), Tone::Plain)).collect();
        frame.begin(area, rows("bcd"), palette, 1);
        for (y, text) in ["b", "c", "d"].iter().enumerate() {
            frame.rows[y].set_string(0, y as u16, text, Color::Red);
        }
        frame.flush(&mut Vec::new(), Some(MoveTo(0, 3))).unwrap();
        assert_eq!(frame.begin(area, rows("abc"), palette, 0), 1..3);
        assert_eq!(frame.rows[2][(0, 2)].symbol(), "c");
        assert_eq!(frame.rows[1][(0, 1)].fg, Color::Red);
        frame.rows[0].set_string(0, 0, "a", Color::Red);
        frame.flush(&mut Vec::new(), Some(MoveTo(0, 3))).unwrap();
        assert_eq!(frame.begin(area, rows("bXd"), palette, 1), 0..1);
        assert_eq!(frame.rows[0][(0, 0)].symbol(), "b");
        assert_eq!(frame.rows[1][(0, 1)].symbol(), " ");
    }

    #[test]
    fn activity_only_repaints_the_rows_after_the_visible_page() {
        let mut frame = Frame::default();
        frame.begin(
            Rect::new(0, 0, 80, 8),
            vec![("reply".into(), Tone::Plain)],
            None,
            0,
        );
        frame.rows[0].set_string(0, 0, "reply", Color::Reset);
        frame.rows[6].set_string(0, 6, "draft", Color::Reset);
        frame.flush(&mut Vec::new(), None).unwrap();
        frame.track_activity(2, None);
        let draw = |rows: &mut [Buffer], width| {
            assert_eq!(width, 80);
            assert_eq!(rows.len(), 2);
            rows[1].set_string(0, 2, "writing", Color::Reset);
        };
        let mut out = Vec::new();
        frame.redraw_activity(&mut out, draw).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("writing"));
        assert_eq!(frame.previous[0][(0, 0)].symbol(), "r");
        assert_eq!(frame.previous[6][(0, 6)].symbol(), "d");
        let mut out = Vec::new();
        frame.redraw_activity(&mut out, draw).unwrap();
        assert!(out.is_empty());
        frame.invalidate();
        frame
            .redraw_activity(&mut out, |_, _| panic!("stale layout"))
            .unwrap();
    }

    #[test]
    fn animation_only_updates_changed_stage_rows_until_a_full_layout_or_resize() {
        let mut frame = Frame::default();
        frame.begin(Rect::new(0, 0, 96, 10), vec![], None, 0);
        frame.rows[1].set_string(0, 1, "scrollback", Color::Reset);
        frame.rows[3].set_string(0, 3, "spark", Color::Reset);
        frame.rows[8].set_string(0, 8, "draft", Color::Reset);
        let caret = Some(MoveTo(6, 8));
        frame.flush(&mut Vec::new(), caret).unwrap();
        frame.stage = Some(Stage {
            row: 3,
            origin: (56, 24),
            caret,
        });
        let draw = |rows: &mut [Buffer], width, origin| {
            assert_eq!((width, origin), (96, (56, 24)));
            assert_eq!(rows.len(), meter::ROWS);
            rows[1].set_string(0, 4, "flash", Color::Reset);
        };
        let mut out = Vec::new();
        frame.redraw_stage(&mut out, draw).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("flash") && !text.contains("scrollback") && !text.contains("draft"));
        assert_eq!(frame.previous[8][(0, 8)].symbol(), "d");
        assert_eq!(frame.previous[3][(0, 3)].symbol(), " ");
        let mut out = Vec::new();
        frame.redraw_stage(&mut out, draw).unwrap();
        assert!(out.is_empty());
        frame.invalidate();
        frame
            .redraw_stage(&mut out, |_, _, _| panic!("stale layout"))
            .unwrap();
        frame.begin(Rect::new(0, 0, 96, 12), vec![], None, 0);
        assert!(frame.stage.is_none());
    }

    #[test]
    fn test_backend_applies_only_changed_cells_including_wide_text_and_styles() {
        let mut frame = Frame::default();
        let area = Rect::new(0, 0, 12, 2);
        let mut screen = TestBackend::new(area.width, area.height);
        frame.begin(area, vec![], None, 0);
        frame.rows[0].set_string(0, 0, "fixed한글", Color::Reset);
        frame.rows[1].set_string(0, 1, "gone", Color::Reset);
        screen.draw(changes(&frame.previous, &frame.rows)).unwrap();
        frame.flush(&mut Vec::new(), Some(MoveTo(1, 1))).unwrap();
        frame.begin(area, vec![], None, 0);
        let red = Style::new().fg(Color::Red).add_modifier(Modifier::BOLD);
        frame.rows[0].set_string(0, 0, "fixed한x", Color::Reset);
        frame.rows[0][(5, 0)].set_style(red);
        let diff: Vec<_> = changes(&frame.previous, &frame.rows).collect();
        assert_eq!(
            diff.iter()
                .filter(|(_, y, _)| *y == 0)
                .map(|(x, _, _)| *x)
                .collect::<Vec<_>>(),
            [5, 7]
        );
        screen.draw(diff.into_iter()).unwrap();
        let mut expected = Buffer::with_lines(["fixed한x    ", "            "]);
        expected[(5, 0)].set_style(red);
        screen.assert_buffer(&expected);
    }

    #[test]
    fn changes_styles_erases_disappearing_rows_and_invalidates_on_resize() {
        let mut frame = Frame::default();
        let mut render = |width, red, erase: bool, force| {
            if force {
                frame.invalidate();
            }
            frame.begin(Rect::new(0, 0, width, 3), vec![], None, 0);
            frame.rows[0].set_string(0, 0, "fixed", Color::Reset);
            frame.rows[1].set_string(0, 1, "content", if red { Color::Red } else { Color::Reset });
            if !erase {
                frame.rows[2].set_string(0, 2, "gone", Color::Reset);
            }
            let mut bytes = Vec::new();
            frame.flush(&mut bytes, Some(MoveTo(1, 1))).unwrap();
            String::from_utf8(bytes).unwrap()
        };
        assert!(render(80, false, false, false).contains("fixed"));
        let changes = render(80, true, true, false);
        assert!(changes.contains("content") && !changes.contains("fixed"));
        assert!(!render(80, true, true, false).contains("content"));
        assert!(render(81, true, true, false).contains("fixed"));
        assert!(render(81, true, true, true).contains("fixed"));
    }
}
