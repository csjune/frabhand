//! Local diagnostics, cleanup, and usage reports. Maintenance stays outside the agent loop so
//! reporting and reclamation do not change how a model turn runs.

mod local;
pub use local::{search, settings_export, storage};

use anyhow::{Result, ensure};
use frabhand::usage::{ReportPrices, Total, from_wire};
use frabhand::{config::Config, services, session};
use serde_json::Value;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::{
    env, fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

fn on_path(name: &str) -> bool {
    env::var_os("PATH").is_some_and(|value| {
        env::split_paths(&value).any(|dir| {
            dir.join(name).is_file() || (cfg!(windows) && dir.join(format!("{name}.exe")).is_file())
        })
    })
}

fn size(path: &Path) -> u64 {
    walkdir::WalkDir::new(path)
        .max_open(10)
        .follow_root_links(false)
        .into_iter()
        .flatten()
        .filter(|entry| !entry.file_type().is_dir())
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .sum()
}

pub async fn doctor(home: &Path, cwd: &Path, cfg: &Config, credentials: &Value) -> bool {
    println!(
        "{} {} ({})",
        crate::APP_NAME,
        env!("FRABHAND_BUILD_VERSION"),
        env::consts::OS
    );
    println!(
        "Working directory: {}\nHome: {}\nProvider: {:?}",
        cwd.display(),
        home.display(),
        cfg.provider
    );
    let (available, shell) = frabhand::shell::diagnostic().await;
    let configured = credentials["chatgpt"] == true
        || credentials["api_keys_saved"]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|key| key == &cfg.api_key_env))
        || env::var_os(&cfg.api_key_env).is_some_and(|value| !value.is_empty());
    println!(
        "Git on PATH: {}\n{shell}\nCredentials configured: {configured}",
        on_path("git")
    );
    let proxies: Vec<_> = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"]
        .into_iter()
        .filter(|key| env::var_os(key).is_some())
        .collect();
    println!("Proxy variables set: {}", proxies.join(", "));
    println!(
        "Editor configured: {}\nNode on PATH: {}",
        env::var_os("VISUAL")
            .or_else(|| env::var_os("EDITOR"))
            .is_some(),
        on_path("node")
    );
    let mut private = true;
    if let Ok(meta) = fs::metadata(home.join("auth.json")) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode() & 0o777;
            println!("auth.json: mode {mode:o}");
            private &= mode & 0o077 == 0;
        }
        #[cfg(not(unix))]
        let _ = (&mut private, meta);
    }
    for name in ["sessions", "trash"] {
        println!("{name}: {} bytes", size(&home.join(name)));
    }
    available
        && private
        && (configured
            || matches!(
                cfg.auth,
                frabhand::config::Auth::None | frabhand::config::Auth::Google
            ))
}

fn was_modified(path: &Path) -> Option<f64> {
    fs::symlink_metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|age| age.as_secs_f64())
}

pub fn trashed_at(dir: &Path) -> Option<f64> {
    was_modified(&dir.join(".trashed-at")).or_else(|| was_modified(dir))
}

pub fn collect_trash(home: &Path, days: f64, dry: bool) -> Result<()> {
    ensure!(
        days.is_finite() && days >= 0.0,
        "--days must be non-negative and finite"
    );
    let cutoff = session::now() - days * 86400.0;
    let root = home.join("trash");
    let mut total = 0;
    for row in session::trash_list(home)? {
        let dir = root.join(row.id);
        let time = trashed_at(&dir);
        if time.is_some_and(|time| time < cutoff) {
            let Ok(file) = session::lock(&dir) else {
                continue;
            };
            let bytes = size(&dir);
            if !dry {
                let staged = root.join(format!(".gc-{}", uuid::Uuid::new_v4()));
                session::move_locked(&dir, &staged, file)?;
                fs::remove_dir_all(staged)?;
            }
            println!(
                "{} {} ({bytes} bytes)",
                if dry { "Would remove" } else { "Removed" },
                dir.display()
            );
            total += bytes;
        }
    }
    let active = session::list(home, None)?;
    for row in &active {
        let dir = home.join("sessions").join(&row.id);
        let outputs = dir.join("outputs");
        if row.updated >= cutoff || !outputs.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let Ok(_lock) = session::lock(&dir) else {
            continue;
        };
        total += collect_path(&outputs, dry)?;
    }
    total += collect_orphan_traces(home, dry)?;
    println!("{} {total} bytes", if dry { "Would free" } else { "Freed" });
    Ok(())
}

// Legacy stand-alone traces have no retention period once both possible owners are
// absent. Unreadable metadata must never make an existing directory look orphaned.
fn collect_orphan_traces(home: &Path, dry: bool) -> Result<u64> {
    let root = home.join("trace");
    if !root.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return Ok(0);
    }
    let mut bytes = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && ["sessions", "trash"].iter().all(|owner| {
                home.join(owner)
                    .join(entry.file_name())
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
        {
            bytes += collect_path(&entry.path(), dry)?;
        }
    }
    Ok(bytes)
}

fn collect_path(path: &Path, dry: bool) -> Result<u64> {
    let bytes = size(path);
    if !dry {
        fs::remove_dir_all(path)?;
    }
    println!(
        "{} {} ({bytes} bytes)",
        if dry { "Would remove" } else { "Removed" },
        path.display()
    );
    Ok(bytes)
}

pub fn credential_names(status: &Value) -> Vec<String> {
    let mut names: Vec<_> = services::key_names()
        .filter(|name| env::var_os(name).is_some_and(|value| !value.is_empty()))
        .map(str::to_owned)
        .collect();
    names.extend(
        status["api_keys_saved"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    );
    names.sort();
    names.dedup();
    names
}

pub async fn check(
    home: &Path,
    cfg: Config,
    store: frabhand::auth::Store,
    http: reqwest::Client,
) -> Result<()> {
    use frabhand::agent::Agent;
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let owner = Cleanup(
        home.join("checks")
            .join(uuid::Uuid::new_v4().simple().to_string()),
    );
    let cwd = owner.0.join("work");
    session::private_dir(&cwd)?;
    let proof = uuid::Uuid::new_v4().simple().to_string();
    session::write_atomic(&cwd.join("check_token.txt"), proof.as_bytes())?;
    let session = session::Session::create(&owner.0, cwd, cfg)?;
    let mut agent = Agent {
        session,
        store,
        http,
    };
    let mut tool_worked = false;
    #[cfg(windows)]
    let prompt = concat!(
        "This is a connectivity check of the Freehand harness. Call the powershell tool with command ",
        "'Write-Output freehand-check && Get-Content check_token.txt' right now, then reply with its output."
    );
    #[cfg(not(windows))]
    let prompt = concat!(
        "This is a connectivity check of the Freehand harness. Call the bash tool with command ",
        "'echo freehand-check && cat check_token.txt' right now, then reply with its output."
    );
    agent
        .run(Some((prompt, &[])), |event| {
            if event["type"] == "tool_end" {
                tool_worked |= event["result"]
                    .as_str()
                    .is_some_and(|result| result.contains(&proof));
            }
        })
        .await?;
    let name = if cfg!(windows) { "PowerShell" } else { "Bash" };
    ensure!(
        tool_worked,
        "the model did not complete the {name} round trip"
    );
    println!("Provider replied and the {name} round trip succeeded.");
    Ok(())
}

// Skip request bodies and response output: a trace can repeat the entire conversation on every call.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct TraceUsage {
    r#type: Value,
    time: Value,
    model: Value,
    accounting: Value,
    usage: Value,
}

fn records<T: serde::de::DeserializeOwned>(
    file: &Path,
    usage_only: bool,
) -> impl Iterator<Item = T> {
    let mut input = fs::File::open(file).ok().map(BufReader::new);
    let mut line = Vec::new();
    std::iter::from_fn(move || {
        let reader = input.as_mut()?;
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line).ok()? == 0 {
                return None;
            }
            let bytes = line.trim_ascii();
            // Our compact request records end with the type. Never parse their entire, often
            // multi-megabyte, conversation payload for a report. Other encodings use normal JSON parsing.
            if !bytes.starts_with(b"{") || (usage_only && bytes.ends_with(br#","type":"request"}"#))
            {
                continue;
            }
            if let Ok(row) = serde_json::from_str(&String::from_utf8_lossy(bytes)) {
                return Some(row);
            }
        }
    })
}

#[derive(Default)]
struct UsageGroup {
    sessions: HashSet<String>,
    usage: Total,
}

impl UsageGroup {
    fn record(&mut self, session: &str, total: &Total) {
        self.sessions.insert(session.to_owned());
        self.usage.add(total);
    }
}

// Match **/rollout-*.jsonl for Codex and */*.jsonl for Claude; never follow directory symlinks.
fn log_files(root: &Path, depth: Option<usize>) -> impl Iterator<Item = PathBuf> {
    let mut walk = walkdir::WalkDir::new(root).max_open(10).min_depth(1);
    if let Some(level) = depth {
        // WalkDir counts the file itself as one more level than its parent.
        walk = walk.min_depth(level + 1).max_depth(level + 1);
    }
    walk.into_iter()
        .flatten()
        .filter(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().is_some_and(|ext| ext == "jsonl")
        })
        .map(walkdir::DirEntry::into_path)
}

fn nonempty_object(value: &Value) -> bool {
    value.as_object().is_some_and(|object| !object.is_empty())
}

fn external_time(row: &Value, modified: f64) -> f64 {
    let time = &row["timestamp"];
    time.as_f64()
        .or_else(|| {
            let t = time.as_str()?.parse::<jiff::Timestamp>().ok()?;
            Some(t.as_microsecond() as f64 / 1_000_000.)
        })
        .unwrap_or(modified)
}

// Rollouts report cumulative snapshots. Advance the baseline even outside the selected
// window, then price only the increment under the model active at this event.
fn codex_delta(snapshot: &Value, previous: &mut Total) -> Total {
    let mut current = from_wire(snapshot);
    current.cached_tokens = snapshot["cached_input_tokens"]
        .as_u64()
        .unwrap_or(current.cached_tokens);
    current.cache_write_tokens = snapshot["cache_write_input_tokens"]
        .as_u64()
        .unwrap_or(current.cache_write_tokens);
    current.reasoning_tokens = snapshot["reasoning_output_tokens"]
        .as_u64()
        .unwrap_or(current.reasoning_tokens);
    let prior = std::mem::replace(previous, current.clone());
    if current.input_tokens < prior.input_tokens || current.output_tokens < prior.output_tokens {
        return current;
    }
    current.input_tokens -= prior.input_tokens;
    current.output_tokens -= prior.output_tokens;
    current.reasoning_tokens = current
        .reasoning_tokens
        .saturating_sub(prior.reasoning_tokens);
    current.cached_tokens = current.cached_tokens.saturating_sub(prior.cached_tokens);
    current.cache_write_tokens = current
        .cache_write_tokens
        .saturating_sub(prior.cache_write_tokens);
    current
}

fn external_usage(
    groups: &mut BTreeMap<(String, String), UsageGroup>,
    root: &Path,
    since: f64,
    prices: &ReportPrices,
) {
    for file in log_files(&root.join(".codex/sessions"), None) {
        if !file
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("rollout-"))
        {
            continue;
        }
        let mut model = String::new();
        let modified = was_modified(&file).unwrap_or_default();
        let sid = file.file_stem().unwrap_or_default().to_string_lossy();
        let mut previous = Total::default();
        for row in records::<Value>(&file, false) {
            let payload = &row["payload"];
            if row["type"] == "turn_context"
                && let Some(value) = payload["model"].as_str().filter(|s| !s.is_empty())
            {
                model = value.into();
            }
            if row["type"] == "event_msg"
                && payload["type"] == "token_count"
                && nonempty_object(&payload["info"])
            {
                let mut delta = payload["info"]
                    .get("total_token_usage")
                    .filter(|v| nonempty_object(v))
                    .map_or_else(
                        || Total {
                            calls: 1,
                            ..Total::default()
                        },
                        |usage| codex_delta(usage, &mut previous),
                    );
                if external_time(&row, modified) < since {
                    continue;
                }
                prices.apply(&model, &mut delta);
                groups
                    .entry(("Codex".into(), model.clone()))
                    .or_default()
                    .record(&sid, &delta);
            }
        }
    }
    for file in log_files(&root.join(".claude/projects"), Some(1)) {
        let modified = was_modified(&file).unwrap_or_default();
        let mut seen = HashSet::new();
        let sid = file.file_stem().unwrap_or_default().to_string_lossy();
        for row in records::<Value>(&file, false).filter(|row| row["type"] == "assistant") {
            let message = &row["message"];
            let id = message["id"].as_str();
            let request_id = row["requestId"].as_str();
            // Some exports omit both IDs. Deduplicate identical rows, not every
            // anonymous message in the file, without retaining conversation text.
            let anonymous = (id.is_none() && request_id.is_none())
                .then(|| session::fingerprint(&row).ok())
                .flatten();
            if !nonempty_object(&message["usage"])
                || !seen.insert((
                    id.map(str::to_owned),
                    request_id.map(str::to_owned),
                    anonymous,
                ))
                || external_time(&row, modified) < since
            {
                continue;
            }
            let mut total = from_wire(&message["usage"]);
            let model = message["model"].as_str().unwrap_or_default();
            prices.apply(model, &mut total);
            groups
                .entry(("Claude Code".into(), model.to_owned()))
                .or_default()
                .record(&sid, &total);
        }
    }
}

pub fn stats(home: &Path, cwd: &Path, all: bool, days: f64, by_model: bool) -> Result<Value> {
    ensure!(
        days.is_finite() && days >= 0.0,
        "--days must be non-negative and finite"
    );
    let since = session::now() - days * 86400.0;
    let sessions = session::list(home, if all { None } else { Some(cwd) })?;
    let mut totals = Total::default();
    let mut groups: BTreeMap<(String, String), UsageGroup> = BTreeMap::new();
    let mut count = 0;
    let mut daily = BTreeMap::<i64, Total>::new();
    let mut projects = BTreeMap::<PathBuf, Total>::new();
    for selected in sessions.iter().filter(|row| {
        row.updated >= since
            || was_modified(
                &home
                    .join("sessions")
                    .join(&row.id)
                    .join(frabhand::usage::AUXILIARY_LOG),
            )
            .is_some_and(|t| t >= since)
    }) {
        count += 1;
        let dir = home.join("sessions").join(&selected.id);
        let cfg: Value = fs::read(dir.join("config.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        for call in records::<TraceUsage>(&dir.join("trace.jsonl"), true)
            .chain(records::<TraceUsage>(
                &dir.join(frabhand::usage::AUXILIARY_LOG),
                true,
            ))
            .filter(|row| matches!(row.r#type.as_str(), Some("response" | "cache_keepalive")))
        {
            if call.time.as_f64().is_some_and(|time| time < since) {
                continue;
            }
            let total = serde_json::from_value::<Total>(call.accounting)
                .unwrap_or_else(|_| from_wire(&call.usage));
            let model = call
                .model
                .as_str()
                .or_else(|| cfg["model"].as_str())
                .unwrap_or_default();
            totals.add(&total);
            let time = call
                .time
                .as_f64()
                .filter(|n| (0.0..253402300800.0).contains(n))
                .unwrap_or(selected.updated);
            let day_start = (time as i64).div_euclid(86400).saturating_mul(86400);
            daily.entry(day_start).or_default().add(&total);
            projects
                .entry(selected.cwd.clone())
                .or_default()
                .add(&total);
            groups
                .entry(("Freehand".into(), model.into()))
                .or_default()
                .record(&selected.id, &total);
        }
    }
    if let Some(root) = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        external_usage(&mut groups, &root, since, &ReportPrices::load(home));
    }
    let mut split: BTreeMap<(String, String), UsageGroup> = BTreeMap::new();
    for ((tool, model), value) in groups {
        let group = split
            .entry((tool, if by_model { model } else { String::new() }))
            .or_default();
        group.sessions.extend(value.sessions);
        group.usage.add(&value.usage);
    }
    let groups: Vec<_> = split
        .into_iter()
        .map(|((tool, model), group)| json!({"tool":tool,"model":model,"sessions":group.sessions.len(),"usage":group.usage}))
        .collect();
    let mut result = serde_json::to_value(totals)?;
    result["sessions"] = json!(count);
    result["groups"] = json!(groups);
    result["daily"] = daily
        .into_iter()
        .map(|(start, usage)| json!({"start":start,"usage":usage}))
        .collect();
    result["projects"] = projects
        .into_iter()
        .map(|(path, usage)| json!({"path":path.to_string_lossy(),"usage":usage}))
        .collect();
    Ok(result)
}

#[cfg(test)]
mod traversal_tests {
    use super::*;

    #[test]
    fn gc_only_reclaims_ownerless_legacy_logs_even_when_session_metadata_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        for id in ["active", "trashed", "orphan"] {
            let log = home.join("trace").join(id);
            fs::create_dir_all(&log).unwrap();
            fs::write(log.join("trace.jsonl"), "data").unwrap();
        }
        fs::create_dir_all(home.join("sessions/active")).unwrap();
        fs::create_dir_all(home.join("trash/trashed")).unwrap();
        assert_eq!(collect_orphan_traces(home, true).unwrap(), 4);
        assert!(home.join("trace/orphan").exists());
        collect_trash(home, 30., false).unwrap();
        assert!(!home.join("trace/orphan").exists());
        assert!(home.join("trace/active/trace.jsonl").exists());
        assert!(home.join("trace/trashed/trace.jsonl").exists());
    }

    #[test]
    fn usage_scans_only_regular_logs_at_the_requested_depth() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join(".project");
        fs::create_dir_all(dir.join("cache")).unwrap();
        let direct = root.join("root.jsonl");
        let wanted = dir.join("project.jsonl");
        let deep = dir.join("cache/extra.jsonl");
        for file in [&direct, &wanted, &deep, &dir.join("notes.txt")] {
            fs::write(file, b"{}").unwrap();
        }
        assert_eq!(size(root), 8);
        assert_eq!(size(&direct), 2);
        assert_eq!(size(&root.join("missing")), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&dir, root.join("alias")).unwrap();
            symlink(&direct, dir.join("alias.jsonl")).unwrap();
            assert_eq!(size(&root.join("alias")), dir.as_os_str().len() as u64);
            assert_eq!(
                size(root),
                8 + (dir.as_os_str().len() + direct.as_os_str().len()) as u64
            );
        }
        let mut logs: Vec<_> = log_files(root, None).collect();
        logs.sort();
        let mut expected = [direct, wanted.clone(), deep];
        expected.sort();
        assert_eq!(logs, expected);
        assert!(log_files(root, Some(1)).eq([wanted]));
    }
}
