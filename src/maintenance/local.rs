//! Read-only local reports. Do not open a live session for search: open may acquire locks or replay recovery.
use super::{session, size};
use anyhow::{Result, ensure};
use frabhand::{config, instructions};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
};

pub fn storage(home: &Path) -> Result<Value> {
    let (mut sessions, mut images, mut outputs, mut other) = (0, 0, 0, 0);
    let (mut snapshots, mut trash, mut traces) = (0, 0, 0);
    if home.try_exists()? {
        for entry in fs::read_dir(home)? {
            let entry = entry?;
            match entry.file_name().to_str() {
                Some("profiles") => continue,
                Some("snapshots") => snapshots += size(&entry.path()),
                Some("trash") => trash += size(&entry.path()),
                Some("trace") => traces += size(&entry.path()),
                Some("sessions") if entry.file_type()?.is_dir() => {
                    for folder in fs::read_dir(entry.path())? {
                        let folder = folder?;
                        if !folder.file_type()?.is_dir() {
                            sessions += size(&folder.path());
                            continue;
                        }
                        for file in fs::read_dir(folder.path())? {
                            let file = file?;
                            let bytes = size(&file.path());
                            match file.file_name().to_str() {
                                Some("images" | "image-blobs") => images += bytes,
                                Some("outputs") => outputs += bytes,
                                Some(name)
                                    if name == "trace.jsonl"
                                        || name.starts_with("trace.jsonl.bak-") =>
                                {
                                    traces += bytes
                                }
                                _ => sessions += bytes,
                            }
                        }
                    }
                }
                _ => other += size(&entry.path()),
            }
        }
    }
    Ok(
        json!({"sessions":sessions, "images":images, "outputs":outputs, "snapshots":snapshots,
              "trash":trash, "traces":traces, "other":other,
              "total":sessions + images + outputs + snapshots + trash + traces + other}),
    )
}

pub fn settings_export(home: &Path) -> Result<Value> {
    // Only scalar preferences; nested objects can contain account overrides, headers or executable hooks.
    let mut data = config::document(home)?;
    data.retain(|name, value| match name.as_str() {
        "model" | "provider" | "reasoning_effort" | "service_tier" | "reasoning_summary"
        | "language" => value.is_string(),
        "max_turns"
        | "max_cost_usd"
        | "max_output_tokens"
        | "context_window"
        | "request_max_retries"
        | "stream_max_retries"
        | "stream_idle_timeout_ms"
        | frabhand::shell::TIMEOUT_KEY
        | "retry_budget_s"
        | "tool_output_max_chars"
        | "image_max_bytes" => value.is_number(),
        "stream"
        | "auto_resume_usage_limit"
        | "unbounded_connection_retries"
        | "status_line"
        | "progress_updates"
        | "next_question"
        | "parallel_tool_calls"
        | "cache_instructions"
        | "request_user_input"
        | "prompt_cache_key" => value.is_boolean(),
        _ => false,
    });
    Ok(Value::Object(data))
}

fn output_hit(dir: &Path, query: &str) -> Result<bool> {
    if !dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return Ok(false);
    }
    for file in fs::read_dir(dir)? {
        let file = file?;
        if !file.file_type()?.is_file() {
            continue;
        }
        let input = BufReader::new(fs::File::open(file.path())?);
        for line in input.split(b'\n') {
            if String::from_utf8_lossy(&line?)
                .to_lowercase()
                .contains(query)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn hit(
    dir: &Path,
    info: &session::Info,
    query: &str,
    outputs: bool,
) -> Result<Option<&'static str>> {
    if info
        .title
        .as_ref()
        .is_some_and(|s| s.to_lowercase().contains(query))
    {
        return Ok(Some("title"));
    }
    let items = session::read_replay_items(dir)?;
    for item in items.iter().rev() {
        let user = match item["role"].as_str() {
            Some("assistant") => false,
            Some("user") => true,
            _ => continue,
        };
        let text = crate::interactive::text(item);
        let body = if user {
            instructions::user_text(&text)
        } else {
            &text
        };
        if !body.starts_with("[harness]") && body.to_lowercase().contains(query) {
            return Ok(Some(if user { "user" } else { "assistant" }));
        }
    }
    if outputs && output_hit(&dir.join("outputs"), query)? {
        return Ok(Some("output"));
    }
    Ok(None)
}

pub fn search(
    home: &Path,
    cwd: Option<&Path>,
    query: &str,
    outputs: bool,
    limit: usize,
) -> Result<Value> {
    let query = query.trim().to_lowercase();
    ensure!(!query.is_empty(), "empty search query");
    let mut matches = Vec::new();
    let mut skipped = 0;
    for info in session::list(home, cwd)? {
        if matches.len() >= limit {
            break;
        }
        let dir = home.join("sessions").join(&info.id);
        match hit(&dir, &info, &query, outputs) {
            // Return references rather than copying private messages or command output to stdout.
            Ok(Some(source)) => {
                matches.push(json!({"id":info.id, "source":source, "updated":info.updated}))
            }
            Ok(None) => (),
            Err(_) => skipped += 1,
        }
    }
    Ok(json!({"matches":matches,"unreadable":skipped}))
}
