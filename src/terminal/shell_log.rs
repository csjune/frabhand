//! Consecutive tool calls share one summary. Keep its details for
//! expansion, but don't read a saved output file merely to render a folded summary.
mod saved;
use super::{Language, OUTPUT_INDENT, TOOL_INDENT, Tone, clean, fit, layout, truncate, wrap};
use serde_json::Value;
use std::{fmt::Write, path::PathBuf, time::Instant};

#[derive(Clone, Copy)]
enum Kind {
    Search,
    Read,
    List,
    Run,
}

fn executable(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

fn discards_output(target: &str) -> bool {
    let trimmed = target.trim_start();
    if trimmed.starts_with(['&', '>']) {
        return true;
    }
    let token = trimmed
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | ')'))
        .next()
        .unwrap_or("");
    token == "/dev/null" || token.eq_ignore_ascii_case("$null")
}

fn classify(command: &str) -> Kind {
    // Presentation only. An inspection piped into a file is a shell operation, not just a read.
    let words = command.split_whitespace();
    if command.split('>').skip(1).any(|s| !discards_output(s))
        || words.clone().any(|s| {
            matches!(s, "tee" | "-delete" | "-exec")
                || ["Out-File", "Set-Content", "Add-Content", "Tee-Object"]
                    .iter()
                    .any(|cmd| cmd.eq_ignore_ascii_case(s))
        })
        || (words.clone().any(|s| s == "sed")
            && words
                .filter(|s| s.starts_with('-'))
                .any(|s| s.contains('i')))
    {
        return Kind::Run;
    }
    for part in command.split([';', '|', '\n', '&']) {
        let mut words = part.split_whitespace();
        return match words.next().map(executable) {
            None | Some("cd" | "export" | "set" | "source" | "." | "pushd" | "popd") => continue,
            Some(cmd)
                if [
                    "Set-Location",
                    "sl",
                    "chdir",
                    "Push-Location",
                    "Pop-Location",
                ]
                .iter()
                .any(|skip| skip.eq_ignore_ascii_case(cmd)) =>
            {
                continue;
            }
            Some(cmd)
                if cmd.eq_ignore_ascii_case("Select-String") || cmd.eq_ignore_ascii_case("sls") =>
            {
                Kind::Search
            }
            Some(cmd)
                if cmd.eq_ignore_ascii_case("Get-Content") || cmd.eq_ignore_ascii_case("gc") =>
            {
                Kind::Read
            }
            Some(cmd)
                if cmd.eq_ignore_ascii_case("Get-ChildItem")
                    || cmd.eq_ignore_ascii_case("gci")
                    || cmd.eq_ignore_ascii_case("dir") =>
            {
                Kind::List
            }
            Some("git") if words.next() == Some("grep") => Kind::Search,
            Some("grep" | "egrep" | "fgrep" | "rg" | "ag" | "ack" | "find" | "fd") => Kind::Search,
            Some("cat" | "head" | "tail" | "less" | "more" | "nl" | "wc" | "bat") => Kind::Read,
            Some("ls" | "tree" | "du" | "exa" | "eza") => Kind::List,
            _ => Kind::Run,
        };
    }
    Kind::Run
}

// Classification for the group title is deliberately loose. Only interpret exit 1 when
// it belongs to a standalone search, not another command, a pipeline, or redirection.
fn no_matches(command: &str, output: &str) -> bool {
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some(q), c) if q == c => quote = None,
            (Some('\''), _) => (),
            (_, '\\') if !cfg!(windows) => {
                chars.next();
            }
            (Some('"'), '`') if cfg!(windows) => {
                chars.next();
            }
            (_, '`' | '$') => return false,
            (Some(_), _) => (),
            (None, '\'' | '"') => quote = Some(ch),
            (None, ';' | '|' | '&' | '<' | '>' | '(' | ')' | '\n') => return false,
            _ => (),
        }
    }
    if quote.is_some() {
        return false;
    }
    let mut words = command.split_whitespace();
    match words.next().map(executable) {
        Some("rg" | "grep" | "egrep" | "fgrep") => (),
        Some("git") if words.next() == Some("grep") => (),
        _ => return false,
    }
    let output = output.trim();
    if output.is_empty() {
        return true;
    }
    let count = words.take_while(|word| *word != "--").any(|word| {
        matches!(word, "--count" | "--count-matches")
            || word.strip_prefix('-').is_some_and(|flags| {
                flags.contains('c') && flags.bytes().all(|b| b.is_ascii_alphabetic())
            })
    });
    count
        && output
            .lines()
            .all(|line| line == "0" || line.strip_suffix(":0").is_some_and(|name| !name.is_empty()))
}

enum Outcome {
    Running,
    Success(String),
    NoMatches(String),
    Failed(String),
    TimedOut(String),
    Stopped,
}

impl Outcome {
    fn status(&self) -> &str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Success(s) | Self::NoMatches(s) | Self::Failed(s) | Self::TimedOut(s) => s,
        }
    }

    fn needs_attention(&self) -> bool {
        matches!(self, Self::Failed(_) | Self::TimedOut(_) | Self::Stopped)
    }
}

pub(super) struct Call {
    command: String,
    timeout: Option<u64>,
    start: Instant,
    outcome: Outcome,
    pub output: String,
    filter: super::ansi::Filter,
    file: Option<saved::Saved>,
}

impl Call {
    pub fn new(args: &Value) -> Self {
        Self {
            command: clean(args["command"].as_str().unwrap_or_default().trim()),
            timeout: args["timeout_s"].as_u64().filter(|&s| s > 0),
            start: Instant::now(),
            outcome: Outcome::Running,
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
        let footer = last.strip_prefix('[').and_then(|s| s.strip_suffix(']'));
        let (body, outcome) = match footer {
            Some(s) if s.starts_with("exit ") => {
                let (exit, duration) = s
                    .split_once(" · ")
                    .or_else(|| s.split_once(", "))
                    .unwrap_or((s, ""));
                let status = clean(s).replace(", ", " · ");
                let outcome = match exit {
                    "exit 0" if !duration.is_empty() => Outcome::Success(clean(duration)),
                    "exit 0" => Outcome::Success(status),
                    "exit 1" if no_matches(&self.command, body) => Outcome::NoMatches(status),
                    _ => Outcome::Failed(status),
                };
                (body, outcome)
            }
            Some(s)
                if s.starts_with("timeout")
                    || s.starts_with("timed out")
                    || (s.starts_with("killed after ") && s.ends_with(" timeout")) =>
            {
                (body, Outcome::TimedOut(clean(s)))
            }
            _ => (result, Outcome::Failed("not run".into())),
        };
        self.outcome = outcome;
        self.output = clean(body.trim_end());
        self.file = file.map(saved::Saved::new);
    }

    pub fn active(&self) -> bool {
        matches!(self.outcome, Outcome::Running)
    }

    pub fn activity(&self, width: usize, indent: &str) -> String {
        let clock = format!(" · {}", layout::duration(self.start.elapsed().as_secs()));
        let command = self.command.lines().next().unwrap_or_default();
        format!(
            "{indent}$ {}{clock}",
            fit(command, width.saturating_sub(8 + layout::cells(&clock)))
        )
    }

    fn header(&self, cols: usize, prefix: &str, ui: Language) -> String {
        let mut lines = self.command.lines();
        let first = lines.next().unwrap_or_default();
        let mut note = match lines.count() {
            0 => String::new(),
            1 => " +1 line".into(),
            n => format!(" +{n} lines"),
        };
        if let Some(t) = self.timeout
            && !matches!(self.outcome, Outcome::TimedOut(_))
        {
            let _ = write!(note, " · timeout {}", layout::duration(t));
        }
        let compact;
        let status = match &self.outcome {
            Outcome::TimedOut(raw)
                if let Some(duration) = raw
                    .strip_prefix("killed after ")
                    .and_then(|s| s.strip_suffix(" timeout")) =>
            {
                compact = format!("{} {duration}", ui.label("timeout"));
                &compact
            }
            Outcome::Stopped => ui.label("stopped"),
            other => other.status(),
        };
        let edge = cols.min(110).saturating_sub(1);
        let mut room = edge.saturating_sub(layout::cells(prefix) + 4 + layout::cells(status));
        if room < layout::cells(&note) + 6 {
            note.clear()
        }
        room = room.saturating_sub(layout::cells(&note));
        let title = format!("{prefix}$ {}{note}", fit(first, room));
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

// Prefer a diagnostic over trailing progress, test totals or stack frames.
fn diagnostic(output: &str) -> Option<&str> {
    let mut best = None;
    let mut rank = 0;
    for line in output
        .lines()
        .rev()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(64)
    {
        let lower = line.to_ascii_lowercase();
        let score = if lower.contains("error[") || lower.contains("panicked at") {
            4
        } else if lower.starts_with("error: could not compile")
            || lower.starts_with("error: test failed")
        {
            2
        } else if [
            "error:",
            "fatal:",
            "permission denied",
            "not found",
            "no such file",
        ]
        .iter()
        .any(|pattern| lower.contains(pattern))
        {
            3
        } else {
            1
        };
        if score > rank || (score == 4 && rank == 4) {
            best = Some(line);
            rank = score;
        }
    }
    best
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

    pub fn has_saved_output(&self) -> bool {
        self.calls.iter().any(|call| call.file.is_some())
    }

    fn summary(&self, ui: Language) -> String {
        let mut counts = [0usize; 4];
        let (mut failed, mut timed_out, mut stopped) = (0, 0, false);
        for c in &self.calls {
            match c.outcome {
                Outcome::Failed(_) => failed += 1,
                Outcome::TimedOut(_) => timed_out += 1,
                Outcome::Stopped => stopped = true,
                _ => continue,
            }
            counts[classify(&c.command) as usize] += 1;
        }
        let mut parts = Vec::new();
        let labels = [
            ("Searched for", "pattern", "patterns", "패턴", "검색"),
            ("Read", "file", "files", "파일", "읽기"),
            ("Listed", "directory", "directories", "디렉터리", "조회"),
            ("Ran", "shell command", "shell commands", "셸 명령", "실행"),
        ];
        for (n, (action, one, many, what, verb)) in counts.into_iter().zip(labels) {
            if n == 0 {
                continue;
            }
            if matches!(ui, Language::Korean) {
                parts.push(format!("{what} {n}개 {verb}"));
            } else {
                let action = if parts.is_empty() {
                    action.to_owned()
                } else {
                    action.to_lowercase()
                };
                parts.push(format!("{action} {n} {}", if n == 1 { one } else { many }));
            }
        }
        let mut summary = parts.join(", ");
        for (count, label) in [(failed, "failed"), (timed_out, "timed out")] {
            if count > 0 {
                let label = ui.label(label);
                match ui {
                    Language::Korean => write!(summary, " · {label} {count}건"),
                    Language::English => write!(summary, " · {count} {label}"),
                }
                .unwrap();
            }
        }
        if stopped {
            let _ = write!(summary, " · {}", ui.label("stopped"));
        }
        summary
    }

    pub fn stop(&mut self) {
        if let Some(c) = self.calls.last_mut().filter(|c| c.active()) {
            c.outcome = Outcome::Stopped;
        }
    }

    // Start from the bottom so a short viewport does not allocate a row per line of a huge log.
    fn expanded(&self, width: usize, limit: usize, ui: Language) -> Vec<(String, Tone)> {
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
            let body = if let Some(saved) = c
                .file
                .as_ref()
                .and_then(|file| file.rows(room, limit - rows.len(), output, ui))
            {
                rows.extend(saved);
                if rows.len() >= limit {
                    break;
                }
                ""
            } else {
                &c.output
            };
            let more = c.command.split_once('\n').map_or("", |(_, rest)| rest);
            for line in body.lines().rev().chain(more.lines().rev()) {
                for (i, part) in wrap(line, room).into_iter().enumerate().rev() {
                    rows.push((format!("{output}{part}"), Tone::ToolOutput.wrapped(i > 0)));
                    if rows.len() >= limit {
                        break 'calls;
                    }
                }
            }
            rows.push((
                c.header(width, self.indent(), ui),
                Tone::Tool(c.outcome.needs_attention()),
            ));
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
            return self.expanded(width, limit, ui);
        }
        if !self.calls.iter().any(|c| c.outcome.needs_attention()) {
            return Vec::new();
        }
        let output = self.output_indent();
        let tone = Tone::Summary {
            active: false,
            in_reply: self.in_reply,
        };
        let mut rows: Vec<_> = super::gutter(&self.summary(ui), &tone, width, limit);
        for (i, c) in self
            .calls
            .iter()
            .filter(|c| c.outcome.needs_attention())
            .enumerate()
        {
            if i == 3 {
                let more = self
                    .calls
                    .iter()
                    .filter(|c| c.outcome.needs_attention())
                    .count()
                    - 3;
                let text = format!("{output}… +{more} {} (ctrl+o)", ui.label("more issues"));
                rows.push((fit(&text, width), Tone::ToolOutput));
                break;
            }
            rows.push((c.header(width, output, ui), Tone::Tool(true)));
            if matches!(c.outcome, Outcome::Failed(_))
                && let Some(reason) = diagnostic(&c.output)
            {
                let line = format!("{output}  {}", fit(reason, width.saturating_sub(8)));
                rows.push((line, Tone::ToolOutput));
            }
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finished(command: &str, result: &str) -> Call {
        let mut call = Call::new(&serde_json::json!({"command": command}));
        call.finish(result, None);
        call
    }

    fn display(group: &Group, expanded: bool, ui: Language) -> String {
        group
            .rows(96, 100, expanded, ui)
            .into_iter()
            .map(|(s, _)| s)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn powershell_commands_are_classified_without_treating_writes_as_reads() {
        assert!(matches!(classify("get-content a.txt"), Kind::Read));
        assert!(matches!(classify("Set-Location src; gc a.txt"), Kind::Read));
        assert!(matches!(classify("Get-ChildItem -Force"), Kind::List));
        assert!(matches!(classify("gci 2>$null"), Kind::List));
        assert!(matches!(classify("dir > $null"), Kind::List));
        assert!(matches!(
            classify("Select-String -Pattern test"),
            Kind::Search
        ));
        assert!(matches!(classify("sls foo src"), Kind::Search));
        assert!(matches!(
            classify("Get-Content a.txt | Out-File b.txt"),
            Kind::Run
        ));
        assert!(matches!(classify("gci > $null_file.txt"), Kind::Run));
        #[cfg(windows)]
        assert!(no_matches(r#"rg "foo\" C:\repo"#, ""));
    }

    #[test]
    fn searches_without_matches_are_neutral_but_keep_the_exit_code() {
        for (cmd, result) in [
            ("rg -n 'one|two' src", "\n[exit 1 · 0.1s]"),
            ("grep -q missing file", "[exit 1]"),
            ("/usr/bin/grep -c absent one two", "one:0\ntwo:0\n[exit 1]"),
            ("/bin/git grep --count x", "dir/a:0\nb:0\n[exit 1]"),
            ("git grep missing", "[exit 1, 0.2s]"),
            ("grep -c missing file", "0\n[exit 1 · 0.1s]"),
        ] {
            let group = Group {
                calls: vec![finished(cmd, result)],
                ..Group::default()
            };
            let folded = display(&group, false, Language::English);
            assert!(folded.is_empty(), "{cmd}: {folded}");
            assert!(display(&group, false, Language::Korean).is_empty());
            let full = display(&group, true, Language::English);
            assert!(full.contains(cmd) && full.contains("exit 1"));
        }
    }

    #[test]
    fn search_errors_and_ambiguous_shell_failures_stay_visible() {
        for (cmd, result) in [
            ("rg '['", "regex parse error\n[exit 2 · 0.1s]"),
            ("grep x missing", "No such file or directory\n[exit 2]"),
            ("find missing", "[exit 1]"),
            ("grep -c x a b", "a:0\nb:1\n[exit 1]"),
            ("rg x", "unexpected:0\n[exit 1]"),
            ("rg x && false", "[exit 1]"),
            ("grep x file; false", "[exit 1]"),
            ("grep x file | false", "[exit 1]"),
            ("grep x < missing", "[exit 1]"),
            ("rg x", "permission denied\n[exit 1]"),
            ("cargo test", "[exit 1]"),
            ("missing", "command not found\n[exit 127]"),
        ] {
            let group = Group {
                calls: vec![finished(cmd, result)],
                ..Group::default()
            };
            let text = display(&group, false, Language::English);
            assert!(
                text.contains("1 failed") && !text.contains("no matches"),
                "{cmd}: {text}"
            );
        }
    }

    #[test]
    fn expanded_large_log_shows_the_last_error_and_refreshes_after_a_rewrite() {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"first line\n").unwrap();
        file.write_all(&b"row\n".repeat(2_050_000)).unwrap();
        writeln!(file, "final error: 마지막 오류").unwrap();
        let mut call = Call::new(&serde_json::json!({"command":"build"}));
        call.finish("preview\n[exit 1]", Some(file.path().to_owned()));
        let group = Group {
            calls: vec![call],
            ..Group::default()
        };
        let expanded = display(&group, true, Language::English);
        assert!(expanded.ends_with("final error: 마지막 오류"));
        std::fs::write(file.path(), "updated output").unwrap();
        assert!(display(&group, true, Language::English).ends_with("updated output"));
    }

    #[test]
    fn actionable_errors_come_before_build_summaries() {
        assert!(matches!(classify("/usr/bin/grep -c x a b"), Kind::Search));
        let details = "error[E0308]: mismatched types\nerror[E0200]: another error\nerror: could not compile example";
        assert_eq!(diagnostic(details), Some("error[E0308]: mismatched types"));
        assert_eq!(diagnostic("progress\nlast line"), Some("last line"));
    }

    #[test]
    fn compact_timeout_keeps_the_command_and_duration_visible() {
        let group = Group {
            calls: vec![finished(
                "sleep 5",
                "partial output\n[killed after 1s timeout]",
            )],
            ..Group::default()
        };
        for (ui, label) in [
            (Language::Korean, "시간 초과 1s"),
            (Language::English, "timeout 1s"),
        ] {
            let rows = group.rows(32, 10, false, ui);
            assert!(rows.iter().all(|(s, _)| layout::cells(s) <= 32));
            assert!(
                rows.iter()
                    .any(|(s, _)| s.contains("$ sleep 5") && s.ends_with(label))
            );
            assert!(display(&group, true, ui).contains("partial output"));
        }
    }

    #[test]
    fn timeouts_and_errors_have_separate_counts_and_expand_to_the_full_output() {
        let group = Group {
            calls: vec![
                finished("grep xyz file", "[exit 1]"),
                finished("slow", "started\nprogress\n[killed after 60s timeout]"),
                finished(
                    "cargo build",
                    "compiling\nerror: missing field\nnote: more details\n[exit 101 · 0.3s]",
                ),
            ],
            ..Group::default()
        };
        let summary = group.summary(Language::English);
        assert!(
            summary.contains("1 failed") && summary.contains("1 timed out"),
            "{summary}"
        );
        let folded = display(&group, false, Language::English);
        assert!(folded.contains("60s") && !folded.contains("not run"));
        assert!(folded.contains("error: missing field") && !folded.contains("more details"));
        assert!(!folded.contains("compiling") && !folded.contains("progress"));
        let ko = display(&group, false, Language::Korean);
        assert!(ko.contains("시간 초과") && !ko.contains("검색 결과 없음") && ko.contains("실패"));
        let full = display(&group, true, Language::English);
        for text in [
            "exit 1",
            "60s",
            "started",
            "progress",
            "compiling",
            "error: missing field",
            "more details",
        ] {
            assert!(full.contains(text), "{text}: {full}");
        }
    }
}
