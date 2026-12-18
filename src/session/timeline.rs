//! /context changes the model's working set, not the conversation that the user saw. Store
//! inverse edits only for presentation; neither checkpoints nor provider requests read these files.
use super::{Info, Session, fingerprint, private_dir, read_items, storage, write_json};
use crate::context;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Edit {
    start: usize,
    end: usize,
    original: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_len: Option<usize>,
}

impl Edit {
    pub(super) fn record(dir: &Path, old: &[Value], new: &[Value]) -> Result<Option<Self>> {
        let start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        if old.len() == start && new.len() == start {
            return Ok(None);
        }
        let suffix = old[start..]
            .iter()
            .rev()
            .zip(new[start..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let removed = &old[start..old.len() - suffix];
        let original = fingerprint(removed)?;
        let folder = dir.join("timeline");
        ensure!(!folder.is_symlink(), "invalid timeline directory");
        private_dir(&folder)?;
        write_json(&folder.join(&original), &removed)?;
        Ok(Some(Self {
            start,
            end: new.len() - suffix,
            original,
            original_len: Some(removed.len()),
        }))
    }

    // Both sides have the same archived prefix. Only the active portions can
    // differ, but replay coordinates include the prefix and exclude summaries.
    pub(super) fn record_active(
        dir: &Path,
        old: &[Value],
        new: &[Value],
        prefix: usize,
    ) -> Result<Option<Self>> {
        fn visible(mut items: &[Value]) -> Cow<'_, [Value]> {
            while items.first().is_some_and(context::is_summary) {
                items = &items[1..];
            }
            if items.iter().any(context::is_summary) {
                Cow::Owned(
                    items
                        .iter()
                        .filter(|v| !context::is_summary(v))
                        .cloned()
                        .collect(),
                )
            } else {
                Cow::Borrowed(items)
            }
        }
        let Some(mut edit) = Self::record(dir, &visible(old), &visible(new))? else {
            return Ok(None);
        };
        edit.end = edit
            .end
            .checked_add(prefix)
            .context("invalid timeline length")?;
        edit.start += prefix;
        Ok(Some(edit))
    }

    fn source(&self, dir: &Path) -> Result<(PathBuf, u64)> {
        let folder = dir.join("timeline");
        ensure!(
            self.original.len() == 64
                && self.original.bytes().all(|b| b.is_ascii_hexdigit())
                && !folder.is_symlink(),
            "invalid timeline reference"
        );
        let path = folder.join(&self.original);
        let meta = path.symlink_metadata()?;
        ensure!(meta.is_file(), "invalid timeline entry");
        Ok((path, meta.len()))
    }

    fn bytes(&self, dir: &Path) -> Result<Vec<u8>> {
        Ok(fs::read(self.source(dir)?.0)?)
    }

    fn read(&self, dir: &Path) -> Result<Vec<Value>> {
        let items: Vec<Value> = serde_json::from_slice(&self.bytes(dir)?)?;
        ensure!(
            fingerprint(&items)? == self.original,
            "timeline entry changed"
        );
        Ok(items)
    }
}

// A reader may be parsing one file while another waits in its channel. Limit
// read-ahead by both CPU count and estimated source bytes, not just edit count.
fn reader_count(dir: &Path, edits: &[Edit]) -> usize {
    const MIN_TOTAL: u64 = 1024 * 1024;
    const READ_AHEAD: u64 = 64 * 1024 * 1024;
    if edits.len() < 2 {
        return 1;
    }
    let mut total = 0u64;
    let mut largest = 1;
    for edit in edits {
        // Let the ordered path report any error at the original position.
        let Ok((_, bytes)) = edit.source(dir) else {
            return 1;
        };
        total = total.saturating_add(bytes);
        largest = largest.max(bytes);
    }
    if total < MIN_TOTAL {
        return 1;
    }
    let budget = (READ_AHEAD / 2 / largest) as usize;
    thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4)
        .min(edits.len())
        .min(budget.max(1))
}

fn apply_edits(
    edits: &[Edit],
    mut items: Vec<Value>,
    mut read: impl FnMut(usize, &Edit) -> Result<Vec<Value>>,
) -> Result<Vec<Value>> {
    for (index, edit) in edits.iter().rev().enumerate() {
        ensure!(
            edit.start <= edit.end && edit.end <= items.len(),
            "invalid timeline range"
        );
        items.splice(edit.start..edit.end, read(index, edit)?);
    }
    Ok(items)
}

pub(super) fn replay(dir: &Path, edits: &[Edit], items: Vec<Value>) -> Result<Vec<Value>> {
    let readers = reader_count(dir, edits);
    if readers == 1 {
        return apply_edits(edits, items, |_, edit| edit.read(dir));
    }
    replay_parallel(dir, edits, items, readers)
}

fn replay_parallel(
    dir: &Path,
    edits: &[Edit],
    items: Vec<Value>,
    readers: usize,
) -> Result<Vec<Value>> {
    // Hashes are independent, but every splice uses coordinates from the previous
    // one. Give each reader a bounded queue and consume them in strict rotation.
    thread::scope(|scope| {
        let mut queues = Vec::with_capacity(readers);
        for first in 0..readers {
            let (send, receive) = mpsc::sync_channel(1);
            let worker = thread::Builder::new().spawn_scoped(scope, move || {
                for edit in edits.iter().rev().skip(first).step_by(readers) {
                    if send.send(edit.read(dir)).is_err() {
                        break;
                    }
                }
            });
            queues.push(worker.ok().map(|_| receive));
        }
        // Dropping the receivers here unblocks all senders before scope joins them,
        // including on an invalid range or a failed checksum.
        apply_edits(edits, items, |index, edit| match &queues[index % readers] {
            Some(queue) => queue.recv().context("timeline reader stopped")?,
            None => edit.read(dir), // Thread creation failed: read this lane inline.
        })
    })
}

// After a fork or rewind a later turn could reuse a discarded range. Only retain edits that
// are wholly in the surviving prefix, translating its length back through each earlier edit.
pub(super) fn prefix(
    dir: &Path,
    info: &Info,
    mut len: usize,
    copy_to: Option<&Path>,
) -> Result<Vec<Edit>> {
    let mut kept = Vec::new();
    for edit in info.timeline.iter().rev() {
        if edit.end > len {
            len = len.min(edit.start);
            continue;
        }
        ensure!(edit.start <= edit.end, "invalid timeline range");
        let removed = edit.read(dir)?;
        if let Some(other) = copy_to {
            let folder = other.join("timeline");
            private_dir(&folder)?;
            write_json(&folder.join(&edit.original), &removed)?;
        }
        len = len - (edit.end - edit.start) + removed.len();
        kept.push(Edit {
            original_len: Some(removed.len()),
            ..edit.clone()
        });
    }
    kept.reverse();
    Ok(kept)
}

// A busy session already holds the exclusive writer lock. The picker only needs an atomic read.
pub fn read_replay_items(dir: &Path) -> Result<Vec<Value>> {
    let info: Info = serde_json::from_slice(&fs::read(dir.join("session.json"))?)?;
    // An external editor can change transcript.json without publishing the
    // inverse edit. Use the same verified pre-edit input as Session::open, but
    // never acquire a writer lock, repair files or create timeline entries.
    let current = read_items(dir);
    let changed = match &current {
        Ok(items) => info.transcript_changed(items)?,
        Err(_) => info.transcript_hash.is_some(),
    };
    let items = if changed {
        super::last_good(dir, info.transcript_hash.as_deref()).or(current)?
    } else {
        current?
    };
    replay(dir, &info.timeline, context::history(dir, &info, items)?)
}

/// The visible suffix always begins at a real user turn, even for a long tool loop.
pub struct ReplayWindow<'a> {
    pub recent: Cow<'a, [Value]>,
    pub earlier: Option<ReplayPrefix>,
    /// Only needed to disambiguate identical exchanges with numbered receipts.
    pub prior_turns: usize,
}

/// Freeze only the editable prefix. Content-addressed edits and immutable archives
/// can be reopened later, even if a new turn changes the active transcript.
pub struct ReplayPrefix {
    items: Vec<Value>,
    edits: Vec<Edit>,
    archives: Vec<String>,
    pub count: Option<usize>,
}

impl ReplayPrefix {
    pub fn load(&self, dir: &Path) -> Result<Cow<'_, [Value]>> {
        if self.edits.is_empty() && self.archives.is_empty() {
            return Ok(Cow::Borrowed(&self.items));
        }
        let items = context::restore_archives(dir, &self.archives, self.items.clone())?;
        Ok(Cow::Owned(replay(dir, &self.edits, items)?))
    }
}

fn recent_start(items: &[Value], limit: usize) -> Option<usize> {
    let cut = items.len().saturating_sub(limit);
    items[cut..]
        .iter()
        .position(context::user_start)
        .map(|i| cut + i)
        .or_else(|| items.iter().rposition(context::user_start))
}

// Translate the boundary back through the inverse edits. Omitted archive prefixes
// and unknown lengths can only increase this lower bound. Count a legacy array
// without materializing its messages only if the bound alone isn't enough.
fn untouched(dir: &Path, edits: &[Edit], mut start: usize) -> Result<bool> {
    let mut unknown: Vec<&Edit> = Vec::new();
    const CACHE: &str = ".lengths";
    let mut lengths: Option<BTreeMap<String, usize>> = None;
    let mut changed = false;
    for edit in edits.iter().rev() {
        while edit.end > start {
            let Some(later) = unknown.pop() else {
                return Ok(false);
            };
            let cache =
                lengths.get_or_insert_with(|| storage::read_cache(dir, CACHE).unwrap_or_default());
            let len = if let Some(&len) = cache.get(&later.original) {
                len
            } else {
                let len =
                    serde_json::from_slice::<Vec<serde::de::IgnoredAny>>(&later.bytes(dir)?)?.len();
                cache.insert(later.original.clone(), len);
                changed = true;
                len
            };
            start = start.checked_add(len).context("invalid timeline length")?;
        }
        ensure!(edit.start <= edit.end, "invalid timeline range");
        start -= edit.end - edit.start;
        if let Some(len) = edit.original_len {
            start = start.checked_add(len).context("invalid timeline length")?;
        } else {
            unknown.push(edit);
        }
    }
    if changed && let Some(lengths) = lengths {
        let _ = storage::write_cache(dir, CACHE, &lengths);
    }
    Ok(true)
}

// Only a numbered receipt anchored to one of the visible turns requires the
// absolute turn index. Earlier duplicates are resolved when the prefix is loaded.
fn needs_turn_numbers(info: &Info, recent: &[Value]) -> bool {
    let numbered: std::collections::HashSet<_> = info
        .receipts
        .keys()
        .filter_map(|key| key.split_once(':').map(|(anchor, _)| anchor))
        .collect();
    if numbered.is_empty() {
        return false;
    }
    let mut end = recent.len();
    for (start, item) in recent.iter().enumerate().rev() {
        if context::user_start(item) {
            let Ok(key) = super::receipt_key(&recent[start..end]) else {
                return true;
            };
            if numbered.contains(key.as_str()) {
                return true;
            }
            end = start;
        }
    }
    false
}

impl Session {
    pub(crate) fn finish_image_edits(&mut self, count: usize, protected: usize) -> Result<()> {
        let mut remaining = count;
        for edit in self.info.timeline.iter_mut().rev() {
            let len = edit.end - edit.start;
            ensure!(
                len > 0 && len <= remaining && edit.original_len == Some(0),
                "invalid image edit"
            );
            edit.start += protected;
            edit.end += protected;
            remaining -= len;
            if remaining == 0 {
                break;
            }
        }
        ensure!(remaining == 0, "missing image edit");
        let start = self.items.len() - protected - count;
        self.items[start..].rotate_left(count);
        Ok(())
    }

    pub fn replay_window(&self, limit: usize) -> ReplayWindow<'_> {
        let info = &self.info;
        let mut current = self.items.as_slice();
        if current.first().is_some_and(context::is_summary) {
            current = &current[1..];
        }
        // Never assume that the currently visible suffix was also the last thing
        // the user saw. Overlapping edits and numbered receipts need exact replay.
        if current.len() >= limit
            && (!info.timeline.is_empty() || !info.context_archives.is_empty())
            && let Some(start) = recent_start(current, limit)
            && !needs_turn_numbers(info, &current[start..])
            && !current.iter().any(context::is_summary)
            && untouched(&self.dir, &info.timeline, start).unwrap_or(false)
        {
            return ReplayWindow {
                recent: Cow::Borrowed(&current[start..]),
                earlier: Some(ReplayPrefix {
                    items: current[..start].to_vec(),
                    edits: info.timeline.clone(),
                    archives: info.context_archives.clone(),
                    count: None,
                }),
                prior_turns: 0,
            };
        }
        let Ok(history) = self.replay_items() else {
            // Never present the model's edited working set as the original chat.
            // A full retry uses this exact snapshot, not later messages in the session.
            return ReplayWindow {
                recent: Cow::Borrowed(&[]),
                earlier: Some(ReplayPrefix {
                    items: self.items.clone(),
                    edits: info.timeline.clone(),
                    archives: info.context_archives.clone(),
                    count: None,
                }),
                prior_turns: 0,
            };
        };
        let start = recent_start(&history, limit).unwrap_or(history.len());
        let prior_turns = history[..start]
            .iter()
            .filter(|v| context::user_start(v))
            .count();
        let (older, recent) = match history {
            Cow::Borrowed(items) => (items[..start].to_vec(), Cow::Borrowed(&items[start..])),
            Cow::Owned(mut items) => {
                let tail = items.split_off(start);
                (items, Cow::Owned(tail))
            }
        };
        ReplayWindow {
            recent,
            earlier: (prior_turns != 0).then_some(ReplayPrefix {
                items: older,
                edits: vec![],
                archives: vec![],
                count: Some(start),
            }),
            prior_turns,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn read_ahead_respects_file_size_and_cpu_limits() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let edit = Edit::record(dir, &[json!({"role":"user"})], &[])
            .unwrap()
            .unwrap();
        let edits = vec![edit.clone(); 8];
        let (path, _) = edit.source(dir).unwrap();
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        // Only metadata is inspected when selecting the number of readers.
        let cpu = thread::available_parallelism().map_or(1, usize::from);
        file.set_len(1024 * 1024).unwrap();
        assert_eq!(reader_count(dir, &edits), cpu.min(4));
        assert_eq!(reader_count(dir, &edits[..2]), cpu.min(2));
        file.set_len(16 * 1024 * 1024).unwrap();
        assert_eq!(reader_count(dir, &edits), cpu.min(2));
        file.set_len(17 * 1024 * 1024).unwrap();
        assert_eq!(reader_count(dir, &edits), 1);
    }

    #[test]
    fn parallel_replay_preserves_overlapping_splices_and_stops_on_the_first_invalid_edit() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let original: Vec<_> = (0..20)
            .map(|i| json!({"role":"user","content":format!("원본 {i}")}))
            .collect();
        let mut current = original.clone();
        let mut edits = Vec::new();
        // Vary the size and position so a later inverse edit depends on all prior splices.
        for i in 0..17 {
            let mut next = current.clone();
            let start = i % 5;
            next.splice(
                start..start + (i % 3),
                (0..(i + 1) % 3).map(|j| json!({"edit":i, "part":j})),
            );
            edits.push(Edit::record(dir, &current, &next).unwrap().unwrap());
            current = next;
        }
        assert_eq!(reader_count(dir, &edits), 1);
        assert_eq!(replay(dir, &edits, current.clone()).unwrap(), original);
        for readers in 2..=4 {
            assert_eq!(
                replay_parallel(dir, &edits, current.clone(), readers).unwrap(),
                original
            );
        }

        // Several workers will still have queued or pending reads when the first one fails.
        let last = edits.last_mut().unwrap();
        let (path, _) = last.source(dir).unwrap();
        let valid = fs::read(&path).unwrap();
        fs::write(&path, b"[{}]").unwrap();
        let error = replay_parallel(dir, &edits, current.clone(), 4).unwrap_err();
        assert_eq!(error.to_string(), "timeline entry changed");
        fs::write(&path, valid).unwrap();
        assert_eq!(
            replay_parallel(dir, &edits, current.clone(), 4).unwrap(),
            original
        );
        edits.last_mut().unwrap().end = usize::MAX;
        let error = replay_parallel(dir, &edits, current, 4).unwrap_err();
        assert_eq!(error.to_string(), "invalid timeline range");
    }
}
