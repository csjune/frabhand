//! Keep search keys and command arguments independent of labels and available terminal cells.
use super::{Language, Picker, PickerKind, clean, fit, layout::cells, wrap};

fn rate_label(rate: &serde_json::Value, ui: Language) -> String {
    let labels = match ui {
        Language::English => ["in", "read", "write", "out"],
        Language::Korean => ["입력", "읽기", "쓰기", "출력"],
    };
    ["input", "cached_input", "cache_write", "output"]
        .into_iter()
        .zip(labels)
        .map(|(field, label)| {
            let value = rate[field]
                .as_f64()
                .map(|n| n * 1e6)
                .filter(|n| n.is_finite() && *n >= 0.);
            let text = match value {
                None => "—".into(),
                Some(n) if n != 0. && !(0.0001..1e6).contains(&n) => format!("${n:.3e}"),
                Some(n) => format!("${n:.8}")
                    .trim_end_matches('0')
                    .trim_end_matches('.')
                    .to_owned(),
            };
            format!("{label} {text}")
        })
        .collect::<Vec<_>>()
        .join("  ")
}

impl PickerKind {
    pub(super) fn simple(self) -> bool {
        matches!(
            self,
            Self::Select(
                "/language"
                    | "/confirm-rewind"
                    | "/effort"
                    | "/theme"
                    | "/thinking"
                    | "/prevent-sleep"
                    | "/context-animation",
                _
            )
        )
    }

    fn sessions(self) -> bool {
        matches!(self, Self::Select("/resume" | "/trash", _))
    }
}

#[derive(Default)]
pub(super) struct Entry {
    pub name: String,
    detail: String,
}

pub(super) struct Panel {
    pub kind: PickerKind,
    pub title: String,
    pub options: Vec<Entry>,
    preview: Option<String>,
    active_session: Option<Entry>,
    notice: Option<&'static str>,
    hints: Vec<&'static str>,
}

impl Picker {
    fn hints(&self) -> Vec<&'static str> {
        if self.edit_session.is_some() || matches!(self.kind, PickerKind::Conversation) {
            return vec![];
        }
        let mut hints = vec!["↑↓ move", "enter select", "esc cancel"];
        match self.kind {
            PickerKind::Select("/resume", _) => {
                hints.push(if self.everywhere {
                    "Ctrl+A here"
                } else {
                    "Ctrl+A all"
                });
                if self.freehand_only {
                    hints.extend(["Enter import", "Tab both"]);
                } else {
                    hints.extend(["Ctrl+R rename", "Ctrl+D delete", "Tab FreeHand"]);
                }
                hints.push("Ctrl+T trash");
            }
            PickerKind::Select("/trash", _) => {
                hints[1] = "Enter restore";
                hints.extend(["Ctrl+D delete forever", "Ctrl+T resume"]);
            }
            PickerKind::Model => {
                if self.routes.is_some() {
                    hints.insert(0, "←→/Tab connection");
                }
                hints.push("Ctrl+R refresh");
            }
            _ => (),
        }
        hints
    }

    fn entry(&self, raw: &str, ui: Language) -> Entry {
        let mut name = clean(raw).replace(char::is_control, " ");
        if self.kind.sessions() {
            // The original ID remains in the searchable value, never in the visible title.
            let (_, rest) = name.split_once("  ").unwrap_or(("", &name));
            if raw.starts_with(crate::import::PREFIX) {
                return Entry {
                    name: rest.to_owned(),
                    ..Entry::default()
                };
            }
            let (meta, title) = rest.split_once("  ").unwrap_or(("", rest));
            let mut prefix = String::new();
            let mut detail = meta;
            if matches!(self.kind, PickerKind::Select("/resume", _)) {
                if let Some(unpinned) = detail.strip_prefix("★ · ") {
                    prefix.push_str("★ ");
                    detail = unpinned;
                }
                if let Some((state, info)) = detail.split_once(" · ") {
                    if state == "unfinished" {
                        prefix.push_str("◷ ");
                    }
                    detail = info;
                }
            }
            let mut info = detail.to_owned();
            if matches!(ui, Language::Korean) {
                let mut parts = detail.splitn(3, " · ");
                let age = parts
                    .next()
                    .unwrap_or_default()
                    .replace("just now", "방금")
                    .replace("m ago", "분 전")
                    .replace("h ago", "시간 전")
                    .replace("d ago", "일 전");
                info = std::iter::once(age)
                    .chain(
                        parts.map(|s| s.replace(" calls", "회 호출").replace(" call", "회 호출")),
                    )
                    .collect::<Vec<_>>()
                    .join(" · ");
            }
            return Entry {
                name: format!("{prefix}{title}"),
                detail: info,
            };
        }
        let detail = match (self.kind, raw) {
            (PickerKind::Select("/theme", _), "auto") => "Follow terminal appearance",
            (PickerKind::Select("/thinking", _), "titles") => "Show the current reasoning step",
            (PickerKind::Select("/thinking", _), "full") => {
                "Keep reasoning summaries in the conversation"
            }
            (PickerKind::Select("/thinking", _), "off") => "Hide reasoning summaries",
            (PickerKind::Select("/context-animation", _), "original") => "Full animation (7.17s)",
            (PickerKind::Select("/context-animation", _), "fast") => "Full animation (2.5s)",
            (PickerKind::Select("/context-animation", _), "minimal") => "Footer only (1.6s)",
            (PickerKind::Select("/context-animation", _), "off") => "Show the result immediately",
            (PickerKind::Select("/prevent-sleep", _), "working") => "Only during tasks",
            (PickerKind::Select("/prevent-sleep", _), "always") => "While frabhand is open",
            (PickerKind::Select("/prevent-sleep", _), "off") => "Allow normal sleep",
            (PickerKind::Select("/login", _), "Continue with ChatGPT") => "use your plan",
            (PickerKind::Select("/login", _), "Another service or gateway") => "custom API base",
            (PickerKind::Select("/login", _), "Continue with GitHub Copilot") => "official SDK",
            _ => "",
        };
        match self.kind {
            PickerKind::Select("/language", _) => {
                name = if raw == "ko" { "한국어" } else { "English" }.into()
            }
            PickerKind::Select("/effort", _) if raw == "persistent" => {
                name = ui.label(raw).to_owned();
            }
            PickerKind::Select("/login" | "/confirm-rewind", _) => {
                name = ui.label(&name).to_owned()
            }
            PickerKind::Select("/rewind", _) => {
                if let Some((n, text)) = name.split_once("  ") {
                    name = format!("{text} · #{}", n.parse::<usize>().unwrap_or_default() + 1);
                }
            }
            PickerKind::Select("/connection", _) => {
                if let Some((key, label)) = name.split_once("  ") {
                    name = format!("{key}  {}", ui.label(label));
                }
            }
            _ => (),
        }
        if self.is_current(raw) {
            if self.effort_fast {
                name.push_str(" fast");
            }
            name.push_str(" · ");
            name.push_str(ui.label("current"));
        }
        if let Some(source) = &self.model_source
            && !self.qualified_model(raw)
        {
            name.push_str(" · ");
            name.push_str(source);
        }
        Entry {
            name,
            detail: self
                .standard_price(raw)
                .map_or_else(|| ui.label(detail).to_owned(), |p| rate_label(p, ui)),
        }
    }

    pub(super) fn panel(&self, choices: &[&str], query: &str, ui: Language) -> Panel {
        let mut title = ui.label(self.label()).to_owned();
        if self.routes.is_some()
            && query.is_empty()
            && let Some(source) = &self.model_source
        {
            title = format!("← {source} → · {title}");
        }
        if self.kind.sessions() && self.edit_session.is_none() && !self.choices.is_empty() {
            title = format!("{}/{} · {title}", choices.len(), self.choices.len());
        }
        let notice = if self.loading.is_some() {
            Some("Loading models…")
        } else if self.load_failed && (query.is_empty() || !choices.is_empty()) {
            Some("Could not load models · type a model ID or retry")
        } else if !choices.is_empty() {
            None
        } else if !query.is_empty() {
            Some(if matches!(self.kind, PickerKind::Model) {
                "No matches · Enter uses the typed model ID"
            } else {
                "No matches"
            })
        } else {
            Some(match self.kind {
                PickerKind::Model => "No models listed · type a model ID",
                PickerKind::Select("/resume", _) => "No earlier sessions.",
                PickerKind::Select("/trash", _) => "Trash is empty",
                PickerKind::History => "No input history",
                PickerKind::Select("/effort", _) => {
                    "This model has no adjustable reasoning effort."
                }
                _ => "No options available",
            })
        };
        let preview = choices.get(self.index).and_then(|row| {
            let text = match self.kind {
                PickerKind::Select("/copy", _) => self
                    .code(row)?
                    .lines()
                    .take(4)
                    .collect::<Vec<_>>()
                    .join("\n"),
                PickerKind::Select("/confirm-rewind", _) => {
                    let (n, text) = self.rewind_target.as_ref()?;
                    format!("#{} {text}", n + 1)
                }
                PickerKind::Select("/rewind", _) => {
                    let (n, text) = row.split_once("  ")?;
                    format!("#{} {text}", n.parse::<usize>().ok()? + 1)
                }
                PickerKind::Select("/resume" | "/trash", _) => {
                    let (id, rest) = row.split_once("  ")?;
                    let (meta, title) = rest.split_once("  ").unwrap_or(("", rest));
                    if self.edit_session.is_some() {
                        let folder = self
                            .folder
                            .as_deref()
                            .or_else(|| meta.split_once(" · ").map(|(_, f)| f))
                            .unwrap_or("");
                        format!("{} · {folder}\n{title}", super::layout::middle(id, 16))
                    } else {
                        title.to_owned()
                    }
                }
                _ => return None,
            };
            Some(clean(&text))
        });
        let active_session = self
            .active_session
            .as_deref()
            .filter(|_| {
                matches!(self.kind, PickerKind::Select("/resume", _))
                    && !self.freehand_only
                    && self.edit_session.is_none()
            })
            .map(|raw| self.entry(raw, ui));
        let options: Vec<_> = choices.iter().map(|s| self.entry(s, ui)).collect();
        if matches!(self.kind, PickerKind::Model) && options.iter().any(|e| !e.detail.is_empty()) {
            title.push_str(ui.label(" · Standard USD / 1M tokens · read/write = cache"));
        }
        Panel {
            preview,
            active_session,
            kind: self.kind,
            title,
            options,
            notice,
            hints: self.hints(),
        }
    }
}

impl Panel {
    pub(super) fn question(title: String, options: &[String], answers: &[String]) -> Self {
        let mut panel = Self::find(title);
        panel.kind = PickerKind::Select("request_user_input", "Question");
        panel.options = options
            .iter()
            .map(|s| s.as_str())
            .chain(["Type your own answer"])
            .map(|name| Entry {
                name: name.to_owned(),
                detail: String::new(),
            })
            .collect();
        if !answers.is_empty() {
            panel.preview = Some(
                answers
                    .iter()
                    .map(|answer| format!("✓ {}", clean(answer).replace('\n', " ")))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        panel.hints = vec!["↑↓ choose", "enter answer", "F3 skip", "esc back"];
        panel
    }

    pub(super) fn answer_hints(&mut self, recalled: bool, multiple: bool) {
        if recalled {
            self.hints = vec!["enter resend", "esc cancel", "↑↓ choose", "F3 skip"];
        }
        if self.options.len() > 1 {
            self.hints.insert(0, "1–6 or click");
        }
        if multiple {
            self.hints.insert(0, "←→/Tab question");
        }
    }

    pub(super) fn find(title: String) -> Self {
        Self {
            kind: PickerKind::Conversation,
            title,
            options: vec![],
            preview: None,
            active_session: None,
            notice: None,
            hints: vec![],
        }
    }

    #[cfg(test)]
    pub(super) fn rows(
        &self,
        cols: usize,
        height: usize,
        selected: usize,
        ui: Language,
    ) -> Vec<String> {
        self.rows_with_hits(cols, height, selected, ui, &mut vec![])
    }

    pub(super) fn rows_with_hits(
        &self,
        cols: usize,
        height: usize,
        selected: usize,
        ui: Language,
        hits: &mut Vec<(usize, usize, usize)>,
    ) -> Vec<String> {
        let mut rows: Vec<_> = wrap(&self.title, cols - 2)
            .into_iter()
            .take(height.saturating_sub(1))
            .map(|s| format!("  {s}"))
            .collect();
        let reserved = usize::from(!self.options.is_empty());
        if let Some(entry) = &self.active_session
            && height > reserved
        {
            rows.truncate(height - reserved - 1);
            let label = ui.label("Current session");
            let name = if entry.name == "(untitled)" {
                ui.label("(untitled)")
            } else {
                &entry.name
            };
            let prefix = format!("   {label} · ");
            let width = cols.saturating_sub(cells(&prefix));
            let detail = format!(" · {}", entry.detail);
            let line = if width >= cells(&detail) + cells(name).min(12) {
                format!("{prefix}{}{detail}", fit(name, width - cells(&detail)))
            } else {
                format!("{prefix}{name}")
            };
            rows.push(fit(&line, cols));
        }
        if let Some(message) = self.notice {
            if height <= 1 + reserved && self.active_session.is_none() {
                rows.clear();
            }
            let available = height.saturating_sub(rows.len() + reserved);
            rows.extend(
                wrap(ui.label(message), cols - 3)
                    .into_iter()
                    .take(available)
                    .map(|s| format!("   {s}")),
            );
        }
        let mut footer: Vec<String> = Vec::new();
        for hint in &self.hints {
            let hint = ui.label(hint);
            if let Some(last) = footer.last_mut()
                && cells(last) + 3 + cells(hint) <= cols
            {
                last.push_str(" · ");
                last.push_str(hint);
            } else {
                footer.push(format!("   {hint}"));
            }
        }
        // Give the selection priority over optional hints on very short terminals.
        let room = height.saturating_sub(rows.len());
        footer.truncate(room.saturating_sub(reserved));
        let mut capacity = room - footer.len();
        let mut preview = vec![];
        let compact = matches!(self.kind, PickerKind::Model)
            && self
                .options
                .iter()
                .any(|e| !e.detail.is_empty() && cells(&e.name) + cells(&e.detail) + 6 > cols);
        let selected_price = self
            .options
            .get(selected)
            .filter(|e| compact && !e.detail.is_empty());
        if let Some(text) = self
            .preview
            .as_ref()
            .or_else(|| selected_price.map(|e| &e.detail))
            && (!self.kind.sessions() || self.hints.is_empty() || cells(text) > cols / 2)
        {
            let limit = capacity
                .saturating_sub(if self.kind.simple() { 2 } else { 1 })
                .min(6);
            let width = cols - 5;
            let lines = if selected_price.is_some() {
                // Keep each price next to its label when the four columns no longer fit.
                let mut lines: Vec<String> = Vec::new();
                for part in text.split("  ") {
                    if let Some(line) = lines.last_mut()
                        && cells(line) + 2 + cells(part) <= width
                    {
                        line.push_str("  ");
                        line.push_str(part);
                    } else {
                        lines.extend(wrap(part, width));
                    }
                }
                lines
            } else {
                wrap(text, width)
            };
            preview = lines
                .into_iter()
                .take(limit)
                .map(|s| format!("     {s}"))
                .collect();
            capacity -= preview.len();
        }
        if capacity > 0 && !self.options.is_empty() {
            let mark = |i| if i == selected { " ❯ " } else { "   " };
            if self.kind.simple() {
                let label = self.options.iter().map(|e| cells(&e.name)).max().unwrap() + 2;
                let stacked = self
                    .options
                    .iter()
                    .any(|e| !e.detail.is_empty() && 3 + label + cells(&e.detail) > cols);
                let mut lines = Vec::new();
                let mut focus = 0;
                let mut end = 0;
                for (i, e) in self.options.iter().enumerate() {
                    if i == selected {
                        focus = lines.len();
                    }
                    if stacked || e.detail.is_empty() {
                        lines.push(format!("{}{}", mark(i), e.name));
                        if !e.detail.is_empty() {
                            lines.extend(
                                wrap(&e.detail, cols - 5)
                                    .into_iter()
                                    .map(|part| format!("     {part}")),
                            );
                        }
                    } else {
                        lines.push(format!(
                            "{}{}{}{}",
                            mark(i),
                            e.name,
                            " ".repeat(label - cells(&e.name)),
                            e.detail
                        ));
                    }
                    if i == selected {
                        end = lines.len();
                    }
                }
                // Keep the whole selected description visible whenever it fits.
                let start = window(focus, lines.len(), capacity)
                    .max(end.saturating_sub(capacity).min(focus));
                rows.extend(lines.into_iter().skip(start).take(capacity));
            } else {
                let start = window(selected, self.options.len(), capacity);
                let visible = &self.options[start..(start + capacity).min(self.options.len())];
                let label = visible
                    .iter()
                    .map(|e| cells(&e.name))
                    .max()
                    .unwrap()
                    .min(cols / 2);
                for (i, e) in visible.iter().enumerate() {
                    let mut line = mark(start + i).to_owned();
                    if self.kind.sessions() && !e.detail.is_empty() {
                        let name = fit(&e.name, label);
                        line.push_str(&name);
                        line.push_str(&" ".repeat(label + 2 - cells(&name)));
                        line.push_str(&e.detail);
                    } else {
                        let suffix = format!(" · {}", ui.label("current"));
                        if let Some((name, rest)) = e.name.split_once(&suffix)
                            && cells(&e.name) > cols - 3
                        {
                            line.push_str(&super::layout::middle(
                                name,
                                cols.saturating_sub(3 + cells(&suffix)),
                            ));
                            line.push_str(&suffix);
                            line.push_str(rest);
                        } else {
                            line.push_str(&super::layout::middle(&e.name, cols - 3));
                        }
                        if !compact && !e.detail.is_empty() {
                            line.push_str(" · ");
                            line.push_str(&e.detail);
                        }
                    }
                    if matches!(self.kind, PickerKind::Select("request_user_input", _)) {
                        let idx = start + i;
                        if idx + 1 < self.options.len() {
                            line.push_str(&format!("  [{}]", idx + 1));
                        }
                        hits.push((rows.len(), idx, cells(&line).min(cols)));
                    }
                    rows.push(line);
                }
            }
        }
        rows.extend(preview);
        rows.extend(footer);
        rows
    }
}

fn window(selected: usize, count: usize, capacity: usize) -> usize {
    selected
        .saturating_sub(capacity / 2)
        .min(count.saturating_sub(capacity))
}
