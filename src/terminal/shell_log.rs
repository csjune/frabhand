//! Consecutive tool calls share one summary. Keep its details for
//! expansion, but don't read a saved output file merely to render a folded summary.
use super::{
    Language, OUTPUT_INDENT, TOOL_INDENT, Tone, clean, fit, layout, saved_output, truncate, wrap,
};
use serde_json::Value;
use std::{fmt::Write, path::PathBuf, time::Instant};

#[derive(Clone, Copy)]
enum Kind {
    Search,
    Read,
    List,
    Run,
}

fn classify(command: &str) -> Kind {
    // Presentation only. An inspection piped into a file is a shell operation, not just a read.
    let words = command.split_whitespace();
    if command.split('>').skip(1).any(|s| {
        !s.trim_start().starts_with(['&', '>']) && !s.trim_start().starts_with("/dev/null")
    }) || words
        .clone()
        .any(|s| matches!(s, "tee" | "-delete" | "-exec"))
        || (words.clone().any(|s| s == "sed")
            && words
                .filter(|s| s.starts_with('-'))
                .any(|s| s.contains('i')))
    {
        return Kind::Run;
    }
    for part in command.split([';', '|', '\n', '&']) {
        let mut words = part.split_whitespace();
        return match words.next() {
            None | Some("cd" | "export" | "set" | "source" | "." | "pushd" | "popd") => continue,
            Some("git") if words.next() == Some("grep") => Kind::Search,
            Some("grep" | "rg" | "ag" | "ack" | "find" | "fd") => Kind::Search,
            Some("cat" | "head" | "tail" | "less" | "more" | "nl" | "wc" | "bat") => Kind::Read,
            Some("ls" | "tree" | "du" | "exa" | "eza") => Kind::List,
            _ => Kind::Run,
        };
    }
    Kind::Run
}

pub(super) struct Call {
    command: String,
    timeout: Option<u64>,
    start: Instant,
    status: Option<String>,
    failed: bool,
    pub output: String,
    filter: super::ansi::Filter,
    file: Option<PathBuf>,
}

impl Call {
    pub fn new(args: &Value) -> Self {
        Self {
            command: clean(args["command"].as_str().unwrap_or_default().trim()),
            timeout: args["timeout_s"].as_u64().filter(|&s| s > 0),
            start: Instant::now(),
            status: None,
            failed: false,
            output: String::new(),
            filter: super::ansi::Filter::default(),
            file: None,
        }
    }

    pub fn append(&mut self, text: &str) {
        self.filter.append(&mut self.output, text);
        if self.output.len() > 8_100_000 {
            let cut = self
                .output
                .ceil_char_boundary(self.output.len() - 8_000_000);
            self.output.drain(..cut);
        }
    }

    pub fn finish(&mut self, result: &str, file: Option<PathBuf>) {
        self.filter = super::ansi::Filter::default();
        let result = result.trim_end();
        let (body, last) = result.rsplit_once('\n').unwrap_or(("", result));
        let status = last.strip_prefix('[').and_then(|s| s.strip_suffix(']'));
        let status = match status {
            Some(s)
                if s.starts_with("exit ")
                    || s.starts_with("timeout")
                    || s.starts_with("timed out") =>
            {
                s
            }
            _ => "not run",
        };
        let (exit, duration) = status
            .split_once(" · ")
            .or_else(|| status.split_once(", "))
            .unwrap_or((status, ""));
        self.failed = exit != "exit 0";
        self.status = Some(
            clean(if !self.failed && !duration.is_empty() {
                duration
            } else {
                status
            })
            .replace(", ", " · "),
        );
        self.output = clean(if status == "not run" {
            result
        } else {
            body.trim_end()
        });
        self.file = file;
    }

    pub fn active(&self) -> bool {
        self.status.is_none()
    }

    pub fn activity(&self, width: usize, indent: &str) -> String {
        let clock = format!(" · {}", layout::duration(self.start.elapsed().as_secs()));
        let command = self.command.lines().next().unwrap_or_default();
        format!(
            "{indent}$ {}{clock}",
            fit(command, width.saturating_sub(8 + layout::cells(&clock)))
        )
    }

    fn header(&self, cols: usize, prefix: &str) -> String {
        let mut lines = self.command.lines();
        let first = lines.next().unwrap_or_default();
        let mut note = match lines.count() {
            0 => String::new(),
            1 => " +1 line".into(),
            n => format!(" +{n} lines"),
        };
        if let Some(t) = self.timeout {
            let _ = write!(note, " · timeout {}", layout::duration(t));
        }
        let status = self.status.as_deref().unwrap_or("running");
        let edge = cols.min(110).saturating_sub(1);
        let mut room = edge.saturating_sub(layout::cells(prefix) + 4 + layout::cells(status));
        if room < layout::cells(&note) + 6 {
            note.clear()
        }
        room = room.saturating_sub(layout::cells(&note));
        let title = format!("{prefix}$ {}{note}", fit(first, room.max(12)));
        let gap = edge.saturating_sub(layout::cells(&title) + layout::cells(status));
        if room < 2 {
            return format!(
                "{prefix}{}",
                fit(status, cols.saturating_sub(layout::cells(prefix)))
            );
        }
        truncate(&format!("{title}{}{status}", " ".repeat(gap.max(2))), cols)
    }
}

#[derive(Default)]
pub(super) struct Group {
    pub calls: Vec<Call>,
    // Calls before the first assistant text have no rail to continue.
    pub in_reply: bool,
}

impl Group {
    pub fn indent(&self) -> &'static str {
        if self.in_reply { " │  " } else { TOOL_INDENT }
    }

    pub fn output_indent(&self) -> &'static str {
        if self.in_reply {
            " │    "
        } else {
            OUTPUT_INDENT
        }
    }

    pub fn running(&self) -> Option<&Call> {
        self.calls.last().filter(|c| c.active())
    }

    fn summary(&self, ui: Language) -> String {
        let mut counts = [0usize; 4];
        let active = self.running().is_some();
        for c in &self.calls {
            counts[classify(&c.command) as usize] += 1;
        }
        let mut parts = Vec::new();
        let labels = [
            (
                "Searching for",
                "Searched for",
                "pattern",
                "patterns",
                "패턴",
                "검색",
            ),
            ("Reading", "Read", "file", "files", "파일", "읽기"),
            (
                "Listing",
                "Listed",
                "directory",
                "directories",
                "디렉터리",
                "조회",
            ),
            (
                "Running",
                "Ran",
                "shell command",
                "shell commands",
                "셸 명령",
                "실행",
            ),
        ];
        for (n, (doing, did, one, many, what, verb)) in counts.into_iter().zip(labels) {
            if n == 0 {
                continue;
            }
            if matches!(ui, Language::Korean) {
                parts.push(format!("{what} {n}개 {verb}"));
            } else {
                let action = if active { doing } else { did };
                let action = if parts.is_empty() {
                    action.to_owned()
                } else {
                    action.to_lowercase()
                };
                parts.push(format!("{action} {n} {}", if n == 1 { one } else { many }));
            }
        }
        let mut summary = parts.join(", ");
        if active {
            summary.push('…');
        }
        let failed = self.calls.iter().filter(|c| c.failed).count();
        if failed > 0 {
            let _ = write!(summary, " · {failed} {}", ui.label("failed"));
        }
        if self
            .calls
            .iter()
            .any(|c| c.status.as_deref() == Some("stopped"))
        {
            summary.push_str(" · stopped");
        }
        summary
    }

    pub fn stop(&mut self) {
        if let Some(c) = self.calls.last_mut().filter(|c| c.active()) {
            c.status = Some("stopped".into());
        }
    }

    // Start from the bottom so a short viewport does not allocate a row per line of a huge log.
    fn expanded(&self, width: usize, limit: usize) -> Vec<(String, Tone)> {
        let mut rows = Vec::new();
        let output = self.output_indent();
        let room = width.saturating_sub(6).max(1);
        'calls: for (i, c) in self.calls.iter().rev().enumerate() {
            if i > 0 {
                let gap = if self.in_reply { super::REPLY_RAIL } else { "" };
                rows.push((gap.into(), Tone::Gap));
            }
            if rows.len() >= limit {
                break;
            }
            let saved = c.file.as_deref().and_then(saved_output);
            let body = saved.as_deref().unwrap_or(&c.output);
            let more = c.command.split_once('\n').map_or("", |(_, rest)| rest);
            for line in body.lines().rev().chain(more.lines().rev()) {
                for (i, part) in wrap(line, room).into_iter().enumerate().rev() {
                    rows.push((format!("{output}{part}"), Tone::ToolOutput.wrapped(i > 0)));
                    if rows.len() >= limit {
                        break 'calls;
                    }
                }
            }
            rows.push((c.header(width, self.indent()), Tone::Tool(c.failed)));
            if rows.len() >= limit {
                break;
            }
        }
        rows.reverse();
        rows
    }

    pub fn rows(
        &self,
        width: usize,
        limit: usize,
        expanded: bool,
        ui: Language,
    ) -> Vec<(String, Tone)> {
        if expanded {
            return self.expanded(width, limit);
        }
        let output = self.output_indent();
        let tone = Tone::Summary {
            active: self.running().is_some(),
            in_reply: self.in_reply,
        };
        let mut rows: Vec<_> = super::gutter(&self.summary(ui), &tone, width, limit);
        for (i, c) in self.calls.iter().filter(|c| c.failed).enumerate() {
            if i == 3 {
                let more = self.calls.iter().filter(|c| c.failed).count() - 3;
                let text = format!("{output}… and {more} more failed (ctrl+o for every command)");
                rows.push((fit(&text, width), Tone::ToolOutput));
                break;
            }
            rows.push((c.header(width, output), Tone::Tool(true)));
            let n = c.output.lines().count();
            let skip = if n > 8 { n - 7 } else { 0 };
            if skip > 0 {
                let hint = if width >= 56 {
                    " (ctrl+o for all of it)"
                } else {
                    " (ctrl+o)"
                };
                let line = format!("{output}  … +{skip} earlier lines{hint}");
                rows.push((fit(&line, width), Tone::ToolOutput));
            }
            for line in c.output.lines().skip(skip) {
                rows.push((
                    format!("{output}  {}", fit(line, width.saturating_sub(9))),
                    Tone::ToolOutput,
                ));
            }
        }
        rows
    }
}
