//! Terminal presentation helpers. Keep cell measurement and layout out of input handling so
//! clipping, responsive footers, and Markdown rows can be tested without opening a terminal.

#[cfg(test)]
use super::markdown::markdown;
use super::{Tone, clean, truncate};
use frabhand::{agent::Agent, config::Provider};
use ratatui_core::style::Color;
use std::{env, path::PathBuf};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const COMMANDS: &[(&str, &str, &str)] = &[
    (
        "Conversation",
        "/copy",
        "copy the model's last reply (/copy 2: the one before it; /copy code: a code block in it)",
    ),
    (
        "",
        "/fork",
        "copy this conversation into a new session and go on there (also /branch)",
    ),
    (
        "",
        "/context",
        "open the model's editable transcript in $EDITOR",
    ),
    (
        "",
        "/thinking",
        "show the model's reasoning summaries (full) or leave them out",
    ),
    (
        "",
        "/export",
        "save this session as a web page (or Markdown: /export notes.md)",
    ),
    ("Session", "/new", "start a new session in this directory"),
    ("", "/resume", "switch to an earlier session"),
    (
        "",
        "/trash",
        "restore or permanently delete trashed sessions",
    ),
    ("", "/rename", "give this session a title"),
    ("", "/status", "model, context and cost of this session"),
    ("", "/quit", "leave (Ctrl+D also works)"),
    ("Model", "/model", "switch the model"),
    ("", "/effort", "change the model's reasoning effort"),
    (
        "",
        "/fast",
        "[on|off|status] toggle ChatGPT Fast · increased usage",
    ),
    ("", "/usage", "this session's tokens and cost"),
    ("Setup", "/login", "sign in with ChatGPT or save an API key"),
    ("", "/logout", "remove a sign-in or saved API key"),
    ("", "/mcp", "your MCP servers and their tools"),
    ("", "/skills", "the skills this session is told about"),
    ("", "/language", "change interface language"),
    ("", "/theme", "dark or light colours, or auto"),
    (
        "",
        "/context-animation",
        "context edits and compaction: original, fast, minimal or off",
    ),
    ("", "/vim", "[on|off] vim keys in the input"),
    ("", "/mouse", "[on|off] wheel scrolls, drag copies"),
    (
        "",
        "/prevent-sleep",
        "prevent system sleep: off, working or always",
    ),
    ("", "/help", "commands and keys"),
    (
        "frabhand",
        "/rewind",
        "rewind to before one of your messages",
    ),
    ("", "/retry", "retry the unfinished turn"),
    ("", "/next", "[on|off|status] next prompt · Tab accepts"),
    (
        "",
        "/auto-reset",
        "[on|off] use Codex reset credits 5 min before expiry",
    ),
    ("", "/connection", "switch the saved connection"),
];

pub const SHORTCUTS: &[(&str, &str)] = &[
    ("/", "commands"),
    ("@", "mention a file"),
    ("!", "shell command"),
    ("enter", "send"),
    ("shift+enter", "new line (or Ctrl+J)"),
    ("↑ ↓", "history"),
    ("ctrl+r", "search history"),
    ("ctrl+g", "edit in $EDITOR"),
    ("alt+p", "switch model"),
    ("esc", "stop the model"),
    ("esc esc", "rewind, or clear"),
    ("ctrl+o", "command output"),
    ("ctrl+v", "paste an image"),
    ("pgup pgdn", "scroll"),
    ("ctrl+f", "search"),
    ("alt+↑ ↓", "your messages"),
    ("ctrl+l", "redraw"),
    ("ctrl+d", "quit"),
];

// tmux 3.4 splits a ZWJ sequence longer than its 21-byte grid cell. A family
// emoji then advances by four columns even though it remains one editable grapheme.
static TMUX_34: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub(super) fn detect_cell_widths() {
    TMUX_34.get_or_init(|| {
        env::var("TERM_PROGRAM").as_deref() == Ok("tmux")
            && env::var("TERM_PROGRAM_VERSION").as_deref() == Ok("3.4")
    });
}

fn long_join(glyph: &str) -> bool {
    glyph.len() > 21 && glyph.contains('\u{200d}')
}

pub(super) fn split_emoji(text: &str) -> bool {
    TMUX_34.get() == Some(&true) && long_join(text) && text.graphemes(true).any(long_join)
}

pub(super) fn min_columns(text: &str) -> usize {
    if split_emoji(text) { 4 } else { 2 }
}

pub fn cells(text: &str) -> usize {
    if split_emoji(text) {
        text.graphemes(true)
            .map(|g| if long_join(g) { 4 } else { g.width() })
            .sum()
    } else {
        text.width()
    }
}

pub(super) fn user_rows(text: &str, width: usize, limit: usize) -> Vec<(String, Tone)> {
    if limit == 0 {
        return Vec::new();
    }
    if width < 8 {
        return super::gutter(text, &Tone::Plain, width, limit);
    }
    // Measure the whole message even when the viewport shows only its tail.
    let room = width.saturating_sub(width / 5 + 4).max(4);
    let mut lines = Vec::new();
    let mut longest = 1;
    for part in text.split('\n') {
        for (i, line) in super::wrap(part, room).into_iter().enumerate() {
            let size = cells(&line);
            longest = longest.max(size);
            lines.push((line, size, i > 0));
        }
    }
    let indent = " ".repeat(width - longest - 4);
    let rule = "─".repeat(longest + 2);
    let mut rows = Vec::with_capacity(limit.min(lines.len() + 2));
    if lines.len() + 2 <= limit {
        rows.push((format!("{indent}╭{rule}╮"), Tone::UserTop));
    }
    let skip = lines.len().saturating_sub(limit - 1);
    let start = indent.len() + "│ ".len();
    for (line, size, wrapped) in lines.into_iter().skip(skip) {
        let tone = Tone::User(start..start + line.len()).wrapped(wrapped);
        let pad = longest - size;
        rows.push((format!("{indent}│ {line}{:pad$} │", ""), tone));
    }
    rows.push((format!("{indent}╰{rule}╯"), Tone::UserBottom));
    rows
}

pub fn fit(text: &str, columns: usize) -> String {
    if cells(text) <= columns {
        text.into()
    } else if columns == 0 {
        String::new()
    } else {
        format!("{}…", truncate(text, columns - 1))
    }
}

// Preserve the effort and Fast indicator when the model name would push them off screen.
fn fit_model(text: &str, columns: usize) -> String {
    if cells(text) > columns
        && let Some((model, effort)) = text.rsplit_once(" · ")
    {
        let available = columns.saturating_sub(cells(effort) + 3);
        if available == 0 {
            return tail(effort, columns);
        }
        return format!("{} · {effort}", fit(model, available));
    }
    fit(text, columns)
}

pub(super) fn middle(text: &str, columns: usize) -> String {
    if cells(text) <= columns {
        return text.into();
    }
    let left = truncate(text, columns / 2);
    format!("{left}{}", tail(text, columns - cells(&left)))
}

pub(super) fn tail(text: &str, columns: usize) -> String {
    if columns == 0 {
        return String::new();
    }
    if cells(text) <= columns {
        return text.into();
    }
    let mut left = columns.saturating_sub(1);
    let suffix: Vec<_> = text
        .graphemes(true)
        .rev()
        .take_while(|glyph| {
            let w = cells(glyph);
            if w > left {
                return false;
            }
            left -= w;
            true
        })
        .collect();
    format!("…{}", suffix.into_iter().rev().collect::<String>())
}

pub(super) fn shortcut_widths(ui: super::Language) -> (usize, usize) {
    let key = SHORTCUTS.iter().map(|(s, _)| cells(s)).max().unwrap_or(0) + 1;
    let what = SHORTCUTS
        .iter()
        .map(|(_, s)| cells(ui.label(s)))
        .max()
        .unwrap_or(0)
        + 1;
    (key, what)
}

pub(super) fn shortcut_page(
    columns: usize,
    height: usize,
    page: usize,
    ui: super::Language,
) -> (Vec<String>, usize) {
    let (key, what) = shortcut_widths(ui);
    let cols = (columns / (2 + key + what)).clamp(1, 3);
    let rows = SHORTCUTS.len().div_ceil(cols);
    let height = height.max(2);
    let count = if rows > height { height - 1 } else { height };
    let pages = rows.div_ceil(count);
    let page = page.min(pages - 1);
    let mut lines = Vec::new();
    for row in page * count..(page * count + count).min(rows) {
        let mut line = String::new();
        for col in 0..cols {
            if let Some((label, summary)) = SHORTCUTS.get(col * rows + row) {
                let summary = ui.label(summary);
                line.push_str(&format!(
                    "  {label:<key$}{summary:<what$}",
                    what = what + summary.chars().count() - cells(summary),
                    key = key + label.chars().count() - cells(label)
                ));
            }
        }
        lines.push(fit(line.trim_end(), columns));
    }
    if pages > 1 {
        lines.push(fit(
            &format!(
                " {}/{} · {}",
                page + 1,
                pages,
                ui.label("↑↓ more · esc close")
            ),
            columns,
        ));
    }
    (lines, pages)
}

// Two dots across and four down per cell keep the claw and its looping wrist light at terminal sizes.
const CLAW: [&str; 6] = [
    " ⢀⡴⢖⡾⠋ ⣀",
    "⣰⠋ ⠻⣄  ⣹⢦",
    "⢿   ⠘⠶⠚⠁⡼",
    "⠈⠳⣄⡀⢀⣀⡤⠞⠁",
    "⢀⡤⠖⠋⠙⡆",
    "⢯⣀⣀⡤⠞⠁",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub claw: [Color; CLAW.len()],
    pub accent: Color,
    pub dim: Color,
    pub rule: Color,
    pub shell: Color,
    pub text: Color,
    pub code: Color,
    pub string: Color,
    pub number: Color,
    pub ok: Color,
    pub add: Color,
    pub remove: Color,
    pub error: Color,
}

impl Palette {
    pub fn new(theme: Option<&str>, colorfgbg: Option<&str>) -> Self {
        let light = match theme {
            Some("light") => true,
            Some("dark") => false,
            _ => colorfgbg
                .and_then(|s| s.rsplit(';').next()?.parse::<u8>().ok())
                .is_some_and(|s| matches!(s, 7 | 9..=15)),
        };
        let rgb = |(r, g, b)| Color::Rgb(r, g, b);
        let (accent, dim, rule, shell) = if light {
            (
                (107, 63, 242),
                (102, 102, 107),
                (180, 180, 174),
                (217, 42, 94),
            )
        } else {
            (
                (164, 139, 255),
                (156, 156, 161),
                (85, 85, 92),
                (255, 77, 141),
            )
        };
        let claw = if light {
            [
                (192, 84, 22),
                (209, 64, 52),
                (206, 44, 93),
                (177, 51, 147),
                (140, 57, 201),
                accent,
            ]
        } else {
            [
                (255, 187, 107),
                (255, 143, 107),
                (255, 110, 138),
                (237, 114, 188),
                (200, 124, 233),
                accent,
            ]
        };
        Self {
            claw: claw.map(rgb),
            accent: rgb(accent),
            dim: rgb(dim),
            rule: rgb(rule),
            shell: rgb(shell),
            text: rgb(if light { (11, 11, 12) } else { (245, 245, 242) }),
            code: rgb(if light {
                (42, 95, 209)
            } else {
                (143, 182, 255)
            }),
            string: rgb(if light {
                (34, 114, 63)
            } else {
                (154, 217, 174)
            }),
            number: rgb(if light { (138, 83, 0) } else { (237, 194, 122) }),
            add: rgb(if light {
                (26, 127, 55)
            } else {
                (126, 226, 168)
            }),
            remove: rgb(if light {
                (207, 34, 46)
            } else {
                (255, 168, 180)
            }),
            ok: rgb(if light { (26, 127, 55) } else { (92, 201, 139) }),
            error: rgb(if light {
                (207, 34, 46)
            } else {
                (255, 107, 107)
            }),
        }
    }
}

#[derive(Clone, Copy, Default)]
enum Bar {
    Line,
    #[default]
    Wide,
    Block,
}

impl Bar {
    fn width(self, columns: usize) -> usize {
        let (standard, wide) = match columns {
            ..72 => (0, 0),
            72..90 => (12, 16),
            90..100 => (16, 24),
            100..140 => (24, 40),
            _ => (32, 48),
        };
        if matches!(self, Self::Wide) {
            wide
        } else {
            standard
        }
    }

    fn display(self, columns: usize, percent: usize) -> String {
        if matches!(self, Self::Block) {
            let eighths = (percent * columns * 8 + 50) / 100;
            let blocks = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
            (0..columns)
                .map(|i| blocks[eighths.saturating_sub(i * 8).min(8)])
                .collect()
        } else {
            let used = ((percent * columns + 50) / 100)
                .max(usize::from(percent > 0))
                .min(columns);
            format!("{}{}", "━".repeat(used), "─".repeat(columns - used))
        }
    }
}

pub fn ago(time: f64) -> String {
    let s = (frabhand::session::now() - time).max(0.) as u64;
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

pub(super) struct FooterLine {
    pub text: String,
    // Animation uses terminal cells; the renderer needs a UTF-8 byte range.
    pub origin: (usize, usize),
    pub bar: Option<std::ops::Range<usize>>,
}

pub struct Footer {
    usage: (Option<u64>, Option<usize>),
    bar: Bar,
    pub(super) model: String,
    provider: String,
    plan: String,
    pub(super) host: String,
    folder: String,
    context: Option<usize>,
    cost: Option<String>,
}

impl Footer {
    pub fn new(agent: &Agent) -> Self {
        let cfg = &agent.session.config;
        let source = frabhand::connections::label(agent.session.home(), cfg)
            .filter(|name| name != "Current connection")
            .map(|name| format!(" · {name}"))
            .unwrap_or_default();
        let cwd = &agent.session.info.cwd;
        let home = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        let folder = home
            .and_then(|home| cwd.strip_prefix(home).ok())
            .map(|p| {
                if p.as_os_str().is_empty() {
                    "~".into()
                } else {
                    format!("~/{}", p.display())
                }
            })
            .unwrap_or_else(|| cwd.display().to_string());
        #[cfg(windows)]
        let folder = folder.strip_prefix(r"\\?\").map_or_else(
            || folder.clone(),
            |path| {
                path.strip_prefix(r"UNC\")
                    .map_or_else(|| path.to_owned(), |unc| format!(r"\\{unc}"))
            },
        );
        let host = reqwest::Url::parse(&cfg.api_base)
            .ok()
            .and_then(|url| {
                let host = url.host()?.to_string();
                Some(
                    url.port()
                        .map_or_else(|| host.clone(), |p| format!("{host}:{p}")),
                )
            })
            .unwrap_or_else(|| "the server".into());
        let plan = if !source.is_empty() {
            source.trim_start_matches(" · ").to_owned()
        } else if cfg.provider == Provider::Copilot {
            "GitHub Copilot subscription (official SDK)".into()
        } else if agent.store.signs_with_plan(cfg) {
            "ChatGPT plan".into()
        } else if cfg.auth == frabhand::config::Auth::Google {
            "Google".into()
        } else if cfg.api_base.trim_end_matches('/') != cfg.provider.defaults().0 {
            if cfg.auth == frabhand::config::Auth::None || cfg.api_key_env.is_empty() {
                format!("No API key via {host}: --api-key-env names one")
            } else {
                format!("{host} · API key")
            }
        } else if cfg.auth == frabhand::config::Auth::None {
            "No API key".into()
        } else if !agent.store.has_api_credentials(cfg).unwrap_or(false) {
            "Not signed in: /login".into()
        } else if !cfg.api_key_env.is_empty() && env::var_os(&cfg.api_key_env).is_some() {
            format!("{} in the environment", cfg.api_key_env)
        } else {
            format!("{} saved", cfg.api_key_env)
        };
        let mut usage = (None, agent.session.context_window());
        let context = agent
            .session
            .context_window()
            .filter(|&n| n != 0 && agent.session.info.calls != 0)
            .map(|n| {
                let used = agent
                    .session
                    .info
                    .last_context_tokens
                    .or_else(|| {
                        agent.session.items.last().and_then(|item| {
                            let note = crate::interactive::text(item);
                            let (_, usage) = note
                                .strip_prefix("[harness] turn ")?
                                .split_once(" | context ")?;
                            usage
                                .split_whitespace()
                                .next()?
                                .replace(',', "")
                                .parse()
                                .ok()
                        })
                    })
                    .unwrap_or_else(|| {
                        frabhand::context::info(&agent.session)["estimated_input_tokens"]
                            .as_u64()
                            .unwrap_or(0)
                    });
                usage.0 = Some(used);
                ((used as f64 / n as f64) * 100.0).round().min(100.0) as usize
            });
        let usd = agent.session.info.usage.cost_usd;
        Self {
            usage,
            plan: clean(&plan).replace('\n', " "),
            host,
            bar: match super::settings(agent.session.home())["context_bar"].as_str() {
                Some("line") => Bar::Line,
                Some("block") => Bar::Block,
                _ => Bar::Wide,
            },
            model: clean(&format!(
                "{} · {}",
                cfg.model,
                crate::interactive::effort_label(agent.session.home(), cfg, "none")
            ))
            .replace('\n', " "),
            provider: if cfg.provider == Provider::OpenaiResponses {
                String::new()
            } else {
                serde_json::to_value(cfg.provider)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default()
            },
            folder: clean(&folder).replace('\n', " "),
            context,
            cost: (usd >= 0.01).then(|| format!("${usd:.2}")),
        }
    }

    pub(super) fn block(&self) -> bool {
        matches!(self.bar, Bar::Block)
    }

    pub(super) fn context_usage(&self) -> (Option<u64>, Option<usize>) {
        self.usage
    }
    pub(super) fn meter(&mut self, tokens: u64, window: u64, usd: f64) {
        self.set_context(tokens, window);
        self.cost = (usd >= 0.01).then(|| format!("${usd:.2}"));
    }
    pub(super) fn set_context(&mut self, tokens: u64, window: u64) {
        self.usage = (Some(tokens), Some(window as usize));
        if window > 0 {
            self.context =
                Some((tokens as f64 / window as f64 * 100.0).round().min(100.0) as usize);
        }
    }

    pub(super) fn banner(&self, columns: usize) -> Vec<(String, Tone)> {
        let draw = columns >= 33;
        let room = columns.saturating_sub(if draw { 14 } else { 2 });
        let mut model = self.model.clone();
        for piece in [&self.provider, &self.plan]
            .into_iter()
            .filter(|v| !v.is_empty())
        {
            if cells(&model) + 3 + cells(piece) >= room {
                break;
            }
            model.push_str(" · ");
            model.push_str(piece);
        }
        let version = concat!("v", env!("CARGO_PKG_VERSION"));
        let (title, subtitle) = if room < cells(crate::APP_NAME) {
            ("frabhand".to_owned(), "[CUSTOM]")
        } else if room < cells(crate::APP_NAME) + 2 + cells(version) {
            (crate::APP_NAME.to_owned(), version)
        } else {
            (
                format!("{}  {version}", crate::APP_NAME),
                "Give the model a freehand!",
            )
        };
        let lines = [
            String::new(),
            fit(&title, room),
            fit(subtitle, room),
            String::new(),
            fit_model(&model, room),
            tail(&self.folder, room),
        ];
        lines
            .into_iter()
            .zip(CLAW)
            .zip(0u8..)
            .skip(usize::from(!draw))
            .map(|((line, mark), row)| {
                let mut text = if draw {
                    format!("  {mark:9}   ")
                } else {
                    " ".repeat(columns.min(2))
                };
                // Keep the byte boundary with the row: selection and scrolling need unstyled text.
                let label = text.len() as u8; // At most nine braille characters and five spaces.
                text.push_str(&line);
                (text, Tone::Banner { row, label })
            })
            .collect()
    }

    #[cfg(test)]
    pub fn line(&self, columns: usize, hint: &str, flash: bool) -> String {
        self.line_at(columns, hint, flash, None, false).text
    }
    pub(super) fn line_at(
        &self,
        columns: usize,
        hint: &str,
        flash: bool,
        level: Option<usize>,
        stage: bool,
    ) -> FooterLine {
        let context = level.or(self.context);
        let model = format!("  {}", self.model);
        let model_hint = if hint.is_empty() {
            model.clone()
        } else {
            format!("{model}   {hint}")
        };
        let percent = context.map(|n| format!("{n}%")).unwrap_or_default();
        let right = |context: &str, cost: Option<&str>| match (context.is_empty(), cost) {
            (false, Some(cost)) => format!("{context}   {cost}  "),
            (false, None) => format!("{context}  "),
            (true, Some(cost)) => format!("{cost}  "),
            _ => String::new(),
        };
        if let Some(level) = context {
            for n in (8..=self.bar.width(columns)).rev() {
                let bar = self.bar.display(n, level);
                let meter = if stage {
                    " ".repeat(n + 5)
                } else {
                    format!("{bar} {level:>3}%")
                };
                let tail = right(&meter, self.cost.as_deref());
                if let Some(text) = align(&model_hint, &tail, columns) {
                    let start = text.len() - tail.len();
                    return FooterLine {
                        text,
                        origin: (columns - cells(&tail), n),
                        bar: (!stage).then_some(start..start + bar.len()),
                    };
                }
            }
        }
        for (left, cost) in [
            (&model_hint, self.cost.as_deref()),
            (&model_hint, None),
            (if flash { &model_hint } else { &model }, None),
        ] {
            let tail = right(&percent, cost);
            if let Some(text) = align(left, &tail, columns) {
                return FooterLine {
                    text,
                    origin: (columns - cells(&tail) + cells(&percent), 12),
                    bar: None,
                };
            }
        }
        let text = if flash {
            truncate(&format!("  {hint}"), columns)
        } else {
            fit_model(&model, columns.saturating_sub(2))
        };
        FooterLine {
            text,
            origin: (columns, 12),
            bar: None,
        }
    }
}

fn align(left: &str, right: &str, columns: usize) -> Option<String> {
    let used = cells(left) + cells(right);
    (used + if right.is_empty() { 0 } else { 2 } <= columns)
        .then(|| format!("{left}{}{right}", " ".repeat(columns - used)))
}

pub fn token_count(n: u64) -> String {
    match n {
        1_000_000.. => format!("{:.1}M", n as f64 / 1e6),
        1_000.. => format!("{:.1}K", n as f64 / 1e3),
        _ => n.to_string(),
    }
}

pub fn duration(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {}s", seconds / 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_page_on_small_terminals_and_keep_the_exit_visible() {
        let (first, pages) = shortcut_page(39, 7, 0, Default::default());
        assert_eq!(pages, 3);
        assert!(first.last().unwrap().contains("1/3 · ↑↓ more · esc close"));
        assert!(
            shortcut_page(39, 7, 2, Default::default())
                .0
                .iter()
                .any(|line| line.contains("ctrl+d"))
        );
    }

    #[test]
    fn bar_width_and_partial_blocks_match_terminal_settings() {
        assert_eq!(Bar::Wide.width(71), 0);
        assert_eq!(Bar::Wide.width(100), 40);
        assert_eq!(Bar::Line.width(100), 24);
        assert_eq!(Bar::Block.display(3, 50), "█▌ ");
    }

    #[test]
    fn crab_claw_aligns_with_brand_and_folds_on_narrow_screens() {
        let footer = Footer {
            usage: (None, None),
            bar: Bar::Wide,
            model: "local · high".into(),
            provider: "test".into(),
            folder: "프로젝트/작업".into(),
            host: String::new(),
            plan: String::new(),
            context: None,
            cost: None,
        };
        for cols in 0..=100 {
            let lines = footer.banner(cols);
            assert!(
                lines.iter().all(|(line, _)| cells(line) <= cols),
                "columns: {cols}"
            );
            assert_eq!(
                lines.iter().any(|(line, _)| line.contains(CLAW[3])),
                cols >= 33
            );
            if cols >= 10 {
                assert!(lines.iter().any(|(line, _)| line.contains("[CUSTOM]")));
            }
            let wide = cols >= 33;
            assert_eq!(lines.len(), if wide { 6 } else { 5 });
            for (line, tone) in lines {
                let Tone::Banner { row, label } = tone else {
                    panic!("banner lost its styling");
                };
                let (mark, text) = line.split_at(usize::from(label));
                assert_eq!(cells(mark), if wide { 14 } else { cols.min(2) });
                if wide {
                    assert_eq!(mark.trim(), CLAW[usize::from(row)].trim());
                }
                if row == 1 && cols >= 11 {
                    assert!(text.starts_with("frabhand"));
                }
            }
        }
    }

    #[test]
    fn footer_drops_the_bar_before_the_hint_and_cost() {
        let footer = Footer {
            usage: (None, None),
            bar: Bar::Wide,
            model: "abcdefghijklmnop · low".into(),
            provider: String::new(),
            folder: String::new(),
            host: String::new(),
            plan: String::new(),
            context: Some(42),
            cost: Some("$1.23".into()),
        };
        let narrow = footer.line(67, "? for shortcuts", false);
        assert!(narrow.ends_with("42%   $1.23  "));
        assert!(!narrow.contains("context"));

        assert!(narrow.contains("? for shortcuts"));
        assert!(!narrow.contains('━'));
        let wide = footer.line(120, "? for shortcuts", false);
        assert!(!wide.contains("context"));
        assert!(wide.ends_with(&format!("{}  42%   $1.23  ", Bar::Wide.display(40, 42))));
    }

    #[test]
    fn meter_coordinates_and_colors_do_not_depend_on_the_label_or_hint_width() {
        use ratatui_core::{buffer::Buffer, layout::Rect};
        let palette = Palette::new(Some("dark"), None);
        for bar in [Bar::Wide, Bar::Line, Bar::Block] {
            let footer = Footer {
                usage: (None, None),
                bar,
                model: "모델 · high".into(),
                provider: String::new(),
                folder: String::new(),
                host: String::new(),
                plan: String::new(),
                context: Some(42),
                cost: None,
            };
            let line = footer.line_at(96, "단축키 보기", false, None, false);
            let stage = footer.line_at(96, "단축키 보기", false, None, true);
            let (x, n) = line.origin;
            let meter = line.bar.as_ref().unwrap();
            assert_eq!(cells(&line.text[..meter.start]), x);
            assert_eq!(line.text[meter.clone()], bar.display(n, 42));
            assert_eq!(&line.text[meter.end..], "  42%  ");
            assert_eq!(stage.origin, line.origin);
            assert!(stage.bar.is_none() && !stage.text.contains("context"));
            let mut row = Buffer::empty(Rect::new(0, 0, 96, 1));
            palette.panel(&mut row, &line.text, Some(meter), 0.0);
            assert_eq!(row[(x as u16, 0)].fg, palette.accent);
            assert_eq!(row[((x + n - 1) as u16, 0)].fg, palette.rule);
        }
    }

    #[test]
    fn table_cells_keep_empty_values_escaped_pipes_and_explicit_breaks() {
        let reply = markdown("A | 한글 | C\n---|:---:|---\n| | x | a\\|b\n1 | 가<br>나 | 3");
        assert_eq!(
            reply.render(80),
            concat!(
                "┌───┬──────┬─────┐\n",
                "│ A │ 한글 │  C  │\n",
                "├───┼──────┼─────┤\n",
                "│   │  x   │ a|b │\n",
                "├───┼──────┼─────┤\n",
                "│ 1 │  가  │ 3   │\n",
                "│   │  나  │     │\n",
                "└───┴──────┴─────┘"
            )
        );
        for width in 7..=40 {
            let display = reply.render(width);
            assert!(
                display.lines().all(|line| cells(line) <= width),
                "{width}: {display}"
            );
            assert!(display.contains('한') && display.contains('가') && display.contains('나'));
        }
    }

    #[test]
    fn table_layout_is_local_to_each_table_and_skips_fenced_code() {
        let code = "```\nA|B\n---|---\n1|2\n```";
        assert_eq!(markdown(code).render(80), "A|B\n---|---\n1|2");
        let source = format!("{code}\n\nA|B\n---|---\nlong|2\n\n> C|D\n> ---|---\n> 3|4");
        let reply = markdown(&source);
        assert_eq!(
            reply.render(80),
            concat!(
                "A|B\n---|---\n1|2\n\n",
                "┌──────┬───┐\n│  A   │ B │\n├──────┼───┤\n│ long │ 2 │\n└──────┴───┘\n\n",
                "▌ ┌───┬───┐\n▌ │ C │ D │\n▌ ├───┼───┤\n▌ │ 3 │ 4 │\n▌ └───┴───┘"
            )
        );
    }

    #[test]
    fn markdown_keeps_text_and_formats_blocks_without_raw_markers() {
        let draft =
            "## 결과\n\n**한글** and `inline`\n\n- first\n- second\n\n```rs\nlet x = 1;\n```";
        let reply = markdown(draft);
        let display = reply.render(80);
        assert!(display.contains("결과\n\n한글 and inline"));
        assert!(display.contains("- first\n- second"));
        assert!(display.ends_with("\n\nlet x = 1;"));
        assert!(!display.contains("```"));
    }
}
