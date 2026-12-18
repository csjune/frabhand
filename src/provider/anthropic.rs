//! Anthropic Messages, including the Vertex-specific wire envelope.
use super::{Reply, array, chat, deployment, read_call, tool_description};
use crate::config::{Auth, Config};
use anyhow::{Context, Result};
use serde_json::{Value, json};

pub(super) fn request(cfg: &Config, items: &[Value], prompt: &str, parameters: Value) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    for item in items {
        let blocks: Vec<_> = array(&item["content"])
            .iter()
            .filter(|block| match block["type"].as_str() {
                Some("thinking") => block["signature"].as_str().is_some_and(|s| !s.is_empty()),
                Some("redacted_thinking") => block["data"].as_str().is_some_and(|s| !s.is_empty()),
                Some("text") => block["text"].as_str().is_some_and(|s| !s.is_empty()),
                _ => true,
            })
            .cloned()
            .collect();
        if blocks.is_empty() {
            continue;
        }
        if let Some(last) = messages
            .last_mut()
            .filter(|last| last["role"] == item["role"])
            .and_then(|last| last["content"].as_array_mut())
        {
            last.extend(blocks);
        } else {
            messages.push(json!({"role":item["role"],"content":blocks}));
        }
    }
    let model = cfg
        .model
        .find("claude-")
        .map_or(cfg.model.as_str(), |at| &cfg.model[at..]);
    let old_model = chat::starts(
        model,
        &[
            "claude-haiku-4-5",
            "claude-sonnet-4-5",
            "claude-opus-4-5",
            "claude-opus-4-1",
            "claude-opus-4-0",
            "claude-sonnet-4-0",
            "claude-3",
        ],
    );
    let mut body = json!({"model":deployment(cfg),"system":prompt,"messages":messages,"stream":cfg.stream,
                "max_tokens":cfg.max_output_tokens.unwrap_or(if old_model {64_000} else {128_000}),
                "cache_control":{"type":"ephemeral"},
                "tools":[{"name":crate::shell::TOOL,
                "description":tool_description(),"input_schema":parameters,
                    "eager_input_streaming":true}]});
    if !old_model {
        let effort = cfg.reasoning_effort.as_deref().unwrap_or("medium");
        if matches!(effort, "none" | "off") {
            body["thinking"] = json!({"type":"disabled"});
        } else {
            body["thinking"] = json!({"type":"adaptive"});
            if cfg.request.reasoning_summary.is_some() {
                body["thinking"]["display"] = json!("summarized");
            }
            body["output_config"] = json!({"effort":effort});
        }
    }
    if cfg.request.parallel_tool_calls == Some(false) {
        body["tool_choice"] = json!({"type":"auto","disable_parallel_tool_use":true});
    }
    if cfg.auth == Auth::Google {
        crate::vertex::wire_body(body)
    } else {
        body
    }
}

pub(super) fn decode(data: &Value, reply: &mut Reply) -> Result<()> {
    let content = data["content"]
        .as_array()
        .context("missing Anthropic content")?;
    reply.incomplete = data["stop_reason"] == "max_tokens";
    for block in content {
        match block["type"].as_str() {
            Some("tool_use") => reply.calls.push(read_call(block, "id", block, "input")?),
            Some("text") => reply
                .text
                .push_str(block["text"].as_str().unwrap_or_default()),
            _ => (),
        }
    }
    reply
        .items
        .push(json!({"role":"assistant","content":content}));
    Ok(())
}
