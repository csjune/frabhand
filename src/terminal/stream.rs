use super::{Value, View, clean};
use serde::Deserialize;
use std::sync::{Arc, Mutex};

// The provider callback is synchronous. Block neither the runtime nor cancellation on a slow
// terminal. Coalesce only adjacent deltas, and drain once per frame and before the receipt.
#[derive(Clone, Default)]
pub(super) struct Events(Arc<Mutex<Vec<Value>>>);

impl Events {
    pub fn push(&self, event: Value) {
        let mut pending = self.0.lock().unwrap();
        if matches!(
            event["type"].as_str(),
            Some("text_delta" | "tool_output" | "reasoning_delta")
        ) && let Some(last) = pending.last_mut()
            && last["type"] == event["type"]
            && let Some(Value::String(text)) = last.get_mut("text")
            && let Some(delta) = event["text"].as_str()
        {
            text.push_str(delta);
        } else {
            pending.push(event);
        }
    }

    pub fn drain(&self, view: &mut View) {
        let batch = std::mem::take(&mut *self.0.lock().unwrap());
        for event in batch {
            view.on_event(event);
        }
    }
}

impl View {
    pub(super) fn commit_steers(&mut self, count: usize) {
        for _ in 0..count.min(self.steering.len()) {
            if let Some(Some(line)) = self.steering.pop_front() {
                self.user(&line);
            }
        }
    }

    pub(super) fn commit_response(&mut self, event: &Value) {
        let Some(text) = event["text"].as_str() else {
            return self.commit_live(None);
        };
        let mut start = 0;
        if let Some(boundaries) = event.get("steers")
            && let Ok(steers) = Vec::<(usize, usize)>::deserialize(boundaries)
        {
            // The server may reject one input but accept a later one in the same response.
            for (removed, (end, index)) in steers.into_iter().enumerate() {
                if let Some(part) = text.get(start..end)
                    && let Some(slot) = index.checked_sub(removed)
                    && let Some(Some(line)) = self.steering.remove(slot)
                {
                    self.commit_live(Some(part));
                    self.user(&line);
                    start = end;
                }
            }
        }
        self.commit_live(Some(&text[start..]));
    }
}

pub(super) struct Retry {
    until: f64,
    detail: String,
}

impl Retry {
    pub fn new(event: &Value) -> Self {
        let until = event["retry_at"].as_f64().unwrap_or_else(|| {
            frabhand::session::now() + event["wait_s"].as_f64().unwrap_or_default()
        });
        let layer = event["layer"].as_str().unwrap_or("request");
        let reason = match (layer, event["status"].as_u64()) {
            ("usage_limit", _) => "ChatGPT plan usage limit reached".to_owned(),
            (_, Some(code)) => format!("HTTP {code}"),
            ("connection", _) => "Waiting for network".into(),
            _ => clean(event["reason"].as_str().unwrap_or_default())
                .lines()
                .next()
                .unwrap_or("")
                .into(),
        };
        let mut detail = reason;
        if let Some(n) = event["attempt"].as_u64() {
            detail.push_str(&format!(" · {layer} retry {n}"));
            if let Some(max) = event["max_retries"].as_u64() {
                detail.push_str(&format!("/{max}"));
            }
        }
        Self { until, detail }
    }
    pub fn label(&self, now: f64) -> String {
        let wait = (self.until - now).ceil().max(0.) as u64;
        if wait == 0 {
            format!("Retrying now · {}", self.detail)
        } else {
            format!("Retrying in {wait}s · {}", self.detail)
        }
    }
}

use super::{Tone, markdown::Markdown};

// A blank line inside a fence or list is not a block boundary. Only freeze complete
// top-level blocks; the provider's canonical text is still parsed as a whole at completion.
#[derive(Default)]
pub(super) struct Live {
    pub source: String,
    filter: super::ansi::Filter,
    frozen: Vec<Markdown>,
    offset: usize,
    tail: Option<Markdown>,
    pub cache: super::syntax::Cache,
}

impl Live {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn is_empty(&self) -> bool {
        self.source.is_empty()
    }
    pub fn append(&mut self, text: &str) {
        use pulldown_cmark::{Event, Options, Parser};
        self.filter.append(&mut self.source, text);
        let pending = &self.source[self.offset..];
        if pending.contains("\n\n") {
            let mut depth = 0usize;
            let mut split = 0;
            for (ev, range) in Parser::new_ext(pending, Options::ENABLE_TABLES).into_offset_iter() {
                match ev {
                    Event::Start(_) => depth += 1,
                    Event::End(_) => depth -= 1,
                    _ => continue,
                }
                if depth == 0
                    && pending[range.end..].starts_with('\n')
                    && pending[..range.end].ends_with('\n')
                {
                    split = range.end + 1;
                }
            }
            if split != 0 {
                self.frozen.push(super::markdown::cached(
                    &pending[..split],
                    &mut self.cache,
                    self.offset,
                ));
                self.offset += split;
            }
        }
        self.tail = Some(super::markdown::cached(
            &self.source[self.offset..],
            &mut self.cache,
            self.offset,
        ));
    }
    pub fn refresh(&mut self) -> bool {
        let mut changed = false;
        for part in self.frozen.iter_mut().chain(self.tail.iter_mut()) {
            changed |= part.refresh();
        }
        changed
    }
    pub fn rows(&self, width: usize, limit: usize, continued: bool) -> Vec<(String, Tone)> {
        let mut rows = Vec::new();
        for (i, block) in self
            .frozen
            .iter()
            .enumerate()
            .chain(self.tail.iter().map(|tail| (self.frozen.len(), tail)))
            .rev()
        {
            if rows.len() >= limit || block.is_empty() {
                continue;
            }
            let first = (i == 0).then_some(super::reply_lead(continued));
            let parts = block.block_rows(width, limit - rows.len(), first);
            rows.extend(parts.into_iter().rev());
            if i > 0 && rows.len() < limit {
                rows.push((" │".into(), Tone::Gap));
            }
            if rows.len() == limit {
                break;
            }
        }
        rows.reverse();
        rows
    }
}

#[test]
fn live_blocks_preserve_fenced_blank_lines_and_styles() {
    let mut live = Live::default();
    live.append("first\n\n```rust\nfn main() {\n\n");
    assert_eq!(live.frozen.len(), 1);
    live.append("}\n```\n\n**끝**");
    let rows = live.rows(50, 20, false);
    assert_eq!(rows.first().unwrap().0, " ╭─ first");
    let (text, Tone::Reply(spans)) = rows.last().unwrap() else {
        panic!()
    };
    assert_eq!(&text[spans[0].range.clone()], "끝");
    assert_eq!(live.rows(50, 1, false).len(), 1);
}

#[test]
#[ignore = "manual release benchmark; run alone with --ignored --nocapture"]
fn measure_fenced_code() {
    use super::markdown::markdown;
    use std::{hint::black_box, time::Instant};
    let lines = "let score = 42; // 한글\n".repeat(100);
    let source = format!("```rs\n{lines}```");
    let render = || {
        let mut md = markdown(&source);
        md.wait();
        black_box(md);
    };
    let start = Instant::now();
    render();
    println!("cold fence: {:?}", start.elapsed());
    let start = Instant::now();
    for _ in 0..50 {
        render();
    }
    println!("warm fence: {:?}", start.elapsed() / 50);
    let start = Instant::now();
    for _ in 0..10 {
        let mut live = Live::default();
        live.append("```rs\n");
        for line in lines.split_inclusive('\n') {
            live.append(line);
            live.tail.as_mut().unwrap().wait();
        }
        live.append("```");
        live.tail.as_mut().unwrap().wait();
        black_box(live);
    }
    println!("streamed fence: {:?}", start.elapsed() / 10);
}

#[test]
fn empty_fragments_keep_the_same_blank_rows_when_the_stream_finishes() {
    let mut live = Live::default();
    for chunk in [
        "first\n\n",
        "```\n```\n\n",
        "<!-- note\nhidden\n-->\n\n",
        "**last**",
    ] {
        live.append(chunk);
    }
    let reply = super::markdown::markdown(&live.source);
    for limit in 0..=10 {
        let text = |rows: Vec<(String, Tone)>| rows.into_iter().map(|r| r.0).collect::<Vec<_>>();
        assert_eq!(
            text(live.rows(48, limit, false)),
            text(reply.rows(48, limit))
        );
    }
}
