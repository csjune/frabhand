//! Lifecycle hooks from user settings. Run hooks separately from model tools so local user scripts
//! do not become part of the provider's tool interface.

use crate::{config, session};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

fn seconds(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite())
}

fn output(mut file: File) -> Result<String> {
    file.rewind()?;
    let mut bytes = Vec::new();
    file.take(65_536).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// Files rather than pipes: a background descendant holding stdout open must
// not keep a completed command waiting for EOF or leak output into a session.
async fn shell_json(
    cwd: &Path,
    command: &str,
    wait: f64,
    body: &[u8],
) -> Result<Option<(ExitStatus, File, File)>> {
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(body)?;
    stdin.rewind()?;
    let stdout = tempfile::tempfile()?;
    let stderr = tempfile::tempfile()?;
    let mut proc = if cfg!(windows) {
        Command::new("cmd")
    } else {
        Command::new("sh")
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Pass the command verbatim inside outer quotes so cmd /C strips only the outer pair
        // and preserves embedded quotes instead of MSVC-escaping them into \" sequences.
        proc.args(["/D", "/C"]);
        proc.as_std_mut().raw_arg(format!("\"{command}\""));
    }
    #[cfg(not(windows))]
    {
        proc.arg("-c").arg(command);
    }
    crate::platform::ProcessTree::configure(&mut proc);
    let mut child = proc
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(stderr.try_clone()?))
        .spawn()?;
    let tree = crate::platform::ProcessTree::attach(&child);
    Ok(
        match timeout(Duration::from_secs_f64(wait), child.wait()).await {
            Ok(status) => {
                tree.disarm();
                Some((status?, stdout, stderr))
            }
            Err(_) => {
                drop(tree);
                let _ = child.start_kill();
                None
            }
        },
    )
}

async fn run_hook(
    cwd: &Path,
    command: &str,
    wait: f64,
    body: &[u8],
    blocking: bool,
) -> Result<Option<String>> {
    let Some((status, stdout, stderr)) = shell_json(cwd, command, wait, body).await? else {
        return Ok(Some(format!("hook timed out after {wait}s")));
    };
    if !blocking || status.success() {
        return Ok(None);
    }
    for file in [stderr, stdout] {
        let message: String = output(file)?.trim().chars().take(1_000).collect();
        if !message.is_empty() {
            return Ok(Some(message));
        }
    }
    Ok(Some(format!("hook exited with {status}")))
}

pub(crate) async fn run(session: &session::Session, event: &str, extra: Value) -> Option<String> {
    let settings = config::document(session.home()).ok()?;
    let raw = settings.get("hooks")?.get(event)?;
    let entries = raw
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(raw));
    let mut data = json!({"event":event,"session":session.info.id,"cwd":session.info.cwd});
    if let (Some(target), Value::Object(extra)) = (data.as_object_mut(), extra) {
        target.extend(extra);
    }
    let mut body = serde_json::to_vec(&data).ok()?;
    body.push(b'\n');
    let blocking = event == "pre_bash";
    for entry in entries {
        let Some(command) = entry
            .as_str()
            .or_else(|| entry["command"].as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        let wait = seconds(&entry["timeout_s"])
            .unwrap_or(15.0)
            .clamp(1.0, 120.0);
        let result = run_hook(&session.info.cwd, command, wait, &body, blocking).await;
        if blocking {
            match result {
                Ok(None) => (),
                Ok(Some(reason)) => return Some(reason),
                Err(error) => return Some(format!("hook could not run ({error})")),
            }
        }
    }
    None
}

/// A terminal-only snapshot. Never serialize a whole session or provider configuration for a child process.
pub struct StatusCommand {
    command: String,
    wait: f64,
    pub refresh: Option<Duration>,
    cwd: PathBuf,
    body: Vec<u8>,
}

impl StatusCommand {
    pub fn for_session(session: &session::Session) -> Option<Self> {
        let settings = config::document(session.home()).ok()?;
        let (spec, command) = ["status_line", "footer_command"]
            .into_iter()
            .find_map(|key| {
                let spec = settings.get(key)?;
                let command = spec.as_str().or_else(|| spec["command"].as_str())?.trim();
                (!command.is_empty()).then_some((spec, command))
            })?;
        let wait = seconds(&spec["timeout_s"]).unwrap_or(5.).clamp(0.1, 120.);
        let refresh = seconds(&spec["refresh_s"])
            .filter(|&n| n > 0.)
            .and_then(|n| Duration::try_from_secs_f64(n.max(1.)).ok());
        let info = &session.info;
        let cfg = &session.config;
        let elapsed = (session::now() - info.created).max(0.);
        let payload = json!({
            "session":info.id, "cwd":info.cwd, "model":cfg.model, "provider":cfg.provider,
            "effort":cfg.reasoning_effort, "last_context_tokens":info.last_context_tokens.unwrap_or_default(),
            "context_window":session.context_window(), "input_tokens":info.usage.input_tokens,
            "output_tokens":info.usage.output_tokens, "cost_usd":info.usage.cost_usd,
            "elapsed_s":(elapsed * 10.).round() / 10., "status":info.status,
        });
        let mut body = serde_json::to_vec(&payload).ok()?;
        body.push(b'\n');
        Some(Self {
            command: command.into(),
            wait,
            refresh,
            cwd: info.cwd.clone(),
            body,
        })
    }

    pub async fn run(self) -> Option<String> {
        let (status, stdout, _) = shell_json(&self.cwd, &self.command, self.wait, &self.body)
            .await
            .ok()??;
        if !status.success() {
            return None;
        }
        let line = output(stdout).ok()?.split('\n').next()?.replace('\r', "");
        (!line.trim().is_empty()).then_some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, session::Session};

    #[test]
    fn personal_status_command_does_not_replace_the_session_flag_or_export_the_command() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let path = home.join("config.json");
        let s = Session::create(
            home,
            home.into(),
            Config::new(Default::default(), Default::default(), false).unwrap(),
        )
        .unwrap();
        let set = |value| {
            session::write_json(&path, &value).unwrap();
            StatusCommand::for_session(&s)
        };
        assert!(set(json!({"status_line":true})).is_none());
        assert_eq!(
            config::settings(home).unwrap().runtime.status_line,
            Some(true)
        );
        let alias = set(json!({"status_line":false,"footer_command":"  echo legacy "})).unwrap();
        assert_eq!(alias.command, "echo legacy");
        assert_eq!(alias.wait, 5.);
        assert_eq!(
            config::settings(home).unwrap().runtime.status_line,
            Some(false)
        );
        assert!(set(json!({"status_line":{"command":"  "}})).is_none());
        for (wait, refresh, expected, interval) in [
            (json!(0), json!(0.01), 0.1, Some(1.)),
            (json!(999), json!("2.5"), 120., Some(2.5)),
            (json!("invalid"), json!(-1), 5., None),
            (json!("2.5"), json!(0), 2.5, None),
        ] {
            let spec = set(
                json!({"status_line":{"command":" echo hi ","timeout_s":wait,"refresh_s":refresh},
                "footer_command":"ignored"}),
            )
            .unwrap();
            assert_eq!(spec.command, "echo hi");
            assert_eq!(spec.wait, expected);
            assert_eq!(spec.refresh.map(|d| d.as_secs_f64()), interval);
            let settings = config::settings(home).unwrap();
            assert_eq!(settings.runtime.status_line, None);
            assert!(
                !serde_json::to_string(&Config::new(settings, Default::default(), false).unwrap())
                    .unwrap()
                    .contains("echo hi")
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn user_status_returns_only_the_first_successful_line_and_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let s = Session::create(
            home,
            home.into(),
            Config::new(Default::default(), Default::default(), false).unwrap(),
        )
        .unwrap();
        for (command, expected) in [
            (r"printf '  OK\r\nignored\n'", Some("  OK")),
            ("echo ignored; exit 2", None),
            (r"printf '\nignored'", None),
            ("echo error >&2", None),
            ("exec sleep 5", None),
        ] {
            session::write_json(
                &home.join("config.json"),
                &json!({"status_line":{"command":command,"timeout_s":0.2}}),
            )
            .unwrap();
            let spec = StatusCommand::for_session(&s).unwrap();
            let result = timeout(Duration::from_secs(3), spec.run()).await.unwrap();
            assert_eq!(result.as_deref(), expected);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_hooks_preserve_embedded_quotes_and_time_out() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let work = home.join("space dir");
        std::fs::create_dir(&work).unwrap();
        let s = Session::create(
            home,
            work.clone(),
            Config::new(Default::default(), Default::default(), false).unwrap(),
        )
        .unwrap();
        let out_file = work.join("quoted out.txt");
        let cmd = format!("echo \"hello world\" > \"{}\"", out_file.display());
        session::write_json(
            &home.join("config.json"),
            &json!({"hooks":{"on_session_start":cmd}}),
        )
        .unwrap();
        assert!(run(&s, "on_session_start", Value::Null).await.is_none());
        let saved = std::fs::read_to_string(&out_file).unwrap();
        assert!(saved.contains("hello world"), "{saved:?}");

        for (command, expected) in [
            ("echo   OK", Some("  OK")),
            ("echo ignored & exit 2", None),
            ("ping -n 6 127.0.0.1 > nul", None),
        ] {
            session::write_json(
                &home.join("config.json"),
                &json!({"status_line":{"command":command,"timeout_s":0.3}}),
            )
            .unwrap();
            let spec = StatusCommand::for_session(&s).unwrap();
            let result = timeout(Duration::from_secs(4), spec.run()).await.unwrap();
            assert_eq!(result.as_deref(), expected, "{command}");
        }
    }
}
