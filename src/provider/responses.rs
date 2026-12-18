//! OpenAI Responses wire format, shared by HTTP and WebSocket transports.
use super::{Reply, array, deployment, read_call, tool_description};
use crate::config::Config;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::HashSet;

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
    let mut pending = HashSet::new();
    let items: Vec<_> = items
        .iter()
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
                "tools":[{"type":"function","name":"bash","description":tool_description(),"parameters":parameters}]});
    if cfg.request.prompt_cache_key.unwrap_or(true) {
        body["prompt_cache_key"] = json!(session);
    }
    if let Some(tier) = cfg.responses_service_tier(plan) {
        body["service_tier"] = json!(tier);
    }
    // Like Codex, keep the picker name in settings and translate it only at the Responses boundary.
    let effort = match cfg.reasoning_effort.as_deref() {
        Some("persistent") => "disabled",
        Some(level) => level,
        None => "medium",
    };
    body["reasoning"] = json!({"effort":effort});
    if let Some(summary) = &cfg.request.reasoning_summary {
        body["reasoning"]["summary"] = json!(summary);
    }
    if let Some(tokens) = cfg.max_output_tokens.filter(|_| !plan) {
        body["max_output_tokens"] = json!(tokens);
    }
    body
}

pub(super) fn decode(data: &Value, reply: &mut Reply, accepted: &[usize]) -> Result<()> {
    if data["status"] == "failed" {
        bail!("model reported a failed response");
    }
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
            Some("reasoning") if item["encrypted_content"].is_string() => {
                reply.items.push(item.clone())
            }
            _ => (),
        }
    }
    Ok(())
}
