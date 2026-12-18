//! Lifecycle hooks from user settings. Run hooks separately from model tools so local user scripts
//! do not become part of the provider's tool interface.

use crate::{config, session};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};
use uuid::Uuid;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn run_hook(
    root: &Path,
    cwd: &Path,
    command: &str,
    wait: f64,
    body: &[u8],
    blocking: bool,
) -> Result<Option<String>> {
    let scratch = Scratch(root.join(format!(".hook-{}", Uuid::new_v4())));
    session::private_dir(&scratch.0)?;
    let mut stdin = session::private_file(&scratch.0.join("in"), true)?;
    stdin.write_all(body)?;
    stdin.seek(SeekFrom::Start(0))?;
    let stdout = session::private_file(&scratch.0.join("out"), true)?;
    let stderr = session::private_file(&scratch.0.join("err"), true)?;
    let mut proc = if cfg!(windows) {
        Command::new("cmd")
    } else {
        Command::new("sh")
    };
    if cfg!(windows) {
        proc.args(["/D", "/C"]);
    } else {
        proc.arg("-c");
    }
    let mut child = proc
        .arg(command)
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(stderr.try_clone()?))
        .spawn()?;
    let status = match timeout(Duration::from_secs_f64(wait), child.wait()).await {
        Ok(status) => status?,
        Err(_) => return Ok(Some(format!("hook timed out after {wait}s"))),
    };
    if !blocking || status.success() {
        return Ok(None);
    }
    for mut output in [stderr, stdout] {
        let mut bytes = Vec::new();
        output.seek(SeekFrom::Start(0))?;
        output.take(65_536).read_to_end(&mut bytes)?;
        let message: String = String::from_utf8_lossy(&bytes)
            .trim()
            .chars()
            .take(1_000)
            .collect();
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
        let wait = entry["timeout_s"]
            .as_f64()
            .or_else(|| entry["timeout_s"].as_str()?.parse().ok())
            .filter(|value| value.is_finite())
            .unwrap_or(15.0)
            .clamp(1.0, 120.0);
        let result = run_hook(
            &session.dir,
            &session.info.cwd,
            command,
            wait,
            &body,
            blocking,
        )
        .await;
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
