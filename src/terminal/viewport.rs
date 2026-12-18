//! Layout and painting use the same scrollback rows as search and copy.
use super::*;

fn placeholder_rows(ui: Language, hint: &str, columns: usize) -> Vec<String> {
    // Windows Terminal previews the first Hangul syllable at the caret before we receive it.
    if cfg!(windows) && matches!(ui, Language::Korean) {
        wrap(&format!("  {hint}"), columns)
    } else {
        wrap(hint, columns)
    }
}

impl View {
    pub(super) fn live_rows(&self, width: usize, limit: usize) -> Vec<(String, Tone)> {
        let continued = self.in_reply();
        let mut rows = self.live.rows(width, limit, continued);
        if !rows.is_empty() && rows.len() < limit {
            let gap = if continued { REPLY_RAIL } else { "" };
            rows.insert(0, (gap.into(), Tone::Gap));
        }
        rows
    }

    pub(super) fn scroll_rows(&self, width: usize, limit: usize) -> Vec<(String, Tone)> {
        let live = self.live_rows(width, limit);
        let mut rows = self.history_rows(width, limit.saturating_sub(live.len()));
        rows.extend(live);
        rows
    }

    // Block zero is the banner, so a search index and a regular viewport use identical row offsets.
    pub(super) fn block_rows(
        &self,
        block: usize,
        width: usize,
        remaining: usize,
    ) -> Vec<(String, Tone)> {
        if block == 0 {
            return self.footer.banner(width);
        }
        match &self.lines[block - 1] {
            Scrollback::User(message) => message.rows(width, remaining),
            Scrollback::Question(card) => card.rows(self.language, width, remaining),
            Scrollback::Reply {
                body, continued, ..
            } => body.block_rows(width, remaining, Some(reply_lead(*continued))),
            Scrollback::Text(text, tone) => gutter(text, tone, width, remaining),
            Scrollback::Context(notice) => {
                gutter(notice.body(width), &Tone::Edit, width, remaining)
            }
            Scrollback::Commands(group) => {
                let mut rows = group.rows(width, remaining, self.output_expanded, self.language);
                if !rows.is_empty() && rows.len() < remaining {
                    let gap = if group.in_reply { REPLY_RAIL } else { "" };
                    rows.insert(0, (gap.into(), Tone::Gap));
                }
                rows
            }
        }
    }

    pub(super) fn history_rows(&self, width: usize, limit: usize) -> Vec<(String, Tone)> {
        let mut rows = Vec::new();
        for index in (0..=self.lines.len()).rev() {
            let remaining = limit.saturating_sub(rows.len());
            if remaining == 0 {
                break;
            }
            let block = self.block_rows(index, width, remaining);
            rows.extend(block.into_iter().rev().take(remaining));
        }
        rows.reverse();
        rows
    }

    pub(super) fn draw(&mut self, screen: &mut Screen, queued: &VecDeque<Queued>) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        let (cols, rows) = terminal::size()?;
        // A pty can report any pair of u16 values. Bound the two cell buffers on pathological sizes.
        let cols = usize::from(cols.min(4096));
        let rows = usize::from(rows).min(524_288 / cols.max(1));
        let out = &mut io::BufWriter::with_capacity(32 * 1024, &mut screen.0);
        let ui = self.language;
        if rows < 6 || cols < 8 {
            screen.2.invalidate();
            queue!(out, ResetColor, Hide, MoveTo(0, 0), Clear(ClearType::All))?;
            queue!(
                out,
                Print(fit(ui.label("Make the terminal larger"), cols)),
                Show
            )?;
            out.flush()?;
            return Ok(());
        }
        self.refresh_find(cols, None);
        let shell = self.input.chars.first() == Some(&'!') && self.modal.is_none();
        let rule = if shell {
            self.palette.shell
        } else {
            self.palette.rule
        };
        let (mut input, caret_row, caret_col) =
            self.input.display(cols - 2, (rows / 3).clamp(1, 12));
        let placeholder = self.input.chars.is_empty() && self.modal.is_none();
        if placeholder {
            let hint = if self.turn.is_some() {
                ui.label("Write to the model; it reads this before its next step")
            } else if let Some(prompt) = &self.next_prompt {
                prompt
            } else {
                ui.label("Ask anything · / commands · @ files")
            };
            input = placeholder_rows(ui, hint, cols - 2);
            input.truncate((rows / 3).clamp(1, 12));
        }
        let mut origin = (cols, 12);
        let mut bar = None;
        let staging = self.staging() && rows >= input.len() + 9;
        let mut panel = Vec::new();
        let mut status_row = false;
        let menu = self.menu();
        let modal = self.modal.is_some();
        let simple = self.modal.as_ref().is_some_and(|panel| panel.kind.simple());
        let input_height = if simple { 0 } else { input.len() + 2 };
        let panel_height = rows.saturating_sub(input_height + 2).max(2);
        let mut hits = Vec::new();
        if let Some(picker) = &self.modal {
            panel = picker.rows_with_hits(cols, panel_height, self.menu_index, ui, &mut hits);
        } else if let Some(page) = self.shortcuts {
            let (options, pages) = layout::shortcut_page(cols, panel_height, page, ui);
            self.shortcut_pages = pages;
            self.shortcuts = Some(page.min(pages - 1));
            panel = options;
        } else if !menu.is_empty() {
            let n = panel_height
                .saturating_sub(usize::from(menu.len() > 8))
                .min(8);
            let selected = self.menu_index.min(menu.len() - 1);
            let start = selected
                .saturating_sub(n / 2)
                .min(menu.len().saturating_sub(n));
            let files = self.files.is_some();
            let label = menu
                .iter()
                .skip(start)
                .take(n)
                .map(|(name, path)| layout::cells(if files { file_name(path) } else { name }))
                .max()
                .unwrap_or_default()
                .min(cols / 2);
            let mut preview = None;
            for (i, (name, about)) in menu.iter().enumerate().skip(start).take(n) {
                let mark = if i == selected { " ❯ " } else { "   " };
                let (name, detail) = if files {
                    let file = file_name(about);
                    (file, about.strip_suffix(file).unwrap_or_default())
                } else {
                    (*name, *about)
                };
                let name = layout::middle(name, label);
                let pad = " ".repeat(label + 2 - layout::cells(&name));
                let room = cols.saturating_sub(label + 5);
                let hint = if files {
                    layout::tail(detail, room)
                } else {
                    fit(detail, room)
                };
                panel.push(format!("{mark}{name}{pad}{hint}"));
                if i == selected && (files || hint != detail) {
                    preview = Some(*about);
                }
            }
            if let Some(text) = preview {
                let available =
                    panel_height.saturating_sub(panel.len() + usize::from(menu.len() > n));
                panel.extend(
                    wrap(text, cols - 3)
                        .into_iter()
                        .take(available)
                        .map(|s| format!("   {s}")),
                );
            }
            if menu.len() > n {
                panel.push(format!(
                    "   {}/{} · {}",
                    selected + 1,
                    menu.len(),
                    ui.label("↑↓ for more")
                ));
            }
        } else if !self.menu_closed && self.files.is_some() {
            panel.push(format!("  {}", ui.label("No matching files")));
        } else {
            let notice = self
                .question_hint()
                .map(|s| ui.label(s))
                .or_else(|| self.notice(Instant::now()));
            let flash = notice.is_some();
            let hint = if let Some(hint) = notice {
                hint
            } else if self.vim_normal {
                ui.label("-- NORMAL -- · i or a to type")
            } else if shell {
                ui.label("! shell · the model sees the output · !! keeps it private")
            } else if self.turn.is_some() {
                ui.label("enter queues a message")
            } else {
                ui.label("? for shortcuts")
            };
            let level = self
                .transition
                .as_ref()
                .and_then(|t| t.sample())
                .map(|frame| frame.0);
            let footer = self.footer.line_at(cols, hint, flash, level, staging);
            origin = footer.origin;
            bar = footer.bar;
            status_row = self.status_line.visible() && rows > input_height + 2;
            if status_row {
                panel.push(String::new());
            }
            panel.push(footer.text);
        }
        panel.truncate(rows - input_height);
        let top = rows - input_height - panel.len();
        let stage = if staging && top > meter::ROWS {
            meter::ROWS
        } else {
            0
        };
        let room = top.saturating_sub(1 + stage);
        let activity = self.activity(cols, room, queued);
        let visible = room.saturating_sub(activity.len());
        let (start, mut page) = self.page_rows(cols, visible);
        let overlays = self.find.is_some() || self.pane.tracking();
        if !overlays && self.scroll > 0 && visible > 1 && page.len() == visible {
            let hint = format!("  ↓ {} newer lines · scroll down, PgDn or End", self.scroll);
            page[visible - 1] = (fit(&hint, cols), Tone::Info);
        }
        let reused = screen.2.begin(
            Rect::new(0, 0, cols as u16, rows as u16),
            page,
            (!overlays).then_some(self.palette),
            start,
        );
        let target = &mut screen.2.rows;
        for (y, (text, tone)) in screen.2.page.iter().enumerate() {
            if reused.contains(&y) {
                continue;
            }
            let row = start + y;
            let out = &mut target[y];
            if let Some(range) = self.pane.highlight(row, text) {
                let mut row = Row::new(out);
                row.put(&text[..range.start], Color::Reset);
                row.put(&text[range.clone()], CellStyle::new().reversed());
                row.put(&text[range.end..], Color::Reset);
                continue;
            }
            self.palette.row(out, text, tone);
            if let Some(hits) = &self.find {
                let from = hits.marks.partition_point(|(r, _, _)| *r < row);
                for (_, span, n) in hits.marks[from..].iter().take_while(|(r, _, _)| *r == row) {
                    let Some(piece) = text.get(span.clone()) else {
                        continue;
                    };
                    let col = layout::cells(&text[..span.start]);
                    let color = if *n == hits.selected {
                        self.palette.accent
                    } else {
                        self.palette.dim
                    };
                    let area = Rect::new(col as u16, y as u16, layout::cells(piece) as u16, 1);
                    out.set_style(area, CellStyle::reset().fg(color).reversed());
                }
            }
        }
        // On short pages the unused space belongs below the activity, not between it and the reply.
        let activity_top = screen.2.page.len();
        for (i, line) in activity.iter().enumerate() {
            self.draw_activity(&mut target[activity_top + i], line);
        }
        if stage > 0
            && let Some(motion) = &self.transition
        {
            motion.draw(
                &mut target[top - stage..top],
                cols,
                origin,
                self.footer.block(),
                self.palette,
            );
        }
        if !simple {
            render::divider(&mut target[top], rule);
            for (i, line) in input.iter().enumerate() {
                let mark = if i != 0 {
                    "  "
                } else if modal {
                    "⌕ "
                } else if shell {
                    ""
                } else {
                    "› "
                };
                let mut out = Row::new(&mut target[top + i + 1]);
                out.put(mark, CellStyle::new().fg(self.palette.accent).bold());
                let color = if shell {
                    self.palette.shell
                } else if placeholder {
                    self.palette.dim
                } else {
                    Color::Reset
                };
                out.put(line, color);
            }
            render::divider(&mut target[top + input.len() + 1], rule);
        }
        self.questions.hits = hits;
        for (row, _, _) in &mut self.questions.hits {
            *row += top + input_height;
        }
        for (i, text) in panel.iter().enumerate() {
            let out = &mut target[top + input_height + i];
            if status_row && i == 0 {
                self.status_line.draw(out);
                continue;
            }
            let heat = self
                .transition
                .as_ref()
                .and_then(|t| t.sample())
                .map_or(0., |frame| frame.1);
            if self.shortcuts.is_some() && !modal {
                self.palette.shortcuts(out, text, ui);
            } else {
                self.palette
                    .panel(out, &fit(text, cols), bar.as_ref(), heat);
            }
        }
        let prefix = if shell && caret_row == 0 { 0 } else { 2 };
        let caret = (!simple).then_some(MoveTo(
            (caret_col + prefix).min(cols - 1) as u16,
            (top + caret_row + 1) as u16,
        ));
        screen.2.flush(out, caret)?;
        screen.2.track_activity(activity.len(), caret);
        if stage > 0 {
            screen.2.stage = Some(frame::Stage {
                row: top - stage,
                origin,
                caret,
            });
        }
        Ok(())
    }
}

#[test]
fn placeholder_reserves_one_hangul_cell_pair_only_on_korean_windows_ui() {
    let rows = placeholder_rows(Language::Korean, "가나다", 6);
    if cfg!(windows) {
        assert_eq!(rows, ["  가나", "다"]);
    } else {
        assert_eq!(rows, ["가나다"]);
    }
    assert_eq!(placeholder_rows(Language::English, "Ask", 6), ["Ask"]);
}
