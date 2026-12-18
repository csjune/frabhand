//! /context changes the model's working set, not the conversation that the user saw. Store
//! inverse edits only for presentation; neither checkpoints nor provider requests read these files.
use super::{Info, fingerprint, private_dir, read_items, write_json};
use crate::context;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::Path};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Edit {
    start: usize,
    end: usize,
    original: String,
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
        }))
    }

    fn read(&self, dir: &Path) -> Result<Vec<Value>> {
        let folder = dir.join("timeline");
        ensure!(
            self.original.len() == 64
                && self.original.bytes().all(|b| b.is_ascii_hexdigit())
                && !folder.is_symlink(),
            "invalid timeline reference"
        );
        let path = folder.join(&self.original);
        ensure!(path.symlink_metadata()?.is_file(), "invalid timeline entry");
        let items: Vec<Value> = serde_json::from_slice(&fs::read(path)?)?;
        ensure!(
            fingerprint(&items)? == self.original,
            "timeline entry changed"
        );
        Ok(items)
    }
}

pub(super) fn replay(dir: &Path, info: &Info, mut items: Vec<Value>) -> Result<Vec<Value>> {
    for edit in info.timeline.iter().rev() {
        ensure!(
            edit.start <= edit.end && edit.end <= items.len(),
            "invalid timeline range"
        );
        items.splice(edit.start..edit.end, edit.read(dir)?);
    }
    Ok(items)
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
        kept.push(edit.clone());
    }
    kept.reverse();
    Ok(kept)
}

// A busy session already holds the exclusive writer lock. The picker only needs an atomic read.
pub fn read_replay_items(dir: &Path) -> Result<Vec<Value>> {
    let info = serde_json::from_slice(&fs::read(dir.join("session.json"))?)?;
    replay(dir, &info, context::history(dir, &info, read_items(dir)?)?)
}
