//! Replay from the provider's stored messages, not the request log. A call id links each
//! result to its own command, even when several were issued in the same response.
use super::{Tone, View};
use frabhand::agent::Agent;
use serde_json::Value;
use std::collections::HashMap;

use frabhand::{
    context::user_start,
    session::{self, Receipt},
};
use std::collections::BTreeMap;

// An in-memory snapshot survives subsequent transcript edits without keeping a
// second provider JSON tree alive. This is not a new on-disk session format.
enum Snapshot {
    Small(Vec<Value>),
    Compressed(Vec<u8>),
}

impl Snapshot {
    fn capture(items: &[Value]) -> Self {
        use flate2::{Compression, write::DeflateEncoder};
        use std::io::{BufWriter, Write};
        if items.len() >= 64 {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
            let written = {
                let mut out = BufWriter::new(&mut encoder);
                serde_json::to_writer(&mut out, items).is_ok() && out.flush().is_ok()
            };
            if written && let Ok(bytes) = encoder.finish() {
                return Self::Compressed(bytes);
            }
        }
        Self::Small(items.to_vec())
    }

    fn unpack(self) -> serde_json::Result<Vec<Value>> {
        match self {
            Self::Small(items) => Ok(items),
            Self::Compressed(bytes) => {
                let decoder = flate2::read::DeflateDecoder::new(bytes.as_slice());
                serde_json::from_reader(std::io::BufReader::new(decoder))
            }
        }
    }
}

pub(super) struct Earlier {
    items: Snapshot,
    receipts: BTreeMap<String, Receipt>,
}

impl View {
    pub(super) fn replay(&mut self, mut history: &[Value], agent: &Agent) {
        let info = &agent.session.info;
        // Don't split a tool call from its result, or drop a single long last turn.
        let cut = history.len().saturating_sub(40);
        let start = history[cut..]
            .iter()
            .position(user_start)
            .map(|i| cut + i)
            .or_else(|| history.iter().rposition(user_start));
        let Some(start) = start else { return };
        if start > 0 && history[..start].iter().any(user_start) {
            let (older, recent) = history.split_at(start);
            self.earlier = Some(Earlier {
                items: Snapshot::capture(older),
                receipts: info.receipts.clone(),
            });
            self.styled(
                &format!("… {start} earlier items · ctrl+o shows them (/export the whole session)"),
                Tone::Info,
            );
            history = recent;
        }
        let fallback = if info.unfinished || info.status.starts_with("stopped_") {
            Some(info.status.as_str())
        } else {
            None
        };
        self.replay_turns(history, &info.receipts, fallback);
        self.gap(false);
        self.styled(
            &format!(
                "Resumed · {} model calls so far · {}",
                info.calls, self.footer.model
            ),
            Tone::Info,
        );
    }
    pub(super) fn show_earlier(&mut self) {
        if let Some(earlier) = self.earlier.take() {
            let mut recent = std::mem::take(&mut self.lines);
            recent.pop_front();
            let running = self.tool_at.take();
            match earlier.items.unpack() {
                Ok(items) => self.replay_turns(&items, &earlier.receipts, None),
                Err(_) => self.styled(
                    "Could not expand earlier items · reopen the session",
                    Tone::Info,
                ),
            }
            self.tool_at = running.map(|n| n + self.lines.len() - 1);
            self.lines.append(&mut recent);
        }
    }
    fn replay_turns(
        &mut self,
        items: &[Value],
        receipts: &BTreeMap<String, Receipt>,
        fallback: Option<&str>,
    ) {
        let mut starts = items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| user_start(item).then_some(i))
            .peekable();
        while let Some(start) = starts.next() {
            let end = starts.peek().copied().unwrap_or(items.len());
            let turn = &items[start..end];
            let receipt = session::receipt_key(turn)
                .ok()
                .and_then(|key| receipts.get(&key));
            let status = if end == items.len() { fallback } else { None };
            self.replay_turn(turn, receipt, status);
        }
    }
    fn replay_turn(&mut self, items: &[Value], receipt: Option<&Receipt>, fallback: Option<&str>) {
        let mut calls = HashMap::new();
        let mut answered = false;
        let mut step = 0;
        let mut changes = receipt.into_iter().flat_map(|r| &r.changes).peekable();
        let mut show_changes = |view: &mut Self, completed: usize| {
            // A model edit is recorded before tool_end counts the command that made it.
            while let Some(change) = changes
                .next_if(|c| c.step < completed || (c.step == completed && c.kind != "model_edit"))
            {
                view.context_change(change, false, false);
            }
        };
        for item in items {
            let role = item["role"].as_str();
            let text = crate::interactive::text(item);
            let blocks = item["content"].as_array().into_iter().flatten();
            if user_start(item) {
                let images = blocks
                    .clone()
                    .filter(|p| {
                        matches!(
                            p["type"].as_str(),
                            Some("image" | "input_image" | "image_url")
                        )
                    })
                    .count();
                self.user_images(frabhand::instructions::user_text(&text), images);
                show_changes(self, step);
            } else if role == Some("assistant") && !text.trim().is_empty() {
                self.reply(&text);
                answered = true;
            }
            let mut remember = |id: &Value, call: &Value| {
                if call["name"] == "bash"
                    && let Some(id) = id.as_str()
                {
                    let args = if let Some(json) = call["arguments"].as_str() {
                        serde_json::from_str(json).unwrap_or_default()
                    } else {
                        call["input"].clone()
                    };
                    calls.insert(id.to_string(), args);
                }
            };
            if item["type"] == "function_call" {
                remember(&item["call_id"], item);
            }
            for call in item["tool_calls"].as_array().into_iter().flatten() {
                remember(&call["id"], &call["function"]);
            }
            for part in blocks.clone().filter(|p| p["type"] == "tool_use") {
                remember(&part["id"], part);
            }
            let mut output = |id: &Value, body: &Value| {
                if let Some(args) = id.as_str().and_then(|id| calls.remove(id)) {
                    self.tool_end(&args, body.as_str().unwrap_or_default(), None);
                    answered = false;
                    step += 1;
                    show_changes(self, step);
                }
            };
            if item["type"] == "function_call_output" {
                output(&item["call_id"], &item["output"]);
            }
            if role == Some("tool") {
                output(&item["tool_call_id"], &item["content"]);
            }
            for part in blocks.filter(|p| p["type"] == "tool_result") {
                output(&part["tool_use_id"], &part["content"]);
            }
        }
        for change in changes {
            self.context_change(change, false, false);
        }
        self.gap(self.in_reply());
        let status = fallback.or_else(|| receipt.map(|r| r.status.as_str()));
        match status {
            Some("done") if let Some(receipt) = receipt => self.styled(
                &format!("✓ Worked for {}", super::layout::duration(receipt.seconds)),
                Tone::Receipt,
            ),
            Some("stopped_usage_limit") => {
                self.styled("Stopped · usage limit reached", Tone::Failed)
            }
            Some("stopped_max_cost") => self.styled("Stopped · cost limit reached", Tone::Failed),
            Some("context_full") => self.styled("Stopped · context window full", Tone::Failed),
            Some("stopped_refusal") => self.styled("Stopped · model declined", Tone::Failed),
            Some("error") => self.styled("Stopped · error", Tone::Failed),
            None if answered => self.styled("✓ Done", Tone::Receipt),
            _ if answered => self.styled("Interrupted · partial reply", Tone::Failed),
            _ => self.styled("Interrupted", Tone::Failed),
        }
    }
}

#[cfg(test)]
#[test]
fn hidden_history_is_an_independent_lossless_snapshot() {
    let mut source =
        vec![serde_json::json!({"role":"assistant","content":"한글".repeat(200)}); 512];
    let snapshot = Snapshot::capture(&source);
    assert!(matches!(&snapshot, Snapshot::Compressed(bytes) if bytes.len() < 100_000));
    source.clear();
    let history = snapshot.unpack().unwrap();
    assert_eq!(history.len(), 512);
    assert!(history.iter().all(|v| v["content"] == "한글".repeat(200)));
}
