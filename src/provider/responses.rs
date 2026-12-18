//! OpenAI Responses wire format, shared by HTTP and WebSocket transports.
use super::{Reply, array, deployment, read_call, tool_description};
use crate::config::Config;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

// Replayed done events replace only the same explicit index in this response.
// A missing index specifies arrival order, not an identity.
#[derive(Default)]
pub(super) struct Output {
    ordered: Vec<(u64, Value)>,
    indexed: HashMap<u64, usize>,
}

impl Output {
    pub(super) fn push(&mut self, event: &Value) {
        let index = event["output_index"].as_u64();
        let item = event["item"].clone();
        if let Some(&slot) = index.and_then(|key| self.indexed.get(&key)) {
            self.ordered[slot].1 = item;
        } else {
            let slot = self.ordered.len();
            if let Some(key) = index {
                self.indexed.insert(key, slot);
            }
            self.ordered.push((index.unwrap_or(slot as u64), item));
        }
    }

    pub(super) fn finish(mut self, response: &mut Value) {
        if !self.ordered.is_empty() && response.is_object() {
            self.ordered.sort_by_key(|(position, _)| *position);
            response["output"] =
                Value::Array(self.ordered.into_iter().map(|(_, item)| item).collect());
        }
    }
}

impl Reply {
    pub(crate) fn prune_removed(&self, history: &mut Vec<Value>, keep_new: bool) {
        let mut removed: HashSet<_> = self
            .transformations
            .iter()
            .filter(|entry| entry["type"] == "reasoning" && entry["action"] == "removed")
            .filter_map(|entry| entry["id"].as_str().filter(|id| !id.is_empty()))
            .collect();
        if removed.is_empty() {
            return;
        }
        if keep_new {
            for item in &self.items {
                if item["type"] == "reasoning"
                    && let Some(id) = item["id"].as_str()
                {
                    removed.remove(id);
                }
            }
        }
        history.retain(|item| {
            item["type"] != "reasoning"
                || !item["id"].as_str().is_some_and(|id| removed.contains(id))
        });
    }
}

pub(super) fn timing(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("reasoning_deadline" | "current_time_reminder" | "clock_call" | "clock_call_output")
    )
}

pub(crate) fn latest_deadline(items: &[Value]) -> Option<&Value> {
    items.iter().rev().find(|item| {
        item["type"] == "reasoning_deadline"
            && item["deadline"].as_str().is_some_and(|s| !s.is_empty())
    })
}

pub(super) fn request(
    cfg: &Config,
    items: &[Value],
    prompt: &str,
    session: &str,
    plan: bool,
    parameters: Value,
) -> Value {
    // A mid-turn edit can remove a call even before its result is appended. With store=false
    // each output must match an earlier call in this request, not just in the saved history.
    let hosted = !plan
        && cfg.supports_hosted_clock()
        && cfg.reasoning_effort.as_deref() == Some("persistent");
    let mut pending = HashSet::new();
    let items: Vec<_> = items
        .iter()
        .filter(|item| hosted || !timing(item))
        .filter(|item| match item["type"].as_str() {
            Some("reasoning") => item["encrypted_content"].is_string(),
            Some("function_call") => item["call_id"]
                .as_str()
                .is_some_and(|id| pending.insert(id)),
            Some("function_call_output") => item["call_id"]
                .as_str()
                .is_some_and(|id| pending.remove(id)),
            _ => true,
        })
        .cloned()
        .map(|mut item| {
            if matches!(
                item["type"].as_str(),
                Some("message" | "reasoning" | "function_call")
            ) && let Some(map) = item.as_object_mut()
            {
                map.remove("id");
            }
            item
        })
        .collect();
    let mut body = json!({"model":deployment(cfg),"instructions":prompt,"input":items,"stream":cfg.stream || plan,
                "store":false,"include":["reasoning.encrypted_content"],
                "parallel_tool_calls":cfg.request.parallel_tool_calls.unwrap_or(true),
                "tools":[{"type":"function","name":crate::shell::TOOL,
                "description":tool_description(),"parameters":parameters}]});
    // Astra can reuse a stable developer prefix. Never change the saved conversation or clock layout.
    if cfg
        .request
        .cache_instructions
        .unwrap_or_else(|| cfg.allows_plan_auth() && cfg.connection_gateway.is_none())
        && body["model"] == "gpt-6.3-astra"
        && !hosted
        && !prompt.is_empty()
    {
        body["input"]
            .as_array_mut()
            .unwrap()
            .insert(0, super::note(cfg.provider, prompt));
        body["instructions"] = json!("");
    }
    if cfg.request.prompt_cache_key.unwrap_or(true) {
        body["prompt_cache_key"] = json!(session);
    }
    if let Some(tier) = cfg.responses_service_tier(plan) {
        body["service_tier"] = json!(tier);
    }
    if hosted {
        body["reasoning"] = json!({"experimental":{"persistent":{"deadline":"24h"}}});
        body["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"clock"}));
    } else {
        let effort = cfg
            .reasoning_effort
            .as_deref()
            .filter(|&v| v != "persistent")
            .unwrap_or("medium");
        body["reasoning"] = json!({"effort":effort});
    }
    if let Some(summary) = &cfg.request.reasoning_summary {
        body["reasoning"]["summary"] = json!(summary);
    }
    if let Some(tokens) = cfg.max_output_tokens.filter(|_| !plan) {
        body["max_output_tokens"] = json!(tokens);
    }
    body
}

pub(super) fn decode(data: &Value, reply: &mut Reply, accepted: &[usize]) -> Result<()> {
    if data["incomplete_details"]["reason"] == "reasoning_deadline_exceeded"
        || data["error"]["code"] == "reasoning_deadline_exceeded"
    {
        bail!("The Persistent reasoning deadline expired.");
    }
    if data["status"] == "failed" {
        bail!("model reported a failed response");
    }
    reply.transformations = array(&data["input_transformations"]).to_vec();
    reply.incomplete = data["status"] == "incomplete";
    for item in array(&data["output"]) {
        match item["type"].as_str() {
            Some("function_call") => {
                reply
                    .calls
                    .push(read_call(item, "call_id", item, "arguments")?);
                reply.items.push(item.clone());
            }
            Some("message") if item["role"] == "user" => {
                // A chained response contains the accepted inputs between assistant replies.
                if let Some(&index) = accepted.get(reply.steers.len()) {
                    reply.steers.push((reply.text.len(), index));
                }
                reply.items.push(item.clone());
            }
            Some("message") => {
                for block in array(&item["content"]) {
                    if let Some(text) = block["text"].as_str().or_else(|| block["refusal"].as_str())
                    {
                        reply.text.push_str(text);
                    }
                }
                let mut item = item.clone();
                if let Some(m) = item.as_object_mut() {
                    m.remove("status");
                }
                reply.items.push(item);
            }
            _ if timing(item) => reply.items.push(item.clone()),
            Some("reasoning") if item["encrypted_content"].is_string() => {
                reply.items.push(item.clone())
            }
            _ => (),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Provider,
        provider::{Assembly, decode},
    };

    #[test]
    fn mixed_done_events_do_not_replace_unindexed_items_or_replay_tools() {
        let mut a = Assembly::default();
        let call = json!({"type":"function_call","name":"bash","call_id":"call","arguments":"{}"});
        let msg = json!({"type":"message","phase":"commentary","content":[{"type":"output_text","text":"A"}]});
        for event in [
            json!({"type":"response.output_item.done","item":msg}),
            json!({"type":"response.output_item.done","item":msg}),
            json!({"type":"response.output_item.done","output_index":1,"item":call}),
            json!({"type":"response.output_item.done","output_index":1,"item":call}),
            json!({"type":"response.completed","response":{"output":[call,call]}}),
        ] {
            a.event(
                Provider::OpenaiResponses,
                &serde_json::to_vec(&event).unwrap(),
                None,
                &mut |_| {},
            )
            .unwrap();
        }
        let reply = decode(
            Provider::OpenaiResponses,
            a.finish(Provider::OpenaiResponses).unwrap(),
        )
        .unwrap();
        assert_eq!(reply.calls.len(), 1);
        assert_eq!(reply.text, "AA");
        assert_eq!(reply.items[0]["phase"], "commentary");
    }

    #[test]
    fn remove_only_discarded_reasoning_including_on_an_empty_retry() {
        let kept = json!({"type":"reasoning","id":"keep","encrypted_content":"test"});
        let mut reply = decode(
            Provider::OpenaiResponses,
            json!({"input_transformations":[
            {"type":"reasoning","id":"old","action":"removed"},
            {"type":"reasoning","id":"keep","action":"removed"},
            {"type":"reasoning","id":"other","action":"unchanged"},null],"output":[kept]}),
        )
        .unwrap();
        let mut history = vec![
            json!({"type":"reasoning","id":"old"}),
            kept.clone(),
            json!({"type":"message","id":"old"}),
            json!({"type":"reasoning","id":"other"}),
        ];
        reply.prune_removed(&mut history, true);
        assert_eq!(history.len(), 3);
        assert_eq!(history[0], kept);
        reply.items.clear();
        reply.prune_removed(&mut history, false);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0]["type"], "message");
    }
}

#[test]
fn hosted_clock_replays_the_original_cutoff_only_for_native_requests() {
    use crate::config::{Auth, Provider, Settings};
    let mut cfg = Config::new(
        Settings {
            model: Some("gpt-6.3-astra".into()),
            auth: Some(Auth::ApiKey),
            reasoning_effort: Some("persistent".into()),
            ..Default::default()
        },
        Settings::default(),
        false,
    )
    .unwrap();
    let deadline = json!({"type":"reasoning_deadline","deadline":"2026-01-01T00:00:00Z"});
    let items = json!([deadline,{"type":"clock_call"},{"type":"clock_call_output"},{"type":"current_time_reminder"}]);
    let reply = super::decode(Provider::OpenaiResponses, json!({"output":items})).unwrap();
    assert_eq!(latest_deadline(&reply.items), Some(&deadline));
    let body = |cfg: &Config| super::request(cfg, &reply.items, "", "", false);
    assert_eq!(body(&cfg)["tools"][1], json!({"type":"clock"}));
    assert_eq!(
        body(&cfg)["reasoning"],
        json!({"experimental":{"persistent":{"deadline":"24h"}}})
    );
    assert_eq!(body(&cfg)["input"], items);
    for (base, effort) in [
        ("https://api.openai.com/v1", "high"),
        ("https://example.invalid/v1", "persistent"),
    ] {
        cfg.api_base = base.into();
        cfg.reasoning_effort = Some(effort.into());
        assert_eq!(body(&cfg)["input"], json!([]));
        assert_eq!(body(&cfg)["tools"].as_array().unwrap().len(), 1);
    }
    let expired = json!({"status":"incomplete","incomplete_details":{"reason":"reasoning_deadline_exceeded"}});
    assert!(
        super::decode(Provider::OpenaiResponses, expired)
            .err()
            .unwrap()
            .to_string()
            .contains("expired")
    );
}

#[test]
fn instruction_prefix_defaults_to_direct_astra_only_and_respects_opt_out() {
    let mut cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    cfg.model = "gpt-6.3-astra".into();
    let body = |cfg: &Config| {
        super::request(
            cfg,
            &[json!({"role":"user","content":"test"})],
            "fixed",
            "s",
            false,
        )
    };
    cfg.api_base = crate::config::OPENAI_BASE.into();
    assert_eq!(body(&cfg)["instructions"], "");
    cfg.request.cache_instructions = Some(false);
    assert_eq!(body(&cfg)["instructions"], "fixed");
    cfg.request.cache_instructions = None;
    cfg.api_base = "https://gateway.invalid/v1".into();
    let original = body(&cfg);
    assert_eq!(original["instructions"], "fixed");
    cfg.request.cache_instructions = Some(true);
    assert_eq!(body(&cfg)["input"][1], original["input"][0]);
    cfg.api_base = crate::config::OPENAI_BASE.into();
    cfg.reasoning_effort = Some("persistent".into());
    assert_eq!(body(&cfg)["instructions"], "fixed");
    cfg.reasoning_effort = None;
    cfg.request.accounts.insert("gpt-".into(), "example".into());
    assert_eq!(body(&cfg)["instructions"], "fixed");
    cfg.model = "gpt-6.3-astra-other".into();
    cfg.request.accounts.clear();
    assert_eq!(body(&cfg)["instructions"], "fixed");
}
