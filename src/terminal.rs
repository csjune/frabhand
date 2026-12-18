//! Interactive terminal state and input routing. Render a local view of agent events while
//! keeping draft editing and terminal lifetimes independent of persisted conversation content.

mod ansi;
use ansi::clean;
mod busy_commands;
mod clipboard;
mod composer;
mod confirmation;
use composer::Composer;
use confirmation::Shortcut;
mod files;
mod find;
mod frame;
mod input;
mod language;
mod lifecycle;
use lifecycle::begin;
pub(crate) mod layout;
use language::Language;
mod markdown;
mod meter;
mod model_cache;
mod picker_panel;
mod program_status;
mod questions;
pub(crate) mod reload;
mod render;
mod replay;
mod scroll;
mod shell_log;
mod shortcuts;
mod status_line;
mod stream;
mod syntax;
mod theme;
mod title;
mod user_message;
mod viewport;
mod wrapping;
use stream::{Events, Retry};

use anyhow::{Context, Result, ensure};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    },
    execute, queue,
    style::{Print, ResetColor},
    terminal::{
        self, Clear, ClearType, DisableLineWrap, EnableLineWrap, EnterAlternateScreen,
        LeaveAlternateScreen,
    },
};
use frabhand::{
    agent::{Agent, Steering, UserShell},
    commands,
    config::Config,
    models,
};
use ratatui_core::{
    layout::Rect,
    style::{Color, Style as CellStyle},
};
use render::Row;
use serde_json::Value;
use std::borrow::Cow;
use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::interval,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use layout::{Footer, Palette, fit};
use model_cache::ModelCache;

const SETUP_TITLE: &str = "Set up frabhand";
const SCROLLBACK_ROWS: usize = 5000;
const EDITOR_BYTES: usize = 16 * 1024 * 1024;

struct Screen(io::Stdout, bool, frame::Frame);
impl Screen {
    fn enter() -> Result<Self> {
        ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            "--tui requires a terminal"
        );
        terminal::enable_raw_mode()?;
        layout::detect_cell_widths();
        let mut screen = Self(io::stdout(), false, frame::Frame::default());
        screen.activate()?;
        Ok(screen)
    }

    fn activate(&mut self) -> Result<()> {
        queue!(
            self.0,
            EnterAlternateScreen,
            DisableLineWrap,
            EnableBracketedPaste
        )?;
        // Otherwise Shift+Enter and Enter both arrive as CR on many Unix terminals.
        #[cfg(unix)]
        queue!(
            self.0,
            event::PushKeyboardEnhancementFlags(
                event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
            )
        )?;
        execute!(self.0, Show)?;
        Ok(())
    }

    fn deactivate(&mut self) -> Result<()> {
        #[cfg(unix)]
        queue!(self.0, event::PopKeyboardEnhancementFlags)?;
        execute!(
            self.0,
            DisableBracketedPaste,
            EnableLineWrap,
            Show,
            LeaveAlternateScreen
        )?;
        Ok(())
    }

    fn mouse(&mut self, enabled: bool) -> Result<()> {
        if enabled && !self.1 {
            execute!(self.0, EnableMouseCapture)?;
            // Crossterm enables all-motion tracking. We only need buttons, wheel and drag.
            #[cfg(unix)]
            execute!(self.0, Print("\x1b[?1003l\x1b[?1002h"))?;
        } else if !enabled && self.1 {
            execute!(self.0, DisableMouseCapture)?;
        }
        self.1 = enabled;
        Ok(())
    }

    // Temporarily release terminal modes so external editors and prompts can use the normal screen.
    fn with_terminal<T>(&mut self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        self.2.invalidate();
        let mouse = self.1;
        self.mouse(false)?;
        self.deactivate()?;
        terminal::disable_raw_mode()?;
        let result = action();
        terminal::enable_raw_mode()?;
        self.activate()?;
        self.mouse(mouse)?;
        result
    }
}
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.mouse(false);
        let _ = self.deactivate();
        let _ = terminal::disable_raw_mode();
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit(std::path::MAIN_SEPARATOR)
        .next()
        .unwrap_or(path)
}

fn width(c: char) -> usize {
    c.width().unwrap_or(0)
}

fn truncate(text: &str, width_limit: usize) -> String {
    let mut size = 0;
    text.graphemes(true)
        .take_while(|glyph| {
            size += layout::cells(glyph);
            size <= width_limit
        })
        .collect()
}

fn wrap(text: &str, columns: usize) -> Vec<String> {
    wrap_text(text, columns, false)
}

fn wrap_text(text: &str, columns: usize, share_separator: bool) -> Vec<String> {
    // A UTF-8 byte count is an upper bound on the cell width of a printable line.
    if text.len() <= columns && !text.contains('\n') {
        return vec![text.to_owned()];
    }
    if let Some(rows) = wrapping::paragraph(text, columns, share_separator) {
        return rows;
    }
    wrap_graphemes(text, columns, share_separator)
}

fn wrap_graphemes(text: &str, columns: usize, share_separator: bool) -> Vec<String> {
    let mut rows = Vec::new();
    let capacity = columns.min(256).min(text.len());
    let mut row = String::with_capacity(capacity);
    let mut size = 0;
    for glyph in text.graphemes(true) {
        let c = glyph.chars().next().unwrap();
        let w = layout::cells(glyph);
        if c == '\n' || (size + w > columns && !row.is_empty()) {
            let mut cut = row.len();
            if c != '\n' && columns >= 4 {
                let last = row.chars().next_back().unwrap_or(' ');
                // Prefer a whole Latin word (including its punctuation) on the next line.
                // CJK can break between characters, but keep closing marks with their base.
                if w == 1
                    && width(last) <= 1
                    && !c.is_whitespace()
                    && !last.is_whitespace()
                    && let Some(space) = row.rfind(' ')
                    && !row[..space].trim().is_empty()
                {
                    cut = space + 1;
                } else if "、。，．！？：；)]}）〉》」』】〕］｝’”％,.:;!?".contains(c)
                    || "([{（〈《「『【〔［｛‘“".contains(last)
                {
                    cut = row
                        .grapheme_indices(true)
                        .rfind(|(_, glyph)| glyph.width() > 0)
                        .map_or(cut, |(i, _)| i);
                }
                if cut == 0 || (cut < row.len() && layout::cells(&row[cut..]) + w > columns) {
                    cut = row.len();
                }
            }
            let share = share_separator && glyph == " " && !row.ends_with(' ');
            let tail = if cut == row.len() {
                size = 0;
                // A hard newline may be followed by another empty line.
                String::with_capacity(if c == '\n' { 0 } else { capacity })
            } else {
                let tail = row.split_off(cut);
                size = layout::cells(&tail);
                tail
            };
            rows.push(std::mem::replace(&mut row, tail));
            // Markdown borrows the last gutter cell for this separator. Keep it in
            // the source slice for copy/search, but don't charge the new line twice.
            if share {
                row.push(' ');
                continue;
            }
        }
        if c != '\n' && w <= columns {
            row.push_str(glyph);
            size += w;
        }
    }
    rows.push(row);
    rows
}

fn edit_draft(draft: &str, cwd: &Path) -> Result<String> {
    let spec = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| frabhand::platform::default_editor().into());
    let (editor, args) = frabhand::platform::parse_editor_command(&spec)
        .context("invalid VISUAL or EDITOR command")?;
    let mut file = tempfile::Builder::new().suffix(".txt").tempfile()?;
    file.write_all(draft.as_bytes())?;
    file.flush()?;
    let status = std::process::Command::new(editor)
        .current_dir(cwd)
        .args(args)
        .arg(file.path())
        .status()?;
    ensure!(status.success(), "editor exited with {status}; draft kept");
    let mut text = String::new();
    std::fs::File::open(file.path())?
        .take((EDITOR_BYTES + 1) as u64)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() <= EDITOR_BYTES,
        "edited draft is too long; draft kept"
    );
    let text = ansi::draft(&text);
    Ok(text)
}

#[derive(Clone, Copy)]
enum PickerKind {
    History,
    Conversation,
    Model,
    Select(&'static str, &'static str),
}

const RESUME: PickerKind = PickerKind::Select("/resume", "Resume a session");
const TRASH: PickerKind = PickerKind::Select("/trash", "Trash");

enum ResumeEdit {
    Rename(String),
    Trash(String),
    Purge(String),
}

struct Picker {
    everywhere: bool,
    include_work: bool,
    freehand_only: bool,
    edit_session: Option<ResumeEdit>,
    active_session: Option<String>,
    codes: Vec<String>,
    rewind_target: Option<(usize, String)>,
    folder: Option<String>,
    loading: Option<Value>,
    model_source: Option<String>,
    prices: Option<frabhand::usage::ReportPrices>,
    routes: Option<Box<model_cache::Routes>>,
    current: Option<String>,
    effort_fast: bool,
    load_failed: bool,
    kind: PickerKind,
    draft: Composer,
    scroll: usize,
    index: usize,
    choices: Vec<String>,
    moving: bool,
}

impl Picker {
    fn new(kind: PickerKind, choices: Vec<String>, view: &mut View) -> Self {
        Self {
            everywhere: false,
            include_work: false,
            freehand_only: false,
            edit_session: None,
            active_session: None,
            codes: vec![],
            rewind_target: None,
            folder: None,
            loading: None,
            model_source: None,
            prices: None,
            routes: None,
            current: None,
            effort_fast: false,
            load_failed: false,
            kind,
            choices,
            draft: std::mem::take(&mut view.input),
            scroll: view.scroll,
            index: 0,
            moving: false,
        }
    }

    fn open(kind: PickerKind, choices: Vec<String>, view: &mut View) -> Self {
        let picker = Self::new(kind, choices, view);
        picker.update(view);
        picker
    }

    fn rewind(agent: &Agent, view: &mut View) -> Option<Self> {
        let points = match agent.session.rewind_points() {
            Ok(rows) if !rows.is_empty() => rows,
            Ok(_) => {
                view.add(view.language.label("Nothing to rewind yet."));
                return None;
            }
            Err(error) => {
                view.add(&error.to_string());
                return None;
            }
        };
        let choices = points
            .iter()
            .enumerate()
            .map(|(n, row)| {
                let text = row["text"].as_str().unwrap_or("");
                let label = if row["archived"] == true {
                    view.language.label("[archived] ")
                } else {
                    ""
                };
                format!("{n}  {label}{text}")
            })
            .collect();
        let mut picker = Self::new(
            PickerKind::Select("/rewind", "Rewind to before which message?"),
            choices,
            view,
        );
        picker.index = points.len() - 1;
        picker.update(view);
        Some(picker)
    }

    fn code(&self, row: &str) -> Option<&str> {
        let n: usize = row
            .split_whitespace()
            .next()?
            .strip_prefix('#')?
            .parse()
            .ok()?;
        self.codes.get(n.checked_sub(1)?).map(String::as_str)
    }

    fn is_current(&self, choice: &str) -> bool {
        let value = if matches!(self.kind, PickerKind::Select("/connection", _)) {
            choice.split_once("  ").map_or(choice, |(id, _)| id)
        } else {
            choice
        };
        self.current.as_deref() == Some(value)
    }

    fn focus_current(&mut self, current: &str, view: &mut View) {
        self.current = Some(current.to_owned());
        self.index = self
            .choices
            .iter()
            .position(|s| self.is_current(s))
            .unwrap_or_default();
        self.update(view);
    }

    fn label(&self) -> &'static str {
        match &self.edit_session {
            Some(ResumeEdit::Rename(_)) => return "Rename session · Enter saves · Esc cancels",
            Some(ResumeEdit::Trash(_)) => return "Move to Trash? Press y · Esc cancels",
            Some(ResumeEdit::Purge(_)) => return "Delete permanently? Press y · Esc cancels",
            None => (),
        }
        match self.kind {
            PickerKind::Model => "Switch model · filter or enter a model ID",
            PickerKind::History => "Search input history",
            PickerKind::Conversation => "Find conversation",
            PickerKind::Select("/resume", _) if self.freehand_only && self.everywhere => {
                "FreeHand · All folders"
            }
            PickerKind::Select("/resume", _) if self.freehand_only => "FreeHand",
            PickerKind::Select("/resume", _) if self.everywhere => "Resume · All folders",
            PickerKind::Select(_, title) => title,
        }
    }

    fn resume_key(
        &mut self,
        view: &mut View,
        agent: &Agent,
        code: KeyCode,
        ctrl: bool,
    ) -> Result<bool> {
        let home = agent.session.home();
        let trash = matches!(self.kind, PickerKind::Select("/trash", _));
        if let Some(edit) = &self.edit_session {
            let deleting = matches!(edit, ResumeEdit::Trash(_) | ResumeEdit::Purge(_));
            let confirm = if deleting {
                !ctrl && code == KeyCode::Char('y')
            } else {
                code == KeyCode::Enter
            };
            if confirm {
                let input = view.input.text();
                let input = input.trim();
                match edit {
                    ResumeEdit::Purge(id) => {
                        frabhand::session::purge_trashed(home, id)?;
                        view.styled(
                            view.language.label("Session permanently deleted"),
                            Tone::Info,
                        );
                    }
                    ResumeEdit::Rename(id) | ResumeEdit::Trash(id)
                        if deleting || !input.is_empty() =>
                    {
                        let info =
                            frabhand::session::find(home, &agent.session.info.cwd, Some(id))?;
                        ensure!(
                            info.id == *id && info.id != agent.session.info.id,
                            "Choose another session"
                        );
                        let mut target = frabhand::session::Session::open(home, info)?;
                        if deleting {
                            target.trash()?;
                        } else {
                            target.rename(input)?;
                        }
                    }
                    _ => (),
                }
            } else if !matches!(code, KeyCode::Esc | KeyCode::Enter)
                && !(ctrl && code == KeyCode::Char('c'))
            {
                if !ctrl && !deleting {
                    view.input.edit(code);
                    self.update(view);
                }
                return Ok(true);
            }
            self.edit_session = None;
            view.input.take();
        } else if ctrl && code == KeyCode::Char('t') {
            let (kind, choices) = if trash {
                (RESUME, session_choices(agent, self.everywhere)?)
            } else {
                (TRASH, trash_choices(home, view.language)?)
            };
            self.kind = kind;
            self.folder = None;
            self.choices = choices;
            self.freehand_only = false;
            view.input.take();
            self.index = 0;
            self.update(view);
            return Ok(true);
        } else if trash {
            if code != KeyCode::Enter && !(ctrl && code == KeyCode::Char('d')) {
                return Ok(false);
            }
            let Some(row) = self.update(view) else {
                return Ok(true);
            };
            let (id, _) = row.split_once("  ").context("Invalid trash entry")?;
            if code == KeyCode::Enter {
                frabhand::session::restore_trashed(home, id)?;
                view.styled(
                    &format!("{} · {id}", view.language.label("Session restored")),
                    Tone::Info,
                );
            } else {
                self.edit_session = Some(ResumeEdit::Purge(id.into()));
                self.choices = vec![row];
                view.input.take();
                self.index = 0;
                self.update(view);
                return Ok(true);
            }
        } else if code == KeyCode::Enter && self.update(view).is_none() {
            // A current-session header is not an action, even when no other session matches.
            return Ok(true);
        } else if code == KeyCode::Tab {
            self.freehand_only = !self.freehand_only;
            self.index = 0;
            self.update(view);
            return Ok(true);
        } else if ctrl && code == KeyCode::Char('a') {
            self.everywhere = !self.everywhere;
        } else if ctrl && matches!(code, KeyCode::Char('r' | 'd')) {
            let Some(row) = self.update(view) else {
                return Ok(true);
            };
            let Some((id, title)) = row.split_once("  ") else {
                return Ok(true);
            };
            ensure!(
                !id.starts_with(crate::import::PREFIX),
                "FreeHand originals are read-only; press Enter to import"
            );
            let info = frabhand::session::find(home, &agent.session.info.cwd, Some(id))?;
            self.folder = Some(clean(&info.cwd.to_string_lossy()).replace(char::is_control, " "));
            view.input.take();
            self.edit_session = Some(if code == KeyCode::Char('r') {
                view.input
                    .set(title.split_once("  ").map_or(title, |(_, t)| t));
                ResumeEdit::Rename(id.into())
            } else {
                ResumeEdit::Trash(id.into())
            });
            self.choices = vec![row];
            self.index = 0;
            self.update(view);
            return Ok(true);
        } else {
            return Ok(false);
        }
        self.index = 0;
        self.folder = None;
        self.choices = if trash {
            trash_choices(home, view.language)?
        } else {
            session_choices(agent, self.everywhere)?
        };
        self.update(view);
        Ok(true)
    }

    fn offered(&self, query: &str) -> Vec<&str> {
        let source = self
            .model_source
            .as_deref()
            .filter(|_| self.routes.is_none())
            .unwrap_or_default()
            .to_lowercase();
        let by_word = matches!(
            self.kind,
            PickerKind::Model | PickerKind::Select("/resume" | "/trash", _)
        );
        // Reuse the literal searches across rows. Don't allocate a search table per
        // word for arbitrarily long pasted text.
        let mut needles = Vec::new();
        let long = by_word && query.len() > 256;
        if by_word && !long {
            needles.extend(
                query
                    .split_whitespace()
                    .filter(|w| !source.contains(w))
                    .map(memchr::memmem::Finder::new),
            );
        } else if !by_word && !query.is_empty() {
            needles.push(memchr::memmem::Finder::new(query));
        }
        let mut choices: Vec<_> = self
            .model_rows(query)
            .iter()
            .map(String::as_str)
            .filter(|line| {
                if self.freehand_only && !line.starts_with(crate::import::PREFIX) {
                    return false;
                }
                if self.edit_session.is_some() || query.is_empty() {
                    return true;
                }
                if !self.codes.is_empty()
                    && self
                        .code(line)
                        .is_some_and(|c| c.to_lowercase().contains(query))
                {
                    return true;
                }
                let mut text = clean(line);
                if text.is_ascii() {
                    text.make_ascii_lowercase();
                } else {
                    text = text.to_lowercase();
                }
                if long {
                    query
                        .split_whitespace()
                        .all(|word| text.contains(word) || source.contains(word))
                } else {
                    needles
                        .iter()
                        .all(|needle| needle.find(text.as_bytes()).is_some())
                }
            })
            .collect();
        if matches!(self.kind, PickerKind::History) {
            choices.reverse();
        }
        choices
    }

    fn update(&self, view: &mut View) -> Option<String> {
        let query = view.input.text();
        if matches!(self.kind, PickerKind::Conversation) {
            view.find_scoped(&query, self.index, !self.include_work);
            return Some(query);
        }
        let query = query.to_lowercase();
        let choices = self.offered(&query);
        let found = choices.get(self.index).map(|&s| s.to_owned());
        view.modal = Some(self.panel(&choices, &query, view.language));
        view.menu_index = self.index;
        view.dirty = true;
        found
    }
}

async fn clipboard_image() -> Result<tempfile::NamedTempFile> {
    clipboard::image().await
}

fn quote_file_mention(path: &str) -> Option<Cow<'_, str>> {
    #[cfg(windows)]
    {
        if path.contains('\0') {
            return None;
        }
        if !path.is_empty()
            && !path
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '\'' | '"' | '`'))
        {
            return Some(Cow::Borrowed(path));
        }
        if !path.contains('\'') {
            return Some(Cow::Owned(format!("'{path}'")));
        }
        if !path.contains('"') {
            return Some(Cow::Owned(format!("\"{path}\"")));
        }
        shlex::try_quote(path).ok()
    }
    #[cfg(not(windows))]
    {
        shlex::try_quote(path).ok()
    }
}

struct FileMenu {
    token: String,
    choices: Vec<(String, String)>,
}

#[derive(Clone, PartialEq, Eq)]
enum Tone {
    Wrapped {
        inner: Box<Tone>,
        body: Option<usize>,
    },
    Banner {
        row: u8,
        label: u8,
    },
    Plain,
    Edit,
    UserTop,
    User(std::ops::Range<usize>),
    UserBottom,
    Question,
    Reply(Vec<markdown::Span>),
    Summary {
        active: bool,
        in_reply: bool,
    },
    Tool(bool),
    ToolOutput,
    Gap,
    Failed,
    Receipt,
    Info,
    Report {
        labels: bool,
    },
}

enum Scrollback {
    User(user_message::Message),
    Question(questions::Card),
    Text(String, Tone),
    Context(meter::Notice),
    Reply {
        body: markdown::Markdown,
        continued: bool,
        intermediate: bool,
    },
    Commands(shell_log::Group),
}

#[cfg(test)]
impl Scrollback {
    fn display(&self, output_expanded: bool) -> Cow<'_, str> {
        match self {
            Self::User(message) => Cow::Borrowed(message.text()),
            Self::Question(card) => Cow::Owned(card.text()),
            Self::Text(text, _) => Cow::Borrowed(text),
            Self::Context(notice) => Cow::Borrowed(notice.line(usize::MAX)),
            Self::Reply { body, .. } => Cow::Borrowed(body.plain()),
            Self::Commands(group) => Cow::Owned(
                group
                    .rows(100, usize::MAX, output_expanded, Language::English)
                    .into_iter()
                    .map(|(s, _)| s)
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        }
    }
}

struct View {
    questions: questions::Questions,
    language: Language,
    footer: Footer,
    status_line: status_line::StatusLine,
    palette: Palette,
    auto_theme: bool,
    commands: Vec<(String, String)>,
    skills: std::collections::HashSet<String>,
    lines: VecDeque<Scrollback>,
    earlier: Option<replay::Earlier>,
    pane: scroll::Pane,
    window: Option<scroll::Window>,
    find: Option<find::Find>,
    input: Composer,
    cleared_draft: Option<Composer>,
    sending: Option<Composer>,
    history_draft: Composer,
    history_at: usize,
    next_prompt: Option<String>,
    scroll: usize,
    dirty: bool,
    status: String,
    flash: Option<Instant>,
    confirmation: Option<(Shortcut, Instant)>,
    cancelling: bool,
    turn: Option<Instant>,
    shown_frame: u128,
    stream_chars: usize,
    phase_start: Instant,
    retry: Option<Retry>,
    compacting: bool,
    animation: meter::Mode,
    transition: Option<meter::Transition>,
    live: stream::Live,
    // Mirror the steering channel, including invisible slots for shared shell notes.
    steering: VecDeque<Option<String>>,
    output_expanded: bool,
    titles: bool,
    thinking: bool,
    tool_at: Option<usize>,
    summary: String,
    summary_filter: ansi::Filter,
    shortcuts: Option<usize>,
    shortcut_pages: usize,
    menu_index: usize,
    menu_closed: bool,
    files: Option<FileMenu>,
    modal: Option<picker_panel::Panel>,
    vim_normal: bool,
}

impl View {
    fn new(agent: &Agent) -> Self {
        let prefs = settings(agent.session.home());
        let language = Language::from_setting(&prefs["language"]);
        let (palette, auto_theme) = theme::setting(prefs["theme"].as_str());
        let mut view = Self {
            language,
            footer: Footer::new(agent),
            questions: Default::default(),
            status_line: Default::default(),
            palette,
            auto_theme,
            skills: Default::default(),
            commands: layout::COMMANDS
                .iter()
                .map(|&(_, c, d)| (c.into(), language.label(d).into()))
                .collect(),
            lines: VecDeque::new(),
            earlier: None,
            pane: scroll::Pane::default(),
            window: None,
            find: None,
            input: Composer::default(),
            cleared_draft: None,
            sending: None,
            history_draft: Composer::default(),
            history_at: 0,
            next_prompt: None,
            scroll: 0,
            dirty: true,
            status: String::new(),
            flash: None,
            confirmation: None,
            cancelling: false,
            turn: None,
            shown_frame: 0,
            phase_start: Instant::now(),
            retry: None,
            compacting: false,
            animation: meter::Mode::setting(&prefs),
            transition: None,
            stream_chars: 0,
            live: stream::Live::default(),
            steering: VecDeque::new(),
            output_expanded: false,
            tool_at: None,
            titles: prefs["show_thinking"] != "off",
            thinking: prefs["show_thinking"] == "full",
            summary: String::new(),
            summary_filter: ansi::Filter::default(),
            shortcuts: None,
            shortcut_pages: 1,
            menu_index: 0,
            menu_closed: false,
            files: None,
            modal: None,
            vim_normal: false,
        };
        for (name, command) in commands::available(
            agent.session.home(),
            &agent.session.info.cwd,
            agent.session.config.trusted,
        ) {
            let name = format!("/{name}");
            if !view.commands.iter().any(|(known, _)| *known == name) {
                if command.is_skill() {
                    view.skills.insert(name.clone());
                }
                view.commands.push((name, command.description));
            }
        }
        view.replay(agent);
        view
    }
    fn switch_session(&mut self, agent: &Agent) {
        let attached = self.input.image_count() > 0;
        *self = Self::new(agent);
        self.status_line.trigger(&agent.session);
        if attached {
            self.add("Session changed. Previous images detached; attach them again to send here.");
        }
    }
    fn push(&mut self, line: Scrollback) {
        self.window = None;
        self.lines.push_back(line);
        self.dirty = true;
    }
    fn styled(&mut self, text: &str, tone: Tone) {
        self.push(Scrollback::Text(clean(text), tone));
    }
    fn add(&mut self, text: &str) {
        self.styled(text, Tone::Plain);
    }
    fn in_reply(&self) -> bool {
        match self.lines.back() {
            Some(Scrollback::Reply { .. } | Scrollback::Context(_) | Scrollback::Question(_)) => {
                true
            }
            Some(Scrollback::Commands(group)) => group.in_reply,
            _ => false,
        }
    }
    fn gap(&mut self, thread: bool) {
        self.styled(if thread { REPLY_RAIL } else { "" }, Tone::Gap);
    }
    fn user_images(&mut self, text: &str, count: usize) {
        if count == 0 {
            self.user(text);
        } else {
            let labels: String = (1..=count).map(|n| format!("[Image #{n}] ")).collect();
            self.user(&format!("{labels}{text}"));
        }
    }
    fn user(&mut self, text: &str) {
        self.gap(false);
        let lines: Vec<_> = text.lines().collect();
        let preview;
        let text = if lines.len() > 12 {
            preview = format!(
                "{}\n… {} more lines\n{}",
                lines[..6].join("\n"),
                lines.len() - 9,
                lines[lines.len() - 3..].join("\n")
            );
            &preview
        } else {
            text
        };
        self.push(Scrollback::User(user_message::Message::new(ansi::user(
            text,
        ))));
    }
    fn push_reply(&mut self, body: markdown::Markdown) {
        let continued = self.in_reply();
        self.gap(continued);
        self.push(Scrollback::Reply {
            body,
            continued,
            intermediate: false,
        });
    }
    fn reply(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.push_reply(markdown::markdown(text));
        }
    }
    fn commit_live(&mut self, canonical: Option<&str>) {
        let mut live = std::mem::take(&mut self.live);
        let text = canonical.unwrap_or(&live.source);
        if !text.trim().is_empty() {
            self.push_reply(markdown::cached(text, &mut live.cache, 0));
        }
    }
    fn clear_draft(&mut self) {
        self.cleared_draft = Some(std::mem::take(&mut self.input));
        self.history_at = 0;
        self.history_draft = Composer::default();
        self.status("Cleared · ↑ brings it back");
    }
    fn running_group(&self) -> Option<&shell_log::Group> {
        match self.lines.get(self.tool_at?)? {
            Scrollback::Commands(group) => Some(group),
            _ => None,
        }
    }
    fn running(&self) -> Option<&shell_log::Call> {
        self.running_group()?.running()
    }
    fn refresh_footer(&mut self, agent: &Agent) {
        let next = Footer::new(agent);
        if next.model != self.footer.model {
            // Search and scrollback both index the banner as their first block.
            self.invalidate_history();
        }
        self.footer = next;
    }
    fn invalidate_history(&mut self) {
        self.window = None;
        if let Some(hits) = &mut self.find {
            hits.invalidate();
        }
    }
    fn mark_intermediate(&mut self) {
        for block in self.lines.iter_mut().rev() {
            match block {
                Scrollback::Reply { intermediate, .. } => *intermediate = true,
                Scrollback::User(_)
                | Scrollback::Question(_)
                | Scrollback::Commands(_)
                | Scrollback::Text(_, Tone::Receipt) => break,
                _ => (),
            }
        }
        self.invalidate_history();
    }
    fn tool_start(&mut self, args: &Value) {
        self.mark_intermediate();
        if !matches!(self.lines.back(), Some(Scrollback::Commands(_))) {
            let in_reply = self.in_reply();
            self.push(Scrollback::Commands(shell_log::Group {
                in_reply,
                ..Default::default()
            }));
        }
        // A slash command or shell prompt can append a notice before the tool finishes.
        self.tool_at = Some(self.lines.len() - 1);
        if let Some(Scrollback::Commands(group)) = self.lines.back_mut() {
            group.stop();
            group.calls.push(shell_log::Call::new(args));
        }
        self.dirty = true;
    }
    fn tool_end(&mut self, args: &Value, result: &str, full: Option<PathBuf>) {
        if self.running().is_none() {
            self.tool_start(args);
        }
        if let Some(at) = self.tool_at.take()
            && let Some(Scrollback::Commands(group)) = self.lines.get_mut(at)
            && let Some(call) = group.calls.last_mut()
        {
            call.finish(result, full);
            self.invalidate_history();
        }
        self.dirty = true;
    }
    fn toggle_output(&mut self) {
        self.invalidate_history();
        self.output_expanded = !self.output_expanded;
        let restored = self.show_earlier();
        self.scroll = 0;
        self.status(if !restored {
            replay::RETRY_HISTORY
        } else if self.output_expanded {
            "Showing every command and its output · ctrl+o to fold"
        } else {
            "Commands folded · ctrl+o to show them"
        });
    }
    fn status(&mut self, status: &str) {
        self.flash = (!status.is_empty()).then(|| Instant::now() + Duration::from_secs(4));
        self.status = clean(self.language.label(status)).replace('\n', " ");
        self.dirty = true;
    }
    async fn attach_clipboard(&mut self) {
        if self.input.image_count() >= 8 {
            self.status("Attach at most eight images");
        } else {
            match clipboard_image().await {
                Ok(file) => {
                    self.input.attach(file.path().to_owned(), Some(file));
                    let count = self.input.image_count();
                    self.status(&format!("Clipboard image attached · {count} image(s)"));
                }
                Err(error) => self.status(&error.to_string()),
            }
        }
    }

    async fn copy(&mut self, text: &str) {
        match crate::interactive::clipboard(text).await {
            Ok(()) => self.status("Copied to the clipboard"),
            Err(error) => self.add(&error.to_string()),
        }
    }
    fn appearance(&mut self, prefs: &Value) {
        self.language = Language::from_setting(&prefs["language"]);
        for ((_, about), (_, _, label)) in self.commands.iter_mut().zip(layout::COMMANDS) {
            *about = self.language.label(label).to_owned();
        }
        let mode = meter::Mode::setting(prefs);
        if mode != self.animation {
            self.end_motion();
            self.animation = mode;
        }
        self.titles = prefs["show_thinking"] != "off";
        self.thinking = prefs["show_thinking"] == "full";
        if !self.thinking {
            self.summary.clear();
            self.summary_filter = ansi::Filter::default();
        }
        (self.palette, self.auto_theme) = theme::setting(prefs["theme"].as_str());
        self.dirty = true;
    }
    fn flush_summary(&mut self) {
        self.summary_filter = ansi::Filter::default();
        if !self.summary.is_empty() {
            let summary = std::mem::take(&mut self.summary);
            if self.thinking {
                self.gap(self.in_reply());
                let summary = summary.trim();
                let (title, body) = summary
                    .strip_prefix("**")
                    .and_then(|s| s.split_once("**"))
                    .or_else(|| summary.split_once('\n'))
                    .unwrap_or((summary, ""));
                self.styled(&format!(" ◇ {}", title.trim()), Tone::Plain);
                for line in body.lines().filter(|line| !line.trim().is_empty()) {
                    self.styled(&format!(" │ {line}"), Tone::ToolOutput);
                }
            }
        }
    }
    fn render_event(&mut self, event: Value, play: bool) {
        let kind = event["type"].as_str();
        if matches!(kind, Some("text_delta" | "text" | "retry" | "model_call"))
            && let Some(hits) = &mut self.find
        {
            hits.invalidate_live();
        }
        if matches!(kind, Some("retry" | "model_call")) {
            self.summary.clear();
            self.summary_filter = ansi::Filter::default();
        } else if kind != Some("reasoning_delta") {
            self.flush_summary();
        }
        if matches!(
            kind,
            Some("text_delta" | "reasoning_delta" | "tool_start" | "text")
        ) && self.retry.take().is_some()
        {
            self.phase_start = Instant::now();
            self.dirty = true;
        }
        match kind {
            Some("compaction_start") => {
                self.compacting = true;
                self.dirty = true;
            }
            Some("context_edit" | "compaction" | "compaction_failed") => {
                self.compacting = false;
                self.retry = None;
                if let Some(change) = frabhand::session::ContextChange::from_event(&event, 0) {
                    self.context_change(&change, true, play);
                }
                if event["type"] == "compaction_failed"
                    && let Some(reason) = event["error"].as_str()
                {
                    self.styled(reason, Tone::Info);
                }
            }
            Some("meter") => {
                self.footer.set_context(
                    event["tokens"].as_u64().unwrap_or_default(),
                    event["window"].as_u64().unwrap_or_default(),
                );
                self.dirty = true;
            }
            Some("text") => self.commit_response(&event),
            Some("steer_saved") => {
                self.commit_steers(event["count"].as_u64().unwrap_or_default() as usize);
            }
            Some("text_delta") => {
                let text = event["text"].as_str().unwrap_or_default();
                self.stream_chars += text.chars().count();
                self.live.append(text);
                self.dirty = true;
            }
            Some("model_call") => {
                self.live.clear();
                self.phase_start = Instant::now();
                self.retry = None;
                self.dirty = true;
            }
            Some("tool_start") if event["name"] == "request_user_input" => {
                self.live.clear();
                self.dirty = true;
            }
            Some("tool_end") if event["name"] == "request_user_input" => {
                let result = event["result"].as_str().unwrap_or_default();
                self.question_receipt(result, &event["args"], None);
            }
            Some("tool_start") => {
                self.live.clear();
                self.tool_start(&event["args"]);
            }
            Some("tool_output") => {
                if let Some(at) = self.tool_at
                    && let Some(Scrollback::Commands(group)) = self.lines.get_mut(at)
                    && let Some(c) = group.calls.last_mut().filter(|c| c.active())
                {
                    c.append(event["text"].as_str().unwrap_or_default());
                    if self.output_expanded {
                        self.invalidate_history();
                    }
                    self.dirty = true;
                }
            }
            Some("reasoning_delta") if self.summary.len() < 64_000 => {
                let delta = event["text"].as_str().unwrap_or_default();
                self.stream_chars += delta.chars().count();
                self.summary_filter.append(&mut self.summary, delta);
                self.dirty = true;
            }
            Some("tool_end") => {
                let result = event["result"].as_str().unwrap_or_default();
                let full = event["output_file"]
                    .as_str()
                    .filter(|_| result.contains("[output shortened; see "));
                self.tool_end(&event["args"], result, full.map(PathBuf::from));
                self.phase_start = Instant::now();
                self.retry = None;
                self.dirty = true;
            }
            Some("retry") => {
                self.live.clear();
                self.retry = Some(Retry::new(&event));
                self.dirty = true;
            }
            Some("transport_fallback") => self.add(event["reason"].as_str().unwrap_or_default()),
            Some("image_warning") => self.add(event["message"].as_str().unwrap_or_default()),
            _ => (),
        }
    }
    fn file_token(&self) -> Option<(usize, String)> {
        if self.input.cursor != self.input.chars.len() || self.modal.is_some() {
            return None;
        }
        let start = self.word_start();
        (self.input.chars.get(start) == Some(&'@'))
            .then(|| (start, self.input.chars[start..].iter().collect()))
    }

    fn refresh_files(&mut self, cwd: &Path, home: &Path) {
        let Some((_, token)) = self.file_token() else {
            self.files = None;
            return;
        };
        if self
            .files
            .as_ref()
            .is_some_and(|files| files.token == token)
        {
            return;
        }
        let choices = files::file_matches(cwd, home, &token[1..])
            .into_iter()
            .filter_map(|path| Some((format!("@{}", quote_file_mention(&path)?), clean(&path))))
            .collect();
        self.files = Some(FileMenu { token, choices });
    }

    fn word_start(&self) -> usize {
        self.input.chars[..self.input.cursor]
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(0, |n| n + 1)
    }

    fn menu(&self) -> Vec<(&str, &str)> {
        if self.menu_closed || self.modal.is_some() {
            return Vec::new();
        }
        if let Some(files) = &self.files {
            return files
                .choices
                .iter()
                .map(|(choice, label)| (choice.as_str(), label.as_str()))
                .collect();
        }
        let cursor = self.input.cursor;
        let chars = &self.input.chars;
        let start = self.word_start();
        if start == cursor
            || chars[start] != '/'
            || chars.get(cursor).is_some_and(|c| !c.is_whitespace())
        {
            return Vec::new();
        }
        let word: String = chars[start..cursor].iter().collect();
        let query = word.to_ascii_lowercase();
        let previous = if start == 0 {
            if cursor != chars.len() {
                return Vec::new();
            }
            None
        } else {
            if self.skills.is_empty() || chars[0].is_whitespace() {
                return Vec::new();
            }
            let before: String = chars[..cursor].iter().collect();
            let Some(previous) = commands::preceding_skills(&before, &word) else {
                return Vec::new();
            };
            Some(previous)
        };
        let mut starts = Vec::new();
        let mut inside = Vec::new();
        for (name, description) in &self.commands {
            if let Some(named) = &previous
                && (!self.skills.contains(name) || named.contains(&name[1..]))
            {
                continue;
            }
            let item = (name.as_str(), description.as_str());
            if name.starts_with(&query) {
                starts.push(item);
            } else if name[1..].contains(&query[1..]) {
                inside.push(item);
            }
        }
        starts.extend(inside);
        starts
    }
}

const REPLY_START: &str = " ╭─ ";
const REPLY_BRANCH: &str = " ├─ ";
const REPLY_RAIL: &str = " │";

fn reply_lead(continued: bool) -> &'static str {
    if continued { REPLY_BRANCH } else { REPLY_START }
}

const TOOL_INDENT: &str = "    ";
const OUTPUT_INDENT: &str = "      ";

fn prefixes(tone: &Tone) -> (&'static str, &'static str) {
    match tone {
        Tone::Reply(_) => (REPLY_START, " │  "),
        Tone::Question => (" ● ", " │ "),
        Tone::Edit => (meter::EDIT_LEAD, " │ "),
        Tone::Summary { in_reply: true, .. } => (" │  ", " │  "),
        Tone::Summary { .. } => (TOOL_INDENT, TOOL_INDENT),
        Tone::Receipt | Tone::Failed => (" ╰─ ", "    "),
        Tone::Report { .. } => ("  ", "  "),
        Tone::Info => ("   ", "   "),
        _ => ("", ""),
    }
}

impl Tone {
    fn wrapped(self, wrapped: bool) -> Self {
        if wrapped {
            Self::Wrapped {
                inner: Box::new(self),
                body: None,
            }
        } else {
            self
        }
    }
    fn base(&self) -> &Self {
        if let Self::Wrapped { inner, .. } = self {
            inner
        } else {
            self
        }
    }
    fn body_range(&self, text: &str) -> std::ops::Range<usize> {
        if let Self::Wrapped { body: Some(at), .. } = self {
            return *at..text.len();
        }
        let count = match self.base() {
            Self::UserTop | Self::UserBottom => return 0..0,
            Self::User(body) => return body.clone(),
            Self::ToolOutput if text.starts_with(OUTPUT_INDENT) || text.starts_with(" │    ") => {
                OUTPUT_INDENT.len()
            }
            Self::ToolOutput | Self::Gap => 2,
            Self::Tool(_) => TOOL_INDENT.len(),
            tone => prefixes(tone).0.chars().count(),
        };
        let start = text
            .char_indices()
            .nth(count)
            .map_or(text.len(), |(n, _)| n);
        start..text.len()
    }
}
fn gutter(text: &str, tone: &Tone, width: usize, limit: usize) -> Vec<(String, Tone)> {
    let (first, rest) = prefixes(tone);
    let room = width.saturating_sub(layout::cells(first)).max(1);
    let mut lines = Vec::new();
    let mut parts = text.rsplit('\n');
    for part in parts.by_ref() {
        lines.extend(wrap(part, room).into_iter().enumerate().rev());
        if lines.len() >= limit {
            break;
        }
    }
    let has_start = lines.len() <= limit && parts.next().is_none();
    lines.truncate(limit);
    lines.reverse();
    lines
        .into_iter()
        .enumerate()
        .map(|(i, (j, text))| {
            let prefix = if i == 0 && has_start { first } else { rest };
            (format!("{prefix}{text}"), tone.clone().wrapped(j > 0))
        })
        .collect()
}

struct Queued {
    route: Option<Box<Config>>,
    draft: String,
    prompt: String,
    answer: Option<questions::QueuedAnswer>,
}

struct Active {
    questions: mpsc::UnboundedReceiver<frabhand::agent::questions::Pending>,
    dir: PathBuf,
    config: Config,
    pending: Option<Config>,
    chose_model: bool,
    chose_effort: bool,
    handle: JoinHandle<(Agent, Result<String>)>,
    cancel: Option<oneshot::Sender<()>>,
    steer: mpsc::Sender<String>,
    live_steering: bool,
    shell: UserShell,
}

impl Active {
    fn enqueue(&self, queue: &mut VecDeque<Queued>, mut item: Queued) {
        item.route = Some(Box::new(self.next_config().clone()));
        queue.push_back(item);
    }

    fn next_config(&self) -> &Config {
        self.pending.as_ref().unwrap_or(&self.config)
    }

    fn choose_model(&mut self, home: &Path, model: &str, view: &mut View) {
        self.choose(home, Some(model), None, view);
    }

    fn choose(&mut self, home: &Path, model: Option<&str>, effort: Option<&str>, view: &mut View) {
        let base = self.next_config();
        match models::selection(home, base.clone(), model, effort) {
            Ok(cfg) => {
                let before = crate::interactive::effort_label(home, base, "default");
                let after = crate::interactive::effort_label(home, &cfg, "default");
                let level = if before == after {
                    after
                } else {
                    format!("{before} → {after}")
                };
                self.chose_model |= model.is_some();
                self.chose_effort |= effort.is_some();
                view.styled(&format!("Next turn: {} · {level}", cfg.model), Tone::Info);
                self.pending = Some(cfg);
            }
            Err(error) => view.add(&error.to_string()),
        }
    }
}

fn select_route(
    agent: &mut Option<Agent>,
    active: &mut Option<Active>,
    target: Config,
    model: &str,
    view: &mut View,
    cache: &mut ModelCache,
    overrides: &mut frabhand::config::Settings,
) -> Result<()> {
    let current = active
        .as_ref()
        .map(Active::next_config)
        .or_else(|| agent.as_ref().map(|a| &a.session.config))
        .context("No active session")?;
    let home = &cache.home;
    let changed = target.connection_id != current.connection_id;
    let config = if changed {
        let cfg = frabhand::connections::routed_model(home, current, target, model)?;
        model_cache::check_route(home, &cache.store, &cfg)?;
        cfg
    } else {
        models::selection(home, current.clone(), Some(model), None)?
    };
    let label = frabhand::connections::label(home, &config).unwrap_or_default();
    let info = format!("{} · {}", config.model, label);
    if let Some(job) = active {
        job.pending = Some(config);
        job.chose_model = true;
        view.styled(
            &format!("{}: {info}", view.language.label("Next turn")),
            Tone::Info,
        );
    } else if let Some(agent) = agent {
        if changed {
            agent.session.switch_config(config)?;
        } else {
            crate::interactive::switch_choice(&mut agent.session, config, overrides, true, false)?;
        }
        cache.remember(&agent.session.config);
        view.status_line.trigger(&agent.session);
        refresh_view(view, agent);
        view.styled(
            &format!("{}: {info}", view.language.label("Model")),
            Tone::Info,
        );
    }
    Ok(())
}

struct ShellJob {
    handle: JoinHandle<Result<String>>,
    command: String,
    share: bool,
}

impl Drop for ShellJob {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn settings(home: &Path) -> Value {
    frabhand::config::document(home)
        .map(Value::Object)
        .unwrap_or_default()
}

fn command_history(home: &Path, cwd: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(cwd.as_os_str().as_encoded_bytes());
    home.join("history")
        .join(format!("{}.json", data_encoding::HEXLOWER.encode(&hash)))
}

// Once the original paste or attachment marker is gone, keep its literal interpretation on recall.
fn recall_text(text: &str, literal: bool) -> Cow<'_, str> {
    if literal && text.starts_with(['!', '/']) {
        Cow::Owned(format!(" {text}"))
    } else {
        Cow::Borrowed(text)
    }
}

fn history_append(path: &Path, value: &str) -> Result<()> {
    let root = path.parent().context("history directory")?;
    frabhand::session::private_dir(root)?;
    let lock = frabhand::session::private_file(&path.with_extension("lock"), false)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut history = history_read(path);
    if history.last().is_some_and(|previous| previous == value) {
        return Ok(());
    }
    if history.len() >= 300 {
        history.remove(0);
    }
    history.push(value.into());
    frabhand::session::write_json(path, &history)
}

fn history_read(path: &Path) -> Vec<String> {
    std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

fn login_choices() -> Vec<String> {
    [
        "Continue with ChatGPT",
        "Paste an OpenAI API key",
        "Paste an Anthropic API key",
        "Another service or gateway",
        "Continue with GitHub Copilot",
    ]
    .map(str::to_owned)
    .into()
}

fn other_services() -> Vec<String> {
    frabhand::services::names()
        .filter(|s| !matches!(*s, "openai" | "anthropic"))
        .chain(["vertex", "vertex-claude", "A gateway or a local server"])
        .map(str::to_owned)
        .collect()
}

fn preference_picker(name: &str, home: &Path, view: &mut View) -> Option<Picker> {
    let (kind, key, values): (_, _, &[&str]) = match name {
        "/context-animation" => (
            PickerKind::Select("/context-animation", "Context animation"),
            "context_animation",
            &crate::interactive::ANIMATIONS,
        ),
        "/language" => (
            PickerKind::Select("/language", "Language"),
            "language",
            &["en", "ko"],
        ),
        "/theme" => (
            PickerKind::Select("/theme", "Theme"),
            "theme",
            &["auto", "dark", "light"],
        ),
        "/thinking" => (
            PickerKind::Select("/thinking", "Reasoning summaries"),
            "show_thinking",
            &["titles", "full", "off"],
        ),
        _ => return None,
    };
    let prefs = settings(home);
    let current = prefs[key]
        .as_str()
        .filter(|v| values.contains(v))
        .unwrap_or(values[0]);
    let mut picker = Picker::new(kind, values.iter().map(|s| (*s).to_owned()).collect(), view);
    picker.focus_current(current, view);
    Some(picker)
}

fn command_picker(
    name: &str,
    agent: &Agent,
    cache: &mut ModelCache,
    view: &mut View,
) -> Result<Option<Picker>> {
    let (kind, choices) = match name {
        "/model" => return Ok(Some(cache.picker(&agent.session.config, view))),
        "/connection" => (
            PickerKind::Select("/connection", "Switch connection"),
            frabhand::connections::list(agent.session.home())?
                .into_iter()
                .map(|(id, name)| format!("{id}  {name}"))
                .collect(),
        ),
        "/effort" => (
            PickerKind::Select("/effort", "Reasoning effort"),
            models::efforts(agent.session.home(), &agent.session.config)
                .into_iter()
                .map(str::to_owned)
                .collect(),
        ),
        "/remove-dir" => {
            let paths =
                crate::interactive::folders::list(agent.session.home(), &agent.session.info.cwd);
            if paths.is_empty() {
                anyhow::bail!("No additional folders.");
            }
            (
                PickerKind::Select("/remove-dir", "Remove a folder from @ completion"),
                paths,
            )
        }
        "/resume" => (RESUME, session_choices(agent, false)?),
        "/trash" => (TRASH, trash_choices(agent.session.home(), view.language)?),
        "/login" => {
            let title = if agent.store.has_api_credentials(&agent.session.config)? {
                "Sign in"
            } else {
                SETUP_TITLE
            };
            (PickerKind::Select("/login", title), login_choices())
        }
        _ => return Ok(None),
    };
    let mut picker = Picker::new(kind, choices, view);
    let cfg = &agent.session.config;
    if matches!(name, "/resume" | "/trash") {
        // Ctrl+T can enter Resume from Trash. Keep the live session out of the selectable rows.
        picker.active_session = Some(session_row(
            &agent.session.info,
            false,
            &settings(agent.session.home())["project_aliases"],
        ));
    }
    match name {
        "/effort" => {
            picker.effort_fast = models::fast_enabled(agent.session.home(), cfg);
            picker.focus_current(cfg.reasoning_effort.as_deref().unwrap_or("none"), view);
        }
        "/connection" => {
            picker.focus_current(cfg.connection_id.as_deref().unwrap_or("current"), view)
        }
        _ => {
            picker.update(view);
        }
    }
    Ok(Some(picker))
}

fn trash_choices(home: &Path, ui: Language) -> Result<Vec<String>> {
    let mut rows = Vec::new();
    for info in frabhand::session::trash_list(home)? {
        // The picker separates the ID from display metadata with a double space.
        ensure!(
            !info.id.contains(char::is_whitespace),
            "Invalid trash entry ID"
        );
        let dir = home.join("trash").join(&info.id);
        let time = crate::maintenance::trashed_at(&dir).unwrap_or(info.updated);
        let title = info.title.as_deref().unwrap_or_else(|| {
            ui.label(if info.known_empty() {
                "(empty session)"
            } else {
                "(untitled)"
            })
        });
        let folder = info
            .cwd
            .to_string_lossy()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        rows.push((
            time,
            format!("{}  {} · {folder}  {title}", info.id, layout::ago(time)),
        ));
    }
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

fn session_row(info: &frabhand::session::Info, all: bool, aliases: &Value) -> String {
    let pin = if info.pinned { "★ · " } else { "" };
    let label = crate::interactive::folders::alias(aliases, &info.cwd);
    let alias = label
        .map(|name| {
            format!(
                " · {}",
                name.split_whitespace().collect::<Vec<_>>().join(" ")
            )
        })
        .unwrap_or_default();
    let folder = if all || label.is_some() {
        format!(
            " · {}",
            info.cwd
                .display()
                .to_string()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        )
    } else {
        String::new()
    };
    let suffix = if info.calls == 1 { "" } else { "s" };
    format!(
        "{}  {pin}{} · {} · {} call{suffix}{alias}{folder}  {}",
        info.id,
        if info.unfinished {
            "unfinished"
        } else {
            &info.status
        },
        match info.status.as_str() {
            "running" => format!(
                "▶ {}",
                layout::duration(
                    (frabhand::session::now() - info.turn_started.unwrap_or(info.updated)).max(0.)
                        as u64
                )
            ),
            "waiting_user_input" => format!("? {}", layout::ago(info.message_time())),
            _ => layout::ago(info.message_time()),
        },
        info.calls,
        info.title.as_deref().unwrap_or("(untitled)")
    )
}

fn session_choices(agent: &Agent, all: bool) -> Result<Vec<String>> {
    let home = agent.session.home();
    let cwd = (!all).then_some(agent.session.info.cwd.as_path());
    let mut sessions = frabhand::session::resumable(home, cwd)?;
    sessions.sort_by_key(|info| !info.pinned);
    let prefs = settings(home);
    Ok(sessions
        .into_iter()
        .filter(|info| info.id != agent.session.info.id)
        .map(|info| session_row(&info, all, &prefs["project_aliases"]))
        .chain(crate::import::choices(home, cwd))
        .collect())
}

fn selection_command(name: &str, selected: &str) -> String {
    let arg = match (name, selected) {
        ("/login", "Continue with ChatGPT") => "chatgpt",
        ("/login", "Paste an OpenAI API key") => "openai",
        ("/login", "Paste an Anthropic API key") => "anthropic",
        ("/login", "Continue with GitHub Copilot") => "copilot",
        ("/resume" | "/connection", selected) => {
            selected.split_whitespace().next().unwrap_or_default()
        }
        _ => selected,
    };
    format!("{name} {arg}")
}

fn refresh_view(view: &mut View, agent: &Agent) {
    let prefs = settings(agent.session.home());
    view.refresh_footer(agent);
    view.appearance(&prefs);
}

fn jump_message(view: &mut View, older: bool) {
    let (cols, _) = terminal::size().unwrap_or((80, 24));
    let rows = view.scroll_rows(usize::from(cols).max(1), usize::MAX);
    // Leave the last viewport row for the scroll hint, not the bottom of the message.
    let marks = rows.iter().rev().enumerate().filter_map(|(i, (_, tone))| {
        matches!(tone, Tone::UserBottom).then_some(i.saturating_sub(1))
    });
    view.scroll = if older {
        marks
            .filter(|i| *i > view.scroll)
            .min()
            .unwrap_or(view.scroll)
    } else {
        marks.filter(|i| *i < view.scroll).max().unwrap_or(0)
    };
    view.dirty = true;
}

pub(crate) fn slash_name(text: &str) -> Option<&str> {
    let name = text.split_whitespace().next()?.strip_prefix('/')?;
    (!name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b)))
    .then_some(name)
}

fn help(view: &mut View) {
    for &(group, name, about) in layout::COMMANDS {
        if !group.is_empty() {
            view.gap(false);
            view.styled(view.language.label(group), Tone::Info);
        }
        view.styled(
            &format!("  {name:<13} {}", view.language.label(about)),
            Tone::Info,
        );
    }
    for (name, about) in &view.commands.clone() {
        if !layout::COMMANDS.iter().any(|&(_, cmd, _)| name == cmd) {
            view.styled(&format!("  {name:<13} {about}"), Tone::Info);
        }
    }
    view.gap(false);
    view.styled(
        view.language
            .label("Keys · ? for shortcuts · Ctrl+G edits draft · Esc twice stops the model"),
        Tone::Info,
    );
}

pub async fn run(
    home: PathBuf,
    agent: Agent,
    images: Vec<PathBuf>,
    initial: Option<String>,
    overrides: &mut frabhand::config::Settings,
    mut sleep: crate::prevent_sleep::PreventSleep,
    launch_dir: &Path,
) -> Result<Option<std::process::Command>> {
    let mut updates = reload::Watcher::new(&home);
    let mut screen = Screen::enter()?;
    let status_setting = settings(&home)["osc_7501"].as_bool();
    let mut status =
        program_status::Reporter::new(io::stdout(), &agent.session.info, status_setting);
    let mut probe = theme::Probe::new(status.querying());
    let mut keys = input::Reader::default();
    let mut mouse = settings(&home)["mouse"].as_bool().unwrap_or(true);
    screen.mouse(mouse)?;
    let mut cwd = agent.session.info.cwd.clone();
    let mut view = View::new(&agent);
    if std::env::var_os("HC_TERMINAL_ID").is_some_and(|id| !id.is_empty()) {
        status.enable_herdr_title(view.language.label("New session"));
    }
    view.status_line.trigger(&agent.session);
    let store = agent.store.clone();
    let mut cache = ModelCache::new(&agent);
    models::sync_later(&home, agent.http.clone());
    let setup = initial.is_none()
        && !agent
            .store
            .has_api_credentials(&agent.session.config)
            .unwrap_or(true);
    if !setup {
        cache.warm(&agent.session.config);
    }
    let mut agent = Some(agent);
    let mut active: Option<Active> = None;
    let tx = Events::default();
    // A positional message is terminal input, not a direct model request. In particular,
    // !! must stay local and a partial slash command must never be autocompleted here.
    let mut submit_initial = initial.is_some();
    if let Some(text) = initial {
        view.input.set(&text);
        view.menu_closed = true;
    }
    for path in images {
        view.input.attach(path, None);
    }
    let mut quitting = false;
    let mut edit_prefix = false;
    let mut picker = if setup {
        Some(Picker::open(
            PickerKind::Select("/login", SETUP_TITLE),
            login_choices(),
            &mut view,
        ))
    } else {
        None
    };
    let mut vim = settings(&home)["editor_mode"] == "vim";
    let mut insert = true;
    let mut queued = VecDeque::<Queued>::new();
    let mut shell: Option<ShellJob> = None;
    let mut shell_note = None;
    let mut next: Option<tokio::task::JoinHandle<Result<String>>> = None;
    let mut title = title::Pending::default();
    let mut requested = false;
    let mut finished = None;
    let mut motion_tick = interval(Duration::from_secs_f64(1. / 60.));
    motion_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tick = interval(Duration::from_millis(30));
    let mut input_tick = interval(Duration::from_millis(12));
    input_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let stopping = quitting || active.as_ref().is_some_and(|job| job.cancel.is_none());
        if stopping {
            view.clear_questions();
            view.end_motion();
        } else if let Some(job) = active.as_mut() {
            view.receive_questions(job);
        }
        if !stopping && picker.is_none() {
            view.show_new_question();
        }
        status.update(
            agent.as_ref().map(|a| &a.session.info),
            view.blocked_on_question(),
            probe.status_reply.take(),
        );
        let working = (active.is_some() && finished.is_none())
            || shell.is_some()
            || next.is_some()
            || title.running();
        if let Err(error) = sleep.update(working) {
            view.add(&format!("Cannot prevent sleep: {error:#}"));
        }
        if let Some(palette) = probe.auto_palette(&mut screen.0, view.auto_theme)?
            && view.palette != palette
        {
            view.palette = palette;
            view.dirty = true;
        }
        if view.dirty {
            view.refresh_files(&cwd, &home);
        }
        view.draw(&mut screen, &queued)?;
        tokio::select! {
            _ = syntax::READY.notified() => {
                view.dirty |= view.live.refresh();
                for line in &mut view.lines {
                    if let Scrollback::Reply { body, .. } = line && body.refresh() {
                        view.window = None;
                        view.dirty = true;
                    }
                }
            }
            result = title.receive(), if agent.is_some() => {
                if let Some(current) = agent.as_mut() {
                    result.apply(&mut current.session);
                }
            }
            suggestion = async {
                match next.as_mut() {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            } => {
                next = None;
                if active.is_none() && view.input.chars.is_empty() && picker.is_none() {
                    match suggestion {
                        Ok(Ok(text)) => {
                            view.next_prompt = Some(text);
                            view.status("Next prompt · Tab or → to edit · Esc to dismiss");
                        }
                        Ok(Err(error)) if requested => view.add(&format!("Next: {error}")),
                        _ => (),
                    }
                }
            }
            loaded = cache.next() => {
                if let Some(search) = &mut picker {
                    let cfg = active.as_ref().map(Active::next_config)
                        .unwrap_or_else(|| &agent.as_ref().unwrap().session.config);
                    cache.finish(search, loaded, cfg, &mut view);
                }
            }
            result = async {
                match &mut shell {
                    Some(job) => (&mut job.handle).await,
                    None => std::future::pending().await,
                }
            } => {
                let job = shell.take().unwrap();
                match result? {
                    Ok(output) => {
                        view.add(&output);
                        if job.share {
                            let note = Agent::shell_note(&job.command, &output);
                            if let Some(agent) = &mut agent {
                                if let Err(error) = agent.record_shell(&note) { view.add(&error.to_string()); }
                            } else if active.as_ref().is_none_or(|job| job.steer.try_send(note.clone()).is_err())
                            {
                                shell_note = Some(note);
                            } else {
                                view.steering.push_back(None);
                            }
                        }
                    }
                    Err(error) => view.add(&format!("Shell: {error:#}")),
                }
                view.status(if active.is_some() { "Working…" } else { "Ready" });
            }
            result = async {
                if let Some(result) = finished.take() { return Ok(result); }
                match &mut active {
                    Some(job) => (&mut job.handle).await,
                    None => std::future::pending().await,
                }
            }, if finished.is_none() || !view.staging() => {
                // Drain even a turn that fit in one frame before deciding whether its receipt must wait.
                tx.drain(&mut view);
                let result = result?;
                if view.staging() && !stopping && result.1.is_ok() {
                    finished = Some(result);
                    continue;
                }
                if view.staging() { view.end_motion(); }
                if let Some(job)=active.as_mut(){view.receive_questions(job);}
                if result.1.is_err() || stopping {view.clear_questions();}
                let pending = active.take().and_then(|mut job| {
                    job.pending.take().map(|cfg| (cfg, job.chose_model, job.chose_effort))
                });
                let (mut completed, result) = result;
                if let Some(note) = shell_note.take()
                    && let Err(error) = completed.record_shell(&note) { view.add(&error.to_string()); }
                if view.turn.is_some_and(|start| start.elapsed() >= Duration::from_secs(30)) && !quitting {
                    let prefs = settings(&home);
                    match prefs["notify"].as_str() {
                        Some("off") => (),
                        #[cfg(target_os = "macos")]
                        Some("system") => {
                            tokio::spawn(async {
                                let _ = tokio::process::Command::new("osascript")
                                    .args(["-e", r#"display notification "Turn finished" with title "frabhand""#])
                                    .status().await;
                            });
                        }
                        _ => execute!(screen.0, Print(char::from(7)))?,
                    }
                }
                status.finish(&result);
                view.finish_turn(&result);
                if result.is_ok() && !quitting {
                    title.start(&completed);
                }
                // A later model selection applies to future input, not an already accepted queued message.
                let mut deferred = None;
                let queued_route = if result.is_ok() && !stopping {
                    queued.front_mut().and_then(|q|q.route.take()).map(|cfg|*cfg)
                } else {None};
                let switched = if let Some(route) = queued_route {
                    deferred = pending;
                    let current=&completed.session.config;
                    if route.connection_id==current.connection_id && route.model==current.model
                        && route.reasoning_effort==current.reasoning_effort
                        && route.chatgpt_fast==current.chatgpt_fast {
                        None
                    } else {Some((route,false,false))}
                } else {pending};
                let switched = switched.map(|(cfg, model, effort)| {
                    if cfg.connection_id != completed.session.config.connection_id {
                        model_cache::check_route(&home, &store, &cfg)?;
                        completed.session.switch_config(cfg)?;
                    } else {
                        crate::interactive::switch_choice(&mut completed.session, cfg, overrides, model, effort)?;
                    }
                    if model { cache.remember(&completed.session.config); }
                    Ok::<(), anyhow::Error>(())
                }).transpose();
                if let Err(error) = &switched {
                    view.add(&format!("Could not change model: {error:#}"));
                }
                view.refresh_footer(&completed);
                if !quitting { view.status_line.trigger(&completed.session); }
                agent = Some(completed);
                if quitting { break; }
                if stopping || result.is_err() || switched.is_err() {
                    view.return_unsent(&mut queued,picker.as_mut());
                } else if let Some(queued) = queued.pop_front() {
                    // Never discover attachments or expand a modified command after Enter.
                    let prompt = view.display_queued(queued);
                    view.start_turn();
                    let mut job=begin(agent.take().unwrap(), Some(prompt), Vec::new(), tx.clone());
                    if let Some((cfg,model,effort))=deferred {
                        job.pending=Some(cfg);job.chose_model=model;job.chose_effort=effort;
                    }
                    active=Some(job);
                } else if view.input.chars.is_empty() && picker.is_none() && !view.answering()
                    && shell.is_none() && settings(&home)["next_question"] == true
                {
                    requested = false;
                    next = Some(tokio::spawn(crate::interactive::follow_up(agent.as_ref().unwrap())));
                }
            }
            _ = motion_tick.tick(), if view.staging() => {
                view.tick_motion();
                if !view.dirty && let Some(motion) = &view.transition {
                    let mut out = io::BufWriter::new(&mut screen.0);
                    screen.2.redraw_stage(&mut out, |rows, width, origin| {
                        motion.draw(rows, width, origin, view.footer.block(), view.palette)
                    })?;
                }
            }
            _ = tick.tick() => {
                let idle = agent.as_ref().filter(|_| !working && !quitting).map(|a| &a.session);
                view.dirty |= view.status_line.poll(idle);
                tx.drain(&mut view);
                if !view.staging() { view.tick_motion(); }
                view.expire_notices(Instant::now());
                if let Some(turn) = view.turn {
                    let frame = turn.elapsed().as_millis()/100;
                    if !view.dirty && frame != view.shown_frame {
                        let mut out = io::BufWriter::new(&mut screen.0);
                        screen.2.redraw_activity(&mut out, |rows, width| {
                            let activity = view.activity(width, rows.len(), &queued);
                            for (row, line) in rows.iter_mut().zip(&activity) {
                                view.draw_activity(row, line);
                            }
                        })?;
                    }
                    view.shown_frame = frame;
                }
            }
            _ = input_tick.tick(), if !quitting => {
                let startup = std::mem::take(&mut submit_initial);
                let input = if startup {
                    Some((Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), 1))
                } else { probe.batch(|| keys.next())? };
                // Drain real input first. Never hand off a queued event, partial paste or unfinished turn.
                let Some((input, repeats)) = input else {
                    if let Some(watcher) = &mut updates {
                        if working || active.is_some() || finished.is_some() || picker.is_some()
                            || !queued.is_empty() || shell_note.is_some() || edit_prefix || keys.incomplete()
                            || probe.incomplete()
                            || !view.reload_ready() || agent.as_ref().is_none_or(|a| a.session.info.unfinished)
                        {
                            watcher.busy();
                        } else if !view.status_line.running()
                            && let Some(session) = agent.as_ref().map(|a| &a.session)
                            && let Some(result) = watcher.poll(session, launch_dir)
                        {
                            match result {
                                Ok(command) => return Ok(Some(command)),
                                Err(error) => view.status(&format!("Reload skipped: {error}")),
                            }
                        }
                    }
                    continue;
                };
                if let Some(watcher) = &mut updates { watcher.busy(); }
                let key = match input {
                    Event::Resize(..) => {
                        screen.2.invalidate();
                        view.dirty = true;
                        continue;
                    }
                    Event::Mouse(event) if mouse && view.question_click(event) => {
                        KeyEvent::new(KeyCode::Enter,KeyModifiers::NONE)
                    }
                    Event::Mouse(event) if mouse => {
                        if matches!(event.kind, event::MouseEventKind::Down(_)) { view.reset_confirmation(); }
                        if view.link_event(event).await { continue; }
                        if let Some(text) = view.mouse_event(event, repeats) {
                            view.copy(&text).await;
                        }
                        continue;
                    }
                    Event::Paste(text) if view.answering() => {
                        view.input.insert(ansi::draft(&text).chars());
                        view.dirty=true;
                        continue;
                    }
                    Event::Paste(text) if text.is_empty() && picker.is_none() => {
                        view.attach_clipboard().await;
                        continue;
                    }
                    Event::Paste(text) => {
                        view.reset_confirmation();
                        if picker.as_ref().is_some_and(|p| p.kind.simple()) { continue; }
                        if let Some(pending) = next.take() { pending.abort(); }
                        view.menu_closed = false;
                        view.menu_index = 0;
                        let text = ansi::draft(&text);
                        if picker.is_none() { view.input.paste(text); }
                        else { view.input.insert(text.chars()); }
                        if let Some(picker) = &mut picker {
                            picker.moving = false;
                            picker.index = 0;
                            picker.update(&mut view);
                        }
                        view.dirty = true;
                        continue;
                    }
                    Event::Key(key) if key.code == KeyCode::Esc && key.kind != KeyEventKind::Press => continue,
                    Event::Key(key) if key.kind != KeyEventKind::Release => key,
                    _ => continue,
                };
                let KeyEvent { code, modifiers, .. } = key;
                view.before_key(key);
                // Any edit, turn or session switch invalidates an in-flight suggestion.
                if let Some(pending) = next.take() { pending.abort(); }
                if view.input.chars.is_empty() && picker.is_none() && !view.answering()
                    && let Some(prompt) = &view.next_prompt {
                    view.dirty = true;
                    if modifiers.is_empty() && matches!(code, KeyCode::Tab | KeyCode::Right) {
                        view.input.set(prompt);
                        view.next_prompt = None;
                        view.status("Edit the draft or press Enter to send");
                        continue;
                    }
                    if code == KeyCode::Esc { view.next_prompt=None; continue; }
                }
                let ctrl = modifiers.contains(KeyModifiers::CONTROL);
                let alt = modifiers.contains(KeyModifiers::ALT);
                if view.answering() && ctrl && code == KeyCode::Char('c') {
                    view.answer_key(KeyCode::Esc,modifiers)?;
                } else if view.answering() || (picker.is_none() && (code == KeyCode::F(2)
                    || alt && code == KeyCode::Char('q'))) {
                    match view.answer_key(code, modifiers) {
                        Ok(Some(reply)) if active.is_some() => active.as_ref().unwrap().enqueue(&mut queued,reply),
                        Ok(Some(reply)) => {
                            let prompt = view.display_queued(reply);
                            view.start_turn();
                            active = Some(begin(agent.take().unwrap(), Some(prompt), vec![], tx.clone()));
                        }
                        Err(error)=>view.status(&error.to_string()),
                        Ok(None)=>(),
                    }
                    continue;
                }
                if let Some(search) = &mut picker {
                    if matches!(search.kind, PickerKind::Conversation) && code == KeyCode::Tab {
                        search.include_work = !search.include_work;
                        search.index = 0;
                        search.moving = false;
                        search.update(&mut view);
                        continue;
                    }
                    if search.routes.is_some() && !ctrl && (matches!(code,KeyCode::Tab | KeyCode::BackTab)
                        || view.input.chars.is_empty() && matches!(code,KeyCode::Left | KeyCode::Right)) {
                        search.change_tab(matches!(code,KeyCode::Left | KeyCode::BackTab), &mut view);
                        continue;
                    }
                    if matches!(search.kind, PickerKind::Model) && ctrl && code == KeyCode::Char('r') {
                        let cfg = active.as_ref().map(Active::next_config)
                            .unwrap_or_else(|| &agent.as_ref().unwrap().session.config);
                        cache.refresh(search, cfg, &mut view);
                        continue;
                    }
                    if matches!(search.kind, PickerKind::Select("/resume" | "/trash", _))
                        && let Some(current) = &agent {
                            match search.resume_key(&mut view, current, code, ctrl) {
                                Ok(true) => continue,
                                Err(error) => { view.add(&error.to_string()); continue; }
                                Ok(false) => (),
                            }
                        }
                    if code == KeyCode::Esc || (ctrl && code == KeyCode::Char('c')) {
                        let search = picker.take().unwrap();
                        if view.find.take().is_none() {view.scroll = search.scroll;}
                        view.input = search.draft;
                        view.modal = None;
                        view.status("");
                        if matches!(search.kind, PickerKind::Select("/rewind" | "/confirm-rewind", _)) {
                            view.add(view.language.label("Rewind cancelled."));
                        }
                    } else if code == KeyCode::Enter && !matches!(search.kind, PickerKind::Conversation) {
                        let selected = search.update(&mut view);
                        if matches!(search.kind, PickerKind::Select("/rewind", _)) {
                            if let Some((n, text)) = selected.as_deref().and_then(|s| s.split_once("  ")) {
                                search.rewind_target = Some((n.parse()?, text.to_owned()));
                                search.kind = PickerKind::Select("/confirm-rewind", "Rewind conversation to before this message?");
                                search.choices = vec!["Never mind".into(), "Restore conversation".into()];
                                search.index = 0;
                                view.input.take();
                                search.update(&mut view);
                            }
                            continue;
                        }
                        let query = view.input.text();
                        let mut search = picker.take().unwrap();
                        view.input = std::mem::take(&mut search.draft);
                        view.modal = None;
                        view.status("");
                        if search.routes.is_some() {
                            match search.route_target(selected.as_deref(), &query) {
                                Ok(Some((target,model))) => {
                                    let result = select_route(&mut agent, &mut active, target, &model,
                                        &mut view, &mut cache, overrides);
                                    if let Err(error) = result {view.add(view.language.label(&error.to_string()));}
                                }
                                Err(error) => view.add(&error.to_string()),
                                Ok(None) => (),
                            }
                        } else if let Some((turn, _)) = search.rewind_target.take() {
                            if selected.as_deref() == Some("Restore conversation") && let Some(current) = agent.as_mut() {
                                let result = crate::terminal_rewind::rewind(&mut current.session, turn);
                                show_rewind(&mut view, current, result);
                            } else {view.add(view.language.label("Rewind cancelled."));}
                        } else if matches!(search.kind, PickerKind::History) {
                            if let Some(selected) = selected { view.input.set(&selected); }
                        } else if matches!(search.kind, PickerKind::Select("/copy", _)) {
                            if let Some(text) = selected.as_deref().and_then(|row|search.code(row)) { view.copy(text).await; }
                        } else if matches!(search.kind, PickerKind::Select("/prevent-sleep", _)) {
                            if let Some(value) = selected {
                                match sleep.command(&home, &value) {
                                    Ok(message) => view.styled(&message, Tone::Info),
                                    Err(error) => view.add(&error.to_string()),
                                }
                            }
                        } else if let PickerKind::Select(cmd @ ("/language" | "/thinking" | "/theme" | "/context-animation"), _)
                            = search.kind {
                            if let Some(value) = selected {
                                match crate::interactive::preference(&home, cmd, &value) {
                                    Ok(message) => {
                                        view.appearance(&settings(&home));
                                        view.styled(&view.language.message(&message), Tone::Info);
                                    }
                                    Err(error) => view.add(&error.to_string()),
                                }
                            }
                        } else if let Some(job) = active.as_mut() {
                            if matches!(search.kind, PickerKind::Model) {
                                let model = selected.as_deref().unwrap_or(query.trim());
                                if !model.is_empty() { job.choose_model(&home, model, &mut view); }
                            }
                        } else if let Some(current) = agent.as_mut() {
                            if let Some("Another service or gateway") = selected.as_deref()
                                && matches!(search.kind, PickerKind::Select("/login", _)) {
                                    picker = Some(Picker::open(PickerKind::Select("/login", "Which service?"),
                                        other_services(), &mut view));
                                    continue;
                                }
                            let command = match search.kind {
                                PickerKind::Model => {
                                    let model = selected.as_deref().unwrap_or(query.trim());
                                    (!model.is_empty()).then(|| format!("/model {model}"))
                                }
                                PickerKind::Select(name, _) => selected.as_deref().map(|s| selection_command(name, s)),
                                _ => None,
                            };
                            if let Some(command) = command {
                                let login = command.starts_with("/login ");
                                let old = current.session.info.id.clone();
                                let response = if login {
                                    drop(screen);
                                    cache.clear();
                                    let response = crate::interactive::command(current, &command, overrides).await;
                                    screen = Screen::enter()?;
                                    screen.mouse(mouse)?;
                                    response
                                } else { crate::interactive::command(current, &command, overrides).await };
                                if response.is_ok() && command.starts_with("/model ") {
                                    cache.remember(&current.session.config);
                                }
                                if response.is_ok() && (login || command.starts_with("/connection ")
                                    || old != current.session.info.id) {
                                    cache.warm(&current.session.config);
                                }
                                if old != current.session.info.id {
                                    cwd.clone_from(&current.session.info.cwd);
                                    view.switch_session(current);
                                } else if response.is_ok() && matches!(command.split_whitespace().next(),
                                    Some("/model" | "/effort" | "/connection" | "/login")) {
                                    view.status_line.trigger(&current.session);
                                }
                                refresh_view(&mut view, current);
                                let message = response.unwrap_or_else(|error| Some(error.to_string()));
                                if let Some(message) = message { view.styled(&view.language.message(&message), Tone::Info); }
                            }
                        }
                    } else if matches!(search.kind, PickerKind::Conversation) &&
                        (code == KeyCode::Enter || search.moving && matches!(code, KeyCode::Char('n' | 'N'))) {
                        if let Some(hits) = &view.find {
                            let count = hits.total.max(1);
                            let step = match (search.moving, code) {
                                (false, _) => 0,
                                (_, KeyCode::Char('N')) => count - 1,
                                _ => 1,
                            };
                            search.index = (hits.reverse_index() + step) % count;
                        }
                        search.moving = true;
                        search.update(&mut view);
                    } else if code == KeyCode::Down || (code == KeyCode::Char('r') && ctrl) {
                        search.index += 1;
                        if search.update(&mut view).is_none() { search.index = 0; search.update(&mut view); }
                    } else if code == KeyCode::Up {
                        search.index = search.index.saturating_sub(1);
                        search.update(&mut view);
                    } else if !search.kind.simple() && !ctrl && view.input.edit(code) {
                        search.moving = false;
                        search.index = 0;
                        search.update(&mut view);
                    }
                    continue;
                }
                let normal = vim && !insert;
                if view.shortcut(key, normal) { continue; }
                let kind = match code {
                    KeyCode::Char('r') if ctrl => Some(PickerKind::History),
                    KeyCode::Char('f') if ctrl => Some(PickerKind::Conversation),
                    KeyCode::Char('p') if alt => Some(PickerKind::Model),
                    _ => None,
                };
                if let Some(kind) = kind {
                    let choices = match kind {
                        PickerKind::History => history_read(&command_history(&home, &cwd)),
                        PickerKind::Conversation | PickerKind::Select(..) => Vec::new(),
                        PickerKind::Model => {
                            let cfg = active.as_ref().map(Active::next_config)
                                .unwrap_or_else(|| &agent.as_ref().unwrap().session.config);
                            picker = Some(cache.picker(cfg, &mut view));
                            view.status("");
                            continue;
                        }
                    };
                    picker = Some(Picker::open(kind, choices, &mut view));
                    view.status("");
                    continue;
                }
                if code == KeyCode::Esc && active.is_none() && shell.is_none()
                    && view.confirm(Shortcut::Escape, Instant::now())
                {
                    if view.input.chars.is_empty() {
                        if let Some(agent) = &mut agent {
                            picker = Picker::rewind(agent, &mut view);
                        }
                    } else {
                        view.clear_draft();
                    }
                    continue;
                }
                let external_editor = (ctrl && code == KeyCode::Char('g'))
                    || (edit_prefix && ctrl && code == KeyCode::Char('e'));
                edit_prefix = ctrl && code == KeyCode::Char('x');
                if edit_prefix { continue; }
                if external_editor {
                    if view.input.image_count() > 0 {
                        view.status("Remove images before editing in an external editor");
                        continue;
                    }
                    let text = view.input.expanded();
                    match screen.with_terminal(|| edit_draft(&text, &cwd)) {
                        Ok(edited) => { view.input.set(&edited); view.status("Draft updated"); }
                        Err(error) => view.status(&error.to_string()),
                    }
                    continue;
                }
                match code {
                    KeyCode::Esc if shell.is_some() => {
                        shell.take();
                        view.status("Shell stopped");
                    }
                    KeyCode::Esc if vim && insert => { insert = false; view.vim_normal = true; view.status(""); }
                    KeyCode::Esc if active.is_some() => {
                        if !stopping && view.confirm(Shortcut::Escape, Instant::now())
                            && let Some(cancel) = active.as_mut().and_then(|job| job.cancel.take())
                        {
                            let _ = cancel.send(());
                            view.cancelling = true;
                            view.status("");
                        }
                    }
                    KeyCode::Char(c @ ('i'|'a'|'I'|'A'|'o'|'O')) if normal && !ctrl && !alt => {
                        match c {
                            'a' => { view.input.edit(KeyCode::Right); }
                            'I' => { view.input.edit(KeyCode::Home); }
                            'A' => { view.input.edit(KeyCode::End); }
                            'o' | 'O' => {
                                view.input.edit(if c == 'o' {KeyCode::End} else {KeyCode::Home});
                                view.input.insert(['\n']);
                                if c == 'O' { view.input.edit(KeyCode::Left); }
                            }
                            _ => ()
                        }
                        insert = true; view.vim_normal = false; view.status("");
                    }
                    KeyCode::Char('j'|'k') if normal && !ctrl => {
                        let up = code == KeyCode::Char('k');
                        view.dirty |= view.input.vertical(up, view.pane.columns.saturating_sub(2));
                    }
                    KeyCode::Char(c @ ('h'|'l'|'x'|'X'|'0'|'$')) if normal && !ctrl => {
                        view.dirty |= view.input.edit(match c {
                            'h'=>KeyCode::Left, 'l'=>KeyCode::Right, 'x'=>KeyCode::Delete,
                            'X'=>KeyCode::Backspace, '0'=>KeyCode::Home, _=>KeyCode::End,
                        });
                    }
                    KeyCode::Char('b') if ctrl => {
                        view.dirty |= view.input.edit(KeyCode::Left);
                    }
                    KeyCode::Char('b') if normal || alt => { view.input.word(false,false,normal); view.dirty=true; }
                    KeyCode::Char('w') if normal && !ctrl => { view.input.word(true,false,true); view.dirty=true; }
                    KeyCode::Char('f') if alt => { view.input.word(true,false,false); view.dirty=true; }
                    KeyCode::Left | KeyCode::Right if ctrl || alt => {
                        view.input.word(code == KeyCode::Right,false,false); view.dirty=true;
                    }
                    KeyCode::Backspace | KeyCode::Delete if ctrl || alt => {
                        view.input.word(code == KeyCode::Delete,true,false); view.dirty=true;
                    }
                    KeyCode::Char('d') if alt => {view.input.word(true,true,false); view.dirty=true;}
                    KeyCode::Char('k') if ctrl => {view.input.kill_line(false); view.dirty=true;}
                    KeyCode::Char('D') if normal && !ctrl => {view.input.kill_line(false); view.dirty=true;}
                    KeyCode::Char('a') if ctrl => { view.dirty |= view.input.edit(KeyCode::Home); }
                    KeyCode::Char('e') if ctrl => { view.dirty |= view.input.edit(KeyCode::End); }
                    KeyCode::Char('v') if ctrl => view.attach_clipboard().await,
                    KeyCode::Char('o') if ctrl => view.toggle_output(),
                    KeyCode::Char('l') if ctrl => {screen.2.invalidate(); view.dirty = true;},
                    KeyCode::Char('j') if ctrl => { view.input.insert(['\n']); view.dirty = true; }
                    KeyCode::End if view.scroll > 0 => { view.scroll = 0; view.dirty = true; }
                    KeyCode::Char('w') if ctrl => {
                        view.input.word(false,true,false); view.dirty = true;
                    }
                    KeyCode::Char('u') if ctrl && active.is_some() && view.input.chars.is_empty() => {
                        if !view.recall_answer(&mut queued) && let Some(item) = queued.pop_back() {
                            view.input.set(&item.draft);
                            view.status("Queued message withdrawn");
                        }
                    }
                    KeyCode::Char('u') if ctrl => { view.input.kill_line(true); view.dirty = true; }
                    KeyCode::Char('c') if ctrl => {
                        if shell.take().is_some() {
                            view.status("Shell stopped");
                        } else if let Some(cancel) = active.as_mut().and_then(|job| job.cancel.take()) {
                            let _ = cancel.send(());
                            view.cancelling = true;
                            view.status("");
                        } else if active.is_none() {
                            if !view.input.chars.is_empty() {
                                view.clear_draft();
                            } else if view.confirm(Shortcut::Quit, Instant::now()) {
                                break;
                            }
                        }
                    }
                    KeyCode::Char('d') if ctrl => {
                        if !view.input.chars.is_empty() {
                            view.dirty |= view.input.edit(KeyCode::Delete);
                        } else if let Some(job) = &mut active {
                            if view.confirm(Shortcut::StopAndQuit, Instant::now()) {
                                quitting = true;
                                if let Some(cancel) = job.cancel.take() { let _ = cancel.send(()); }
                            }
                        } else { break; }
                    }
                    KeyCode::PageUp => {
                        view.scroll = view.scroll.saturating_add(view.pane.page());
                        view.dirty = true;
                    }
                    KeyCode::PageDown => {
                        view.scroll = view.scroll.saturating_sub(view.pane.page());
                        view.dirty = true;
                    }
                    KeyCode::Up if active.is_some() && view.recall_answer(&mut queued) => {}
                    KeyCode::Up if view.input.chars.is_empty() && view.cleared_draft.is_some() => {
                        view.input = view.cleared_draft.take().unwrap();
                        view.dirty = true;
                    }
                    KeyCode::Up if active.is_some() && view.input.chars.is_empty() && !queued.is_empty() => {
                        view.input.set(&queued.pop_back().unwrap().draft);
                        view.dirty = true;
                    }
                    KeyCode::Up | KeyCode::Down if view.input.vertical(
                        code == KeyCode::Up, view.pane.columns.saturating_sub(2)) => { view.dirty = true; }
                    KeyCode::Up | KeyCode::Down => {
                        {
                            let history = history_read(&command_history(&home, &cwd));
                            if code == KeyCode::Up && !history.is_empty() {
                                if view.history_at == 0 { view.history_draft = std::mem::take(&mut view.input); }
                                view.history_at = (view.history_at + 1).min(history.len());
                            } else if code == KeyCode::Down && view.history_at > 0 {
                                view.history_at -= 1;
                            } else { continue; }
                            if let Some(text) = view.history_at.checked_sub(1)
                                .and_then(|at| history.iter().rev().nth(at)) {
                                view.input.set(text);
                            } else { view.input = std::mem::take(&mut view.history_draft); }
                            view.dirty = true;
                        }
                    }
                    KeyCode::Enter => {
                        if alt || ctrl || modifiers.contains(KeyModifiers::SHIFT) {
                            view.input.insert(['\n']); view.dirty = true; continue;
                        }
                        if !startup && view.input.cursor > 0 && view.input.chars[view.input.cursor - 1] == '\\' {
                            let at = view.input.cursor;
                            view.input.remove(at - 1, at);
                            view.input.insert(['\n']);
                            view.dirty = true;
                            continue;
                        }
                        let original = view.input.expanded();
                        // A collapsed paste must never turn a visually ordinary prompt into a shell command.
                        let literal = original.starts_with(char::is_whitespace)
                            || (original.starts_with(['!', '/'])
                                && view.input.chars.first().copied() != original.chars().next());
                        if view.input.image_count() > 0 && !literal && original.starts_with(['!', '/']) {
                            view.status("Remove images before running a command");
                            continue;
                        }
                        let line = original.trim();
                        if let Some(command) = line.strip_prefix('!').filter(|_| !literal) {
                            if shell.is_some() { view.status("A shell command is running · Esc stops it"); continue; }
                            let (command, share) = command.strip_prefix('!')
                                .map_or((command, true), |cmd| (cmd, false));
                            let command = command.trim();
                            if command.is_empty() { view.status("Enter a shell command after !"); continue; }
                            let Some(runner) = active.as_ref().map(|job| job.shell.clone())
                                .or_else(|| agent.as_ref().map(|agent| UserShell::new(&agent.session)))
                            else { continue; };
                            view.input.take();
                            if share { let _ = history_append(&command_history(&home, &cwd), line); }
                            view.history_at = 0;
                            view.styled(&format!(" ! {command}"), Tone::Info);
                            view.status("Shell running · Esc stops it");
                            let cmd = command.to_owned();
                            let handle = tokio::spawn(async move { runner.run(&cmd, |_| {}).await });
                            shell = Some(ShellJob { handle, command: command.to_owned(), share });
                            continue;
                        }
                        let (name, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
                        let arg = arg.trim();
                        if !literal && name == "/copy" {
                            let _ = history_append(&command_history(&home, &cwd), line);
                            view.history_at = 0;
                            view.input.take();
                            let choices = if let Some(job) = &active {
                                frabhand::session::read_replay_items(&job.dir)
                                    .and_then(|items| crate::interactive::copy_choices(&items, arg))
                            } else {
                                agent.as_ref().unwrap().session.replay_items()
                                    .and_then(|items| crate::interactive::copy_choices(&items, arg))
                            };
                            match choices {
                                Ok(options) if options.len() > 1 => {
                                    let kind = PickerKind::Select("/copy", "Copy which code block?");
                                    let labels = options.iter().enumerate().map(|(i,(lang,code))| {
                                        let n=code.lines().count();
                                        format!("#{}  {lang} · {n} {}",i+1,view.language.label(if n==1 {"line"} else {"lines"}))
                                    }).collect();
                                    let mut menu = Picker::new(kind,labels,&mut view);
                                    menu.codes = options.into_iter().map(|(_,text)|text).collect();
                                    menu.update(&mut view);
                                    picker = Some(menu);
                                }
                                Ok(options) => view.copy(&options[0].1).await,
                                Err(error) => view.add(&error.to_string()),
                            }
                            continue;
                        }
                        if !literal && name == "/next" && arg.is_empty() && active.is_none() {
                            view.input.take();
                            view.history_at = 0;
                            requested = true;
                            view.status("Suggesting next prompt…");
                            next = Some(tokio::spawn(crate::interactive::follow_up(agent.as_ref().unwrap())));
                            continue;
                        }
                        if !literal && name == "/questions" {
                            let current=active.as_ref().map(|job| &job.config)
                                .or_else(||agent.as_ref().map(|a|&a.session.config));
                            let result=crate::interactive::questions_command(&home,arg,
                                current.and_then(|c|c.runtime.request_user_input));
                            view.input.take();view.history_at=0;
                            let line=result.unwrap_or_else(|e|e.to_string());
                            view.styled(&view.language.message(&line),Tone::Info);
                            continue;
                        }
                        if !literal && name == "/prevent-sleep" {
                            view.input.take();
                            view.history_at = 0;
                            if arg.is_empty() {
                                let kind = PickerKind::Select("/prevent-sleep", "Prevent sleep");
                                let modes = crate::prevent_sleep::MODES;
                                let mut menu = Picker::new(kind, modes.map(str::to_owned).into(), &mut view);
                                menu.focus_current(sleep.mode(), &mut view);
                                picker = Some(menu);
                            } else {
                                match sleep.command(&home, arg) {
                                    Ok(message) => view.styled(&message, Tone::Info),
                                    Err(error) => view.add(&error.to_string()),
                                }
                            }
                            continue;
                        }
                        if !literal && name == "/auto-reset" {
                            view.input.take();
                            view.history_at = 0;
                            match crate::codex_reset::command(&home, arg).await {
                                Ok(message) => view.styled(&message, Tone::Info),
                                Err(error) => view.add(&format!("Error: {error:#}")),
                            }
                            continue;
                        }
                        if !literal && matches!(name, "/language" | "/mouse" | "/vim" | "/theme" | "/thinking" | "/context-animation")
                        {
                            let _ = history_append(&command_history(&home, &cwd), line);
                            view.history_at = 0;
                            view.input.take();
                            if arg.is_empty()
                                && let Some(menu) = preference_picker(name, &home, &mut view) {
                                    picker = Some(menu);
                                    continue;
                                }
                            match crate::interactive::preference(&home, name, arg) {
                                Ok(message) => {
                                    let prefs = settings(&home);
                                    if name == "/mouse" {
                                        mouse = prefs["mouse"].as_bool().unwrap_or(true);
                                        screen.mouse(mouse)?;
                                    } else if name == "/vim" {
                                        vim = prefs["editor_mode"] == "vim";
                                        insert = true;
                                        view.vim_normal = false;
                                    } else { view.appearance(&prefs); }
                                    view.styled(&view.language.message(&message), Tone::Info);
                                }
                                Err(error) => view.add(&error.to_string()),
                            }
                            continue;
                        }
                        if let Some(job) = &mut active {
                            if view.input.image_count() > 0 {
                                view.status("Send images after the current task finishes");
                                continue;
                            }
                            if line.is_empty() { continue; }
                            if !literal && matches!(name, "/quit" | "/exit") {
                                quitting = true;
                                if let Some(cancel) = job.cancel.take() { let _ = cancel.send(()); }
                                continue;
                            }
                            if !literal && job.command(line, &mut view, busy_commands::BusyCommands {
                                home: &home, cwd: &cwd, store: &store, cache: &mut cache, picker: &mut picker,
                            }) { continue; }
                            let expanded = if literal { None } else {
                                commands::expand(&home, &cwd, job.config.trusted, &original)
                            };
                            if !literal && slash_name(line).is_some() && expanded.is_none() {
                                view.styled("Use this command after the current task finishes", Tone::Info);
                                continue;
                            }
                            let prompt = expanded.unwrap_or_else(|| original.clone());
                            let mut images = Vec::new();
                            crate::interactive::include_images(&cwd, &prompt, &mut images);
                            if !images.is_empty() {
                                view.status("Send images after the current task finishes");
                                continue;
                            }
                            let recalled = recall_text(&original, literal);
                            if queued.is_empty() && job.pending.is_none() && job.live_steering
                                && job.steer.try_send(prompt.clone()).is_ok()
                            {
                                view.steering.push_back(Some(line.to_owned()));
                            } else {
                                job.enqueue(&mut queued,Queued {route:None,
                                    draft:recalled.to_string(),prompt,answer:None});
                            }
                            let _ = history_append(&command_history(&home, &cwd), &recalled);
                            view.history_at = 0;
                            view.input.take();
                            view.scroll = 0;
                            view.dirty = true;
                            continue;
                        }
                        if shell.is_some() { view.status("A shell command is running · Esc stops it"); continue; }
                        let Some(current) = agent.as_mut() else { continue; };
                        let draft = std::mem::take(&mut view.input);
                        let input = original;
                        let text = input.trim();
                        view.scroll = 0;
                        view.dirty = true;
                        view.history_at = 0;
                        if !text.is_empty() {
                            let path = command_history(&home, &current.session.info.cwd);
                            if let Err(error) = history_append(&path, &recall_text(&input, literal)) {
                                view.status(&error.to_string());
                            }
                        }
                        let builtin = if literal { "" } else { text };
                        match builtin {
                            "" if text.is_empty() && draft.image_count() == 0 => (),
                            "/quit" | "/exit" => break,
                            "/help" => { view.gap(false); view.styled(" › /help", Tone::Plain); help(&mut view); }
                            "/add-dir" => {
                                view.input.set("/add-dir ");
                                view.status("Add a folder to @ completion · Enter a path");
                            }
                            "/skills" => {
                                let cwd = &current.session.info.cwd;
                                let trusted = current.session.config.trusted;
                                for skill in commands::skills(&home, cwd, trusted) {
                                    view.add(&format!("{}  {}", skill.name, skill.description));
                                }
                            }
                            "/rewind" => {
                                picker = Picker::rewind(current, &mut view);
                            }
                            "/retry" => {
                                view.start_turn();
                                view.status("Retrying…");
                                active = Some(begin(agent.take().unwrap(), None, Vec::new(), tx.clone()));
                            }
                            _ => {
                                let old = current.session.info.id.clone();
                                let command = builtin.split_whitespace().next().unwrap_or_default();
                                if command == text {
                                    match command_picker(command, current, &mut cache, &mut view) {
                                        Ok(Some(search)) => {
                                            picker = Some(search);
                                            view.status("");
                                            continue;
                                        }
                                        Err(error) => { view.styled(&error.to_string(), Tone::Info); continue; }
                                        _ => (),
                                    }
                                }
                                if !literal && matches!(command, "/login" | "/logout" | "/context") {
                                    drop(screen);
                                    if matches!(command, "/login" | "/logout") { cache.clear(); }
                                    let result = crate::interactive::command(current, text, overrides).await;
                                    if matches!(command,"/login"|"/logout") && result.is_ok() {
                                        cache.warm(&current.session.config);
                                    }
                                    screen = Screen::enter()?;
                                    screen.mouse(mouse)?;
                                    refresh_view(&mut view, current);
                                    view.styled(&result.unwrap_or_else(|error| Some(error.to_string())).unwrap_or_default(), Tone::Info);
                                    continue;
                                }
                                let response = if literal { Ok(None) }
                                    else { crate::interactive::command(current, text, overrides).await };
                                match response {
                                    Ok(Some(response)) => {
                                        if command == "/model" && text.split_whitespace().nth(1).is_some() {
                                            cache.remember(&current.session.config);
                                        }
                                        if old != current.session.info.id || command == "/connection" {
                                            cache.warm(&current.session.config);
                                        }
                                        if old != current.session.info.id {
                                            cwd.clone_from(&current.session.info.cwd);
                                            view.switch_session(current);
                                        } else if matches!(command, "/model" | "/effort" | "/connection") {
                                            view.status_line.trigger(&current.session);
                                        }
                                        refresh_view(&mut view, current);
                                        view.gap(false);
                                        view.styled(&format!(" › {text}"), Tone::Plain);
                                        if matches!(command, "/status" | "/usage") {
                                            view.styled(&response, Tone::Report {labels: command == "/status"});
                                        } else if command == "/fast" {
                                            view.styled(view.language.label(&response), Tone::Info);
                                        } else {view.styled(&response, Tone::Info);}
                                        continue;
                                    }
                                    Err(error) => {
                                        let message = error.to_string();
                                        view.add(if command == "/fast" {view.language.label(&message)} else {&message});
                                        continue;
                                    }
                                    Ok(None) => ()
                                }
                                let typed = if text.is_empty() { "(see the image)" } else { text };
                                let expanded = if literal { None } else {
                                    commands::expand(&home, &current.session.info.cwd, current.session.config.trusted, typed)
                                };
                                if !literal && expanded.is_none() && slash_name(typed).is_some() {
                                    view.styled(&format!("No command {command}. /help lists them; a space first sends it to the model."), Tone::Info);
                                    view.input = draft;
                                    view.menu_closed = true;
                                    continue;
                                }
                                if !current.store.has_api_credentials(&current.session.config).unwrap_or(true) {
                                    view.input = draft;
                                    picker = Some(Picker::open(PickerKind::Select("/login", SETUP_TITLE),
                                        login_choices(), &mut view));
                                    continue;
                                }
                                let prompt = expanded.unwrap_or_else(|| if literal { input.to_owned() } else { typed.to_owned() });
                                let mut images = draft.image_paths();
                                view.sending = Some(draft);
                                crate::interactive::include_images(&current.session.info.cwd, &prompt, &mut images);
                                view.user_images(typed, images.len());
                                view.start_turn();
                                active = Some(begin(agent.take().unwrap(), Some(prompt), images, tx.clone()));
                            }
                        }
                    }
                    _ if !ctrl && insert => { view.dirty |= view.input.edit(code); }
                    _ => (),
                }
            }
        }
    }
    drop(screen);
    if let Some(mut agent) = agent {
        agent.session.end_terminal().await;
        let mut out = io::stdout().lock();
        let width = terminal::size().map_or(80, |(w, _)| usize::from(w).max(8));
        for (line, _) in view.scroll_rows(width, SCROLLBACK_ROWS) {
            writeln!(out, "{line}")?;
        }
        let usage = frabhand::usage::total(&agent.session)?;
        let id = agent.session.info.id.clone();
        if agent.session.close_terminal() {
            return Ok(None);
        }
        let tokens = if usage.input_tokens > 0 {
            format!(
                "{} in · {} out · ",
                layout::token_count(usage.input_tokens),
                layout::token_count(usage.output_tokens)
            )
        } else {
            String::new()
        };
        let cost = if usage.cost_usd > 0.0 {
            format!("${:.2} · ", usage.cost_usd)
        } else {
            String::new()
        };
        // The invoking shell stays in the launch folder even when /resume changes our cwd.
        let latest = frabhand::session::find(&home, launch_dir, None).ok();
        let resume = if latest.is_some_and(|row| row.id == id) {
            format!("-c resumes it here (or --resume {id})")
        } else {
            format!("--resume {id}")
        };
        writeln!(out, "Session saved · {tokens}{cost}frabhand {resume}")?;
    }
    Ok(None)
}

fn show_rewind(view: &mut View, agent: &Agent, result: Result<crate::terminal_rewind::Rewind>) {
    match result {
        Ok(rewind) => {
            if let Some((text, files)) = rewind.draft {
                *view = View::new(agent);
                // Rewind retrieves a model message, not a command, even for a pasted shell example.
                view.input.set(&recall_text(&text, true));
                for file in files {
                    view.input.attach(file.path().to_owned(), Some(file));
                }
            }
            view.add(view.language.label(&rewind.message));
        }
        Err(error) => view.add(&error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frabhand::shell::TOOL;

    #[test]
    fn picker_matches_contiguous_text_in_order_and_checks_each_model_word() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let rows = [
            "Alpha 모델 👩‍💻",
            "alphabet testing",
            "a-l-p-h-a",
            "#1 snippet",
            "\x1b[34mALPHA\x1b[0m",
        ];
        let mut picker = Picker::new(PickerKind::Model, rows.map(String::from).into(), &mut view);
        picker.model_source = Some("Provider".into());
        picker.codes.push("Full SAMPLE".into());
        assert_eq!(picker.offered("alpha"), [rows[0], rows[1], rows[4]]);
        assert_eq!(picker.offered("모델  provider alpha"), [rows[0]]);
        assert_eq!(picker.offered("full sample"), [rows[3]]);
        assert_eq!(picker.offered("provider"), rows);
        assert_eq!(
            picker.offered(&"provider alpha ".repeat(32)),
            [rows[0], rows[1], rows[4]]
        );
        picker.kind = PickerKind::History;
        assert_eq!(picker.offered("alpha"), [rows[4], rows[1], rows[0]]);
        assert!(picker.offered("alpha testing").is_empty());
    }

    #[test]
    fn paragraph_wrap_preserves_separator_ownership_and_source_bytes() {
        let text = "abc def ghi jkl ".repeat(10);
        let text = text.trim_end();
        let plain = wrap_text(text, 7, false);
        let markdown = wrap_text(text, 7, true);
        assert_eq!(&plain[..3], ["abc def", " ghi ", "jkl abc"]);
        assert_eq!(&markdown[..3], ["abc def", " ghi jkl", " abc def"]);
        assert_eq!(plain.concat(), text);
        assert_eq!(markdown.concat(), text);
    }

    #[test]
    fn escape_confirmation_expires_and_cannot_cross_turn_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let now = Instant::now();
        assert!(!view.confirm(Shortcut::Escape, now));
        assert!(!view.confirm(Shortcut::Escape, now + Duration::from_millis(650)));
        view.start_turn();
        let first = now + Duration::from_secs(1);
        assert!(!view.confirm(Shortcut::Escape, first));
        let expired = first + Duration::from_secs(2);
        assert!(!view.confirm(Shortcut::Escape, expired));
        assert!(view.confirm(Shortcut::Escape, expired + Duration::from_millis(1999)));
        assert!(view.confirmation.is_none());
        let next = expired + Duration::from_secs(3);
        assert!(!view.confirm(Shortcut::Escape, next));
        view.finish_turn(&Ok(String::new()));
        assert!(!view.confirm(Shortcut::Escape, next));
        assert!(view.confirm(Shortcut::Escape, next + Duration::from_millis(300)));
    }

    #[test]
    fn quit_confirmation_and_busy_notices_are_scoped_to_one_turn() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let now = Instant::now();
        view.start_turn();
        assert!(!view.confirm(Shortcut::StopAndQuit, now));
        assert!(view.notice(now).unwrap().contains("Ctrl+D"));
        assert!(view.notice(now + Duration::from_secs(3)).is_none());
        view.before_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert!(view.notice(now).is_none());
        assert!(!view.confirm(Shortcut::StopAndQuit, now));
        view.finish_turn(&Ok(String::new()));
        view.start_turn();
        assert!(!view.confirm(Shortcut::StopAndQuit, now));
        view.before_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(view.confirm(Shortcut::StopAndQuit, now));
        let text = "Send images after the current task finishes";
        view.status(text);
        assert_eq!(view.notice(now), Some(text));
        view.finish_turn(&Ok(String::new()));
        assert!(view.notice(now).is_none());
    }

    #[test]
    fn sent_message_box_aligns_content_left_and_the_frame_right_even_in_a_partial_view() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.user("한글\n코드 12");
        let expected = [
            "         ╭─────────╮",
            "         │ 한글    │",
            "         │ 코드 12 │",
            "         ╰─────────╯",
        ];
        for n in 0..=expected.len() {
            let page = view.scroll_rows(20, n);
            assert_eq!(
                page.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(),
                expected[expected.len() - n..]
            );
        }
    }

    #[test]
    fn unsaved_input_keeps_attachments_and_newer_text_but_confirmed_messages_never_return() {
        let home = tempfile::tempdir().unwrap();
        let agent = model_agent(home.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let file = tempfile::NamedTempFile::new_in(home.path()).unwrap();
        let path = file.path().to_owned();
        let mut draft = Composer::default();
        draft.set("[Image #1] literal ");
        draft.attach(path.clone(), Some(file));
        view.sending = Some(draft);
        assert!(!view.reload_ready());
        view.input.set("editing");
        let mut queue = VecDeque::from([Queued {
            route: None,
            draft: "queued".into(),
            prompt: "queued".into(),
            answer: None,
        }]);
        view.return_unsent(&mut queue, None);
        assert!(queue.is_empty());
        assert_eq!(
            view.input.expanded(),
            "[Image #1] literal \nqueued\nediting"
        );
        assert!(path.exists());
        assert_eq!(view.input.image_paths(), vec![path.clone()]);
        view.sending = Some(std::mem::take(&mut view.input));
        view.input.set("new");
        view.on_event(serde_json::json!({"type":"session"}));
        view.return_unsent(&mut queue, None);
        assert_eq!(view.input.text(), "new");
        assert!(!path.exists());
    }

    #[test]
    fn steering_preserves_reply_boundaries_repeated_inputs_and_interrupted_turns() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let chat = |v: &View| {
            v.scroll_rows(80, 100)
                .into_iter()
                .filter_map(|(line, tone)| match tone {
                    Tone::User(body) => Some(line[body].to_owned()),
                    Tone::Reply(_) => Some(line),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        view.user("시작");
        view.start_turn();
        view.on_event(json!({"type":"retry", "seconds":1}));
        assert!(view.retry.is_some());
        view.on_event(json!({"type":"text_delta", "text":"작성 중"}));
        assert!(view.retry.is_none());
        view.steering.extend([
            Some("추가".into()),
            None,
            Some("추가".into()),
            Some("다음".into()),
        ]);
        assert_eq!(chat(&view), ["시작", " ╭─ 작성 중"]);
        view.on_event(json!({"type":"text", "text":"첫째둘째셋째",
            "steers":[["첫째".len(), 0], ["첫째".len(), 1], ["첫째둘째".len(), 2]]}));
        assert_eq!(
            chat(&view),
            ["시작", " ╭─ 첫째", "추가", " ╭─ 둘째", "추가", " ╭─ 셋째"]
        );
        view.steering.push_back(Some("중단 전".into()));
        view.on_event(json!({"type":"steer_saved", "count":1}));
        view.on_event(json!({"type":"text_delta", "text":"부분 답변"}));
        view.finish_turn(&Err(anyhow::anyhow!("interrupted by user")));
        assert_eq!(&chat(&view)[6..], ["다음", " ╭─ 부분 답변", "중단 전"]);
        assert!(view.steering.is_empty());
    }

    #[test]
    fn editing_holds_model_events_until_result_and_releases_them_only_once() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.start_turn();
        view.footer.set_context(90_000, 100_000);
        let change = json!({"type":"context_edit","when":"between turns", "images_before":2,"images_after":1,
            "tokens_before":90000,"estimated_tokens_after":12000});
        let events = Events::default();
        events.push(change.clone());
        events.push(json!({"type":"text_delta","text":"first"}));
        events.push(json!({"type":"text","text":"first"}));
        events.push(
            json!({"type":"context_edit","when":"mid-turn", "tokens_before":12000,
            "estimated_tokens_after":6000}),
        );
        events.push(json!({"type":"meter","tokens":6521, "window":100000}));
        events.push(json!({"type":"text","text":"last"}));
        events.drain(&mut view);
        assert!(view.staging() && view.live.is_empty());
        assert_eq!(view.footer.context_usage().0, Some(12000));
        assert!(
            !view
                .lines
                .iter()
                .any(|line| line.display(false).contains("first"))
        );
        view.end_motion();
        view.end_motion();
        assert!(!view.staging());
        assert_eq!(view.footer.context_usage().0, Some(6521));
        view.finish_turn(&Ok("last".into()));
        let text = view
            .lines
            .iter()
            .map(|line| line.display(false))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            text.matches("You edited the context · 90.0K → ≈12.0K tokens (-87%) · -1 image")
                .count(),
            1
        );
        let labels = [
            "You edited",
            "first",
            "The model edited",
            "last",
            "Worked for",
        ];
        let positions = labels.map(|marker| text.find(marker).unwrap());
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        let replay = frabhand::session::ContextChange::from_event(&change, 0).unwrap();
        view.context_change(&replay, false, false);
        assert_eq!(view.footer.context_usage().0, Some(6521));
        assert!(!view.staging());
        view.on_event(json!({"type":"context_edit","when":"mid-turn", "viewed":1,
            "tokens_before":90000, "estimated_tokens_after":91500}));
        assert!(!view.staging());
    }

    #[test]
    fn context_edit_keeps_the_reply_rail_when_staged_immediate_or_replayed() {
        use frabhand::session::{self, ContextChange, Receipt};
        use meter::Mode;
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let event = json!({"type":"context_edit", "when":"mid-turn", "tokens_before":90000,
            "estimated_tokens_after":12000});
        let args = json!({"command":"python3 shorten.py"});
        let items = [
            json!({"role":"user", "content":"작업"}),
            json!({"role":"assistant", "content":"시작"}),
            json!({"type":"function_call", "name":TOOL, "call_id":"edit", "arguments":args.to_string()}),
            json!({"type":"function_call_output", "call_id":"edit", "output":"[exit 0 · 0.1s]"}),
            json!({"role":"assistant", "content":"계속"}),
        ];
        agent.session.info.receipts.insert(
            session::receipt_key(&items).unwrap(),
            Receipt {
                seconds: 1,
                status: "done".into(),
                changes: vec![ContextChange::from_event(&event, 0).unwrap()],
            },
        );
        let expected = [
            " ╭─ 시작",
            " │",
            " ◆ The model edited its own context · 90.0K → ≈12.0K tokens (-87%)",
            " │",
            " ├─ 계속",
        ];
        let check = |view: &View| {
            let rows = view
                .scroll_rows(96, 24)
                .into_iter()
                .map(|(s, _)| s)
                .skip_while(|s| !s.contains("시작"))
                .take(expected.len())
                .collect::<Vec<_>>();
            assert_eq!(rows, expected);
        };
        agent.session.items = items.to_vec();
        check(&View::new(&agent));
        agent.session.items.clear();
        for mode in [Mode::Original, Mode::Fast, Mode::Minimal, Mode::Off] {
            let mut view = View::new(&agent);
            view.animation = mode;
            view.footer.set_context(90_000, 100_000);
            view.reply("시작");
            view.on_event(json!({"type":"tool_start", "args":args}));
            view.on_event(event.clone());
            view.on_event(json!({"type":"tool_end", "args":args, "result":"[exit 0 · 0.1s]"}));
            view.on_event(json!({"type":"text_delta", "text":"계속"}));
            view.end_motion();
            check(&view);
            view.on_event(json!({"type":"text", "text":"계속"}));
            check(&view);
        }
    }

    #[test]
    fn context_results_share_one_styled_line_and_reflow_without_losing_counts() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        for (event, when, title, brief) in [
            (
                "context_edit",
                "mid-turn",
                "The model edited its own context",
                "Model edit",
            ),
            (
                "context_edit",
                "between turns",
                "You edited the context",
                "Your edit",
            ),
            ("compaction", "threshold", "Context compacted", "Compacted"),
        ] {
            let mut view = View::new(&agent);
            view.animation = meter::Mode::Off;
            view.on_event(
                json!({"type": event, "when": when, "tokens_before": 1_200_000,
                "estimated_tokens_after": 180_000}),
            );
            let detail = "1.2M → ≈180.0K tokens (-85%)";
            for (width, label, count) in [
                (96, title, 1),
                (48, brief, 1),
                (32, brief, 2),
                (96, title, 1),
            ] {
                let rows: Vec<_> = view
                    .scroll_rows(width, 24)
                    .into_iter()
                    .filter(|(_, tone)| matches!(tone.base(), Tone::Edit))
                    .collect();
                assert_eq!(rows.len(), count);
                assert!(rows.iter().all(|(row, _)| layout::cells(row) <= width));
                assert!(rows[0].0.starts_with(" ◆ "));
                assert!(rows.iter().skip(1).all(|(row, _)| row.starts_with(" │ ")));
                let body: String = rows
                    .iter()
                    .map(|(row, tone)| &row[tone.body_range(row)])
                    .collect();
                assert_eq!(body, format!("{label} · {detail}"));
            }
        }
    }

    #[test]
    fn successful_compaction_honors_animation_mode_without_replaying_or_duplicating() {
        use meter::Mode;
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        for mode in [Mode::Original, Mode::Fast, Mode::Minimal, Mode::Off] {
            let mut view = View::new(&agent);
            view.animation = mode;
            view.start_turn();
            view.footer.set_context(90_000, 100_000);
            view.on_event(json!({"type":"compaction_start"}));
            assert!(view.compacting && !view.staging());
            view.on_event(
                json!({"type":"compaction", "tokens_before":90000, "estimated_tokens_after":13500}),
            );
            assert!(!view.compacting);
            assert_eq!(view.staging(), matches!(mode, Mode::Original | Mode::Fast));
            assert_eq!(view.transition.is_some(), mode != Mode::Off);
            assert_eq!(view.footer.context_usage().0, Some(13500));
            view.on_event(json!({"type":"text", "text":"after summary"}));
            assert_eq!(view.lines.is_empty(), view.staging());
            view.end_motion();
            view.end_motion();
            let lines = view
                .lines
                .iter()
                .map(|line| line.display(false))
                .collect::<Vec<_>>();
            assert_eq!(
                lines[0],
                " ◆ Context compacted · 90.0K → ≈13.5K tokens (-85%)"
            );
            assert_eq!(
                lines
                    .iter()
                    .filter(|s| s.contains("Context compacted"))
                    .count(),
                1
            );
            assert_eq!(lines.last().unwrap(), "after summary");
            view.on_event(json!({"type":"compaction_failed", "error":"no summary"}));
            assert!(!view.staging());
            assert_eq!(view.lines.back().unwrap().display(false), "no summary");
        }
    }

    #[test]
    fn burst_then_interruption_preserves_only_the_current_attempt() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let events = Events::default();
        view.start_turn();
        for _ in 0..2000 {
            events.push(json!({"type":"text_delta","text":"가나다라마바사아자차"}));
        }
        let answer = format!("{}tail", "가나다라마바사아자차".repeat(2000));
        events.push(json!({"type":"text","text":answer}));
        events.drain(&mut view);
        view.finish_turn(&Ok(answer.clone()));
        assert!(view.lines.iter().any(|line| line.display(false) == answer));
        view.start_turn();
        view.on_event(json!({"type":"text_delta","text":"discard"}));
        view.on_event(
            json!({"type":"retry","retry_at":20,"status":503,"attempt":2,"max_retries":4}),
        );
        assert!(view.live.is_empty());
        assert_eq!(
            view.retry.as_ref().unwrap().label(14.2),
            "Retrying in 6s · HTTP 503 · request retry 2/4"
        );
        assert!(
            view.retry
                .as_ref()
                .unwrap()
                .label(20.)
                .starts_with("Retrying now · HTTP 503")
        );
        view.on_event(json!({"type":"model_call"}));
        view.on_event(json!({"type":"text_delta","text":"partial"}));
        view.finish_turn(&Err(anyhow::anyhow!("interrupted by user")));
        let lines: Vec<_> = view.lines.iter().map(|line| line.display(false)).collect();
        assert_eq!(lines.iter().filter(|s| **s == "partial").count(), 1);
        assert!(!lines.iter().any(|s| s.contains("discard")));
    }

    #[test]
    fn long_pastes_and_draft_restores_round_trip_without_silent_truncation() {
        let mut input = Composer::default();
        let text = format!("{} 끝", "a가\n".repeat(25000));
        input.set(&text);
        input.insert(['!']);
        assert_eq!(input.take(), format!("{text}!"));
        input.set(&text);
        assert_eq!(input.text(), text);
    }

    #[test]
    fn rewound_model_messages_cannot_be_reinterpreted_as_commands() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        for text in ["!printf example", "/quit", " !already escaped", "plain"] {
            let rewind = crate::terminal_rewind::Rewind {
                message: "rewound".into(),
                draft: Some((text.into(), Vec::new())),
            };
            show_rewind(&mut view, &agent, Ok(rewind));
            let draft = view.input.expanded();
            assert!(!draft.starts_with(['!', '/']));
            assert_eq!(draft.trim_start(), text.trim_start());
        }
    }

    #[test]
    fn recalled_literals_keep_their_command_escape_without_the_original_marker() {
        for text in ["!printf example", "/quit"] {
            assert_eq!(recall_text(text, true), format!(" {text}"));
            assert_eq!(recall_text(text, false), text);
            let escaped = format!("  {text}");
            assert_eq!(recall_text(&escaped, true), escaped);
        }
    }

    #[test]
    fn inline_menu_ignores_code_and_accepts_without_sending_or_replacing_the_draft() {
        let temp = tempfile::tempdir().unwrap();
        for name in ["deploy", "debug", "predeploy"] {
            let dir = temp.path().join("skills").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), "demo").unwrap();
        }
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut v = View::new(&agent);
        for text in [
            "run /mo",
            "!echo /de",
            "example `run /de",
            "example\n```sh\nrun /de",
            "a/de",
        ] {
            v.input.set(text);
            assert!(v.menu().is_empty(), "{text}");
        }
        v.input.set("/mo");
        assert_eq!(v.menu()[0].0, "/model");
        v.input.set("/debug then /DE");
        assert_eq!(
            v.menu().iter().map(|m| m.0).collect::<Vec<_>>(),
            ["/deploy", "/predeploy"]
        );
        assert!(v.shortcut(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false));
        assert_eq!(v.input.text(), "/debug then /deploy ");
        v.menu_closed = false;
        v.input.set("`run /deploy` 다음 /dep staging");
        v.input.cursor = "`run /deploy` 다음 /dep".chars().count();
        assert!(v.shortcut(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), false));
        assert_eq!(v.input.text(), "`run /deploy` 다음 /deploy staging");
    }

    pub(super) fn model_agent(home: &Path, base: &str) -> Agent {
        let cfg = frabhand::config::Config::new(
            Default::default(),
            frabhand::config::Settings {
                api_base: Some(base.into()),
                auth: Some(frabhand::config::Auth::None),
                model: Some("current-model".into()),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Agent {
            session: frabhand::session::Session::create(home, home.to_owned(), cfg).unwrap(),
            store: frabhand::auth::Store::new(home, http.clone()),
            http,
        }
    }

    #[tokio::test]
    async fn persistent_picker_is_localized_only_for_the_api_key() {
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), frabhand::config::OPENAI_BASE);
        agent.session.config.auth = frabhand::config::Auth::Chatgpt;
        agent.session.config.set_model("gpt-6.3-astra".into());
        let mut view = View::new(&agent);
        view.language = Language::Korean;
        let picker = command_picker("/effort", &agent, &mut ModelCache::new(&agent), &mut view)
            .unwrap()
            .unwrap();
        assert!(!picker.choices.iter().any(|s| s == "persistent"));
        let error =
            crate::interactive::command(&mut agent, "/effort persistent", &mut Default::default())
                .await
                .unwrap_err();
        assert!(error.to_string().contains("OpenAI Responses API key"));
        agent.session.config.auth = frabhand::config::Auth::ApiKey;
        agent.session.config.api_key_env = "TEST_HOSTED_EFFORT".into();
        agent
            .store
            .save_key("TEST_HOSTED_EFFORT", Some("placeholder"))
            .await
            .unwrap();
        agent.session.config.reasoning_effort = Some("persistent".into());
        let picker = command_picker("/effort", &agent, &mut ModelCache::new(&agent), &mut view)
            .unwrap()
            .unwrap();
        let last = picker.choices.last().unwrap();
        assert_eq!(selection_command("/effort", last), "/effort persistent");
        let panel = view.modal.as_ref().unwrap();
        let menu = panel
            .rows(80, 20, picker.choices.len() - 1, view.language)
            .join("\n");
        assert!(menu.contains("지속 모드 (persistent) · 현재"));
        assert!(!menu.contains(" fast"));
    }

    #[tokio::test]
    async fn fast_follows_the_effort_on_screen_but_not_in_command_values() {
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), frabhand::config::OPENAI_BASE);
        agent.session.config.auth = frabhand::config::Auth::Chatgpt;
        agent.session.config.set_model("gpt-6.3-astra".into());
        agent.session.config.reasoning_effort = Some("high".into());
        let mut view = View::new(&agent);
        let mut overrides = Default::default();
        for (command, fast) in [("/fast on", true), ("/fast off", false)] {
            crate::interactive::command(&mut agent, command, &mut overrides)
                .await
                .unwrap();
            refresh_view(&mut view, &agent);
            let label = if fast { "high fast" } else { "high" };
            for width in [28, 36, 80] {
                let banner = view.block_rows(0, width, usize::MAX);
                let model = &banner
                    .iter()
                    .find(|(row, _)| row.contains(label))
                    .unwrap()
                    .0;
                let footer = view.footer.line(width, "", false);
                assert!(footer.contains(label));
                for row in [model, &footer] {
                    assert_eq!(row.contains(" fast"), fast);
                    assert!(layout::cells(row) <= width);
                }
            }
            for command in ["/effort", "/effort high", "/status"] {
                let output = crate::interactive::command(&mut agent, command, &mut overrides)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(output.contains(label));
                assert_eq!(output.contains("high fast"), fast);
            }
            let json = crate::interactive::line_command(&mut agent, "/status", &mut overrides)
                .await
                .unwrap()
                .unwrap();
            let report: Value = serde_json::from_str(&json).unwrap();
            assert_eq!(report["reasoning_effort"], "high");
            assert_eq!(
                report.get("fast").and_then(Value::as_bool),
                fast.then_some(true)
            );
        }
    }

    #[tokio::test]
    async fn fast_is_saved_per_session_and_status_does_not_stage_a_change() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let mut agent = model_agent(home, frabhand::config::OPENAI_BASE);
        agent.session.config.auth = frabhand::config::Auth::Chatgpt;
        agent.session.config.set_model("gpt-6.3-astra".into());
        assert!(!models::fast_enabled(home, &agent.session.config));
        let enabled = crate::interactive::command(&mut agent, "/fast", &mut Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Language::Korean.label(&enabled), "Fast: 켜짐 · 사용량 증가");
        assert!(models::fast_enabled(home, &agent.session.config));
        let msg = crate::interactive::command(&mut agent, "/fast", &mut Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Language::Korean.label(&msg), "Fast: 꺼짐");
        let disabled = frabhand::session::read_config(home, &agent.session.info).unwrap();
        assert_eq!(disabled.chatgpt_fast, Some(false));
        let msg = crate::interactive::command(&mut agent, "/fast on", &mut Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Language::Korean.label(&msg), "Fast: 켜짐 · 사용량 증가");
        let saved = frabhand::session::read_config(home, &agent.session.info).unwrap();
        assert_eq!(saved.chatgpt_fast, Some(true));
        for arg in ["status", "on"] {
            let (change, _) = crate::interactive::fast_command(home, &saved, arg).unwrap();
            assert!(change.is_none());
        }
        assert!(crate::interactive::fast_command(home, &saved, "bogus").is_err());
        let mut signed_out = saved;
        signed_out.auth = frabhand::config::Auth::Auto;
        let (change, msg) = crate::interactive::fast_command(home, &signed_out, "off").unwrap();
        assert_eq!(Language::Korean.label(msg), "Fast: 꺼짐");
        assert_eq!(change.unwrap().responses_service_tier(true), None);
    }

    #[tokio::test]
    async fn command_reports_are_distinct() {
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        agent.session.info.calls = 1;
        agent.session.info.usage.input_tokens = 125000;
        agent.session.info.usage.cached_tokens = 100000;
        let changes = [
            "context_edit",
            "compaction",
            "compaction_failed",
            "context_edit",
        ]
        .map(|kind| {
            frabhand::session::ContextChange::from_event(&serde_json::json!({"type": kind}), 0)
                .unwrap()
        });
        agent.session.info.receipts.insert(
            "example".into(),
            frabhand::session::Receipt {
                seconds: 1,
                status: "ok".into(),
                changes: changes.into(),
            },
        );
        for name in ["/status", "/usage"] {
            let line = crate::interactive::line_command(&mut agent, name, &mut Default::default())
                .await
                .unwrap()
                .unwrap();
            let data: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(data["model"], "current-model");
            assert_eq!(data["usage"]["input_tokens"], 125000);
            let text = crate::interactive::command(&mut agent, name, &mut Default::default())
                .await
                .unwrap()
                .unwrap();
            assert!(text.contains("125,000 (80% cached)"));
            assert_eq!(text.contains("Credentials"), name == "/status");
            assert_eq!(text.contains("context edits 2"), name == "/status");
            assert_eq!(
                text.starts_with("This session: 1 model call ·"),
                name == "/usage"
            );
        }
    }

    #[test]
    fn cancelled_images_only_return_with_explicit_draft_restore() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.input.attach("private".into(), None);
        view.clear_draft();
        view.input.set("unrelated");
        assert_eq!(view.input.image_count(), 0);
        view.input = view.cleared_draft.take().unwrap();
        assert_eq!(view.input.image_count(), 1);
        view.clear_draft();
        view.start_turn();
        assert!(view.cleared_draft.is_none());
    }

    #[test]
    fn session_switch_drops_private_clipboard_files_and_old_draft_history() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let other = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let file = tempfile::NamedTempFile::new_in(temp.path()).unwrap();
        let path = file.path().to_path_buf();
        view.input.attach(path.clone(), Some(file));
        view.history_draft.set("old input");
        view.history_at = 3;
        view.cleared_draft = Some(Composer::default());
        view.switch_session(&other);
        assert!(!path.exists());
        assert!(view.input.image_count() == 0 && view.cleared_draft.is_none());
        assert!(view.history_draft.chars.is_empty());
        assert_eq!(view.history_at, 0);
    }

    #[test]
    fn reply_tables_align_by_terminal_cells_and_reflow_on_resize() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let table = "| 항목 | 수 |\n| --- | ---: |\n| **테스트** | `12` |\n| A | 3 |";
        let replies = |view: &View, width| {
            view.scroll_rows(width, 100)
                .into_iter()
                .filter_map(|(line, tone)| matches!(tone, Tone::Reply(_)).then_some(line))
                .collect::<Vec<_>>()
        };
        view.on_event(serde_json::json!({"type":"text_delta", "text":table}));
        let streaming = replies(&view, 80);
        view.on_event(serde_json::json!({"type":"text", "text":table}));
        assert_eq!(streaming, replies(&view, 80));
        assert_eq!(
            replies(&view, 80),
            [
                " ╭─ ┌────────┬────┐",
                " │  │  항목  │ 수 │",
                " │  ├────────┼────┤",
                " │  │ 테스트 │ 12 │",
                " │  ├────────┼────┤",
                " │  │ A      │  3 │",
                " │  └────────┴────┘"
            ]
        );
        assert_eq!(
            replies(&view, 13),
            [
                " ╭─ 항목 │ 수",
                " │  ─────┼───",
                " │  테스 │ 12",
                " │  트   │",
                " │  A    │  3"
            ]
        );
    }

    #[test]
    fn earlier_output_is_retained_beyond_five_hundred_entries() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.add("first line");
        for _ in 0..600 {
            view.add("additional line");
        }
        assert!(
            view.scroll_rows(80, 1000)
                .iter()
                .any(|(text, _)| text == "first line")
        );
    }

    #[tokio::test]
    async fn session_panel_aligns_titles_without_exposing_keys_and_keeps_searchable_ids() {
        let temp = tempfile::tempdir().unwrap();
        let mut info = model_agent(temp.path(), "http://127.0.0.1:1/v1")
            .session
            .info;
        info.status = "running".into();
        info.turn_started = Some(frabhand::session::now() - 120.);
        assert!(session_row(&info, false, &Value::Null).contains("▶ 2m"));
        info.status = "waiting_user_input".into();
        assert!(session_row(&info, false, &Value::Null).contains("? "));
        let root = tempfile::tempdir().unwrap();
        let agent = model_agent(root.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let picker = Picker::open(
            RESUME,
            vec![
                "private-id  ★ · done · just now · 1 call  한글".into(),
                "other-id  unfinished · 2m ago · 2 calls  Working".into(),
                "freehand:source  [FreeHand] Imported".into(),
            ],
            &mut view,
        );
        let panel = view.modal.as_ref().unwrap();
        let rows = panel.rows(48, 12, 1, view.language);
        assert!(rows[1].contains("★ 한글"));
        assert!(rows[2].starts_with(" ❯ ◷ Working"));
        assert_eq!(
            layout::cells(rows[1].split_once("just now").unwrap().0),
            layout::cells(rows[2].split_once("2m ago").unwrap().0)
        );
        assert!(rows[3].contains("[FreeHand] Imported"));
        assert!(
            rows.iter()
                .all(|s| layout::cells(s) <= 48 && !s.contains("-id") && !s.contains("source"))
        );
        assert!(!rows[0].contains("Ctrl"));
        assert!(rows[4..].join(" ").contains("Ctrl+R rename"));
        view.input.set("other-id");
        let selected = picker.update(&mut view).unwrap();
        assert_eq!(selection_command("/resume", &selected), "/resume other-id");
        view.input.set("missing");
        assert!(picker.update(&mut view).is_none());
        let rows = view.modal.as_ref().unwrap().rows(48, 12, 0, view.language);
        assert!(rows.iter().any(|s| s.contains("No matches")));
    }

    #[tokio::test]
    async fn model_panel_selects_current_on_load_and_preserves_a_filtered_choice_on_refresh() {
        let root = tempfile::tempdir().unwrap();
        let agent = model_agent(root.path(), "http://127.0.0.1:1/v1");
        let cfg = &agent.session.config;
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        let mut picker = cache.picker(cfg, &mut view);
        let key = picker.loading.clone().unwrap();
        let rows = view.modal.as_ref().unwrap().rows(60, 10, 0, view.language);
        assert!(rows.iter().any(|s| s.contains("Loading models")));
        let models = vec!["a-model".into(), "current-model".into(), "b-model".into()];
        cache.finish(&mut picker, (key.clone(), Ok(models)), cfg, &mut view);
        assert_eq!(picker.index, 1);
        let rows = view
            .modal
            .as_ref()
            .unwrap()
            .rows(60, 10, view.menu_index, view.language);
        assert!(rows.iter().any(|s| s.contains("❯ current-model · current")));
        view.input.set("model");
        picker.index = 2;
        picker.loading = Some(key.clone());
        let changed = vec!["b-model".into(), "current-model".into()];
        cache.finish(&mut picker, (key, Ok(changed)), cfg, &mut view);
        assert_eq!(picker.update(&mut view).as_deref(), Some("b-model"));
        assert_eq!(view.input.text(), "model");
    }

    #[tokio::test]
    async fn resume_picker_filters_and_never_edits_freehand_originals() {
        let root = tempfile::tempdir().unwrap();
        let agent = model_agent(root.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let mut pick = Picker::open(
            PickerKind::Select("/resume", "Resume"),
            vec!["1  local".into(), "freehand:source  [FreeHand] 원본".into()],
            &mut view,
        );
        assert!(
            pick.resume_key(&mut view, &agent, KeyCode::Tab, false)
                .unwrap()
        );
        assert_eq!(pick.offered("").len(), 1);
        let selected = pick.update(&mut view).unwrap();
        assert_eq!(
            selection_command("/resume", &selected),
            "/resume freehand:source"
        );
        for key in ['d', 'r'] {
            assert!(
                pick.resume_key(&mut view, &agent, KeyCode::Char(key), true)
                    .is_err()
            );
            assert!(pick.edit_session.is_none());
        }
        assert!(
            pick.resume_key(&mut view, &agent, KeyCode::Tab, false)
                .unwrap()
        );
        assert_eq!(pick.offered("").len(), 2);
    }

    #[tokio::test]
    async fn project_alias_keeps_folder_trust_and_searchable_original_path() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let cwd = agent.session.info.cwd.clone();
        let mut other = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        other.session.rename("work").unwrap();
        let id = other.session.info.id.clone();
        drop(other);
        let home = agent.session.home().to_owned();
        frabhand::config::edit_document(&home, |doc| {
            doc.insert("projects".into(), json!({"unrelated":"untrusted"}));
            Ok(())
        })
        .unwrap();
        let mut overrides = Default::default();
        for arg in ["/project-name 새 이름", "/project-name", "/resume"] {
            let text = crate::interactive::line_command(&mut agent, arg, &mut overrides)
                .await
                .unwrap()
                .unwrap();
            assert!(text.contains("새 이름"));
        }
        for all in [false, true] {
            let mut view = View::new(&agent);
            let picker = Picker::open(RESUME, session_choices(&agent, all).unwrap(), &mut view);
            for query in ["새 이름", &cwd.to_string_lossy().to_lowercase()] {
                let rows = picker.offered(query);
                assert_eq!(rows.len(), 1);
                assert_eq!(
                    selection_command("/resume", rows[0]),
                    format!("/resume {id}")
                );
            }
        }
        assert!(crate::interactive::folders::project_name(&home, &cwd, "bad\nname").is_err());
        crate::interactive::folders::project_name(&home, &cwd, "-").unwrap();
        assert!(settings(&home).get("project_aliases").is_none());
        assert_eq!(
            settings(&home)["projects"],
            json!({"unrelated":"untrusted"})
        );
        assert_eq!(agent.session.info.cwd, cwd);
    }

    #[tokio::test]
    async fn resume_current_session_is_a_read_only_header_even_when_there_are_no_choices() {
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        agent.session.rename("열린 작업").unwrap();
        let id = agent.session.info.id.clone();
        let mut view = View::new(&agent);
        view.language = Language::Korean;
        let mut cache = ModelCache::new(&agent);
        let mut picker = command_picker("/resume", &agent, &mut cache, &mut view)
            .unwrap()
            .unwrap();
        let rows = |v: &View| {
            v.modal
                .as_ref()
                .unwrap()
                .rows(72, 10, 0, v.language)
                .join("\n")
        };
        assert!(rows(&view).contains("현재 세션 · 열린 작업 · 방금 · 0회 호출"));
        assert!(!rows(&view).contains('❯'));
        for (key, ctrl) in [
            (KeyCode::Enter, false),
            (KeyCode::Char('r'), true),
            (KeyCode::Char('d'), true),
        ] {
            assert!(picker.resume_key(&mut view, &agent, key, ctrl).unwrap());
            assert!(picker.edit_session.is_none());
        }
        for (key, ctrl) in [(KeyCode::Tab, false), (KeyCode::Char('t'), true)] {
            for visible in [false, true] {
                picker.resume_key(&mut view, &agent, key, ctrl).unwrap();
                assert_eq!(rows(&view).contains("현재 세션"), visible);
            }
        }
        let mut other = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        other.session.rename("다른 작업").unwrap();
        let other_id = other.session.info.id.clone();
        drop(other);
        picker
            .resume_key(&mut view, &agent, KeyCode::Char('a'), true)
            .unwrap();
        assert!(picker.update(&mut view).unwrap().starts_with(&other_id));
        let small = view.modal.as_ref().unwrap().rows(32, 2, 0, view.language);
        assert!(small[0].contains("현재 세션 · 열린 작업"));
        assert!(small[1].starts_with(" ❯ 다른 작업"));
        view.input.set(&id);
        assert!(picker.update(&mut view).is_none());
        assert!(rows(&view).contains("현재 세션"));
        assert!(!rows(&view).contains(&id));
        let mut overrides = Default::default();
        let list = crate::interactive::line_command(&mut agent, "/resume", &mut overrides)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(list.matches(&id).count(), 1);
        assert!(list.contains(&format!("Current session: {id}\t열린 작업")));
        assert!(
            crate::interactive::line_command(&mut agent, &format!("/resume {id}"), &mut overrides)
                .await
                .is_err()
        );
        assert_eq!(agent.session.info.id, id);
    }

    #[tokio::test]
    async fn resume_picker_excludes_active_session_and_confirms_trash() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let agent = model_agent(home, "http://127.0.0.1:1/v1");
        let mut other = model_agent(home, "http://127.0.0.1:1/v1");
        assert!(session_choices(&agent, false).unwrap().is_empty());
        other
            .session
            .items
            .push(serde_json::json!({"role":"user","content":"hello"}));
        other.session.save().unwrap();
        let id = other.session.info.id.clone();
        drop(other);
        let mut view = View::new(&agent);
        let choices = session_choices(&agent, false).unwrap();
        assert_eq!(choices.len(), 1);
        assert!(choices[0].starts_with(&id));
        let mut picker = Picker::open(PickerKind::Select("/resume", "Resume"), choices, &mut view);
        picker
            .resume_key(&mut view, &agent, KeyCode::Char('r'), true)
            .unwrap();
        view.input.set("renamed");
        picker
            .resume_key(&mut view, &agent, KeyCode::Enter, false)
            .unwrap();
        assert!(picker.choices[0].ends_with("renamed"));
        assert_eq!(picker.offered("renamed idle").len(), 1);
        for answer in [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('y')] {
            picker
                .resume_key(&mut view, &agent, KeyCode::Char('d'), true)
                .unwrap();
            picker.resume_key(&mut view, &agent, answer, false).unwrap();
            assert!(picker.edit_session.is_none());
            assert_eq!(picker.choices.is_empty(), answer == KeyCode::Char('y'));
        }
        frabhand::session::restore_trashed(home, &id).unwrap();
        assert_eq!(session_choices(&agent, false).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn busy_model_picker_keeps_the_draft_and_stages_only_the_last_valid_choice() {
        use axum::{Json, Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/models",
            get(|| async { Json(serde_json::json!({"data":[{"id":"next-model"}]})) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), &base);
        let mut view = View::new(&agent);
        view.input.set("draft");
        let mut cache = ModelCache::new(&agent);
        let tx = Events::default();
        let mut job = begin(agent, None, vec![], tx);
        cache.warm(&job.config);
        let mut picker = cache.picker(&job.config, &mut view);
        let loaded = cache.next().await;
        cache.finish(&mut picker, loaded, &job.config, &mut view);
        let selected = picker.update(&mut view).unwrap();
        assert_eq!(selected, "next-model");
        assert_eq!(picker.draft.text(), "draft");
        job.choose_model(temp.path(), "intermediate", &mut view);
        let mut queued = VecDeque::new();
        for text in ["first", "second"] {
            job.enqueue(
                &mut queued,
                Queued {
                    route: None,
                    draft: text.into(),
                    prompt: text.into(),
                    answer: None,
                },
            );
        }
        job.choose_model(temp.path(), &selected, &mut view);
        assert_eq!(queued[0].route.as_ref().unwrap().model, "intermediate");
        view.start_turn();
        let preview = view
            .activity(80, 20, &queued)
            .into_iter()
            .filter_map(|row| match row {
                render::Activity::Tail(s) => Some(s),
                _ => None,
            })
            .collect::<String>();
        assert!(preview.contains("first") && preview.contains("+1") && !preview.contains("second"));
        job.choose_model(temp.path(), " ", &mut view);
        assert_eq!(job.config.model, "current-model");
        job.choose(temp.path(), None, Some("low"), &mut view);
        job.choose(temp.path(), None, Some("invalid"), &mut view);
        assert!(job.chose_effort && job.chose_model);
        assert_eq!(job.pending.as_ref().unwrap().model, "next-model");
        let reopened = cache.picker(job.next_config(), &mut view);
        assert!(reopened.is_current("next-model"));
        assert_eq!(
            job.pending.as_ref().unwrap().reasoning_effort.as_deref(),
            Some("low")
        );
        server.abort();
    }

    #[tokio::test]
    async fn model_picker_loads_all_provider_models_and_filters_them() {
        use axum::{Json, Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/models",
            get(|| async {
                Json(serde_json::json!({"data":(0..60)
                    .map(|i| serde_json::json!({"id":format!("remote-{i:02}")}))
                    .collect::<Vec<_>>()}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), &base);
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        cache.warm(&agent.session.config);
        cache.next().await.1.unwrap();
        let picker = command_picker("/model", &agent, &mut cache, &mut view)
            .unwrap()
            .unwrap();
        assert!(matches!(picker.kind, PickerKind::Model));
        assert!(picker.loading.is_none());
        assert_eq!(picker.choices.len(), 60);
        assert_eq!(picker.choices[0], "remote-00");
        assert_eq!(picker.choices[59], "remote-59");
        // Alt+P uses the same loader as /model.
        view.input.set("unsent draft");
        let shortcut = cache.picker(&agent.session.config, &mut view);
        assert_eq!(shortcut.choices, picker.choices);
        view.input.set("REMOTE-59");
        assert_eq!(shortcut.update(&mut view).as_deref(), Some("remote-59"));
        assert_eq!(shortcut.draft.text(), "unsent draft");
        server.abort();
    }

    #[tokio::test]
    async fn model_cache_shares_warmup_and_refreshes_expired_lists_in_place() {
        use axum::{Json, Router, http::StatusCode, routing::get};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().route(
            "/v1/models",
            get(move || {
                let number = counter.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if number == 2 {
                        return Err(StatusCode::SERVICE_UNAVAILABLE);
                    }
                    Ok(Json(
                        serde_json::json!({"data":[{"id":format!("model-{number}")}]}),
                    ))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), &base);
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        let cfg = &agent.session.config;
        cache.warm(cfg);
        let mut picker = cache.picker(cfg, &mut view);
        assert!(picker.loading.is_some());
        let loaded = cache.next().await;
        cache.finish(&mut picker, loaded, cfg, &mut view);
        assert_eq!(picker.choices, ["model-1"]);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(599)).await;
        assert_eq!(cache.picker(cfg, &mut view).choices, ["model-1"]);
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let mut stale = cache.picker(cfg, &mut view);
        assert!(stale.loading.is_none());
        assert_eq!(stale.choices, ["model-1"]);
        assert!(cache.next().await.1.is_err());
        assert_eq!(cache.picker(cfg, &mut view).choices, ["model-1"]);
        let loaded = cache.next().await;
        cache.finish(&mut stale, loaded, cfg, &mut view);
        assert_eq!(stale.choices, ["model-1"]);
        assert_eq!(cache.picker(cfg, &mut view).choices, ["model-3"]);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        cache.refresh(&mut picker, cfg, &mut view);
        cache.refresh(&mut picker, cfg, &mut view);
        let refreshed = cache.next().await;
        cache.finish(&mut picker, refreshed, cfg, &mut view);
        assert_eq!(picker.choices, ["model-4"]);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        server.abort();
    }

    #[tokio::test]
    async fn model_cache_isolates_connections_and_discards_prior_login_requests() {
        use axum::{Json, Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/models",
            get(|| async { Json(serde_json::json!({"data":[{"id":"remote"}]})) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), &base);
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        let cfg = &agent.session.config;
        cache.warm(cfg);
        let first = cache.next().await;
        let mut other = cfg.clone();
        other.connection_id = Some("another".into());
        let mut picker = cache.picker(&other, &mut view);
        cache.finish(&mut picker, first, &other, &mut view);
        assert!(picker.loading.is_some());
        assert!(picker.choices.is_empty());
        assert_eq!(cache.picker(cfg, &mut view).choices, ["remote"]);
        cache.clear();
        assert!(cache.picker(cfg, &mut view).loading.is_some());
        let (key, choices) = cache.next().await;
        assert_eq!(key, frabhand::connections::identity(cfg));
        assert_eq!(choices.unwrap(), ["remote"]);
        server.abort();
    }

    #[tokio::test]
    async fn model_picker_prefers_saved_connection_models() {
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let cfg = serde_json::json!({
            "auth":"none", "api_base":agent.session.config.api_base, "model":"current-model"
        });
        frabhand::session::write_json(&temp.path().join("config.json"), &serde_json::json!({
            "active_connection":"local",
            "connections":{"local":{"name":"Local", "config":cfg, "models":["saved-b", "saved-a"]}}
        })).unwrap();
        agent.session.config = frabhand::config::Config::new(
            frabhand::config::settings(temp.path()).unwrap(),
            Default::default(),
            false,
        )
        .unwrap();
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        cache.warm(&agent.session.config);
        let picker = command_picker("/model", &agent, &mut cache, &mut view)
            .unwrap()
            .unwrap();
        assert_eq!(picker.choices, ["saved-b", "saved-a"]);
        assert_eq!(picker.offered("-a sav"), ["saved-a"]);
        assert_eq!(
            view.modal.as_ref().unwrap().options[0].name,
            "saved-b · Local"
        );
        view.input.set("LOCAL -a");
        assert_eq!(picker.update(&mut view).as_deref(), Some("saved-a"));
        view.input.take();
        let mut moved = agent.session.config.clone();
        moved.api_base = "http://localhost:12345".into();
        assert!(frabhand::connections::label(temp.path(), &moved).is_none());
        let connections = command_picker("/connection", &agent, &mut cache, &mut view)
            .unwrap()
            .unwrap();
        assert_eq!(
            selection_command("/connection", connections.offered("local")[0]),
            "/connection local"
        );
        let mut typed = agent.session.config.clone();
        typed.model = "private-local".into();
        cache.remember(&typed);
        cache.remember(&typed);
        assert_eq!(
            cache.picker(&typed, &mut view).choices,
            ["saved-b", "saved-a", "private-local"]
        );
        assert_eq!(
            frabhand::connections::saved_models(temp.path(), &typed).unwrap(),
            ["saved-b", "saved-a"]
        );
        cache.clear();
        assert_eq!(
            cache.picker(&typed, &mut view).choices,
            ["saved-b", "saved-a"]
        );
        assert!(picker.loading.is_none());
    }

    #[tokio::test]
    async fn model_picker_keeps_manual_entry_when_discovery_is_unsupported() {
        use axum::{Router, http::StatusCode, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route("/v1/models", get(|| async { StatusCode::NOT_FOUND }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), &base);
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        let mut picker = command_picker("/model", &agent, &mut cache, &mut view)
            .unwrap()
            .unwrap();
        assert!(picker.loading.is_some());
        let loaded = cache.next().await;
        cache.finish(&mut picker, loaded, &agent.session.config, &mut view);
        assert_eq!(
            picker.choices,
            models::choices(temp.path(), &agent.session.config)
        );
        assert!(
            view.lines
                .iter()
                .any(|line| line.display(false).contains("HTTP 404"))
        );
        let rows = view.modal.as_ref().unwrap().rows(80, 10, 0, view.language);
        assert!(rows.iter().any(|s| s.contains("Could not load models")));
        view.input.set("custom-model");
        assert_eq!(picker.update(&mut view), None);
        assert_eq!(view.input.text(), "custom-model");
        server.abort();
    }

    #[test]
    fn terminal_thread_matches_the_reference_timeline_and_keeps_failures_visible() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut v = View::new(&agent);
        v.user("결과를 확인해 줘");
        v.start_turn();
        for (cmd, result) in [
            ("cd project && rg test", "found\n[exit 0 · 0.2s]"),
            ("cat sample", "data\n[exit 0 · 0.1s]"),
            ("ls", "sample\n[exit 0 · 0.0s]"),
            ("cargo check", "missing field\n[exit 1 · 0.3s]"),
        ] {
            v.on_event(serde_json::json!({"type":"tool_start","args":{"command":cmd}}));
            v.on_event(serde_json::json!({"type":"tool_end","result":result}));
        }
        v.on_event(serde_json::json!({"type":"text","text":"## 결과\n\n`cargo check` 실패"}));
        v.finish_turn(&Ok(String::new()));
        let lines: Vec<_> = v
            .scroll_rows(96, 40)
            .into_iter()
            .skip(6)
            .map(|(s, _)| s)
            .collect();
        assert_eq!(lines[0], "");
        assert!(lines[1].ends_with('╮'));
        assert_eq!(lines[2].trim_start(), "│ 결과를 확인해 줘 │");
        assert!(lines[3].ends_with('╯'));
        assert_eq!(lines[4], "");
        assert_eq!(lines[5], "    Ran 1 shell command · 1 failed");
        assert!(lines[6].starts_with("      $ cargo check") && lines[6].ends_with("exit 1 · 0.3s"));
        assert_eq!(
            &lines[7..13],
            [
                "        missing field",
                "",
                " ╭─ 결과",
                " │",
                " │  cargo check 실패",
                " │"
            ]
        );
        assert!(lines[13].starts_with(" ╰─ ✓ Worked for "));
        v.toggle_output();
        let expanded = v.scroll_rows(96, 40);
        assert!(
            expanded
                .iter()
                .any(|(s, _)| s.starts_with("    $ cat sample"))
        );
        assert!(expanded.iter().any(|(s, _)| s == "      data"));
        v.toggle_output();
        v.language = Language::Korean;
        for width in 8..=48 {
            for (row, tone) in v.scroll_rows(width, 120) {
                assert!(layout::cells(&row) <= width, "{width}: {row}");
                let mut buffer =
                    ratatui_core::buffer::Buffer::empty(Rect::new(0, 0, width as u16, 1));
                v.palette.row(&mut buffer, &row, &tone);
            }
        }
    }

    #[test]
    fn tools_have_a_clear_margin_and_the_reply_starts_at_its_first_line() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.language = Language::Korean;
        view.user("작업");
        for command in ["rg pattern", "echo command"] {
            view.on_event(json!({"type":"tool_start", "args":{"command":command}}));
            view.on_event(json!({"type":"tool_end", "result":"output\n[exit 0 · 0.1s]"}));
        }
        let tail = |view: &View| {
            view.scroll_rows(60, 100)
                .into_iter()
                .skip_while(|(_, tone)| !matches!(tone, Tone::UserBottom))
                .skip(1)
                .map(|(line, _)| line)
                .collect::<Vec<_>>()
        };
        assert!(tail(&view).is_empty());
        view.toggle_output();
        let expanded = tail(&view);
        assert!(expanded.iter().any(|s| s.starts_with("    $ rg pattern")));
        assert!(
            expanded
                .iter()
                .all(|s| s.is_empty() || s.starts_with("    "))
        );
        view.toggle_output();
        let text = "첫줄\n\n다음 문단";
        view.on_event(json!({"type":"text_delta", "text":text}));
        let live = tail(&view);
        assert_eq!(live, ["", " ╭─ 첫줄", " │", " │  다음 문단"]);
        view.on_event(json!({"type":"text", "text":text}));
        assert_eq!(tail(&view), live);
    }

    #[test]
    fn replies_share_one_gutter_across_tools_until_the_next_user_message() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.language = Language::Korean;
        view.user("작업");
        view.start_turn();
        view.on_event(json!({"type":"text", "text":"시작"}));
        for cmd in ["rg abc", "echo ok"] {
            view.on_event(json!({"type":"tool_start", "args":{"command":cmd}}));
            view.on_event(json!({"type":"tool_end", "result":"output\n[exit 0 · 0.1s]"}));
        }
        view.on_event(json!({"type":"text_delta", "text":"완료"}));
        let tail = |v: &View, width| {
            v.scroll_rows(width, 100)
                .into_iter()
                .map(|(s, _)| s)
                .skip_while(|s| !s.ends_with("╭─ 시작"))
                .collect::<Vec<_>>()
        };
        let live = tail(&view, 60);
        assert_eq!(live, [" ╭─ 시작", " │", " ├─ 완료"]);
        view.on_event(json!({"type":"text", "text":"완료"}));
        assert_eq!(tail(&view, 60), live);
        view.toggle_output();
        for width in [12, 60] {
            let expanded = tail(&view, width);
            assert!(expanded.len() > live.len());
            assert!(
                expanded[1..expanded.len() - 1]
                    .iter()
                    .all(|s| s.starts_with(" │")),
                "{expanded:?}"
            );
        }
        view.finish_turn(&Ok(String::new()));
        view.user("다음 질문");
        view.reply("새 답변");
        let rows = tail(&view, 60);
        assert_eq!(&rows[rows.len() - 2..], ["", " ╭─ 새 답변"]);
    }

    #[test]
    fn footer_ignores_saved_and_live_costs_without_losing_context() {
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let baseline = View::new(&agent);
        agent.session.info.usage.cost_usd = 12.34;
        let mut view = View::new(&agent);
        for width in [67, 120] {
            assert_eq!(
                view.footer.line(width, "hint", false),
                baseline.footer.line(width, "hint", false)
            );
        }
        for cost in [12.34, 56.78] {
            view.on_event(
                serde_json::json!({"type":"meter","tokens":32000,"window":400000,"cost":cost}),
            );
            for width in [67, 120] {
                let line = view.footer.line(width, "hint", false);
                assert!(line.contains("current-model") && line.contains("hint"));
                assert!(line.ends_with("8%  ") && !line.contains('$'), "{line}");
            }
        }
        assert_eq!(agent.session.info.usage.cost_usd, 12.34);
    }

    #[test]
    fn running_command_has_a_live_tail_separate_from_history_and_other_notices() {
        use render::Activity;
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.start_turn();
        view.on_event(
            serde_json::json!({"type":"meter","tokens":32000,"window":400000,"cost":0.12}),
        );
        assert!(
            view.footer
                .line(120, "? for shortcuts", false)
                .ends_with("  8%  ")
        );
        view.on_event(serde_json::json!({"type":"tool_start","args":{"command":"head notes"}}));
        view.add("A user command completed");
        view.on_event(
            serde_json::json!({"type":"tool_output","text":"one\ntwo\nthree\nfour\nfive\n"}),
        );
        let rows = view.activity(80, 14, &VecDeque::new());
        assert_eq!(rows.len(), 7);
        assert!(matches!(&rows[1],Activity::Label(s,_) if s=="Running…"));
        assert!(matches!(&rows[2],Activity::Command(s) if s.starts_with("    $ head notes · ")));
        assert!(matches!(&rows[3],Activity::Tail(s) if s=="      two"));
        assert!(matches!(&rows[6],Activity::Tail(s) if s=="      five"));
        view.on_event(serde_json::json!({"type":"tool_end","result":"ok\n[exit 0 · 1.1s]"}));
        assert!(view.running().is_none());
        assert!(
            !view
                .scroll_rows(80, 40)
                .iter()
                .any(|(s, _)| s == "    Read 1 file")
        );
        view.on_event(serde_json::json!({"type":"text_delta","text":"**한글** 답"}));
        let rows = view.activity(80, 14, &VecDeque::new());
        assert!(
            matches!(&rows[1],Activity::Label(s,t) if s=="Writing…" && t.contains("↓ 2 tokens"))
        );
    }

    #[test]
    fn replay_loads_earlier_turns_on_demand_and_preserves_real_receipts() {
        use frabhand::session::{self, ContextChange, Receipt};
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        for i in 0..25 {
            agent.session.items.push(json!({"role":"user", "content": [
                {"type":"input_text", "text": format!("q{i}")}, {"type":"input_image"}]}));
            agent
                .session
                .items
                .push(json!({"role":"assistant", "content":"reply"}));
            let key = session::receipt_key(&agent.session.items).unwrap();
            agent.session.info.receipts.insert(
                key,
                Receipt {
                    seconds: i,
                    status: if i == 24 {
                        "interrupted".into()
                    } else {
                        "done".into()
                    },
                    changes: vec![ContextChange {
                        kind: "compaction".into(),
                        before: 8000,
                        after: 2000,
                        tokens: true,
                        image_delta: 0,
                        viewed: 0,
                        step: 0,
                    }],
                },
            );
        }
        let mut view = View::new(&agent);
        let history = |v: &View| {
            v.lines
                .iter()
                .map(|l| l.display(false).into_owned())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let recent = history(&view);
        assert!(!view.staging());
        assert!(recent.contains("earlier items") && !recent.contains("q0\n"));
        assert!(
            recent.contains("[Image #1] q24") && recent.contains("Interrupted · partial reply")
        );
        assert!(
            recent.contains("Worked for 23s")
                && recent.contains(" ◆ Context compacted · 8.0K → ≈2.0K tokens (-75%)")
        );
        view.toggle_output();
        assert!(history(&view).contains("q0\n"));
        assert!(!history(&view).contains("earlier items"));
    }

    #[test]
    fn replay_failure_warns_instead_of_showing_the_working_set_and_retries_in_place() {
        use frabhand::session;
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let s = &mut agent.session;
        s.items = vec![
            json!({"role":"user","content":"original"}),
            json!({"role":"assistant","content":"answer"}),
        ];
        s.save().unwrap();
        session::write_json(
            &s.dir.join("transcript.json"),
            &vec![json!({"role":"user","content":"edited-context"})],
        )
        .unwrap();
        s.reload_items().unwrap();
        let timeline = s.dir.join("timeline");
        let held = temp.path().join("held");
        std::fs::rename(&timeline, &held).unwrap();
        let mut view = View::new(&agent);
        let text = |v: &View| {
            v.lines
                .iter()
                .map(|l| l.display(false).into_owned())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text(&view).contains(replay::RETRY_HISTORY));
        assert!(!text(&view).contains("edited-context"));
        view.page_rows(80, 20);
        view.toggle_output();
        assert!(view.earlier.is_some());
        view.add("new message");
        std::fs::rename(held, timeline).unwrap();
        view.find_query("original", 0);
        assert_eq!(view.find.as_ref().unwrap().total, 1);
        view.toggle_output();
        let log = text(&view);
        assert!(!log.contains(replay::RETRY_HISTORY) && !log.contains("edited-context"));
        assert_eq!(log.matches("original").count(), 1);
        assert!(log.find("answer").unwrap() < log.find("new message").unwrap());
    }

    #[test]
    fn replay_search_retries_an_unavailable_edit_without_losing_or_repeating_newer_turns() {
        use frabhand::session;
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let s = &mut agent.session;
        s.items = (0..50)
            .map(|i| json!({"role":"user","content":format!("question-{i:02}")}))
            .collect();
        s.save().unwrap();
        session::write_json(&s.dir.join("transcript.json"), &s.items[4..].to_vec()).unwrap();
        s.reload_items().unwrap();
        let edits = s.dir.join("timeline");
        let held = temp.path().join("held");
        std::fs::rename(&edits, &held).unwrap();
        let mut view = View::new(&agent);
        view.page_rows(80, 18);
        view.toggle_output();
        assert!(view.earlier.is_some());
        view.add("new input");
        let args = json!({"command":"echo running"});
        view.tool_start(&args);
        std::fs::rename(held, edits).unwrap();
        view.find_query("question-00", 0);
        assert!(view.earlier.is_none());
        assert_eq!(view.find.as_ref().unwrap().total, 1);
        assert!(view.running().is_some());
        view.tool_end(&args, "done", None);
        view.toggle_output();
        let text = view
            .lines
            .iter()
            .map(|l| l.display(false).into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let mut rest = text.as_str();
        for i in 0..50 {
            let label = format!("question-{i:02}");
            assert_eq!(text.matches(&label).count(), 1);
            rest = rest.split_once(&label).unwrap().1;
        }
        assert!(rest.contains("new input"));
    }

    #[test]
    fn replay_keeps_the_last_user_and_answer_after_many_tools() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let items = &mut agent.session.items;
        items.push(json!({"role":"user", "content":"older question"}));
        items.push(json!({"role":"assistant", "content":"older reply"}));
        items.push(json!({"role":"user", "content":"long question"}));
        for index in 0..45 {
            let id = format!("call{index}");
            items.push(json!({"type":"function_call","name":TOOL,"call_id":id,"input":{"command":"echo test"}}));
            items.push(json!({"type":"function_call_output","call_id":id,"output":"test"}));
        }
        items.push(json!({"role":"assistant", "content":"last answer"}));
        let mut view = View::new(&agent);
        for expanded in [false, true] {
            let rows = view.scroll_rows(80, usize::MAX);
            for label in ["long question", "last answer"] {
                assert_eq!(rows.iter().filter(|(s, _)| s.contains(label)).count(), 1);
            }
            assert_eq!(
                rows.iter().any(|(s, _)| s.contains("older question")),
                expanded
            );
            view.toggle_output();
        }
    }

    #[test]
    fn resumed_tools_are_matched_by_id_without_replaying_harness_notes_or_commands() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        for (call, result) in [
            (
                json!({"type":"function_call","name":TOOL,"arguments":r#"{"command":"cat sample"}"#,"call_id":"a"}),
                json!({"type":"function_call_output","call_id":"a","output":"value\n[exit 0, 0.2s]"}),
            ),
            (
                json!({"role":"assistant","tool_calls":[{"id":"a","function":{"name":TOOL,
                "arguments":r#"{"command":"cat sample"}"#}}]}),
                json!({"role":"tool","tool_call_id":"a","content":"value\n[exit 0 · 0.2s]"}),
            ),
            (
                json!({"role":"assistant","content":[{"type":"tool_use","id":"a","name":TOOL,
                "input":{"command":"cat sample"}}]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"a",
                "content":"value\n[exit 0 · 0.2s]"}]}),
            ),
        ] {
            agent.session.items = vec![
                json!({"role":"user","content":"check"}),
                call,
                result,
                json!({"role":"assistant","content":"done"}),
                json!({"role":"user","content":"[harness] note"}),
            ];
            let mut view = View::new(&agent);
            let rows = view.scroll_rows(100, 30);
            assert_eq!(
                rows.iter()
                    .filter(|(_, tone)| matches!(tone, Tone::User(_)))
                    .count(),
                1
            );
            assert!(!rows.iter().any(|(s, _)| s == "    Read 1 file"));
            assert!(rows.iter().any(|(s, _)| s == " ╰─ ✓ Done"));
            assert!(!rows.iter().any(|(s, _)| s.contains("harness")));
            view.toggle_output();
            assert!(
                view.scroll_rows(100, 30)
                    .iter()
                    .any(|(s, _)| s.starts_with("    $ cat sample"))
            );
        }
    }

    #[test]
    fn command_output_can_be_expanded_during_and_after_execution() {
        let temp = tempfile::tempdir().unwrap();
        let cfg =
            frabhand::config::Config::new(Default::default(), Default::default(), false).unwrap();
        let http = frabhand::auth::client().unwrap();
        let agent = Agent {
            session: frabhand::session::Session::create(temp.path(), temp.path().to_owned(), cfg)
                .unwrap(),
            store: frabhand::auth::Store::new(temp.path(), http.clone()),
            http,
        };
        let mut view = View::new(&agent);
        view.on_event(serde_json::json!({"type":"tool_start","args":{}}));
        view.on_event(serde_json::json!({"type":"tool_output","text":"first line\nlatest line\n"}));
        assert_eq!(
            view.running().unwrap().output.lines().last(),
            Some("latest line")
        );
        view.toggle_output();
        assert_eq!(view.running().unwrap().output, "first line\nlatest line\n");
        view.on_event(
            serde_json::json!({"type":"tool_end","result":"first line\nlatest line\n[exit 0]"}),
        );
        assert!(view.running().is_none());
        assert!(
            view.lines
                .back()
                .unwrap()
                .display(view.output_expanded)
                .contains("first line")
        );
        view.toggle_output();
        let summary = view.lines.back().unwrap().display(view.output_expanded);
        assert!(!summary.contains("first line"));
        assert!(summary.is_empty());
        let full = temp.path().join("tool-log");
        std::fs::write(&full, "Complete output, not the model preview.").unwrap();
        view.on_event(
            serde_json::json!({"type":"tool_end","result":"[output shortened; see log]\n[exit 0]",
            "output_file":full}),
        );
        let row = view.lines.back().unwrap();
        assert!(!row.display(false).contains("Complete output"));
        assert!(row.display(true).contains("Complete output"));
    }

    #[test]
    fn find_updates_in_place_command_output_and_folded_summaries() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.page_rows(60, 12);
        view.toggle_output();
        view.find_query("needle", 0);
        let args = json!({"command":"echo needle"});
        view.on_event(json!({"type":"tool_start", "args":args}));
        view.refresh_find(60, None);
        assert_eq!(view.find.as_ref().unwrap().total, 1);
        view.on_event(json!({"type":"tool_output", "text":"needle needle"}));
        view.refresh_find(60, None);
        assert_eq!(view.find.as_ref().unwrap().total, 3);
        view.on_event(json!({"type":"tool_end", "args":args, "result":"needle\n[exit 0]"}));
        view.refresh_find(60, None);
        assert_eq!(view.find.as_ref().unwrap().total, 2);
        view.toggle_output();
        view.refresh_find(60, None);
        assert_eq!(view.find.as_ref().unwrap().total, 0);
    }

    #[test]
    fn narrowing_search_matches_full_search_across_wraps_edits_and_streaming() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.user("한글 AaAb · 한글 aaab");
        view.reply("A long reply with İ🙂 plus ΟΣ and ος.");
        let check = |v: &mut View, width, query| {
            v.page_rows(width, 12);
            v.find_query(query, 1);
            let full = find::Find::new(&v.scroll_rows(width, usize::MAX), query, 1);
            let hits = v.find.as_ref().unwrap();
            assert_eq!(
                (hits.total, hits.selected),
                (full.total, full.selected),
                "{query}"
            );
            assert_eq!(hits.marks, full.marks, "{query}");
        };
        for query in [
            "",
            "한",
            "한글",
            "한글 aa",
            "한글 aab",
            "AA",
            "aab",
            "i",
            "İ",
            "İ🙂",
            "ο",
            "ος",
        ] {
            check(&mut view, 12, query);
        }
        check(&mut view, 12, "한");
        check(&mut view, 48, "한글");
        check(&mut view, 48, "추가");
        assert_eq!(view.find.as_ref().unwrap().total, 0);
        view.user("추가된 질문");
        view.on_event(json!({"type":"text_delta","text":"추가된 답변"}));
        check(&mut view, 48, "추가된");
        assert_eq!(view.find.as_ref().unwrap().total, 2);
        view.on_event(json!({"type":"text_delta","text":"입니다"}));
        check(&mut view, 48, "추가된 답변입니다");
        assert_eq!(view.find.as_ref().unwrap().total, 1);
        view.on_event(json!({"type":"model_call"}));
        check(&mut view, 48, "추가된 답변입니다!");
    }

    #[test]
    fn longer_search_rescans_changed_output_after_expanding_commands() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let path = tmp.path().join("log");
        let args = json!({"command":"echo message"});
        std::fs::write(&path, "old text").unwrap();
        view.tool_start(&args);
        view.tool_end(&args, "preview\n[exit 0]", Some(path.clone()));
        view.page_rows(80, 12);
        view.find_query("needle", 0);
        view.toggle_output();
        view.find_query("needle-", 0);
        assert_eq!(view.find.as_ref().unwrap().total, 0);
        std::fs::write(&path, "needle-123").unwrap();
        view.find_query("needle-1", 0);
        assert_eq!(view.find.as_ref().unwrap().total, 1);
        std::fs::write(&path, "new line\nneedle-123\nneedle-123").unwrap();
        view.find_query("needle-12", 0);
        let full = find::Find::new(&view.scroll_rows(80, usize::MAX), "needle-12", 0);
        let hits = view.find.as_ref().unwrap();
        assert_eq!(hits.total, 2);
        assert_eq!(hits.marks, full.marks);
        view.toggle_output();
        view.find_query("needle-123", 0);
        assert_eq!(view.find.as_ref().unwrap().total, 0);
    }

    #[test]
    fn find_tracks_stream_retries_and_final_text_without_duplicate_matches() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.page_rows(40, 10);
        view.user("고정");
        view.find_query("검색", 0);
        let mut update = |events: Vec<Value>, expected| {
            for event in events {
                view.on_event(event);
            }
            view.refresh_find(40, None);
            let log = view.scroll_rows(40, usize::MAX);
            let fresh = find::Find::new(&log, "검색", 0);
            let hits = view.find.as_ref().unwrap();
            assert_eq!(hits.total, expected);
            assert_eq!(hits.marks, fresh.marks);
        };
        use serde_json::json;
        update(vec![json!({"type":"text_delta", "text":"검색"})], 1);
        update(
            vec![
                json!({"type":"model_call"}),
                json!({"type":"text_delta", "text":"교체"}),
            ],
            0,
        );
        update(
            vec![json!({"type":"text_delta", "text":"\n\n다음 검색"})],
            1,
        );
        update(vec![json!({"type":"text", "text":"답변 검색"})], 1);
        update(vec![json!({"type":"text_delta", "text":"새 검색"})], 2);
        update(vec![json!({"type":"text", "text":"새로운 답변"})], 1);
    }

    #[test]
    fn find_jumps_across_scroll_windows_match_full_history() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        for i in 0..180 {
            view.user(&format!("사용자 {i} 찾기"));
            view.reply(&format!(
                "**result** {i} {}",
                "한글 sample words ".repeat(i % 5)
            ));
        }
        view.page_rows(80, 14);
        for cols in [80, 15, 36, 80] {
            view.refresh_find(cols, None);
            view.page_rows(cols, 14);
            let full = view.scroll_rows(cols, usize::MAX);
            for i in [0, 179, 90, 1, 178, 76, 121, 0] {
                view.find_query("찾기", i);
                let (start, page) = view.page_rows(cols, 14);
                assert!(page == full[start..start + page.len()]);
                let hits = view.find.as_ref().unwrap();
                assert_eq!(hits.total, 180);
                assert_eq!(hits.reverse_index(), i);
                let row = hits.marks.iter().find(|m| m.2 == hits.selected).unwrap().0;
                assert!((start..start + page.len()).contains(&row));
            }
        }
    }

    #[test]
    fn find_updates_marks_when_rows_change_at_the_same_width_or_after_reflow() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.user("first Needle대화");
        view.page_rows(80, 12);
        let mut picker = Picker::open(PickerKind::Conversation, vec![], &mut view);
        view.input.set("needle대화");
        picker.update(&mut view);
        view.page_rows(80, 12);
        assert_eq!(view.find.as_ref().unwrap().total, 1);
        view.reply("second Needle대화");
        view.refresh_find(80, None);
        view.page_rows(80, 12);
        assert_eq!(view.find.as_ref().unwrap().total, 2);
        picker.index = 1;
        picker.update(&mut view);
        assert_eq!(view.find.as_ref().unwrap().selected, 0);
        view.refresh_find(12, None);
        view.page_rows(12, 12);
        let rows = view.scroll_rows(12, usize::MAX);
        let hits = view.find.as_ref().unwrap();
        assert_eq!(hits.total, 2);
        let matched: String = hits
            .marks
            .iter()
            .map(|(r, span, _)| &rows[*r].0[span.clone()])
            .collect();
        assert_eq!(matched, "Needle대화Needle대화");
    }

    #[test]
    #[ignore = "local timing only: run in release mode without other tests"]
    fn measure_composer_viewport() {
        use std::hint::black_box;
        for (name, text, iterations) in [
            ("multi", "가a\n".repeat(25_000), 50),
            ("single", "가a ".repeat(25_000), 50),
            ("short", "hello world".into(), 50_000),
        ] {
            let mut input = Composer::default();
            input.set(&text);
            let mut samples = [0; 9];
            for ns in &mut samples {
                let start = std::time::Instant::now();
                for _ in 0..iterations {
                    black_box(black_box(&input).display(90, 8));
                }
                *ns = start.elapsed().as_nanos() / iterations;
            }
            samples.sort_unstable();
            println!("{name}: {} ns", samples[4]);
        }
    }

    #[test]
    fn wheel_pages_match_the_full_log_across_cache_edges_resize_and_reversal() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        for i in 0..80 {
            view.user(&format!("prompt {i}"));
            view.reply(&format!("**reply {i}** {}", "hello 한글 world ".repeat(40)));
        }
        for (width, height) in [(80, 32), (48, 28), (96, 45)] {
            let full = view.scroll_rows(width, usize::MAX);
            for offset in [
                0,
                3,
                90,
                165,
                315,
                460,
                234,
                100,
                0,
                99999,
                full.len() - 100,
                300,
                1,
                0,
            ] {
                view.scroll = offset;
                let (_, page) = view.page_rows(width, height);
                assert_eq!(view.scroll, offset.min(full.len() - height));
                let end = full.len() - view.scroll;
                assert_eq!(page.len(), height);
                for ((text, _), (expected, _)) in page.iter().zip(&full[end - height..end]) {
                    assert_eq!(text, expected);
                }
            }
        }
    }

    #[test]
    fn reading_a_streamed_answer_stays_anchored_as_activity_and_footer_rows_change() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        for offset in [0, 10, 40] {
            let mut view = View::new(&agent);
            view.user("question");
            view.start_turn();
            let answer = (0..60)
                .map(|i| format!("paragraph {i}\n\n"))
                .collect::<String>();
            view.live.append(&answer);
            view.scroll = offset;
            let before: Vec<_> = view
                .page_rows(80, 12)
                .1
                .into_iter()
                .map(|row| row.0)
                .collect();
            assert!(before.iter().any(|line| line.contains("paragraph")));
            view.commit_live(Some(&answer));
            view.finish_turn(&Ok(answer.clone()));
            for height in [14, 13] {
                let (_, page) = view.page_rows(80, height);
                if offset == 0 {
                    assert!(page.last().unwrap().0.contains("Worked for"));
                } else {
                    assert!(page.iter().map(|row| &row.0).take(before.len()).eq(&before));
                }
            }
        }
    }

    #[test]
    fn scrolling_during_a_turn_stays_anchored_across_stream_and_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        for i in 0..1000 {
            view.add(&format!("line {i}"));
        }
        view.start_turn();
        view.scroll = 50;
        let page = |view: &mut View| {
            view.page_rows(80, 25)
                .1
                .into_iter()
                .map(|(s, _)| s)
                .collect::<Vec<_>>()
        };
        let initial = page(&mut view);
        view.live.append(&"streaming\n\n".repeat(180));
        assert_eq!(page(&mut view), initial);
        view.commit_live(None);
        view.finish_turn(&Ok(String::new()));
        assert_eq!(page(&mut view), initial);
        view.scroll = 0;
        assert!(page(&mut view).last().unwrap().contains("Worked for"));
    }

    #[test]
    fn viewport_retains_wrapped_rows_before_the_cursor_and_stops_after_visible_lines() {
        let mut input = Composer::default();
        input.set(&format!(
            "{}가나다라\nabc\n{}",
            "old\n".repeat(25000),
            "next\n".repeat(25000)
        ));
        input.cursor = 100006;
        assert_eq!(
            input.display(4, 2),
            (vec!["다라".into(), "abc".into()], 1, 1)
        );
        input.cursor = 100004;
        assert_eq!(
            input.display(4, 2),
            (vec!["가나".into(), "다라".into()], 1, 3)
        );
        input.cursor = 0;
        assert_eq!(input.display(4, 1), (vec!["old".into()], 0, 0));
    }

    #[test]
    fn composer_keeps_explicit_lines_and_moves_between_them() {
        let mut input = Composer::default();
        input.set(
            "first
second",
        );
        assert_eq!(
            input.display(20, 12),
            (vec!["first".into(), "second".into()], 1, 6)
        );
        assert!(input.vertical(true, 20));
        assert_eq!(input.cursor, 5);
        assert!(!input.vertical(true, 20));
        assert!(input.vertical(false, 20));
        assert_eq!(input.cursor, 12);
    }

    #[test]
    fn composer_keeps_a_wide_cursor_in_view_and_removes_control_codes() {
        let mut input = Composer::default();
        input.insert(clean("가界ab\u{1b}").chars());
        assert_eq!(
            input.display(5, 4),
            (vec!["가界a".into(), "b".into()], 1, 1)
        );
        input.edit(KeyCode::Left);
        input.edit(KeyCode::Backspace);
        input.edit(KeyCode::Home);
        assert_eq!(input.display(3, 4), (vec!["가".into(), "界b".into()], 0, 0));
        assert_eq!(input.take(), "가界b");
        assert_eq!(wrap("가界ab\nshort", 4), ["가界", "ab", "shor", "t"]);
        assert_eq!(wrap("word test", 7), ["word ", "test"]);
        assert_eq!(wrap("  abcdefg", 6), ["  abcd", "efg"]);
    }
}
