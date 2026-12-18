//! Replay from the provider's stored messages, not the request log. A call id links each
//! result to its own command, even when several were issued in the same response.
use super::{Tone, View, questions::FollowUps};
use frabhand::agent::Agent;
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use frabhand::{
    context::user_start,
    session::{self, Receipt},
};
use std::collections::BTreeMap;

// The preview already carries its file reference, including for pre-index sessions. Never
// open a path supplied by a transcript: rebuild the numeric name under this session only.
fn saved_output(dir: &Path, text: &str) -> Option<PathBuf> {
    let (_, rest) = text.split_once("\n[output shortened; see ")?;
    let (reference, _) = rest.split_once("]\n")?;
    let folder = dir.join("outputs");
    let name = Path::new(reference).file_name()?.to_str()?;
    let (turn, index) = name.strip_suffix(".txt")?.split_once('-')?;
    let turn: usize = turn.parse().ok()?;
    let index: usize = index.parse().ok()?;
    let path = folder.join(format!("{turn}-{index}.txt"));
    if turn == 0 || index == 0 || reference != path.to_string_lossy() || folder.is_symlink() {
        return None;
    }
    path.symlink_metadata().ok()?.is_file().then_some(path)
}

pub(super) const RETRY_HISTORY: &str = "Could not restore conversation history · ctrl+o to retry";

pub(super) struct Earlier {
    items: session::ReplayPrefix,
    dir: PathBuf,
    receipts: BTreeMap<String, Receipt>,
    fallback: Option<String>,
}

fn visit_tools(
    item: &Value,
    calls: &mut HashMap<String, (bool, Value)>,
    mut visit: impl FnMut(bool, Value, &str),
) {
    let blocks = item["content"].as_array().into_iter().flatten();
    let mut remember = |id: &Value, call: &Value| {
        if matches!(
            call["name"].as_str(),
            Some(frabhand::shell::TOOL | "request_user_input")
        ) && let Some(id) = id.as_str()
        {
            let args = if let Some(json) = call["arguments"].as_str() {
                serde_json::from_str(json).unwrap_or_default()
            } else {
                call["input"].clone()
            };
            calls.insert(id.to_string(), (call["name"] == "request_user_input", args));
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
        if let Some((question, args)) = id.as_str().and_then(|id| calls.remove(id)) {
            visit(question, args, body.as_str().unwrap_or_default());
        }
    };
    if item["type"] == "function_call_output" {
        output(&item["call_id"], &item["output"]);
    }
    if item["role"] == "tool" {
        output(&item["tool_call_id"], &item["content"]);
    }
    for part in blocks.filter(|p| p["type"] == "tool_result") {
        output(&part["tool_use_id"], &part["content"]);
    }
}

impl Earlier {
    // A follow-up may be the first visible turn. Resolve the original question
    // without inserting old conversation rows, and only for an unmatched reply.
    pub(super) fn collect_questions(&self, pending: &mut FollowUps) {
        let Ok(items) = self.items.load(&self.dir) else {
            return;
        };
        let mut calls = HashMap::new();
        for item in items.iter() {
            if user_start(item) {
                calls.clear();
                pending.consume(&crate::interactive::text(item));
            }
            visit_tools(item, &mut calls, |question, args, text| {
                if question && let Ok(data) = serde_json::from_str::<Value>(text) {
                    pending.remember(&data, &args);
                }
            });
        }
    }
}

impl View {
    pub(super) fn replay(&mut self, agent: &Agent) {
        let info = &agent.session.info;
        let history = agent.session.replay_window(40);
        let fallback = (info.unfinished || info.status.starts_with("stopped_"))
            .then_some(info.status.as_str());
        if let Some(items) = history.earlier {
            let full_retry = history.recent.is_empty();
            if full_retry {
                self.styled(RETRY_HISTORY, Tone::Failed);
            } else {
                let count = items.count.map(|n| format!("{n} ")).unwrap_or_default();
                self.styled(
                    &format!(
                        "… {count}earlier items · ctrl+o shows them (/export the whole session)"
                    ),
                    Tone::Info,
                );
            }
            self.earlier = Some(Earlier {
                items,
                dir: agent.session.dir.clone(),
                receipts: info.receipts.clone(),
                fallback: if full_retry {
                    fallback.map(str::to_owned)
                } else {
                    None
                },
            });
        } else if history.recent.is_empty() {
            return;
        }
        self.replay_turns(
            &history.recent,
            &info.receipts,
            fallback,
            history.prior_turns,
            &agent.session.dir,
        );
        self.gap(false);
        self.styled(
            &format!(
                "Resumed · {} model calls so far · {}",
                info.calls, self.footer.model
            ),
            Tone::Info,
        );
    }
    pub(super) fn show_earlier(&mut self) -> bool {
        let Some(earlier) = self.earlier.take() else {
            return true;
        };
        self.invalidate_history();
        let Ok(items) = earlier.items.load(&earlier.dir) else {
            self.earlier = Some(earlier);
            self.lines[0] = super::Scrollback::Text(RETRY_HISTORY.into(), Tone::Failed);
            return false;
        };
        let mut recent = std::mem::take(&mut self.lines);
        recent.pop_front();
        let running = self.tool_at.take();
        self.replay_turns(
            &items,
            &earlier.receipts,
            earlier.fallback.as_deref(),
            0,
            &earlier.dir,
        );
        self.tool_at = running.map(|n| (n + self.lines.len()).saturating_sub(1));
        self.lines.append(&mut recent);
        true
    }
    fn replay_turns(
        &mut self,
        items: &[Value],
        receipts: &BTreeMap<String, Receipt>,
        fallback: Option<&str>,
        mut number: usize,
        dir: &Path,
    ) {
        let mut pending = FollowUps::default();
        let mut starts = items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| user_start(item).then_some(i))
            .peekable();
        while let Some(start) = starts.next() {
            let end = starts.peek().copied().unwrap_or(items.len());
            let turn = &items[start..end];
            number += 1;
            let receipt = session::receipt_key(turn).ok().and_then(|key| {
                receipts
                    .get(&format!("{key}:{number}"))
                    .or_else(|| receipts.get(&key))
            });
            let status = if end == items.len() { fallback } else { None };
            self.replay_turn(turn, receipt, status, dir, &mut pending);
        }
    }
    fn replay_turn(
        &mut self,
        items: &[Value],
        receipt: Option<&Receipt>,
        fallback: Option<&str>,
        dir: &Path,
        pending: &mut FollowUps,
    ) {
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
                let message = frabhand::instructions::user_text(&text);
                if images != 0 || pending.display(self, message).is_none() {
                    self.user_images(message, images);
                }
                show_changes(self, step);
            } else if role == Some("assistant") && !text.trim().is_empty() {
                self.reply(&text);
                answered = true;
            }
            visit_tools(item, &mut calls, |question, args, text| {
                if question {
                    self.question_receipt(text, &args, Some(pending));
                } else {
                    self.tool_end(&args, text, saved_output(dir, text));
                }
                answered = false;
                step += 1;
                show_changes(self, step);
            });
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

#[test]
fn only_reconnect_original_output_inside_the_session() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let folder = dir.join("outputs");
    std::fs::create_dir(&folder).unwrap();
    let path = folder.join("23-1.txt");
    let preview = |p: &Path| {
        format!(
            "first\n[output shortened; see {}]\nlast\n[exit 0 · 0.1s]",
            p.display()
        )
    };
    assert!(saved_output(dir, &preview(&path)).is_none());
    std::fs::write(&path, "first middle last").unwrap();
    assert_eq!(
        saved_output(dir, &preview(&path)).as_deref(),
        Some(path.as_path())
    );
    assert!(saved_output(dir, &preview(&folder.join("../outputs/23-1.txt"))).is_none());
    assert!(saved_output(dir, &preview(&dir.join("23-1.txt"))).is_none());
    #[cfg(unix)]
    {
        let link = folder.join("42-1.txt");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(saved_output(dir, &preview(&link)).is_none());
    }
}
