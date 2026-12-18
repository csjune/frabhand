//! Offline conversion of one locked session. Only a verified, smaller log can replace the source.

use super::{Delta, State, verify_request};
use crate::session::{
    MeasuredHash,
    storage::{self, Stamp},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Seek, Write},
    path::Path,
};
use tempfile::NamedTempFile;

struct Audit {
    raw: [u8; 32],
    expanded: [u8; 32],
}

// Large audits can take seconds. Leave them to explicit trace access, while
// retaining automatic migration for small legacy sessions.
pub(in crate::session) fn upgrade_on_open(dir: &Path) {
    upgrade(dir, 1024 * 1024);
}

// Session::open owns the lock; standalone readers try it before calling us.
// This cache only skips conversion, never replay or wire digest verification.
pub(super) fn upgrade(dir: &Path, limit: u64) {
    const CACHE: &str = ".trace";
    let path = dir.join("trace.jsonl");
    let Some(stamp) = Stamp::read(&path) else {
        return;
    };
    if stamp.len == 0
        || stamp.len > limit
        || storage::read_cache(dir, CACHE).as_ref() == Some(&stamp)
    {
        return;
    }
    // Disk errors and damaged old logs must not prevent opening a conversation.
    if let Ok(checked) = convert(dir, &path, stamp) {
        let _ = storage::write_cache(dir, CACHE, &checked);
    }
}

fn needs_conversion(path: &Path) -> Result<bool> {
    let mut state = State::default();
    for line in BufReader::new(File::open(path)?).split(b'\n') {
        let row: Value = serde_json::from_slice(&line?)?;
        if row["type"] != "request" {
            continue;
        }
        if row["sha256"].is_string()
            && let Some(body) = row.get("body")
            && Delta::smaller(&state.previous, body, None)?.is_some()
        {
            return Ok(true);
        }
        state.accept(row)?;
    }
    Ok(false)
}

// Hash the ordered, reconstructed events as well as checking each available wire digest.
// This covers responses, errors, request metadata and legacy requests without digests.
fn audit(dir: &Path, input: &mut File, mut output: Option<&mut File>) -> Result<Audit> {
    let mut raw = Sha256::new();
    let mut expanded = BufWriter::new(MeasuredHash::default());
    let mut writer = State::default();
    let mut number = 0;
    State::default().replay(input, |row, bytes| {
        raw.update(bytes);
        serde_json::to_writer(&mut expanded, row)?;
        expanded.write_all(b"\n")?;
        let kind = row["type"].as_str().context("missing trace event type")?;
        if kind == "request" {
            number += 1;
            verify_request(dir, number, row)?;
            let body = row.get("body").context("missing request body")?;
            if let Some(file) = output.as_deref_mut() {
                let metadata = row
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(key, _)| *key != "body")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                writer.write_request(file, Value::Object(metadata), body, None)?;
            }
        } else if let Some(file) = output.as_deref_mut() {
            file.write_all(bytes)?;
        }
        Ok(())
    })?;
    Ok(Audit {
        raw: raw.finalize().into(),
        expanded: expanded
            .into_inner()
            .map_err(|e| e.into_error())?
            .0
            .finalize()
            .into(),
    })
}

fn checksum(file: &mut File) -> Result<[u8; 32]> {
    let mut hash = MeasuredHash::default();
    file.rewind()?;
    io::copy(file, &mut hash)?;
    Ok(hash.0.finalize().into())
}

fn convert(dir: &Path, path: &Path, stamp: Stamp) -> Result<Stamp> {
    if !needs_conversion(path)? {
        return Ok(stamp);
    }
    let mut candidate = NamedTempFile::new_in(dir)?;
    let original = audit(dir, &mut File::open(path)?, Some(candidate.as_file_mut()))
        .context("checking original trace")?;
    candidate.as_file().sync_all()?;
    let converted =
        audit(dir, &mut candidate.reopen()?, None).context("checking converted trace")?;
    ensure!(
        original.expanded == converted.expanded,
        "converted trace differs from original"
    );
    if candidate.as_file().metadata()?.len() >= stamp.len {
        return Ok(stamp);
    }

    // Keep the verified copy alive through replacement, without leaving a second trace on disk.
    let mut backup = tempfile::tempfile_in(dir)?;
    io::copy(&mut File::open(path)?, &mut backup)?;
    backup.sync_all()?;
    ensure!(
        checksum(&mut backup)? == original.raw,
        "backup differs from original trace"
    );
    ensure!(
        path.symlink_metadata()?.is_file() && checksum(&mut File::open(path)?)? == original.raw,
        "trace changed during conversion"
    );
    candidate.persist(path).context("replacing trace")?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Stamp::read(path).context("missing converted trace")
}
