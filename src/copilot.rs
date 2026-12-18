//! Adapter for the optional Copilot SDK bridge. The subprocess owns SDK interaction while
//! frabhand keeps responsibility for the transcript and local tool calls.

use crate::{config, session, wire};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{env, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

pub const BASE: &str = "https://api.githubcopilot.com";
const INSTALL: &str = "Install Freehand with the Copilot SDK extra and set FREEHAND_COPILOT_PYTHON to its Python executable";

pub async fn invoke(
    home: &Path,
    operation: &str,
    mut data: Value,
    mut event: impl FnMut(&Value),
) -> Result<Value> {
    let executable = env::var_os("FREEHAND_COPILOT_PYTHON")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "python.exe".into()
            } else {
                "python3".into()
            }
        });
    let mut command = Command::new(executable);
    command
        .args(["-I", "-u", "-m", "freehand.copilot_bridge"])
        .env("FREEHAND_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for (key, _) in env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("COPILOT_PROVIDER")
            || matches!(&*name, "COPILOT_API_URL" | "GITHUB_COPILOT_API_TOKEN")
        {
            command.env_remove(key);
        }
    }
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().context(INSTALL)?;
    #[cfg(unix)]
    let mut group = Group(child.id());
    let mut stdin = child.stdin.take().context("missing Copilot input pipe")?;
    let mut stdout = BufReader::new(child.stdout.take().context("missing Copilot output pipe")?);
    data["operation"] = json!(operation);
    let mut request = serde_json::to_vec(&data)?;
    request.push(b'\n');
    timeout(Duration::from_secs(30), stdin.write_all(&request))
        .await
        .context("Copilot adapter is not responding")??;
    drop(stdin);
    let mut bytes = Vec::new();
    let deadline = Duration::from_secs(if operation == "login" { 900 } else { 300 });
    let result = timeout(deadline, async {
        loop {
            bytes.clear();
            if !wire::line(&mut stdout, &mut bytes).await? {
                bail!("Copilot adapter stopped; {INSTALL}");
            }
            let value: Value = serde_json::from_slice(&bytes)
                .context("Copilot adapter returned an invalid reply")?;
            if value.get("error").is_some() {
                let status = value["status"].as_u64().and_then(|s| u16::try_from(s).ok());
                return Err(match status {
                    None => anyhow::anyhow!(INSTALL),
                    Some(401) => {
                        anyhow::anyhow!("Copilot sign-in required; run `frabhand login copilot`")
                    }
                    Some(403) => anyhow::anyhow!(
                        "Copilot denied this request; check subscription and managed policy"
                    ),
                    Some(413) => crate::provider::ApiError {
                        status: 413,
                        body: json!({"code":"copilot_prompt_limit", "counts":overflow_counts(&value["error"])}),
                        retry_after: None,
                    }.into(),
                    Some(code) => crate::provider::ApiError {
                        status: code,
                        body: Value::Null,
                        retry_after: None,
                    }
                    .into(),
                });
            }
            if let Some(result) = value.get("result") {
                return Ok(result.clone());
            }
            event(&value);
        }
    })
    .await
    .context("Copilot adapter timed out")??;
    let finished = timeout(Duration::from_secs(2), child.wait()).await;
    #[cfg(unix)]
    if matches!(finished, Ok(Ok(_))) {
        group.0 = None;
    }
    #[cfg(not(unix))]
    let _ = finished;
    Ok(result)
}

#[cfg(unix)]
struct Group(Option<u32>);
#[cfg(unix)]
impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: the child was started in its own process group.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

pub async fn login(
    home: &Path,
    allow_plaintext: bool,
    no_browser: bool,
    default: bool,
) -> Result<()> {
    ensure!(
        allow_plaintext,
        "Copilot sign-in is stored in a file under FRABHAND_HOME/copilot-sdk; use --allow-plaintext to agree"
    );
    let result = invoke(home, "login", json!({"allow_plaintext":true}), |event| {
        let link = &event["login"];
        let url = link["url"].as_str().unwrap_or("");
        if url.trim_end_matches('/') == "https://github.com/login/device"
            && let Some(code) = link["code"].as_str().filter(|s| {
                s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            eprintln!("Open {url} and enter device code {code}");
            if !no_browser {
                crate::auth::open_browser(url);
            }
        }
    })
    .await?;
    ensure!(
        result["authenticated"] == true,
        "Copilot sign-in did not complete"
    );
    remember(home, &result)?;
    if default {
        config::edit_document(home, |data| {
            for key in [
                "gateway",
                "active_connection",
                "reasoning_effort",
                "max_output_tokens",
                "request_extra",
            ] {
                data.remove(key);
            }
            for (key, value) in [
                ("provider", "copilot"),
                ("auth", "auto"),
                ("api_base", BASE),
                ("api_key_env", "COPILOT_GITHUB_TOKEN"),
                ("model", "auto"),
            ] {
                data.insert(key.into(), json!(value));
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub fn remember(home: &Path, result: &Value) -> Result<()> {
    session::private_dir(home)?;
    session::write_json(
        &home.join("copilot-status.json"),
        &json!({"authenticated":result["authenticated"] == true,
        "login":result["login"].as_str().unwrap_or_default()}),
    )
}

// Only transport numeric counts, never arbitrary bridge error text.
fn overflow_counts(message: &Value) -> Vec<u64> {
    let Some(detail) = message
        .as_str()
        .and_then(|s| s.strip_prefix("Copilot prompt token limit exceeded ("))
        .and_then(|s| s.strip_suffix(" tokens)."))
    else {
        return vec![];
    };
    let parse = |n: &str| n.replace(',', "").parse::<u64>().ok().filter(|&x| x > 0);
    if let Some(limit) = detail.strip_prefix("limit ") {
        return parse(limit).into_iter().collect();
    }
    if let Some((used, limit)) = detail.split_once(" > ")
        && let (Some(used), Some(limit)) = (parse(used), parse(limit))
        && used > limit
    {
        return vec![used, limit];
    }
    vec![]
}

#[test]
fn reports_only_numeric_copilot_overflow_details() {
    for (msg, expected) in [
        (
            "Copilot prompt token limit exceeded (5,000 > 4,096 tokens).",
            vec![5000, 4096],
        ),
        (
            "Copilot prompt token limit exceeded (limit 4,096 tokens).",
            vec![4096],
        ),
        ("unrecognized bridge text", vec![]),
    ] {
        assert_eq!(overflow_counts(&json!(msg)), expected);
    }
}
