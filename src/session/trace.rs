//! Only trace storage is incremental. The wire digest and CLI see the same requests as before.

use super::{Session, fingerprint_with_size, private_file};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    fs::File,
    io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
};

mod compact;
pub(super) use compact::upgrade_on_open;

const MAX_REPLAY_BYTES: u64 = 8 * 1024 * 1024;
const ARRAYS: [&str; 3] = ["input", "messages", "items"];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Delta {
    base: String,
    field: String,
    keep: usize,
    append: Vec<Value>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    set: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    remove: Vec<String>,
}

impl Delta {
    fn between(previous: &Value, body: &Value) -> Option<Self> {
        let base = previous["sha256"].as_str()?;
        let old = previous["body"].as_object()?;
        let new = body.as_object()?;
        let field = ARRAYS.into_iter().find(|&key| {
            old.get(key).is_some_and(Value::is_array) && new.get(key).is_some_and(Value::is_array)
        })?;
        let before = old[field].as_array()?;
        let after = new[field].as_array()?;
        let keep = before.iter().zip(after).take_while(|(a, b)| a == b).count();
        let set = new
            .iter()
            .filter(|(key, value)| key.as_str() != field && old.get(*key) != Some(*value))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let remove = old
            .keys()
            .filter(|key| !new.contains_key(*key))
            .cloned()
            .collect();
        Some(Self {
            base: base.to_owned(),
            field: field.to_owned(),
            keep,
            append: after[keep..].to_vec(),
            set,
            remove,
        })
    }

    fn smaller(previous: &Value, body: &Value, size: Option<usize>) -> Result<Option<Self>> {
        let Some(delta) = Self::between(previous, body) else {
            return Ok(None);
        };
        let full_size = match size {
            Some(size) => size,
            None => serde_json::to_vec(body)?.len(),
        };
        // The key "delta" is one byte longer than "body".
        Ok((serde_json::to_vec(&delta)?.len() + 1 < full_size).then_some(delta))
    }

    fn apply(self, previous: &mut Value) -> Result<Value> {
        ensure!(
            previous["sha256"] == self.base,
            "missing or mismatched trace delta base"
        );
        ensure!(
            ARRAYS.contains(&self.field.as_str())
                && !self.set.contains_key(&self.field)
                && !self.remove.contains(&self.field),
            "invalid trace delta field"
        );
        let mut body = previous["body"].take();
        let fields = body.as_object_mut().context("invalid trace delta base")?;
        let items = fields
            .get_mut(&self.field)
            .and_then(Value::as_array_mut)
            .context("missing trace delta array")?;
        ensure!(self.keep <= items.len(), "invalid trace delta prefix");
        items.truncate(self.keep);
        items.extend(self.append);
        for key in self.remove {
            fields.remove(&key);
        }
        fields.extend(self.set);
        Ok(body)
    }
}

#[derive(Default)]
pub(super) struct State {
    previous: Value,
    offset: u64,
}

impl State {
    fn open_log(&mut self, dir: &Path) -> Result<File> {
        let mut file = private_file(&dir.join("trace.jsonl"), false)?;
        let end = file.seek(SeekFrom::End(0))?;
        if end != self.offset {
            if end > 0 {
                file.seek(SeekFrom::End(-1))?;
                let mut last = [0];
                file.read_exact(&mut last)?;
                if last[0] != b'\n' {
                    file.write_all(b"\n")?;
                }
            }
            // Resuming must not require scanning a large legacy log. A full row restarts the chain.
            if end < self.offset
                || end - self.offset > MAX_REPLAY_BYTES
                || self.replay(&mut file, |_, _| Ok(())).is_err()
            {
                self.previous = Value::Null;
                self.offset = file.seek(SeekFrom::End(0))?;
            }
        }
        Ok(file)
    }

    fn accept(&mut self, mut row: Value) -> Result<&Value> {
        if let Some(delta) = row.as_object_mut().and_then(|o| o.remove("delta")) {
            ensure!(
                row.get("body").is_none() && row["sha256"].is_string(),
                "invalid trace delta record"
            );
            let delta: Delta = serde_json::from_value(delta).context("invalid trace delta")?;
            row["body"] = delta.apply(&mut self.previous)?;
        }
        self.previous = row;
        Ok(&self.previous)
    }

    fn write_request(
        &mut self,
        file: &mut File,
        mut row: Value,
        stored: &Value,
        size: Option<usize>,
    ) -> Result<()> {
        if row["sha256"].is_string()
            && let Some(delta) = Delta::smaller(&self.previous, stored, size)?
        {
            row["delta"] = serde_json::to_value(delta)?;
        }
        if row.get("delta").is_none() {
            row["body"] = stored.clone();
        }
        write_row(file, &row)?;
        self.accept(row)?;
        Ok(())
    }

    fn replay(
        &mut self,
        file: &mut File,
        mut visit: impl FnMut(&Value, &[u8]) -> Result<()>,
    ) -> Result<()> {
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let bytes = reader.read_until(b'\n', &mut line)?;
            if bytes == 0 {
                return Ok(());
            }
            let row: Value = serde_json::from_slice(&line).context("invalid trace record")?;
            if row["type"] == "request" {
                visit(self.accept(row)?, &line)?;
            } else {
                visit(&row, &line)?;
            }
            self.offset += bytes as u64;
        }
    }
}

pub fn trace_body<'a>(dir: &Path, row: &'a Value) -> std::borrow::Cow<'a, Value> {
    let mut body = std::borrow::Cow::Borrowed(&row["body"]);
    if row["image_refs"] == true {
        crate::image_blobs::expand_request(dir, body.to_mut());
    }
    body
}

pub fn verify_request(dir: &Path, number: usize, row: &Value) -> Result<bool> {
    let Some(hash) = row.get("sha256") else {
        return Ok(false);
    };
    let body = trace_body(dir, row);
    ensure!(
        super::fingerprint(body.as_ref())? == *hash,
        "request {number} differs from its digest"
    );
    Ok(true)
}

pub fn visit_trace(path: &Path, mut visit: impl FnMut(&Value) -> Result<()>) -> Result<()> {
    if let Some(dir) = path.parent()
        && path.file_name().is_some_and(|name| name == "trace.jsonl")
        && dir.join("session.json").is_file()
        && let Ok(_lock) = super::lock(dir)
    {
        compact::upgrade(dir, u64::MAX);
    }
    State::default().replay(&mut File::open(path)?, |row, _| visit(row))
}

impl Session {
    /// Expand image references for the wire digest while storing only references in the trace.
    pub fn prepare_and_trace_request(
        &self,
        call: usize,
        body: &mut Value,
        purpose: &str,
    ) -> Result<()> {
        let compact = crate::image_blobs::prepare_request(&self.dir, body);
        let mut state = self.trace_state.lock().expect("trace state poisoned");
        let mut file = state.open_log(&self.dir)?;
        let (hash, size) = fingerprint_with_size(body)?;
        let mut row = json!({"type":"request", "call":call, "purpose":purpose, "sha256":hash});
        if compact.is_some() {
            row["image_refs"] = json!(true);
        }
        state.write_request(
            &mut file,
            row,
            compact.as_ref().unwrap_or(body),
            compact.is_none().then_some(size),
        )?;
        state.offset = file.stream_position()?;
        Ok(())
    }

    pub fn trace(&self, value: &impl Serialize) -> Result<()> {
        let mut state = self.trace_state.lock().expect("trace state poisoned");
        let mut file = state.open_log(&self.dir)?;
        write_row(&mut file, value)
    }
}

fn write_row(file: &mut File, value: &impl Serialize) -> Result<()> {
    let mut writer = BufWriter::new(file);
    serde_json::to_writer(&mut writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
