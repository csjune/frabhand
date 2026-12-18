//! The editable prefix, pending tool suffix and metadata have different lifetimes. Publish
//! the pending suffix first, and retire it only once the joined transcript is durable.
use super::{
    EditBase, Info, Session, Transcript, TranscriptBackup, fingerprint, last_good, now,
    parse_items, recover_invalid, timeline, write_json,
};
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

// Advisory indexes never change the session directory or affect its ordering.
// Only cache counts and file stamps, not messages or request data.
fn cache_path(dir: &Path, suffix: &str) -> Option<PathBuf> {
    let sessions = dir.parent()?;
    if sessions.file_name()? != "sessions" {
        return None;
    }
    let folder = sessions.parent()?.join("resume-cache");
    let mut name = dir.file_name()?.to_owned();
    name.push(suffix);
    let path = folder.join(name);
    (!folder.is_symlink() && !path.is_symlink()).then_some(path)
}

pub(super) fn read_cache<T>(dir: &Path, suffix: &str) -> Option<T>
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    let path = cache_path(dir, suffix)?;
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let (digest, data): (String, T) = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (fingerprint(&data).ok()? == digest).then_some(data)
}

pub(super) fn write_cache(dir: &Path, suffix: &str, data: &impl serde::Serialize) -> Result<()> {
    if let Some(path) = cache_path(dir, suffix) {
        super::private_dir(path.parent().context("missing cache directory")?)?;
        write_json(&path, &(fingerprint(data)?, data))?;
    }
    Ok(())
}

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Stamp {
    pub(super) len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Stamp {
    pub(super) fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

// A pending request may include a new user message that must survive rollback.
// Keep that input separate from the last transcript actually accepted by the API.
const EDIT_INPUT: &str = "transcript.edit-base.json";

impl EditBase {
    pub(super) fn load(&self, dir: &Path) -> Result<Vec<Value>> {
        if let Ok(items) = last_good(dir, Some(&self.hash)) {
            return Ok(items);
        }
        let items = parse_items(&fs::read(dir.join(EDIT_INPUT))?)?;
        anyhow::ensure!(fingerprint(&items)? == self.hash, "stale edit backup");
        Ok(items)
    }
}

impl Info {
    fn set_edit_base(
        &mut self,
        dir: &Path,
        items: &[Value],
        timeline_len: usize,
        tokens_before: Option<u64>,
    ) -> Result<()> {
        let hash = fingerprint(items)?;
        if self
            .pending_edit
            .as_ref()
            .is_none_or(|base| base.hash != hash)
            && last_good(dir, Some(&hash)).is_err()
        {
            write_json(&dir.join(EDIT_INPUT), &Transcript { items })?;
        }
        self.pending_edit = Some(EditBase {
            hash,
            timeline_len,
            tokens_before,
        });
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Reload {
    Publish,
    Observe,
    FinishWait,
}

impl Session {
    // Newly received input and completed work belong to both sides of an unaccepted edit.
    pub(crate) fn append_shared(&mut self, item: Value) {
        if let Some(backup) = &mut self.transcript_backup {
            backup.items.push(item.clone());
        }
        self.items.push(item);
    }

    pub fn save(&mut self) -> Result<()> {
        self.save_at(now(), 0)
    }

    // Publish only a hint for observers. A full save would retire the pending tool
    // checkpoint; the next tool checkpoint or turn cancellation replaces this hint.
    pub(crate) fn publish_question_wait(&self) {
        let mut info = self.info.clone();
        info.status = "waiting_user_input".into();
        let _ = write_json(&self.dir.join("session.json"), &info);
    }

    pub(crate) fn checkpoint_tools(&mut self, protected: usize) -> Result<()> {
        self.save_at(now(), protected)
    }

    pub(super) fn save_at(&mut self, updated: f64, protected: usize) -> Result<()> {
        let captured = crate::image_blobs::capture(self)?;
        let start = self
            .items
            .len()
            .checked_sub(protected)
            .context("invalid tool checkpoint")?;
        let (editable, tail) = self.items.split_at(start);
        let checkpoint = self.dir.join("pending-tools.json");
        let finishing = self.info.tool_turn_start.is_some() && tail.is_empty();
        if !tail.is_empty() {
            write_json(&checkpoint, &Transcript { items: tail })?;
        }
        let path = self.dir.join("transcript.json");
        let saved = self.saved.is_some() && self.saved == Stamp::read(&path);
        if !saved && self.saved.is_some() && path.try_exists()? {
            // A writer raced the last observation (e.g. during a hook or retry). Never
            // silently overwrite bytes we couldn't merge with this checkpoint.
            let bytes = fs::read(&path)?;
            if !parse_items(&bytes).is_ok_and(|items| items == editable) {
                let name = format!("transcript.conflict-{}.json", uuid::Uuid::new_v4().simple());
                super::write_atomic(&self.dir.join(name), &bytes)?;
                anyhow::ensure!(fs::read(&path)? == bytes, "transcript changed during save");
            }
        }
        // Only tool results are appended between protected checkpoints. An external edit
        // invalidates the stamp in reload_with, even when the number of items is unchanged.
        let extending_tail = !tail.is_empty() && self.info.tool_turn_start == Some(start);
        if !saved || captured || !extending_tail {
            let hash = fingerprint(editable)?;
            if !saved || self.info.transcript_hash.as_ref() != Some(&hash) {
                write_json(&path, &Transcript { items: editable })?;
                self.saved = Stamp::read(&path);
            }
            if self.info.transcript_hash.as_ref() != Some(&hash) {
                self.info.last_message = Some(updated);
            } else {
                self.info.last_message.get_or_insert(self.info.updated);
            }
            self.info.transcript_hash = Some(hash);
        }
        self.info.tool_turn_start = (!tail.is_empty()).then_some(start);
        self.info.updated = updated;
        let was_pending = self.info.pending_edit.is_some();
        if self.transcript_backup.is_none() {
            self.info.pending_edit = None;
        } else if let Some(backup) = &self.transcript_backup {
            // Reopening joins pending-tools.json to both histories. Persist only the rollback prefix.
            let prefix = backup
                .items
                .len()
                .checked_sub(protected)
                .context("invalid rollback boundary")?;
            self.info.set_edit_base(
                &self.dir,
                &backup.items[..prefix],
                backup.timeline_len,
                backup.tokens_before,
            )?;
        }
        write_json(&self.dir.join("session.json"), &self.info)?;
        if was_pending && self.info.pending_edit.is_none() {
            let _ = fs::remove_file(self.dir.join(EDIT_INPUT));
        }
        if finishing {
            fs::remove_file(checkpoint)?;
        }
        Ok(())
    }

    pub fn reload_items(&mut self) -> Result<()> {
        self.reload_inner(Reload::Publish, |_, _| ()).map(|_| ())
    }

    // Give editors a private draft. A failed editor, archive read or timeline write
    // must not change the live model input, even when there is no last-good file.
    pub async fn edit_transcript(
        &mut self,
        edit: impl AsyncFnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        self.reload_items()?;
        let path = self.dir.join("transcript.json");
        let original = fs::read(&path)?;
        let staging = tempfile::Builder::new()
            .prefix(".context-")
            .tempdir_in(&self.dir)?;
        let draft = staging.path().join("transcript.json");
        super::write_atomic(&draft, &original)?;
        let result = edit(&draft).await.and_then(|()| {
            anyhow::ensure!(
                draft.symlink_metadata()?.is_file(),
                "invalid transcript draft"
            );
            let bytes = fs::read(&draft)?;
            if bytes == original {
                return Ok(());
            }
            self.apply_edit(&bytes, Some(&original), true, |_, _| ())
                .map(|_| ())
        });
        if let Err(error) = result {
            if draft.symlink_metadata().is_ok_and(|m| m.is_file())
                && fs::read(&draft).is_ok_and(|b| b != original)
            {
                let saved = self
                    .dir
                    .join(format!("transcript.invalid-{}.json", uuid::Uuid::new_v4()));
                let saved = if fs::rename(&draft, &saved).is_ok() {
                    saved
                } else {
                    staging.keep().join("transcript.json")
                };
                return Err(error.context(format!(
                    "Invalid edit saved separately in {}; previous conversation unchanged",
                    saved.display()
                )));
            }
            return Err(error);
        }
        Ok(())
    }

    // Archive IDs are immutable. Recount only a missing or changed stamp, never
    // cache the text itself, and always read the original when actually replaying.
    fn archived_len(&self) -> Result<usize> {
        use std::collections::BTreeMap;
        const CACHE: &str = ".archives";
        if self.info.context_archives.is_empty() {
            return Ok(0);
        }
        let mut lengths: BTreeMap<String, (Stamp, usize)> =
            read_cache(&self.dir, CACHE).unwrap_or_default();
        let mut changed = false;
        let mut total = 0usize;
        for (index, id) in self.info.context_archives.iter().enumerate() {
            let path = crate::context::archive_file(&self.dir, id)?;
            let stamp = Stamp::read(&path).context("missing or invalid context archive")?;
            let len = match lengths.get(id) {
                Some((saved, len)) if *saved == stamp => *len,
                _ => {
                    let len = crate::context::archive_prefix(
                        &self.dir,
                        id,
                        &self.info.context_archives[..index],
                    )?
                    .iter()
                    .filter(|item| !crate::context::is_summary(item))
                    .count();
                    lengths.insert(id.clone(), (stamp, len));
                    changed = true;
                    len
                }
            };
            total = total.checked_add(len).context("invalid archive length")?;
        }
        if changed {
            let _ = write_cache(&self.dir, CACHE, &lengths);
        }
        Ok(total)
    }

    pub(super) fn record_edit(
        &self,
        old: &[Value],
        new: &[Value],
    ) -> Result<Option<timeline::Edit>> {
        timeline::Edit::record_active(&self.dir, old, new, self.archived_len()?)
    }

    pub(crate) fn reload_with<T>(
        &mut self,
        measure: impl FnOnce(&[Value], &[Value]) -> T,
    ) -> Result<Option<T>> {
        self.reload_inner(Reload::Observe, measure)
    }

    // A completed response or cancellation still needs its final checkpoint after a
    // malformed concurrent edit was recovered. Ordinary explicit edits still fail loudly.
    pub(crate) fn finish_wait<T>(
        &mut self,
        measure: impl FnOnce(&[Value], &[Value]) -> T,
    ) -> Result<Option<T>> {
        self.reload_inner(Reload::FinishWait, measure)
    }

    fn reload_inner<T>(
        &mut self,
        mode: Reload,
        measure: impl FnOnce(&[Value], &[Value]) -> T,
    ) -> Result<Option<T>> {
        let path = self.dir.join("transcript.json");
        let stamp = Stamp::read(&path);
        if stamp.is_some() && self.saved == stamp {
            return Ok(None);
        }
        self.saved = None;
        let bytes = fs::read(&path)?;
        match self.apply_edit(&bytes, None, mode == Reload::Publish, measure) {
            Ok(None) => {
                self.saved = stamp;
                Ok(None)
            }
            Ok(change) => Ok(change),
            Err(error) => {
                let start = self.info.tool_turn_start.unwrap_or(self.items.len());
                let editable = self
                    .items
                    .get(..start)
                    .context("invalid tool checkpoint boundary")?;
                recover_invalid(&self.dir, &bytes, editable)?;
                if mode == Reload::FinishWait {
                    return Ok(None);
                }
                Err(error.context("Invalid edit saved separately; previous conversation restored"))
            }
        }
    }

    // None means an external edit is already on disk. For /context the draft
    // stays separate until the inverse edits and rollback point are ready.
    fn apply_edit<T>(
        &mut self,
        bytes: &[u8],
        original: Option<&[u8]>,
        publish: bool,
        measure: impl FnOnce(&[Value], &[Value]) -> T,
    ) -> Result<Option<T>> {
        let start = self.info.tool_turn_start.unwrap_or(self.items.len());
        let editable = self
            .items
            .get(..start)
            .context("invalid tool checkpoint boundary")?;
        let mut items = parse_items(bytes)?;
        if items == editable {
            return Ok(None);
        }
        let normalized =
            crate::context::pairs::normalize(self.config.provider, editable, &mut items);
        let change = measure(editable, &items);
        let mut info = self.info.clone();
        let timeline_len = info.timeline.len();
        if let Some(edit) = self.record_edit(editable, &items)? {
            info.timeline.push(edit);
        }
        let tokens_before = info.last_context_tokens.take();
        let publish = publish && info.tool_turn_start.is_none();
        if publish {
            let backup = self.transcript_backup.as_ref();
            info.set_edit_base(
                &self.dir,
                backup.map_or(&self.items, |b| &b.items),
                backup.map_or(timeline_len, |b| b.timeline_len),
                backup.map_or(tokens_before, |b| b.tokens_before),
            )?;
            info.transcript_hash = Some(fingerprint(&items)?);
        }
        let path = self.dir.join("transcript.json");
        let replace = original.is_some() || normalized;
        let output = if replace {
            let data = serde_json::to_vec_pretty(&Transcript { items: &items })?;
            anyhow::ensure!(
                fs::read(&path)? == original.unwrap_or(bytes),
                "transcript changed while editing"
            );
            super::write_atomic(&path, &data)?;
            Some(data)
        } else {
            None
        };
        if publish && let Err(error) = write_json(&self.dir.join("session.json"), &info) {
            if let Some(data) = output
                && fs::read(&path)? == data
            {
                super::write_atomic(&path, original.unwrap_or(bytes))?;
            }
            return Err(error);
        }
        if info.tool_turn_start.is_some() {
            info.tool_turn_start = Some(items.len());
        }
        items.extend_from_slice(&self.items[start..]);
        let old = std::mem::replace(&mut self.items, items);
        self.transcript_backup.get_or_insert(TranscriptBackup {
            items: old,
            timeline_len,
            tokens_before,
        });
        self.info = info;
        self.saved = None;
        Ok(Some(change))
    }

    pub(crate) fn revert_edit(&mut self) {
        let backup = self
            .transcript_backup
            .take()
            .expect("transcript backup exists");
        self.saved = None;
        self.info.timeline.truncate(backup.timeline_len);
        self.info.last_context_tokens = backup.tokens_before;
        self.items = backup.items;
    }

    pub(crate) fn accept_items(&mut self) -> Result<()> {
        self.transcript_backup = None;
        write_json(&self.dir.join("transcript.last_good.json"), &self.items)
    }
}

#[cfg(unix)]
#[test]
fn checkpoints_reuse_the_prefix_and_notice_same_size_external_edits() {
    use crate::config::Config;
    use serde_json::json;
    use std::os::unix::fs::MetadataExt;

    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut s = Session::create(home.path(), home.path().into(), cfg).unwrap();
    let path = s.dir.join("transcript.json");
    s.items.push(json!({"role":"user","content":"before"}));
    s.save().unwrap();
    let file = fs::File::open(&path).unwrap();
    let inode = file.metadata().unwrap().ino();
    s.items.push(json!({"type":"function_call","call_id":"a"}));
    s.checkpoint_tools(1).unwrap();
    s.items
        .push(crate::provider::tool_result(s.config.provider, "a", "done"));
    s.checkpoint_tools(2).unwrap();
    assert_eq!(inode, fs::metadata(&path).unwrap().ino());
    assert!(s.reload_with(|_, _| ()).unwrap().is_none());
    let body = fs::read_to_string(&path)
        .unwrap()
        .replace("before", "edited");
    super::write_atomic(&path, body.as_bytes()).unwrap();
    assert!(s.reload_with(|_, _| ()).unwrap().is_some());
    s.checkpoint_tools(2).unwrap();
    assert_eq!(s.items[0]["content"], "edited");
    assert_eq!(s.items.len(), 3);
    assert_eq!(super::read_items(&s.dir).unwrap(), s.items[..1]);
    s.checkpoint_tools(0).unwrap();
    assert_eq!(super::read_items(&s.dir).unwrap(), s.items);
}

#[test]
fn a_manual_edit_keeps_the_accepted_rollback_point_across_reopen() {
    use crate::config::Config;
    use serde_json::json;
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut s = Session::create(home.path(), home.path().to_owned(), cfg).unwrap();
    let original = vec![
        json!({"role":"user","content":"first"}),
        json!({"role":"assistant","content":"accepted"}),
    ];
    s.items = original.clone();
    s.info.last_context_tokens = Some(42);
    s.save().unwrap();
    s.accept_items().unwrap();
    for text in ["edit one", "edit two"] {
        let mut edited = original.clone();
        edited[1]["content"] = json!(text);
        write_json(&s.dir.join("transcript.json"), &edited).unwrap();
        s.reload_items().unwrap();
        let info = s.info.clone();
        drop(s);
        s = Session::open(home.path(), info).unwrap();
        assert_eq!(s.items, edited);
        assert_eq!(&*s.replay_items().unwrap(), &original);
    }
    s.revert_edit();
    assert_eq!(s.items, original);
    assert!(s.info.timeline.is_empty());
    assert_eq!(s.info.last_context_tokens, Some(42));
}

#[test]
fn editing_after_multiple_summaries_uses_only_visible_archive_offsets() {
    use crate::{config::Config, context};
    use serde_json::json;
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut s = Session::create(home.path(), home.path().to_owned(), cfg).unwrap();
    let original: Vec<_> = (0..6)
        .map(|i| json!({"role":"user","content":format!("{i} {}","body".repeat(256))}))
        .collect();
    s.items = original.clone();
    s.save().unwrap();
    context::compact(&mut s, 2, "one", &original).unwrap();
    let first = s.items.clone();
    context::compact(&mut s, 3, "two", &first).unwrap();
    let mut edited = s.items.clone();
    edited[1]["content"] = json!("change");
    write_json(&s.dir.join("transcript.json"), &edited).unwrap();
    s.reload_items().unwrap();
    assert_eq!(&*s.replay_items().unwrap(), &original);
    assert_eq!(super::read_replay_items(&s.dir).unwrap(), original);
}

#[test]
fn rollback_cannot_cross_a_partial_fork_trim_or_rewind() {
    use crate::{config::Config, context};
    use serde_json::json;
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut s = Session::create(home.path(), home.path().into(), cfg).unwrap();
    let original: Vec<_> = (0..4)
        .map(|i| json!({"role":"user","content":i.to_string()}))
        .collect();
    s.items = original.clone();
    s.save().unwrap();
    s.accept_items().unwrap();
    let mut partial = s.fork_at(2).unwrap();
    let edited = vec![json!({"role":"user","content":"only for the model"})];
    let edit = |s: &mut Session, items: &Vec<Value>| {
        write_json(&s.dir.join("transcript.json"), items).unwrap();
        s.reload_items().unwrap();
    };
    edit(&mut partial, &edited);
    let reopen = |s: Session| {
        let info = s.info.clone();
        drop(s);
        Session::open(home.path(), info).unwrap()
    };
    let mut partial = reopen(partial);
    partial.revert_edit();
    assert_eq!(partial.items, original[..2]);
    let mut replacement = original.clone();
    replacement[3] = edited[0].clone();
    edit(&mut s, &replacement);
    assert!(s.fork_at(2).unwrap().transcript_backup.is_none());
    context::trim(&mut s, 2).unwrap();
    let mut s = reopen(s);
    assert!(s.transcript_backup.is_none());
    assert_eq!(&*s.replay_items().unwrap(), &original);
    edit(&mut s, &edited);
    s.rewind_conversation(s.plan_rewind(1).unwrap()).unwrap();
    assert!(reopen(s).transcript_backup.is_none());
}

#[test]
fn mid_tool_edit_recovery_restores_only_one_copy_of_the_pending_suffix() {
    use crate::config::Config;
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut s = Session::create(home, home.into(), cfg).unwrap();
    let original = json!({"role":"user","content":"original"});
    s.items.push(original.clone());
    s.save().unwrap();
    s.accept_items().unwrap();
    let call = json!({"type":"function_call","call_id":"a","name":"bash","arguments":"{}"});
    let result = json!({"type":"function_call_output","call_id":"a","output":"done"});
    s.items.push(call.clone());
    s.checkpoint_tools(1).unwrap();
    let edited = json!({"role":"user","content":"edited"});
    write_json(&s.dir.join("transcript.json"), &[&edited, &edited]).unwrap();
    s.reload_with(|_, _| ()).unwrap();
    s.append_shared(result.clone());
    s.checkpoint_tools(2).unwrap();
    let info = s.info.clone();
    drop(s);
    let mut s = Session::open(home, info).unwrap();
    assert_eq!(
        s.items,
        [edited.clone(), edited, call.clone(), result.clone()]
    );
    assert!(s.transcript_backup.is_some(), "missing checkpoint rollback");
    s.revert_edit();
    assert_eq!(s.items, [original, call, result]);
}

#[test]
fn unmerged_write_is_preserved_before_checkpoint_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = crate::config::Config::new(Default::default(), Default::default(), false).unwrap();
    let mut session = Session::create(tmp.path(), tmp.path().into(), cfg).unwrap();
    let edit = br#"[{"role":"user","content":"concurrent"}]"#;
    fs::write(session.dir.join("transcript.json"), edit).unwrap();
    session
        .items
        .push(serde_json::json!({"role":"user","content":"current"}));
    session.save().unwrap();
    assert_eq!(super::read_items(&session.dir).unwrap(), session.items);
    let recovered = fs::read_dir(&session.dir)
        .unwrap()
        .flatten()
        .find(|file| {
            file.file_name()
                .to_string_lossy()
                .starts_with("transcript.conflict-")
        })
        .unwrap();
    assert_eq!(fs::read(recovered.path()).unwrap(), edit);
}
