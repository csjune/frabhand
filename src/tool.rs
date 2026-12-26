//! Bash execution, environment filtering, and output capture. Surface bounded output to the
//! agent while keeping process cleanup and platform shell discovery local to this module.

use crate::{
    provider::ToolCall,
    session::{ACP_MCP_ENV, Session},
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::{collections::BTreeMap, env, ffi::OsString, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

#[cfg(windows)]
fn normalize_win_dir(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_owned()
}

#[cfg(windows)]
fn find_bash() -> Option<std::path::PathBuf> {
    let system = env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("WINDIR").map(std::path::PathBuf::from));
    let path: Vec<_> = env::var_os("PATH")
        .iter()
        .flat_map(|value| env::split_paths(value))
        .filter(|dir| dir.is_absolute())
        .collect();
    let native = path.iter().filter_map(|dir| {
        // Windows ships a bash.exe launcher that requires a WSL distribution.
        let normalized = normalize_win_dir(dir);
        let wsl = system.as_ref().is_some_and(|root| {
            ["System32", "SysWOW64", "Sysnative"]
                .iter()
                .any(|part| normalized.eq_ignore_ascii_case(&normalize_win_dir(&root.join(part))))
        });
        (!wsl).then(|| dir.join("bash.exe"))
    });
    let git_on_path = path.iter().flat_map(|dir| {
        let root = dir
            .join("git.exe")
            .is_file()
            .then(|| dir.parent())
            .flatten();
        [
            root.map(|r| r.join("bin").join("bash.exe")),
            root.map(|r| r.join("usr").join("bin").join("bash.exe")),
        ]
        .into_iter()
        .flatten()
    });
    let installed = [
        ("ProgramFiles", "Git/bin/bash.exe"),
        ("ProgramW6432", "Git/bin/bash.exe"),
        ("ProgramFiles(x86)", "Git/bin/bash.exe"),
        ("LocalAppData", "Programs/Git/bin/bash.exe"),
    ]
    .into_iter()
    .filter_map(|(var, relative)| env::var_os(var).map(|dir| Path::new(&dir).join(relative)));
    native
        .chain(git_on_path)
        .chain(installed)
        .find(|candidate| candidate.is_file())
}

fn bash(command: &str, cwd: &Path) -> Result<Command> {
    #[cfg(windows)]
    let program =
        find_bash().context("Bash not found. Install Git for Windows or add Bash to PATH")?;
    #[cfg(not(windows))]
    let program = if UserShell::bash_available() {
        "bash"
    } else {
        "sh"
    };
    let mut child = Command::new(program);
    child.args(["-lc", command]).current_dir(cwd);
    Ok(child)
}

const MODEL_LIMIT: usize = 40_000;
const CAPTURE_LIMIT: usize = 4_000_000;
const CORE: &[&str] = &[
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "USER",
    "TZ",
    "FRABHAND_HOME",
    "FRABHAND_SESSION",
    "CRABHAND_HOME",
    "CRABHAND_SESSION",
];

#[cfg(windows)]
const WINDOWS_CORE: &[&str] = &[
    "APPDATA",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "OS",
    "PATHEXT",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
];

fn is_core_env(name: &str) -> bool {
    #[cfg(windows)]
    {
        CORE.iter()
            .chain(WINDOWS_CORE)
            .any(|key| key.eq_ignore_ascii_case(name))
    }
    #[cfg(not(windows))]
    {
        CORE.contains(&name)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Environment {
    pub inherit: Option<String>,
    pub ignore_default_excludes: Option<bool>,
    pub exclude: Vec<String>,
    pub include_only: Vec<String>,
    pub set: BTreeMap<String, Value>,
}

// Environment names are not paths. Preserve the existing byte-oriented * ?
// and [!a-z] dialect without enabling regex syntax, OS separators or globstar.
fn env_pattern(pattern: &str) -> String {
    use std::fmt::Write;
    let mut expression = String::from(r"\A");
    let mut bytes = pattern.as_bytes();
    while let Some((&token, rest)) = bytes.split_first() {
        bytes = rest;
        match token {
            b'*' => expression.push_str(".*"),
            b'?' => expression.push('.'),
            b'[' if let Some(end) = rest.iter().position(|&b| b == b']').filter(|&i| i > 0) => {
                bytes = &rest[end + 1..];
                let class = &rest[..end];
                let negative = class.starts_with(b"!");
                let mut parts = &class[usize::from(negative)..];
                let mut ranges = String::new();
                while let Some((&first, tail)) = parts.split_first() {
                    if let [b'-', last, rest @ ..] = tail {
                        if first <= *last {
                            write!(ranges, r"\x{first:02X}-\x{last:02X}").unwrap();
                        }
                        parts = rest;
                    } else {
                        write!(ranges, r"\x{first:02X}").unwrap();
                        parts = tail;
                    }
                }
                if ranges.is_empty() {
                    expression.push_str(if negative { "." } else { r"[^\x00-\xFF]" });
                } else {
                    expression.push_str(if negative { "[^" } else { "[" });
                    expression.push_str(&ranges);
                    expression.push(']');
                }
            }
            _ => write!(expression, r"\x{token:02X}").unwrap(),
        }
    }
    expression.push_str(r"\z");
    expression
}

fn env_patterns(patterns: &[String]) -> Result<regex_automata::meta::Regex> {
    use regex_automata::{meta::Regex, util::syntax};
    let expressions: Vec<_> = patterns.iter().map(|pat| env_pattern(pat)).collect();
    Regex::builder()
        .syntax(
            syntax::Config::new()
                .unicode(false)
                .utf8(false)
                .dot_matches_new_line(true),
        )
        .build_many(&expressions)
        // Never silently drop an exclusion or echo a sensitive filter on failure.
        .map_err(|_| anyhow::anyhow!("could not compile shell environment policy"))
}

impl Environment {
    fn apply(
        &self,
        mut values: BTreeMap<OsString, OsString>,
    ) -> Result<BTreeMap<OsString, OsString>> {
        let exclude: Vec<_> = self
            .exclude
            .iter()
            .map(|p| p.to_uppercase())
            .chain(
                ["*KEY*", "*SECRET*", "*TOKEN*"]
                    .into_iter()
                    .filter(|_| self.ignore_default_excludes == Some(false))
                    .map(str::to_owned),
            )
            .collect();
        let include: Vec<_> = self.include_only.iter().map(|p| p.to_uppercase()).collect();
        let exclude = env_patterns(&exclude)?;
        let include = (!include.is_empty())
            .then(|| env_patterns(&include))
            .transpose()?;
        values.retain(|key, _| {
            let name = key.to_string_lossy();
            match self.inherit.as_deref() {
                Some(value) if value.eq_ignore_ascii_case("none") => return false,
                Some(value)
                    if value.eq_ignore_ascii_case("core") && !is_core_env(name.as_ref()) =>
                {
                    return false;
                }
                _ => (),
            }
            let name = name.to_uppercase();
            !exclude.is_match(name.as_bytes())
                && include
                    .as_ref()
                    .is_none_or(|set| set.is_match(name.as_bytes()))
        });
        for (key, value) in &self.set {
            if !key.is_empty() && !key.contains(['=', '\0']) && !value.is_null() {
                let value = match value {
                    Value::String(text) => text.clone(),
                    Value::Bool(true) => "True".into(),
                    Value::Bool(false) => "False".into(),
                    other => other.to_string(),
                };
                if !value.contains('\0') {
                    #[cfg(windows)]
                    values.retain(|existing, _| {
                        !existing.to_string_lossy().eq_ignore_ascii_case(key)
                    });
                    values.insert(key.into(), value.into());
                }
            }
        }
        Ok(values)
    }
}

// An EOF while polling a growing file is temporary. Keep only the unfinished code point
// between reads, and handle genuinely invalid bytes as in the final lossy preview.
#[derive(Default)]
struct LiveUtf8(Vec<u8>);

impl LiveUtf8 {
    fn push(&mut self, bytes: &[u8], emit: &mut impl FnMut(&str)) {
        self.0.extend_from_slice(bytes);
        let mut end = self.0.len();
        if let Some(chunk) = self.0.utf8_chunks().last()
            && !chunk.invalid().is_empty()
            && std::str::from_utf8(chunk.invalid()).is_err_and(|e| e.error_len().is_none())
        {
            end -= chunk.invalid().len();
        }
        if end > 0 {
            emit(&String::from_utf8_lossy(&self.0[..end]));
            self.0.drain(..end);
        }
    }

    fn finish(&mut self, emit: &mut impl FnMut(&str)) {
        if !self.0.is_empty() {
            emit(&String::from_utf8_lossy(&self.0));
            self.0.clear();
        }
    }
}

async fn collect(
    mut out: impl AsyncRead + Unpin,
    mut err: impl AsyncRead + Unpin,
    mut on_output: impl FnMut(&str),
) -> Result<(Vec<u8>, Vec<u8>, bool)> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut out_buffer = [0u8; 8192];
    let mut err_buffer = [0u8; 8192];
    let (mut out_text, mut err_text) = (LiveUtf8::default(), LiveUtf8::default());
    let (mut out_open, mut err_open) = (true, true);
    let mut truncated = false;
    let mut observed = 0;
    while out_open || err_open {
        let (read, bytes, target, open, text) = tokio::select! {
            n = out.read(&mut out_buffer), if out_open => (n?, &out_buffer, &mut stdout, &mut out_open, &mut out_text),
            n = err.read(&mut err_buffer), if err_open => (n?, &err_buffer, &mut stderr, &mut err_open, &mut err_text),
        };
        *open = read != 0;
        let copy = read.min(CAPTURE_LIMIT - target.len());
        target.extend_from_slice(&bytes[..copy]);
        truncated |= copy < read;
        let shown = copy.min(MODEL_LIMIT - observed);
        if shown > 0 {
            observed += shown;
            text.push(&bytes[..shown], &mut on_output);
        }
        if !*open || observed == MODEL_LIMIT {
            text.finish(&mut on_output);
        }
    }
    Ok((stdout, stderr, truncated))
}

pub async fn run(
    call: &ToolCall,
    session: &Session,
    output_file: &Path,
    on_output: impl FnMut(&str),
) -> String {
    if call.name != "bash" {
        return format!("unknown tool: {}", call.name);
    }
    let Some(command) = call.args["command"].as_str() else {
        return "bash requires a command string".into();
    };
    let requested = call.args.get("timeout_s");
    let seconds = match requested {
        None | Some(Value::Null) => Some(session.config.bash_timeout_s),
        Some(value) => value
            .as_f64()
            .map(|n| n as u64)
            .or_else(|| value.as_str()?.trim().parse().ok()),
    };
    let Some(seconds @ 1..=86400) = seconds else {
        return "timeout_s must be between 1 and 86400 seconds".into();
    };
    let seconds = Duration::from_secs(seconds);
    if let Some(reason) =
        crate::hooks::run(session, "pre_bash", serde_json::json!({"command":command})).await
    {
        return format!("bash: blocked by pre_bash hook: {reason}");
    }
    let started = tokio::time::Instant::now();
    let execution = match exec(command, session, seconds, output_file, on_output).await {
        Ok(result) => result,
        Err(e) => return format!("[could not run bash: {e:#}]"),
    };
    let elapsed = started.elapsed().as_secs_f64();
    let status = execution.status.code();
    #[cfg(unix)]
    let status = {
        use std::os::unix::process::ExitStatusExt;
        status.or_else(|| execution.status.signal().map(|signal| -signal))
    };
    crate::hooks::run(
        session,
        "post_bash",
        serde_json::json!({
            "command":command, "exit_code":status, "duration_s":elapsed,
        }),
    )
    .await;
    let out = execution.output;
    if execution.timed_out {
        let tail = format!("[killed after {}s timeout]", seconds.as_secs());
        if out.trim().is_empty() {
            return tail;
        }
        return format!("{}\n{tail}", out.trim_end_matches('\n'));
    }
    let code = status.map_or_else(|| "signal".into(), |code| code.to_string());
    format!("{out}\n[exit {code} · {elapsed:.1}s]")
}

#[derive(Clone)]
pub struct UserShell {
    cwd: std::path::PathBuf,
    key_env: String,
    limit: usize,
}

impl UserShell {
    pub fn bash_available() -> bool {
        #[cfg(windows)]
        return find_bash().is_some();
        #[cfg(not(windows))]
        return env::var_os("PATH")
            .is_some_and(|path| env::split_paths(&path).any(|p| p.join("bash").is_file()));
    }

    pub fn new(session: &Session) -> Self {
        Self {
            cwd: session.info.cwd.clone(),
            key_env: session.config.api_key_env.clone(),
            limit: session
                .config
                .runtime
                .tool_output_max_chars
                .unwrap_or(MODEL_LIMIT),
        }
    }

    pub async fn run(&self, command: &str, on_output: impl FnMut(&str)) -> Result<String> {
        let mut cmd = bash(command, &self.cwd)?;
        strip_keys(&mut cmd, &self.key_env);
        let (out, status) = capture(cmd, None, on_output)
            .await?
            .context("shell command stopped")?;
        let status = status.map_or_else(|| "signal".into(), |code| code.to_string());
        let chars = out.chars().count();
        if chars <= self.limit {
            return Ok(format!("{out}\n[exit {status}]"));
        }
        let first: String = out.chars().take(self.limit / 2).collect();
        let last: String = out.chars().skip(chars - self.limit.div_ceil(2)).collect();
        Ok(format!(
            "{first}\n[output shortened]\n{last}\n[exit {status}]"
        ))
    }
}

// A user or model command does not need the agent's credentials in its child process environment.
fn strip_keys(cmd: &mut Command, key: &str) {
    for name in [
        key,
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "COPILOT_GITHUB_TOKEN",
        "GITHUB_COPILOT_API_TOKEN",
    ] {
        cmd.env_remove(name);
    }
}

struct Execution {
    output: String,
    status: std::process::ExitStatus,
    timed_out: bool,
}

async fn exec(
    command: &str,
    session: &Session,
    timeout_s: Duration,
    output_file: &Path,
    mut on_output: impl FnMut(&str),
) -> Result<Execution> {
    let mut cmd = bash(command, &session.info.cwd)?;
    let mut environment: BTreeMap<_, _> = env::vars_os().collect();
    for prefix in ["FRABHAND", "CRABHAND"] {
        for (suffix, val) in [
            ("HOME", session.home().as_os_str()),
            ("SESSION", session.dir.as_os_str()),
        ] {
            let key = format!("{prefix}_{suffix}");
            #[cfg(windows)]
            environment
                .retain(|existing, _| !existing.to_string_lossy().eq_ignore_ascii_case(&key));
            environment.insert(key.into(), val.into());
        }
    }
    if let Some(policy) = &session.config.runtime.shell_environment_policy {
        environment = policy.apply(environment)?;
    }
    cmd.env_clear().envs(environment).env_remove(ACP_MCP_ENV);
    if let Some(path) = &session.acp_mcp {
        cmd.env(ACP_MCP_ENV, path);
    }
    strip_keys(&mut cmd, &session.config.api_key_env);
    // One shared file description preserves stdout/stderr order, including non-UTF-8 bytes.
    let dir = output_file.parent().context("output directory missing")?;
    let file = tempfile::NamedTempFile::new_in(dir)?;
    let mut reader = file.reopen()?;
    cmd.stdin(Stdio::null())
        .stdout(file.as_file().try_clone()?)
        .stderr(file.as_file().try_clone()?)
        .kill_on_drop(true);
    crate::platform::ProcessTree::configure(&mut cmd);
    let mut child = cmd.spawn().context("start bash")?;
    drop(cmd);
    let group = crate::platform::ProcessTree::attach(&child);
    // Cancelling a turn drops this future, so publish the private output file before the first await.
    file.persist(output_file)?;
    let mut remaining = MODEL_LIMIT;
    let mut live = LiveUtf8::default();
    let mut relay = || -> Result<()> {
        let mut buffer = [0u8; 8192];
        while remaining > 0 {
            let size = remaining.min(buffer.len());
            let count = reader.read(&mut buffer[..size])?;
            if count == 0 {
                break;
            }
            remaining -= count;
            live.push(&buffer[..count], &mut on_output);
        }
        Ok(())
    };
    let mut interval = tokio::time::interval(Duration::from_millis(100));
    let timer = tokio::time::sleep(timeout_s);
    tokio::pin!(timer);
    let (status, timed_out) = loop {
        tokio::select! {
            status = child.wait() => {
                group.disarm();
                break (status?, false);
            }
            _ = &mut timer => {
                drop(group);
                let _ = child.start_kill();
                break (child.wait().await?, true);
            }
            _ = interval.tick() => relay()?,
        }
    };
    relay()?;
    live.finish(&mut on_output);
    let limit = session
        .config
        .runtime
        .tool_output_max_chars
        .unwrap_or(MODEL_LIMIT);
    Ok(Execution {
        output: preview(&mut reader, output_file, limit)?,
        status,
        timed_out,
    })
}

fn preview(file: &mut std::fs::File, path: &Path, limit: usize) -> Result<String> {
    let len = file.metadata()?.len();
    let side = (limit.div_ceil(2) as u64).saturating_mul(4).max(1);
    file.rewind()?;
    let mut first = Vec::new();
    file.take(side.min(len)).read_to_end(&mut first)?;
    let mut last = Vec::new();
    if side < len {
        file.seek(SeekFrom::Start(side.max(len - side)))?;
        file.take(side).read_to_end(&mut last)?;
    }
    if first.len() as u64 + last.len() as u64 == len {
        first.append(&mut last);
        let out = String::from_utf8_lossy(&first);
        if out.chars().count() <= limit {
            return Ok(out.into_owned());
        }
    }
    let head: String = String::from_utf8_lossy(&first)
        .chars()
        .take(limit / 2)
        .collect();
    let end = if last.is_empty() { &first } else { &last };
    let tail: String = String::from_utf8_lossy(end)
        .chars()
        .rev()
        .take(limit.div_ceil(2))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Ok(format!(
        "{head}\n[output shortened; see {}]\n{tail}",
        path.display()
    ))
}

async fn capture(
    mut cmd: Command,
    timeout_s: Option<Duration>,
    on_output: impl FnMut(&str),
) -> Result<Option<(String, Option<i32>)>> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::platform::ProcessTree::configure(&mut cmd);
    let mut child = cmd.spawn().context("start bash")?;
    let group = crate::platform::ProcessTree::attach(&child);
    let out = child.stdout.take().context("missing stdout pipe")?;
    let err = child.stderr.take().context("missing stderr pipe")?;
    let collect = async {
        tokio::try_join!(
            async { Ok(child.wait().await?) },
            collect(out, err, on_output)
        )
    };
    let result = if let Some(timeout_s) = timeout_s {
        match timeout(timeout_s, collect).await {
            Ok(result) => result,
            Err(_) => {
                drop(group);
                let _ = child.kill().await;
                return Ok(None);
            }
        }
    } else {
        collect.await
    };
    let (status, (out, err, truncated)) = result?;
    group.disarm();
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if !err.is_empty() {
        text.push_str(&format!("\n[stderr]\n{}", String::from_utf8_lossy(&err)));
    }
    if truncated {
        text.push_str("\n[output capture limit reached]");
    }
    Ok(Some((text, status.code())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::json;

    #[test]
    fn live_output_preserves_split_utf8_even_after_non_utf8_bytes() {
        let mut bytes = vec![b'a'; 8191];
        bytes.extend_from_slice("한글🦀".as_bytes());
        bytes.extend_from_slice(b"\xff\xed\x95\x9c\xea\xb0");
        for size in [1, 2, 3, 8192, bytes.len()] {
            let mut text = String::new();
            let mut live = LiveUtf8::default();
            for part in bytes.chunks(size) {
                live.push(part, &mut |s| text.push_str(s));
            }
            live.finish(&mut |s| text.push_str(s));
            assert_eq!(text, String::from_utf8_lossy(&bytes));
        }
    }

    #[test]
    fn shell_boolean_values_use_python_spelling() {
        let env = Environment {
            set: BTreeMap::from([("TEST".to_owned(), json!(false))]),
            ..Default::default()
        };
        assert_eq!(
            env.apply(BTreeMap::new()).unwrap()[std::ffi::OsStr::new("TEST")],
            "False"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_leaves_partial_output_but_does_not_report_completion() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
        let session = Session::create(path, path.to_owned(), cfg).unwrap();
        std::fs::write(
            path.join("config.json"),
            r#"{"hooks":{"post_bash":"touch completed"}}"#,
        )
        .unwrap();
        let output = path.join("cancelled.txt");
        let call = ToolCall {
            id: "test".into(),
            name: "bash".into(),
            args: json!({"command":"printf partial; sleep 30"}),
        };
        let received = tokio::sync::Notify::new();
        tokio::select! {
            result = run(&call, &session, &output, |_| received.notify_one()) => panic!("{result}"),
            () = received.notified() => (),
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("no output"),
        }
        assert_eq!(std::fs::read(&output).unwrap(), b"partial");
        assert!(!path.join("completed").exists());
    }

    #[tokio::test]
    async fn invalid_timeout_does_not_start_bash_and_complete_binary_output_is_recoverable() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
        let session = Session::create(path, path.to_owned(), cfg).unwrap();
        let output = path.join("test.txt");
        for limit in [
            json!(-1),
            json!(0),
            json!(86401),
            json!("2.5"),
            json!(false),
        ] {
            let call = ToolCall {
                id: "test".into(),
                name: "bash".into(),
                args: json!({"command":"touch ran", "timeout_s":limit}),
            };
            assert!(
                run(&call, &session, &output, |_| {})
                    .await
                    .contains("timeout_s")
            );
            assert!(!path.join("ran").exists());
        }
        let call = ToolCall {
            id: "test".into(),
            name: "bash".into(),
            args: json!({"command":"printf first; printf second >&2; printf third; head -c 4050000 /dev/zero; printf end",
            "timeout_s":"30"}),
        };
        let result = run(&call, &session, &output, |_| {}).await;
        assert!(result.starts_with("firstsecondthird"));
        assert!(result.len() < 41000);
        assert!(result.contains("end\n[exit 0 · "));
        assert!(result.contains("output shortened"));
        let saved = std::fs::read(&output).unwrap();
        assert_eq!(saved.len(), 4050019);
        assert!(saved.ends_with(b"end"));
    }
}

#[test]
fn environment_globs_are_byte_patterns_not_file_paths() {
    for (pattern, name, expected) in [
        ("a**b", "a/b", true),
        ("a/**/b", "a/b", false),
        ("a/**/b", "a/c/b", true),
        ("?", "한", false),
        ("???", "한", true),
        ("*", "\n", true),
        ("", "", true),
        ("[!A-Z]", "1", true),
        ("[!A-Z]", "B", false),
        ("[^A]", "^", true),
        ("[^A]", "B", false),
        ("[0-9]", "5", true),
        ("[z-a]", "a", false),
        ("[!]", "a", true),
        ("[", "[", true),
        ("a[]", "a[]", true),
        ("{a,b}", "a", false),
        ("{a,b}", "{a,b}", true),
        (r"a\b", r"a\b", true),
        ("V[AR]*", "VAL", true),
        ("abc", "abcd", false),
    ] {
        assert_eq!(
            env_patterns(&[pattern.to_owned()])
                .unwrap()
                .is_match(name.as_bytes()),
            expected,
            "{pattern} {name}"
        );
    }
}

#[test]
fn environment_filters_preserve_priority_and_case_folding() {
    let policy = Environment {
        exclude: vec!["Build_[!0-4]".into()],
        include_only: vec!["BUILD_*".into(), "custom?".into()],
        ignore_default_excludes: Some(false),
        set: BTreeMap::from([("extra".into(), serde_json::json!(true))]),
        ..Default::default()
    };
    let values = [
        "Build_0",
        "build_5",
        "build_key",
        "CustomA",
        "CustomAB",
        "OTHER",
    ]
    .into_iter()
    .map(|k| (OsString::from(k), OsString::from("fixture")))
    .collect();
    let filtered = policy.apply(values).unwrap();
    assert_eq!(
        filtered.into_keys().collect::<Vec<_>>(),
        ["Build_0", "CustomA", "extra"]
    );
}

#[cfg(windows)]
#[test]
fn windows_core_env_is_case_insensitive_and_includes_system_vars() {
    let policy = Environment {
        inherit: Some("core".into()),
        set: BTreeMap::from([("Path".into(), serde_json::json!(r"C:\Bin"))]),
        ..Default::default()
    };
    let values = [
        ("Path", r"C:\Windows"),
        ("SystemRoot", r"C:\Windows"),
        ("USERPROFILE", r"C:\Users\demo"),
        ("ComSpec", r"C:\Windows\System32\cmd.exe"),
        ("CUSTOM_SECRET", "hidden"),
    ]
    .into_iter()
    .map(|(k, v)| (OsString::from(k), OsString::from(v)))
    .collect();
    let filtered = policy.apply(values).unwrap();
    assert_eq!(filtered[std::ffi::OsStr::new("Path")], r"C:\Bin");
    assert!(filtered.contains_key(std::ffi::OsStr::new("SystemRoot")));
    assert!(filtered.contains_key(std::ffi::OsStr::new("USERPROFILE")));
    assert!(filtered.contains_key(std::ffi::OsStr::new("ComSpec")));
    assert!(!filtered.contains_key(std::ffi::OsStr::new("CUSTOM_SECRET")));
    assert_eq!(
        normalize_win_dir(Path::new(r"C:\Windows\System32\")),
        normalize_win_dir(Path::new(r"C:/Windows/System32"))
    );
}
