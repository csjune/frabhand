//! Durable session state shared across front ends. Store provider-native transcripts and keep
//! filesystem operations for save, fork, rewind, and trash in one place.

use crate::config::{Config, Provider};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

mod storage;
mod timeline;
mod trace;
pub use timeline::{ReplayPrefix, ReplayWindow, read_replay_items};
pub use trace::{trace_body, verify_request, visit_trace};

pub const ACP_MCP_ENV: &str = "FREEHAND_RS_ACP_MCP";

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .with_context(|| format!("create {}", path.display()))
}

pub fn private_file(path: &Path, create_new: bool) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    if create_new {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

// Replacing a sibling temporary file keeps readers from seeing a partially written session document.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let publish = || -> std::io::Result<()> {
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let mut tmp = tempfile::Builder::new()
            .prefix(".write-")
            .suffix(".tmp")
            .tempfile_in(dir)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        Ok(())
    };
    publish().with_context(|| format!("write {}", path.display()))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

// Without provenance a title may be an excerpt of the first prompt, not a display name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    Generated,
    Imported,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Info {
    pub id: String,
    pub cwd: PathBuf,
    pub created: f64,
    pub updated: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_started: Option<f64>,
    pub status: String,
    pub calls: usize,
    #[serde(default)]
    pub tool_calls: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_context_tokens: Option<u64>,
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_set_by_user: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_source: Option<TitleSource>,
    #[serde(default)]
    pub unfinished: bool,
    #[serde(default)]
    pub usage: crate::usage::Total,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    // Even a rewind to an empty transcript is intentional, not an untouched terminal session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    rewound: bool,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub receipts: std::collections::BTreeMap<String, Receipt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) context_archives: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rejected_compaction: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    timeline: Vec<timeline::Edit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_edit: Option<EditBase>,
    // The current reply is checkpointed outside the model-editable transcript until all tools finish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_turn_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    copilot_window: Option<CopilotWindow>,
}

impl Info {
    pub fn message_time(&self) -> f64 {
        self.last_message.unwrap_or(self.updated)
    }
    fn transcript_changed(&self, items: &[Value]) -> Result<bool> {
        match &self.transcript_hash {
            Some(hash) => Ok(*hash != fingerprint(items)?),
            None => Ok(false),
        }
    }

    pub fn known_empty(&self) -> bool {
        !self.unfinished
            && self.context_archives.is_empty()
            && self.timeline.is_empty()
            && self.transcript_hash.is_some()
            && self.transcript_hash == fingerprint(&[] as &[Value]).ok()
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct CopilotWindow {
    model: String,
    connection: Option<String>,
    limit: usize,
}

// Only store presentation metadata, never request bodies, reasoning or provider errors.
#[derive(Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub seconds: u64,
    pub status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<ContextChange>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ContextChange {
    pub kind: String,
    pub step: usize,
    pub before: u64,
    pub after: u64,
    pub tokens: bool,
    #[serde(default)]
    pub image_delta: i64,
    #[serde(default)]
    pub viewed: u64,
}

impl ContextChange {
    pub fn from_event(event: &Value, step: usize) -> Option<Self> {
        let kind = match event["type"].as_str()? {
            "context_edit" => match event["when"].as_str() {
                Some("mid-turn") => "model_edit",
                Some("provider recovery") => "recovery",
                _ => "edit",
            },
            "compaction" => "compaction",
            "compaction_failed" => "failed",
            _ => return None,
        };
        let get = |token_key: &str, item_key: &str| {
            event[token_key]
                .as_u64()
                .or_else(|| event[item_key].as_u64())
                .unwrap_or_default()
        };
        Some(Self {
            kind: kind.into(),
            step,
            tokens: event["tokens_before"].is_u64() && event["estimated_tokens_after"].is_u64(),
            image_delta: event["images_after"].as_i64().unwrap_or_default()
                - event["images_before"].as_i64().unwrap_or_default(),
            viewed: event["viewed"].as_u64().unwrap_or_default(),
            before: get("tokens_before", "before"),
            after: get("estimated_tokens_after", "after"),
        })
    }
}

// A saved manual edit is visible to readers immediately, but the provider
// has not accepted it yet. Only a matching pre-edit copy may undo that edit.
#[derive(Clone, Serialize, Deserialize)]
struct EditBase {
    hash: String,
    timeline_len: usize,
    tokens_before: Option<u64>,
}

#[derive(Clone)]
pub(crate) struct TranscriptBackup {
    pub tokens_before: Option<u64>,
    pub items: Vec<Value>,
    timeline_len: usize,
}

pub struct Session {
    pub dir: PathBuf,
    pub info: Info,
    pub config: Config,
    pub items: Vec<Value>,
    pub prompt: String,
    pub acp_mcp: Option<PathBuf>,
    pub acp_mcp_names: Vec<String>,
    pub(crate) transcript_backup: Option<TranscriptBackup>,
    new_terminal: bool,
    saved: Option<storage::Stamp>,
    trace_state: std::sync::Mutex<trace::State>,
    pub(crate) terminal_started: bool,
    _lock: SessionLock,
}

#[derive(Serialize)]
struct Transcript<'a> {
    items: &'a [Value],
}

#[derive(Serialize, Deserialize)]
struct ConnectionChange {
    config: Config,
    info: Info,
    items: Vec<Value>,
    prompt: String,
}

pub struct ConversationRewind {
    items: Vec<Value>,
    archives: Vec<String>,
}

impl ConnectionChange {
    fn apply(&self, dir: &Path) -> Result<()> {
        write_json(&dir.join("config.json"), &self.config)?;
        write_atomic(&dir.join("prompt.md"), self.prompt.as_bytes())?;
        write_json(
            &dir.join("transcript.json"),
            &Transcript { items: &self.items },
        )?;
        write_json(&dir.join("session.json"), &self.info)?;
        fs::remove_file(dir.join("connection-change.json"))?;
        Ok(())
    }
}

fn image_part(provider: Provider) -> &'static str {
    match provider.transcript() {
        Provider::Anthropic => "an image block",
        Provider::OpenaiChat => "an image_url part",
        _ => "an input_image part",
    }
}

fn root(home: &Path) -> PathBuf {
    home.join("sessions")
}

// Windows cannot rename a directory containing an open file. Serialize opening a session
// with the short handoff from its lock file to the directory rename, not with the turn itself.
#[cfg(windows)]
fn move_guard(dir: &Path) -> Result<File> {
    let home = dir
        .parent()
        .and_then(Path::parent)
        .context("missing session home")?;
    let guard = private_file(&home.join(".session-move.lock"), false)?;
    FileExt::lock_exclusive(&guard)?;
    Ok(guard)
}

pub struct SessionLock(File);

impl Drop for SessionLock {
    fn drop(&mut self) {
        // A subprocess between fork and exec may briefly own another copy of this descriptor.
        let _ = FileExt::unlock(&self.0);
    }
}

pub fn move_locked(dir: &Path, destination: &Path, lock: SessionLock) -> Result<()> {
    #[cfg(windows)]
    let _guard = move_guard(dir)?;
    #[cfg(windows)]
    drop(lock);
    fs::rename(dir, destination)?;
    #[cfg(not(windows))]
    drop(lock);
    Ok(())
}

pub fn lock(dir: &Path) -> Result<SessionLock> {
    #[cfg(windows)]
    let _guard = move_guard(dir)?;
    let file = private_file(&dir.join("session.lock"), false)?;
    FileExt::try_lock_exclusive(&file).context(SessionBusy)?;
    Ok(SessionLock(file))
}

pub fn list(home: &Path, cwd: Option<&Path>) -> Result<Vec<Info>> {
    list_directory(&root(home), cwd)
}

// Keep the management list and explicit IDs complete, even for untouched sessions.
// An empty transcript has a stable digest, so normal pickers need no transcript reads.
pub fn resumable(home: &Path, cwd: Option<&Path>) -> Result<Vec<Info>> {
    let empty = fingerprint(&[] as &[Value])?;
    let mut rows = list(home, cwd)?;
    rows.retain(|info| {
        if info.unfinished
            || info.calls > 0
            || info.title_set_by_user
            || info.pinned
            || info.rewound
            || !info.context_archives.is_empty()
            || !info.timeline.is_empty()
        {
            return true;
        }
        let dir = root(home).join(&info.id);
        let has_items = match &info.transcript_hash {
            Some(hash) => hash != &empty,
            None if info.status == "idle" => read_items(&dir).is_ok_and(|items| !items.is_empty()),
            None => true,
        };
        // Legacy sessions may have only the old browser recovery file after a full rewind.
        has_items || dir.join("conversation-before-rewind.json").is_file()
    });
    Ok(rows)
}

pub fn read_config(home: &Path, selected: &Info) -> Result<Config> {
    let path = root(home).join(&selected.id).join("config.json");
    let mut config: Config = serde_json::from_slice(&fs::read(path)?)?;
    config.upgrade_key();
    // Ignore the retired subscription alias in memory only. Never rewrite a session just for opening it.
    if config.reasoning_effort.as_deref() == Some("persistent")
        && (config.auth == crate::config::Auth::Chatgpt
            || crate::auth::Store::signs_with_plan_at(home, &config))
    {
        config.reasoning_effort = None;
        crate::models::fit_effort(home, &mut config);
    }
    config.validate()?;
    Ok(config)
}

pub fn trash_list(home: &Path) -> Result<Vec<Info>> {
    list_directory(&home.join("trash"), None)
}

fn list_directory(root: &Path, cwd: Option<&Path>) -> Result<Vec<Info>> {
    let mut infos = matching_directory(root, cwd, "")?;
    infos.sort_by(|a, b| b.message_time().total_cmp(&a.message_time()));
    Ok(infos)
}

fn matching_directory(root: &Path, cwd: Option<&Path>, prefix: &str) -> Result<Vec<Info>> {
    let dirs = match fs::read_dir(root) {
        Ok(dirs) => dirs,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut infos = Vec::new();
    for entry in dirs {
        let entry = entry?;
        // Filter directory names before opening metadata. Never turn a caller's prefix into a path.
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(prefix) || !entry.file_type()?.is_dir() {
            continue;
        }
        if let Ok(bytes) = fs::read(entry.path().join("session.json"))
            && let Ok(info) = serde_json::from_slice::<Info>(&bytes)
            && name == info.id
            && cwd.is_none_or(|cwd| crate::platform::paths_match(cwd, &info.cwd))
        {
            if name == prefix {
                return Ok(vec![info]);
            }
            infos.push(info);
        }
    }
    Ok(infos)
}

#[derive(Debug)]
pub struct SessionBusy;

impl std::fmt::Display for SessionBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another process is using this session")
    }
}

#[derive(Debug)]
pub struct SessionLookupError(String, pub &'static str);

impl std::fmt::Display for SessionLookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SessionLookupError {}

pub fn find(home: &Path, cwd: &Path, id: Option<&str>) -> Result<Info> {
    if let Some(id) = id {
        // Generated IDs can be checked directly without enumerating every session. For all other
        // strings, preserve prefix lookup and never interpret arbitrary user input as a path.
        if let Some((time, key)) = id.split_once('-')
            && !time.is_empty()
            && time.bytes().all(|b| b.is_ascii_digit())
            && key.len() == 32
            && key.bytes().all(|b| b.is_ascii_hexdigit())
        {
            let dir = root(home).join(id);
            if dir.symlink_metadata().is_ok_and(|m| m.is_dir())
                && let Ok(data) = fs::read(dir.join("session.json"))
                && let Ok(info) = serde_json::from_slice::<Info>(&data)
                && info.id == id
            {
                return Ok(info);
            }
        }
        let mut matches = matching_directory(&root(home), None, id)?.into_iter();
        let first = matches.next().ok_or_else(|| {
            SessionLookupError(
                format!("no Rust session matches {id:?}"),
                "session_not_found",
            )
        })?;
        if matches.next().is_some() {
            return Err(SessionLookupError(
                format!("more than one session matches {id:?}"),
                "session_not_unique",
            )
            .into());
        }
        return Ok(first);
    }
    resumable(home, Some(cwd))?
        .into_iter()
        .next()
        .context("no Rust sessions in this working directory yet")
}

impl Session {
    /// A process replacement continues the same terminal, not a second open/close hook pair.
    pub fn continue_terminal(&mut self, fresh: bool) {
        self.new_terminal = fresh;
        self.terminal_started = true;
    }

    pub fn is_new_terminal(&self) -> bool {
        self.new_terminal
    }

    pub async fn start_terminal(&mut self) {
        if !self.terminal_started {
            self.terminal_started = true;
            crate::hooks::run(self, "on_session_start", Value::Null).await;
        }
    }

    pub async fn end_terminal(&mut self) {
        if self.terminal_started {
            self.terminal_started = false;
            crate::hooks::run(self, "on_session_end", Value::Null).await;
        }
    }

    pub fn create(home: &Path, cwd: PathBuf, config: Config) -> Result<Self> {
        let id = format!("{}-{}", now() as u64, Uuid::new_v4().simple());
        Self::initialize(home, root(home).join(&id), id, cwd, config)
    }

    pub fn create_terminal(home: &Path, cwd: PathBuf, config: Config) -> Result<Self> {
        let mut session = Self::create(home, cwd, config)?;
        session.new_terminal = true;
        Ok(session)
    }

    // Imports use an unpublished directory; embedded paths must refer to the final location.
    pub(crate) fn initialize(
        home: &Path,
        dir: PathBuf,
        id: String,
        cwd: PathBuf,
        mut config: Config,
    ) -> Result<Self> {
        crate::models::apply_catalog(home, &mut config);
        private_dir(&dir)?;
        let lock = lock(&dir)?;
        let prompt = include_str!("../FreeHand/src/freehand/prompt.md")
            .replacen("Tool: bash.", &format!("Tool: {}.", crate::shell::TOOL), 1)
            .replace(
                "{transcript_path}",
                &root(home)
                    .join(&id)
                    .join("transcript.json")
                    .display()
                    .to_string(),
            )
            .replace("{image_part}", image_part(config.provider));
        let info = Info {
            id,
            cwd,
            created: now(),
            updated: now(),
            last_message: None,
            turn_started: None,
            status: "idle".into(),
            calls: 0,
            tool_calls: 0,
            last_context_tokens: None,
            title: None,
            title_set_by_user: false,
            title_source: None,
            unfinished: false,
            usage: crate::usage::Total::default(),
            pinned: false,
            archived: false,
            rewound: false,
            receipts: Default::default(),
            context_archives: Vec::new(),
            rejected_compaction: None,
            timeline: Vec::new(),
            transcript_hash: None,
            pending_edit: None,
            tool_turn_start: None,
            copilot_window: None,
        };
        write_json(&dir.join("config.json"), &config)?;
        write_atomic(&dir.join("prompt.md"), prompt.as_bytes())?;
        let mut session = Self {
            dir,
            info,
            config,
            items: vec![],
            prompt,
            acp_mcp: None,
            acp_mcp_names: Vec::new(),
            transcript_backup: None,
            new_terminal: false,
            saved: None,
            trace_state: Default::default(),
            terminal_started: false,
            _lock: lock,
        };
        session.save()?;
        Ok(session)
    }

    pub fn open(home: &Path, selected: Info) -> Result<Self> {
        let dir = root(home).join(&selected.id);
        let lock = lock(&dir)?;
        match fs::read(dir.join("connection-change.json")) {
            Ok(data) => {
                let change: ConnectionChange = serde_json::from_slice(&data)?;
                change.apply(&dir)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        // A killed one-shot switch is not authorization to route later conversations to the new address.
        Self::rollback_pending(&dir)?;
        let metadata = fs::read(dir.join("session.json"))?;
        let mut info: Info = serde_json::from_slice(&metadata)?;
        let mut config = read_config(home, &selected)?;
        crate::models::apply_catalog(home, &mut config);
        let prompt = fs::read_to_string(dir.join("prompt.md"))?;
        let bytes = fs::read(dir.join("transcript.json"))?;
        let mut items = match parse_items(&bytes) {
            Ok(items) => items,
            Err(error) => {
                let good = last_good(&dir, info.transcript_hash.as_deref()).map_err(|_| error)?;
                recover_invalid(&dir, &bytes, &good)?;
                good
            }
        };
        let mut edited = info.transcript_changed(&items)?;
        let mut pending = Vec::new();
        if info.tool_turn_start.is_some() {
            let tail = parse_items(&fs::read(dir.join("pending-tools.json"))?)?;
            anyhow::ensure!(!tail.is_empty(), "empty tool checkpoint");
            // A crash can land between the transcript and metadata renames. A final edit
            // may also have shifted the start of the reply since the previous checkpoint.
            if edited && let Some(start) = items.windows(tail.len()).rposition(|part| part == tail)
            {
                pending = items.split_off(start);
                edited = info.transcript_changed(&items)?;
            } else {
                pending = tail;
            }
        }
        let transcript_backup = if edited {
            last_good(&dir, info.transcript_hash.as_deref())
                .ok()
                .map(|items| TranscriptBackup {
                    items,
                    timeline_len: info.timeline.len(),
                    tokens_before: info.last_context_tokens,
                })
        } else if let Some(base) = &info.pending_edit {
            base.load(&dir).ok().map(|items| TranscriptBackup {
                items,
                timeline_len: base.timeline_len,
                tokens_before: base.tokens_before,
            })
        } else {
            None
        };
        if edited || transcript_backup.is_none() {
            info.pending_edit = None;
        }
        let normalized = edited
            && crate::context::pairs::normalize(
                config.provider,
                transcript_backup.as_ref().map_or(&[], |old| &old.items),
                &mut items,
            );
        let mut session = Self {
            dir,
            info,
            config,
            items,
            prompt,
            acp_mcp: None,
            acp_mcp_names: Vec::new(),
            transcript_backup,
            new_terminal: false,
            saved: None,
            trace_state: Default::default(),
            terminal_started: false,
            _lock: lock,
        };
        if edited {
            session.info.last_context_tokens = None;
            if let Some(old) = &session.transcript_backup {
                match session.record_edit(&old.items, &session.items) {
                    Ok(Some(edit)) => session.info.timeline.push(edit),
                    Ok(None) => (),
                    Err(error) => {
                        recover_invalid(&session.dir, &bytes, &old.items)?;
                        return Err(
                            error.context("Could not record edit; previous conversation restored")
                        );
                    }
                }
            }
            if normalized && pending.is_empty() {
                write_json(
                    &session.dir.join("transcript.json"),
                    &Transcript {
                        items: &session.items,
                    },
                )?;
            }
        }
        // The session owner already holds the lock. Do not re-save the transcript or change
        // the resume ordering just to add provenance to an old import.
        if session.info.id == selected.id
            && crate::freehand::verified_import_title(&session.info).unwrap_or(false)
        {
            let path = session.dir.join("session.json");
            let mut metadata: Value = serde_json::from_slice(&metadata)?;
            metadata["title_source"] = json!(TitleSource::Imported);
            write_json(&path, &metadata)?;
            session.info.title_source = Some(TitleSource::Imported);
        }
        if !pending.is_empty() {
            if let Some(backup) = &mut session.transcript_backup {
                backup.items.extend_from_slice(&pending);
            }
            session.items.extend(pending);
            session.save_at(session.info.updated, 0)?;
        }
        trace::upgrade_on_open(&session.dir);
        Ok(session)
    }

    pub(crate) fn record_copilot_window(&mut self, limit: usize) {
        self.info.copilot_window = Some(CopilotWindow {
            model: self.config.model.clone(),
            connection: self.config.connection_id.clone(),
            limit,
        });
    }

    pub fn context_window(&self) -> Option<usize> {
        // Keep the configured ceiling independent so a later SDK measurement can increase.
        let cfg = &self.config;
        if let Some(sample) = self.info.copilot_window.as_ref().filter(|sample| {
            cfg.provider == Provider::Copilot
                && cfg.model == sample.model
                && cfg.connection_id == sample.connection
                && sample.limit > 0
        }) {
            return Some(
                cfg.context_window
                    .filter(|n| *n > 0)
                    .unwrap_or(usize::MAX)
                    .min(sample.limit),
            );
        }
        cfg.context_window
    }

    pub(crate) fn publish_import(mut self, updated: f64) -> Result<Info> {
        self.save_at(updated, 0)?;
        let home = self.home();
        private_dir(&root(home))?;
        let target = root(home).join(&self.info.id);
        if target.try_exists()? || home.join("trash").join(&self.info.id).try_exists()? {
            bail!("session already exists or is in trash");
        }
        move_locked(&self.dir, &target, self._lock)?;
        Ok(self.info)
    }

    /// Only explicit picker or /model choices become defaults, never startup overrides.
    pub fn switch_choice(&mut self, config: Config, model: bool, effort: bool) -> Result<()> {
        self.switch_config(config)?;
        if !model && !effort {
            return Ok(());
        }
        crate::connections::remember_choice(self.home(), &self.config, model, effort)
            .context("selection changed for this session, but could not save the default")
    }

    pub fn begin_switch(&mut self, config: Config) -> Result<()> {
        // Keep the complete original: converting a conversation between provider formats can be lossy.
        let previous = ConnectionChange {
            config: read_config(self.home(), &self.info)?,
            info: self.info.clone(),
            items: self.items.clone(),
            prompt: self.prompt.clone(),
        };
        write_json(&self.dir.join("pending-switch.json"), &previous)?;
        self.switch_config(config)
    }

    fn rollback_pending(dir: &Path) -> Result<()> {
        let path = dir.join("pending-switch.json");
        match fs::read(&path) {
            Ok(bytes) => {
                let mut change: ConnectionChange = serde_json::from_slice(&bytes)?;
                // Undo the route and transcript, not work already billed or logged. The same
                // journal is replayed after a crash, so use absolute counters, never deltas.
                let latest: Info = serde_json::from_slice(&fs::read(dir.join("session.json"))?)?;
                anyhow::ensure!(
                    latest.id == change.info.id,
                    "switch journal session mismatch"
                );
                change.info.calls = change.info.calls.max(latest.calls);
                change.info.tool_calls = change.info.tool_calls.max(latest.tool_calls);
                if latest.usage.calls > change.info.usage.calls {
                    change.info.usage = latest.usage;
                    change.info.updated = change.info.updated.max(latest.updated);
                }
                write_json(&dir.join("connection-change.json"), &change)?;
                change.apply(dir)?;
                fs::remove_file(path)?;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    pub fn finish_switch(&self, success: bool) -> Result<()> {
        if success {
            fs::remove_file(self.dir.join("pending-switch.json"))?;
        } else {
            Self::rollback_pending(&self.dir)?;
        }
        Ok(())
    }

    pub fn switch_config(&mut self, mut config: Config) -> Result<()> {
        config.validate()?;
        crate::models::apply_catalog(self.home(), &mut config);
        if config.provider.transcript() == self.config.provider.transcript() {
            write_json(&self.dir.join("config.json"), &config)?;
            self.config = config;
            return Ok(());
        }
        crate::image_blobs::capture(self)?;
        let items = crate::provider::convert(&self.items, self.config.provider, config.provider)?;
        let prompt = self.prompt.replace(
            image_part(self.config.provider),
            image_part(config.provider),
        );
        let mut info = self.info.clone();
        // Changing provider can split or merge tool items, invalidating offsets in the old transcript.
        if !info.timeline.is_empty() {
            let new = crate::context::history(&self.dir, &info, items.clone())?;
            info.timeline = timeline::Edit::record(&self.dir, &self.replay_items()?, &new)?
                .into_iter()
                .collect();
        }
        info.last_message.get_or_insert(info.updated);
        info.updated = now();
        info.pending_edit = None;
        info.last_context_tokens = None;
        info.transcript_hash = Some(fingerprint(&items)?);
        let change = ConnectionChange {
            config,
            info,
            items,
            prompt,
        };
        // Keep the converted state available if the process exits between file replacements.
        write_json(&self.dir.join("connection-change.json"), &change)?;
        change.apply(&self.dir)?;
        self.saved = None;
        self.config = change.config;
        self.info = change.info;
        self.items = change.items;
        self.prompt = change.prompt;
        self.transcript_backup = None;
        Ok(())
    }

    // Shell notes may precede the first question, and calls survive a full conversation rewind.
    pub fn awaiting_first_question(&self) -> bool {
        self.info.context_archives.is_empty() && !self.items.iter().any(crate::context::user_start)
    }

    pub fn rewind_points(&self) -> Result<Vec<Value>> {
        let history = self.history_items()?;
        let archived = history
            .iter()
            .filter(|item| crate::context::user_start(item))
            .count()
            .saturating_sub(
                self.items
                    .iter()
                    .filter(|item| crate::context::user_start(item))
                    .count(),
            );
        Ok(history.iter().filter(|item| crate::context::user_start(item)).enumerate()
            .map(|(turn, item)| json!({"turn":turn,"archived":turn < archived,
                "text":crate::instructions::user_text(&crate::context::text(item)).chars().take(240).collect::<String>()}))
            .collect())
    }

    pub fn turn_item(&self, turn: usize) -> Result<Value> {
        let mut item = self
            .history_items()?
            .into_iter()
            .filter(crate::context::user_start)
            .nth(turn)
            .context("choose a conversation turn")?;
        crate::image_blobs::expand(&self.dir, std::slice::from_mut(&mut item));
        Ok(item)
    }

    pub fn turn_text(item: &Value) -> String {
        crate::instructions::user_text(&crate::context::text(item)).to_owned()
    }

    pub fn plan_rewind(&self, turn: usize) -> Result<ConversationRewind> {
        let (items, archives) = crate::context::rewind_prefix(self, turn)?;
        Ok(ConversationRewind { items, archives })
    }

    pub fn rewind_conversation(&mut self, plan: ConversationRewind) -> Result<()> {
        if !self.info.timeline.is_empty() {
            let mut retained = self.info.clone();
            retained.context_archives.clone_from(&plan.archives);
            let len = crate::context::history(&self.dir, &retained, plan.items.clone())?.len();
            self.info.timeline = timeline::prefix(&self.dir, &self.info, len, None)?;
        }
        self.transcript_backup = None;
        self.info.last_context_tokens = None;
        self.items = plan.items;
        self.info.context_archives = plan.archives;
        self.info.rewound = true;
        self.info.unfinished = false;
        self.info.status = "idle".into();
        self.save()
    }

    /// Borrow the live transcript when no archive needs to be spliced in.
    pub fn replay_items(&self) -> Result<std::borrow::Cow<'_, [Value]>> {
        use crate::context;
        if self.info.timeline.is_empty()
            && self.info.context_archives.is_empty()
            && !self.items.iter().any(context::is_summary)
        {
            Ok(std::borrow::Cow::Borrowed(&self.items))
        } else {
            Ok(std::borrow::Cow::Owned(timeline::replay(
                &self.dir,
                &self.info.timeline,
                self.history_items()?,
            )?))
        }
    }

    // The last item normally includes a unique status note. Only walk the visible history
    // when that anchor collides, e.g. repeated identical exchanges with status notes off.
    pub(crate) fn record_receipt(&mut self, receipt: Receipt) -> Result<()> {
        let mut key = receipt_key(&self.items)?;
        if self.info.receipts.contains_key(&key) {
            let history = self.replay_items()?;
            let turn = history
                .iter()
                .filter(|item| crate::context::user_start(item))
                .count();
            key = format!("{key}:{turn}");
        }
        self.info.receipts.insert(key, receipt);
        Ok(())
    }

    pub fn history_items(&self) -> Result<Vec<Value>> {
        crate::context::history(&self.dir, &self.info, self.items.clone())
    }

    pub fn set_generated_title(&mut self, title: &str) -> Result<()> {
        if self.info.title_set_by_user || self.info.title_source.is_some() {
            return Ok(());
        }
        let title: String = title.chars().filter(|c| !c.is_control()).take(80).collect();
        let title = title.trim();
        if title.is_empty() {
            return Ok(());
        }
        // A late answer must not rewrite the transcript or reorder the session list.
        let mut info = self.info.clone();
        info.title = Some(title.to_owned());
        info.title_source = Some(TitleSource::Generated);
        write_json(&self.dir.join("session.json"), &info)?;
        self.info = info;
        Ok(())
    }

    pub fn rename(&mut self, title: &str) -> Result<()> {
        let title = title.trim();
        anyhow::ensure!(!title.is_empty(), "session title must not be empty");
        self.info.title = Some(title.chars().take(100).collect());
        self.info.title_set_by_user = true;
        self.info.title_source = None;
        self.save()
    }

    pub fn home(&self) -> &Path {
        self.dir
            .parent()
            .and_then(Path::parent)
            .expect("session path belongs to a Freehand home")
    }

    pub fn fork_at(&self, len: usize) -> Result<Self> {
        let items = self
            .items
            .get(..len)
            .context("invalid fork point")?
            .to_vec();
        let archives = &self.info.context_archives;
        anyhow::ensure!(
            !items.is_empty() || !archives.is_empty(),
            "Nothing to fork yet: send a message first."
        );
        let mut copy = Self::create(self.home(), self.info.cwd.clone(), self.config.clone())?;
        let result = (|| -> Result<()> {
            copy.info.unfinished = self.info.unfinished && len == self.items.len();
            copy.items = items;
            copy.info.receipts.clone_from(&self.info.receipts);
            copy.info.title = self
                .info
                .title
                .as_ref()
                .map(|title| format!("{title} (branch)"));
            copy.info.title_set_by_user = self.info.title_set_by_user;
            copy.info.title_source = self.info.title_source;
            if !archives.is_empty() {
                private_dir(&copy.dir.join("context-archives"))?;
                for id in archives {
                    let source = crate::context::archive_file(&self.dir, id)?;
                    let destination = crate::context::archive_file(&copy.dir, id)?;
                    write_atomic(&destination, &fs::read(source)?)?;
                }
                copy.info.context_archives.clone_from(archives);
            }
            if !self.info.timeline.is_empty() {
                let len = copy.history_items()?.len();
                copy.info.timeline = timeline::prefix(&self.dir, &self.info, len, Some(&copy.dir))?;
            }
            crate::image_blobs::copy(&self.dir, &copy)?;
            copy.info.status = "idle".into();
            // Only a full branch can inherit a pending edit. A partial branch
            // must never recover the discarded suffix of the parent transcript.
            if len == self.items.len() {
                copy.transcript_backup.clone_from(&self.transcript_backup);
            }
            copy.save()?;
            if copy.transcript_backup.is_none()
                && let Some(hash) = self.info.transcript_hash.as_deref()
                && let Ok(accepted) = last_good(&self.dir, Some(hash))
                && accepted.get(..len) == Some(&copy.items)
            {
                copy.accept_items()?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let dir = copy.dir.clone();
            drop(copy);
            let _ = fs::remove_dir_all(dir);
            return Err(error);
        }
        Ok(copy)
    }

    // Only a normal terminal exit/switch can discard a session it created. Never do this
    // in Drop: imports, forks, resumed sessions and errors must survive.
    pub fn close_terminal(self) -> bool {
        let info = &self.info;
        if !self.new_terminal
            || !self.items.is_empty()
            || self.transcript_backup.is_some()
            || info.status != "idle"
            || info.calls != 0
            || info.tool_calls != 0
            || info.title.is_some()
            || info.pinned
            || info.rewound
            || info.archived
            || info.unfinished
            || !info.receipts.is_empty()
            || !info.context_archives.is_empty()
            || !info.timeline.is_empty()
        {
            return false;
        }
        if !self.untouched_on_disk().unwrap_or(false) {
            return false;
        }
        self.trash().is_ok()
    }

    fn untouched_on_disk(&self) -> Result<bool> {
        // Check under the session lock. Preserve unexpected files, including drafts and
        // recovery data, and never move a transcript edited outside the terminal.
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file()
                || !matches!(
                    entry.file_name().to_str(),
                    Some(
                        "session.lock"
                            | "session.json"
                            | "config.json"
                            | "prompt.md"
                            | "transcript.json"
                    )
                )
            {
                return Ok(false);
            }
        }
        let unchanged = |name: &str, expected: Vec<u8>| -> Result<bool> {
            let path = self.dir.join(name);
            Ok(fs::metadata(&path)?.len() == expected.len() as u64 && fs::read(path)? == expected)
        };
        Ok(!self.home().join("trash").join(&self.info.id).try_exists()?
            && unchanged("session.json", serde_json::to_vec_pretty(&self.info)?)?
            && unchanged(
                "transcript.json",
                serde_json::to_vec_pretty(&Transcript { items: &[] })?,
            )?)
    }

    pub fn trash(self) -> Result<()> {
        let trash = self.home().join("trash");
        private_dir(&trash)?;
        write_atomic(&self.dir.join(".trashed-at"), b"")?;
        move_locked(&self.dir, &trash.join(&self.info.id), self._lock)
    }
}

pub fn restore_trashed(home: &Path, id: &str) -> Result<()> {
    let info = trash_list(home)?
        .into_iter()
        .find(|row| row.id == id)
        .context("no matching trashed Rust session")?;
    let former = home.join("trash").join(&info.id);
    let lock = lock(&former)?;
    let target = root(home);
    private_dir(&target)?;
    anyhow::ensure!(
        !target.join(id).exists(),
        "there is already a Rust session with this ID"
    );
    move_locked(&former, &target.join(id), lock)
}

pub fn receipt_key(items: &[Value]) -> Result<String> {
    let user = items
        .iter()
        .rev()
        .find(|item| crate::context::user_start(item));
    fingerprint(&(user, items.last()))
}

pub fn fingerprint<T: Serialize + ?Sized>(body: &T) -> Result<String> {
    Ok(fingerprint_with_size(body)?.0)
}

// Measure the full request during hashing instead of allocating a second serialized copy.
#[derive(Default)]
struct MeasuredHash(Sha256, usize);
impl Write for MeasuredHash {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        self.1 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn fingerprint_with_size<T: Serialize + ?Sized>(body: &T) -> Result<(String, usize)> {
    let mut writer = BufWriter::new(MeasuredHash::default());
    serde_json::to_writer(&mut writer, body)?;
    let MeasuredHash(hash, size) = writer.into_inner().map_err(|err| err.into_error())?;
    Ok((data_encoding::HEXLOWER.encode(&hash.finalize()), size))
}

pub fn purge_trashed(home: &Path, id: &str) -> Result<()> {
    let entry = trash_list(home)?
        .into_iter()
        .find(|row| row.id == id)
        .context("no matching Rust trash entry")?;
    let root = home.join("trash");
    let source = root.join(entry.id);
    let lock = lock(&source)?;
    let deleting = root.join(format!(".purge-{}", Uuid::new_v4().simple()));
    move_locked(&source, &deleting, lock)?;
    fs::remove_dir_all(deleting)?;
    Ok(())
}

fn recover_invalid(dir: &Path, bytes: &[u8], previous: &[Value]) -> Result<()> {
    let path = dir.join("transcript.json");
    let invalid = dir.join(format!(
        "transcript.invalid-{}.json",
        Uuid::new_v4().simple()
    ));
    write_atomic(&invalid, bytes)?;
    anyhow::ensure!(
        fs::read(&path)? == bytes,
        "transcript changed during recovery"
    );
    write_json(&path, &Transcript { items: previous })
}

// Both the session owner and read-only history readers must reject a stale
// snapshot after a trim or rewind, even if it is otherwise valid JSON.
fn last_good(dir: &Path, expected: Option<&str>) -> Result<Vec<Value>> {
    let items = parse_items(&fs::read(dir.join("transcript.last_good.json"))?)?;
    if let Some(hash) = expected {
        anyhow::ensure!(hash == fingerprint(&items)?, "stale transcript backup");
    }
    Ok(items)
}

pub fn read_items(dir: &Path) -> Result<Vec<Value>> {
    parse_items(&fs::read(dir.join("transcript.json"))?)
}

fn parse_items(bytes: &[u8]) -> Result<Vec<Value>> {
    let mut data: Value =
        serde_json::from_slice(bytes).context("invalid Rust session transcript")?;
    if data.is_object() {
        data = data["items"].take();
    }
    let Value::Array(items) = data else {
        bail!("invalid Rust session transcript: expected a list of items");
    };
    anyhow::ensure!(
        items.iter().all(Value::is_object),
        "transcript items must be JSON objects"
    );
    Ok(items)
}

#[test]
fn tool_checkpoints_recover_once_even_if_the_final_transcript_was_already_written() {
    for published in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
        let mut s = Session::create(home.path(), home.path().to_owned(), cfg).unwrap();
        let call = |id| json!({"type":"function_call","call_id":id});
        s.items = vec![
            json!({"role":"user","content":"start"}),
            call("a"),
            call("b"),
            crate::provider::tool_result(s.config.provider, "a", "done"),
        ];
        s.checkpoint_tools(3).unwrap();
        assert_eq!(read_items(&s.dir).unwrap(), s.items[..1]);
        if published {
            s.items.remove(0); // A final mid-turn edit shortened the prefix.
            s.items.push(crate::provider::tool_result(
                s.config.provider,
                "b",
                "also done",
            ));
            write_json(
                &s.dir.join("transcript.json"),
                &Transcript { items: &s.items },
            )
            .unwrap();
        }
        let expected = s.items.clone();
        let info = s.info.clone();
        drop(s);
        let s = Session::open(home.path(), info).unwrap();
        assert_eq!(s.items, expected);
        assert_eq!(read_items(&s.dir).unwrap(), expected);
        assert!(!s.dir.join("pending-tools.json").exists());
        let info = s.info.clone();
        drop(s);
        assert_eq!(Session::open(home.path(), info).unwrap().items, expected);
    }
}

#[test]
fn mid_turn_estimates_exclude_protected_calls_and_rollback_restores_the_whole_turn() {
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut s = Session::create(home.path(), home.path().to_owned(), cfg).unwrap();
    let user = json!({"role":"user","content":"x".repeat(300)});
    let call = json!({"type":"function_call","call_id":"live","arguments":"x".repeat(3000)});
    let original = vec![user, call.clone()];
    s.items = original.clone();
    s.checkpoint_tools(1).unwrap();
    let short = [json!({"role":"user","content":"short"})];
    write_json(&s.dir.join("transcript.json"), &short).unwrap();
    let measure = |before: &[Value], after: &[Value]| {
        crate::context::edit::event("mid-turn", Some(90000), before, after)
    };
    assert_eq!(
        s.reload_with(measure).unwrap().unwrap(),
        measure(&original[..1], &short)
    );
    assert_eq!(s.items[1], call);
    s.revert_edit();
    assert_eq!(s.items, original);
}

#[test]
fn repeated_identical_turns_keep_distinct_receipts_after_reopening() {
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut session = Session::create(home.path(), home.path().into(), cfg).unwrap();
    for seconds in 1..=3 {
        session.items.extend([
            json!({"role":"user","content":"same"}),
            json!({"role":"assistant","content":"reply"}),
        ]);
        session
            .record_receipt(Receipt {
                seconds,
                status: "done".into(),
                changes: vec![],
            })
            .unwrap();
    }
    session.save().unwrap();
    let info = session.info.clone();
    drop(session);
    let session = Session::open(home.path(), info).unwrap();
    let key = receipt_key(&session.items).unwrap();
    assert_eq!(session.info.receipts.len(), 3);
    assert_eq!(session.info.receipts[&key].seconds, 1);
    assert_eq!(session.info.receipts[&format!("{key}:2")].seconds, 2);
    assert_eq!(session.info.receipts[&format!("{key}:3")].seconds, 3);
}

#[test]
fn changing_the_working_set_drops_stale_context_measurements() {
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut s = Session::create(home.path(), home.path().into(), cfg).unwrap();
    s.items = vec![
        json!({"role":"user","content":"one"}),
        json!({"role":"assistant","content":"answer"}),
        json!({"role":"user","content":"two"}),
        json!({"role":"assistant","content":"answer"}),
    ];
    s.info.last_context_tokens = Some(1234);
    s.save().unwrap();
    let archive = crate::context::trim(&mut s, 1).unwrap();
    assert_eq!(s.info.last_context_tokens, None);
    s.info.last_context_tokens = Some(789);
    crate::context::restore(&mut s, archive["archive"].as_str().unwrap()).unwrap();
    assert_eq!(s.info.last_context_tokens, None);
    s.info.last_context_tokens = Some(9876);
    s.rewind_conversation(s.plan_rewind(1).unwrap()).unwrap();
    assert_eq!(s.items.len(), 2);
    assert_eq!(s.info.last_context_tokens, None);
    s.info.last_context_tokens = Some(456);
    write_json(&s.dir.join("transcript.json"), &&s.items[..1]).unwrap();
    s.reload_items().unwrap();
    assert_eq!(s.info.last_context_tokens, None);
}

#[test]
fn image_append_after_tool_results_preserves_original_replay_and_rollback() {
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut s = Session::create(home.path(), home.path().into(), cfg).unwrap();
    let user = json!({"role":"user","content":"first"});
    let picture =
        json!({"role":"user","content":[{"type":"input_image","image_url":"file:///missing"}]});
    let thought = json!({"type":"reasoning","id":"one"});
    let call = json!({"type":"function_call","call_id":"active"});
    let result = json!({"type":"function_call_output","call_id":"active","output":"ok"});
    s.items = vec![user.clone(), thought.clone(), call.clone()];
    s.checkpoint_tools(2).unwrap();
    write_json(
        &s.dir.join("transcript.json"),
        &[user.clone(), picture.clone()],
    )
    .unwrap();
    let count = s
        .reload_with(crate::context::edit::appended_images)
        .unwrap()
        .unwrap();
    s.items.push(result.clone());
    s.transcript_backup
        .as_mut()
        .unwrap()
        .items
        .push(result.clone());
    s.finish_image_edits(count, 3).unwrap();
    assert_eq!(
        s.items,
        [
            user.clone(),
            thought.clone(),
            call.clone(),
            result.clone(),
            picture
        ]
    );
    let original = vec![user, thought, call, result];
    assert_eq!(s.replay_items().unwrap(), original);
    s.revert_edit();
    assert_eq!(s.items, original);
}

#[test]
fn rename_and_status_do_not_reorder_conversations() {
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut session = Session::create(home.path(), home.path().into(), cfg.clone()).unwrap();
    session
        .items
        .push(serde_json::json!({"role":"user","content":"hello"}));
    session.save_at(1., 0).unwrap();
    let newer = Session::create(home.path(), home.path().into(), cfg).unwrap();
    session.info.last_message = None;
    session.rename("renamed").unwrap();
    assert_eq!(session.info.message_time(), 1.);
    assert_eq!(list(home.path(), None).unwrap()[0].id, newer.info.id);
}
