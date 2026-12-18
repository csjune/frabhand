//! Read Microsoft FreeHand's Python sessions as data. Only the selected frabhand profile supplies
//! the connection, project trust, prompt, tools and hooks. Nothing here starts the agent.
use crate::{
    config::{self, Config, Provider},
    context, image_blobs, models, provider,
    session::{self, Session},
    usage::Total,
};
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

pub fn source_home() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("FREEHAND_HOME").filter(|p| !p.is_empty()) {
        return Ok(dir.into());
    }
    let home = ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(|key| env::var_os(key).filter(|v| !v.is_empty()))
        .context("set FREEHAND_HOME or specify --from")?;
    Ok(PathBuf::from(home).join(".freehand"))
}

fn present(path: &Path, directory: bool) -> Result<bool> {
    let kind = match fs::symlink_metadata(path) {
        Ok(m) => m.file_type(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        if directory {
            kind.is_dir()
        } else {
            kind.is_file()
        },
        "expected a regular FreeHand entry, not a link"
    );
    Ok(true)
}

fn read(path: &Path) -> Result<Value> {
    ensure!(present(path, false)?, "missing FreeHand session file");
    serde_json::from_reader(BufReader::new(File::open(path)?)).context("invalid FreeHand JSON")
}

// An unmarked title can be an excerpt of a private first message. For old imports only the
// source metadata can vouch for it. Never fall back to a trashed namesake of a live session.
pub(crate) fn verified_import_title(info: &session::Info) -> Result<bool> {
    let Some(id) = info.id.strip_prefix("freehand-") else {
        return Ok(false);
    };
    let Some(title) = info.title.as_deref() else {
        return Ok(false);
    };
    if info.title_source.is_some()
        || info.title_set_by_user
        || !valid_id(id)
        || title.trim().is_empty()
        || !info.cwd.is_absolute()
    {
        return Ok(false);
    }
    let home = source_home()?;
    for bucket in ["sessions", "trash"] {
        let parent = home.join(bucket);
        let dir = parent.join(id);
        if !present(&parent, true)? || !present(&dir, true)? {
            continue;
        }
        let source = read(&dir.join("session.json"))?;
        return Ok(source["id"] == id
            && source["cwd"].as_str().map(Path::new) == Some(info.cwd.as_path())
            && source["title"] == title);
    }
    Ok(false)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn modified(path: &Path) -> Result<f64> {
    Ok(path
        .metadata()?
        .modified()?
        .duration_since(UNIX_EPOCH)?
        .as_secs_f64())
}

// Python writes strftime("%Y-%m-%dT%H:%M:%S%z"), including the machine's UTC offset at creation.
fn timestamp(s: &str) -> Option<f64> {
    if !s.is_ascii()
        || s.len() < 20
        || &s[4..5] != "-"
        || &s[7..8] != "-"
        || &s[10..11] != "T"
        || &s[13..14] != ":"
        || &s[16..17] != ":"
    {
        return None;
    }
    let number = |part: &str| part.parse::<u32>().ok();
    let (year, month, day) = (number(&s[..4])?, number(&s[5..7])?, number(&s[8..10])?);
    let (h, m, sec) = (
        number(&s[11..13])?,
        number(&s[14..16])?,
        number(&s[17..19])?,
    );
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let months = [
        31,
        28 + u32::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let index = month.checked_sub(1)? as usize;
    if year < 1970 || day == 0 || day > *months.get(index)? || h >= 24 || m >= 60 || sec >= 60 {
        return None;
    }
    let before = |y: u32| 365 * y + y / 4 - y / 100 + y / 400;
    let days = before(year - 1) - before(1969) + months[..index].iter().sum::<u32>() + day - 1;
    let zone = s[19..].replace(':', "");
    let offset = if zone == "Z" {
        0
    } else {
        if zone.len() != 5 {
            return None;
        }
        let sign = match &zone[..1] {
            "+" => 1,
            "-" => -1,
            _ => return None,
        };
        let (hours, minutes) = (number(&zone[1..3])?, number(&zone[3..])?);
        if hours >= 24 || minutes >= 60 {
            return None;
        }
        sign * (hours * 3600 + minutes * 60) as i32
    };
    Some(f64::from(days) * 86400.0 + f64::from(h * 3600 + m * 60) - f64::from(offset))
}

fn items(path: &Path) -> Result<Vec<Value>> {
    let mut data = read(path)?;
    if data.is_object() {
        data = data["items"].take();
    }
    let Value::Array(items) = data else {
        bail!("expected FreeHand transcript items")
    };
    ensure!(
        !items.is_empty()
            && items
                .iter()
                .all(|m| m.is_object() && (m["role"].is_string() || m["type"].is_string())),
        "empty or invalid FreeHand transcript"
    );
    Ok(items)
}

#[derive(Clone)]
pub struct Candidate {
    dir: PathBuf,
    id: String,
    pub cwd: PathBuf,
    project: Option<PathBuf>,
    pub title: Option<String>,
    pub updated: f64,
    created: Option<f64>,
    explicit_title: bool,
}

pub fn catalog(base: &Path) -> Result<Vec<Candidate>> {
    let root = base.join("sessions");
    if !present(&root, true)? {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(id) = name.to_str() else { continue };
        if !valid_id(id) {
            continue;
        }
        if let Ok(row) = Candidate::header(entry.path(), id) {
            rows.push(row);
        }
    }
    rows.sort_by(|a, b| {
        b.updated
            .total_cmp(&a.updated)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(rows)
}

pub fn select(mut rows: Vec<Candidate>, prefix: &str) -> Result<Candidate> {
    ensure!(!prefix.is_empty(), "provide a FreeHand session ID");
    rows.retain(|row| row.id.starts_with(prefix));
    if let Some(i) = rows.iter().position(|row| row.id == prefix) {
        return Ok(rows.swap_remove(i));
    }
    ensure!(rows.len() <= 1, "ambiguous FreeHand session prefix");
    rows.pop().context("no matching FreeHand session")
}

#[derive(Serialize)]
pub struct Report {
    pub id: String,
    pub model: String,
    pub origin: String,
    pub provider: Provider,
    pub items: usize,
    pub images: usize,
    pub archives: usize,
    pub incomplete_history: bool,
    pub converted: bool,
    pub snapshots_excluded: bool,
}

pub fn connection(cfg: &Config) -> String {
    reqwest::Url::parse(&cfg.api_base)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_default()
}

impl Candidate {
    fn header(dir: PathBuf, id: &str) -> Result<Self> {
        let file = dir.join("session.json");
        let header = read(&file)?;
        ensure!(header["id"] == id, "FreeHand session ID mismatch");
        let cwd = PathBuf::from(
            header["cwd"]
                .as_str()
                .context("missing project directory")?,
        );
        ensure!(cwd.is_absolute(), "expected an absolute working directory");
        let created = header["created"]
            .as_f64()
            .or_else(|| header["created"].as_str().and_then(timestamp));
        let state = dir.join(".state");
        let meta = state.join("meta.json");
        let updated = if present(&state, true)? && present(&meta, false)? {
            modified(&meta)?
        } else {
            modified(&file)?
        };
        let title = header["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().filter(|c| !c.is_control()).take(200).collect());
        Ok(Self {
            dir,
            id: id.to_owned(),
            cwd,
            created,
            updated: header["updated"].as_f64().unwrap_or(updated),
            project: header["project"].as_str().map(PathBuf::from),
            title,
            explicit_title: header["title_set_by_user"] == true,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn destination(&self) -> String {
        format!("freehand-{}", self.id)
    }

    pub fn in_project(&self, project: &Path) -> bool {
        self.cwd == project || self.project.as_deref() == Some(project)
    }

    pub fn exists(&self, home: &Path) -> bool {
        ["sessions", "trash"].iter().any(|folder| {
            home.join(folder)
                .join(self.destination())
                .symlink_metadata()
                .is_ok()
        })
    }

    fn check_destination(&self, home: &Path) -> Result<()> {
        // Resolve the nearest existing ancestor without creating a home during previews.
        let root = self
            .dir
            .parent()
            .context("missing sessions directory")?
            .canonicalize()?;
        let target = std::path::absolute(home)?;
        let anchor = target
            .ancestors()
            .find(|p| p.exists())
            .context("missing destination parent")?;
        let resolved = anchor.canonicalize()?.join(target.strip_prefix(anchor)?);
        ensure!(
            resolved.join("sessions") != root && !resolved.starts_with(&root),
            "FreeHand and frabhand must have separate session directories"
        );
        present(&home.join("sessions"), true)?;
        Ok(())
    }

    fn guard(&self) -> Result<Option<File>> {
        let state = self.dir.join(".state");
        let lock = state.join("session.lock");
        if !present(&state, true)? || !present(&lock, false)? {
            return Ok(None);
        }
        // Python uses flock(LOCK_EX) during a turn. Never create a lock or write to the source.
        let file = File::open(lock)?;
        FileExt::try_lock_shared(&file).context("FreeHand session is busy")?;
        Ok(Some(file))
    }

    fn target_config(
        &self,
        home: &Path,
        mut cfg: Config,
        source: &Value,
        provider: Provider,
    ) -> Result<Config> {
        cfg.trusted = config::document(home)?
            .get("projects")
            .and_then(|p| p.get(self.cwd.to_string_lossy().as_ref()))
            .is_some_and(|v| v == "trusted");
        if provider == cfg.provider
            && let Some(model) = source["model"].as_str()
            && !model.is_empty()
            && model.len() <= 256
            && model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:/@".contains(&b))
        {
            // A gateway can route a model name to a different host. Never allow source data to rebind it.
            let next = models::selection(home, cfg.clone(), Some(model), None)?;
            if next.provider == cfg.provider && next.api_base == cfg.api_base {
                cfg = next;
            }
        }
        if source["model"] == cfg.model
            && let Some(effort) = source["reasoning_effort"].as_str()
            && models::check_effort(home, &cfg, effort).is_ok()
        {
            cfg.reasoning_effort = Some(effort.to_owned());
        }
        models::fit_effort(home, &mut cfg);
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn import(&self, home: &Path, config: Config, dry_run: bool) -> Result<Report> {
        self.check_destination(home)?;
        ensure!(!self.exists(home), "already imported or in trash");
        ensure!(present(&self.dir, true)?, "source session unavailable");
        let _lock = self.guard()?;
        let meta_file = self.dir.join(".state/meta.json");
        let meta = if present(&meta_file, false)? {
            read(&meta_file)?
        } else {
            json!({})
        };
        ensure!(meta.is_object(), "invalid session metadata");
        ensure!(meta["status"] != "running", "FreeHand session is running");
        let source = read(&self.dir.join("config.json"))?;
        let provider: Provider = serde_json::from_value(source["provider"].clone())
            .context("unsupported FreeHand provider")?;
        let cfg = self.target_config(home, config, &source, provider)?;
        let mut current = items(&self.dir.join("transcript.json"))?;
        let converted = provider.transcript() != cfg.provider.transcript();
        let (mut archives, incomplete_history) = prior_history(&self.dir, &current, converted)?;
        if converted {
            current = convert(current, provider, cfg.provider)?;
        }
        let mut usage = Total::deserialize(&meta).context("invalid FreeHand usage counts")?;
        usage.calls = meta["model_calls"].as_u64().unwrap_or(usage.calls);
        if meta["cost_known"] == false {
            usage.unpriced_calls = usage.calls;
        }
        let mut report = Report {
            id: self.destination(),
            model: cfg.model.clone(),
            origin: connection(&cfg),
            provider: cfg.provider,
            items: current.len(),
            images: 0,
            archives: archives.len(),
            incomplete_history,
            converted,
            snapshots_excluded: self.dir.join("snapshots.json").symlink_metadata().is_ok(),
        };
        let staging = if dry_run {
            None
        } else {
            session::private_dir(home)?;
            Some(
                tempfile::Builder::new()
                    .prefix(".freehand-import-")
                    .tempdir_in(home)?,
            )
        };
        let target = staging.as_ref().map(|temp| temp.path().join(&report.id));
        for items in std::iter::once(&mut current).chain(archives.iter_mut().map(|a| &mut a.items))
        {
            report.images +=
                image_blobs::import(&self.dir, target.as_deref(), items, cfg.provider)?;
        }
        let Some(dir) = target else { return Ok(report) };
        let mut session = Session::initialize(home, dir, report.id.clone(), self.cwd.clone(), cfg)?;
        session.info.created = self
            .created
            .or_else(|| meta["t0"].as_f64())
            .unwrap_or(self.updated);
        session.info.calls = usage.calls as usize;
        session.info.tool_calls = meta["tool_calls"].as_u64().unwrap_or_default() as usize;
        session.info.usage = usage;
        session.info.pinned = meta["pinned"] == true;
        session.info.title = self.title.clone().or_else(|| {
            let first = archives
                .last()
                .map(|a| a.items.as_slice())
                .unwrap_or(&current);
            first
                .iter()
                .find(|item| context::user_start(item))
                .map(Session::turn_text)
                .and_then(|t| {
                    t.trim()
                        .lines()
                        .next()
                        .map(|s| s.chars().filter(|c| !c.is_control()).take(80).collect())
                })
        });
        session.info.title_set_by_user = self.explicit_title && self.title.is_some();
        if self.title.is_some() && !self.explicit_title {
            session.info.title_source = Some(session::TitleSource::Imported);
        }
        session.info.status = "done".into();
        session.items = current;
        while let Some(archive) = archives.pop() {
            let later = archives
                .last()
                .map(|a| a.items.as_slice())
                .unwrap_or(&session.items);
            let retained = later[..archive.kept + 1].to_vec();
            let cut = archive.items.len() - archive.kept;
            context::save_archive(&mut session, archive.items, &retained, cut, true)?;
        }
        if !matches!(
            meta["status"].as_str(),
            None | Some("idle" | "done" | "replied")
        ) {
            session.info.unfinished = true;
            session.info.status = "interrupted".into();
        }
        if session.info.calls > 0 {
            // Only aggregate usage survives. Never copy raw API traces or the Python request configuration.
            session.trace(&json!({"type":"response","purpose":"import","time":self.updated,
                "model":source["model"].as_str().unwrap_or(&report.model),"accounting":session.info.usage}))?;
        }
        session.publish_import(self.updated)?;
        Ok(report)
    }
}

fn convert(mut items: Vec<Value>, from: Provider, to: Provider) -> Result<Vec<Value>> {
    // Older transcripts also use abbreviated text messages without a type or list of parts.
    if from == Provider::OpenaiResponses {
        for item in &mut items {
            if item["role"].is_string() && item["type"].is_null() {
                item["type"] = json!("message");
            }
            if item["type"] == "message" && item["content"].is_string() {
                let kind = if item["role"] == "assistant" {
                    "output_text"
                } else {
                    "input_text"
                };
                item["content"] = json!([{"type":kind,"text":item["content"]}]);
            }
        }
    }
    let converted = provider::convert(&items, from, to)?;
    ensure!(!converted.is_empty(), "no compatible messages");
    Ok(converted)
}

fn prior_history(dir: &Path, current: &[Value], converted: bool) -> Result<(Vec<Archive>, bool)> {
    if !compacted(current) || converted {
        return Ok((Vec::new(), compacted(current)));
    }
    let mut archives = Vec::new();
    for record in compactions(dir)?.into_iter().rev() {
        let later = archives
            .last()
            .map(|a: &Archive| a.items.as_slice())
            .unwrap_or(current);
        if !compacted(later) {
            break;
        }
        let Some(archive) = record.verified(dir, later) else {
            break;
        };
        archives.push(archive);
    }
    let incomplete = archives
        .last()
        .is_none_or(|archive| compacted(&archive.items));
    Ok((archives, incomplete))
}

fn compacted(items: &[Value]) -> bool {
    items
        .first()
        .is_some_and(|item| context::text(item).starts_with(context::PREFIX))
}

#[derive(Deserialize)]
struct Compaction {
    kind: String,
    archive: PathBuf,
    old_items: usize,
    new_items: usize,
}
struct Archive {
    items: Vec<Value>,
    kept: usize,
}

fn compactions(dir: &Path) -> Result<Vec<Compaction>> {
    let log = dir.join("log");
    let file = log.join("journal.jsonl");
    if !present(&log, true)? || !present(&file, false)? || !present(&log.join("outputs"), true)? {
        return Ok(vec![]);
    }
    let mut result = vec![];
    for line in BufReader::new(File::open(file)?).lines() {
        if let Ok(record) = serde_json::from_str::<Compaction>(&line?)
            && record.kind == "compaction"
        {
            result.push(record);
        }
    }
    Ok(result)
}

impl Compaction {
    fn verified(&self, dir: &Path, later: &[Value]) -> Option<Archive> {
        // Only follow a local basename with a provably matching retained suffix. A copied journal
        // may refer to a different project or a discarded branch of an edited conversation.
        let name = self.archive.file_name()?.to_str()?;
        if !name.starts_with("compaction-") || !name.ends_with(".json") {
            return None;
        }
        let prior = items(&dir.join("log/outputs").join(name)).ok()?;
        let kept = self.new_items.checked_sub(1)?;
        let cut = prior.len().checked_sub(kept)?;
        if cut == 0
            || prior.len() != self.old_items
            || later.get(1..self.new_items)? != &prior[cut..]
        {
            return None;
        }
        Some(Archive { items: prior, kept })
    }
}
