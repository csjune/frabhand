//! Offline conversion of one locked session. Only a verified, smaller log can replace the source.

use super::{Delta, State, verify_request};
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

// Session::open already owns the lock; standalone trace readers try it before calling us.
// A full disk or an invalid old log must not prevent a conversation from resuming.
pub(in crate::session) fn upgrade(dir: &Path) {
    let _ = convert(dir);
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
    let mut expanded = BufWriter::new(Sha256::new());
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
            .finalize()
            .into(),
    })
}

fn checksum(file: &mut File) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    file.rewind()?;
    io::copy(file, &mut hash)?;
    Ok(hash.finalize().into())
}

fn convert(dir: &Path) -> Result<()> {
    let path = dir.join("trace.jsonl");
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || !needs_conversion(&path)? {
        return Ok(());
    }
    let mut candidate = NamedTempFile::new_in(dir)?;
    let original = audit(dir, &mut File::open(&path)?, Some(candidate.as_file_mut()))
        .context("checking original trace")?;
    candidate.as_file().sync_all()?;
    let converted =
        audit(dir, &mut candidate.reopen()?, None).context("checking converted trace")?;
    ensure!(
        original.expanded == converted.expanded,
        "converted trace differs from original"
    );
    if candidate.as_file().metadata()?.len() >= meta.len() {
        return Ok(());
    }

    // Keep the verified copy alive through replacement, without leaving a second trace on disk.
    let mut backup = tempfile::tempfile_in(dir)?;
    io::copy(&mut File::open(&path)?, &mut backup)?;
    backup.sync_all()?;
    ensure!(
        checksum(&mut backup)? == original.raw,
        "backup differs from original trace"
    );
    ensure!(
        path.symlink_metadata()?.is_file() && checksum(&mut File::open(&path)?)? == original.raw,
        "trace changed during conversion"
    );
    candidate.persist(&path).context("replacing trace")?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}
