//! Chat Completions request shaping. Keep narrow provider and model compatibility rules separate
//! from the shared Responses and Anthropic wire paths.

use super::{Reply, array, read_call};
use crate::config::Config;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const DEEPSEEK: &[&str] = &[
    "deepseek-reasoner",
    "deepseek-r",
    "deepseek-v3.2",
    "deepseek-v4",
    "deepseek-flash",
];
const KIMI: &[&str] = &["moonshot.ai", "moonshot.cn", "kimi.ai", "kimi.com"];
const ZAI: &[&str] = &["bigmodel.cn", "z.ai"];
const MINIMAX: &[&str] = &["minimax.io", "minimax.cn", "minimaxi.com"];
const QWEN: &[&str] = &["aliyuncs.com", "qwencloud.com"];

pub(crate) fn starts(value: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| value.starts_with(prefix))
}

pub(crate) fn on_host(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn hosted(host: &str, domains: &[&str]) -> bool {
    domains.iter().any(|domain| on_host(host, domain))
}

fn newer_model(slug: &str, family: &str, first: u8) -> bool {
    slug.strip_prefix(family)
        .and_then(|name| name.bytes().next())
        .is_some_and(|major| (first..=b'9').contains(&major))
}

fn effort(host: &str, slug: &str, level: &str) -> Value {
    let off = matches!(level, "none" | "off");
    let thinking = |kind| json!({"thinking":{"type":kind}});
    let plain = || json!({"reasoning_effort":level});
    let toggle = || thinking(if off { "disabled" } else { "enabled" });
    if on_host(host, "openrouter.ai") {
        json!({"reasoning":{"effort":if off { "none" } else { level }}})
    } else if on_host(host, "mistral.ai") && slug.starts_with("deepseek-v4") {
        json!({"reasoning_effort":if off { "none" } else { level }})
    } else if on_host(host, "deepseek.com") || starts(slug, DEEPSEEK) {
        if !off && starts(slug, &["deepseek-v4", "deepseek-flash"]) {
            json!({"thinking":{"type":"enabled"},"reasoning_effort":level})
        } else {
            toggle()
        }
    } else if hosted(host, KIMI) || starts(slug, &["kimi-k2", "kimi-k3"]) {
        match slug {
            s if s.starts_with("kimi-k3") && !off => plain(),
            s if s.starts_with("kimi-k2.7") => thinking("enabled"),
            s if starts(s, &["kimi-k2.5", "kimi-k2.6"]) => toggle(),
            _ => json!({}),
        }
    } else if hosted(host, ZAI) || starts(slug, &["glm-4.5", "glm-4.6", "glm-4.7", "glm-5"]) {
        let always = starts(
            slug,
            &[
                "glm-5.3", "glm-5.4", "glm-5.5", "glm-5.6", "glm-5.7", "glm-5.8", "glm-5.9",
            ],
        );
        match (always, off) {
            (true, true) => thinking("enabled"),
            (_, false) if always || slug.starts_with("glm-5.2") => {
                json!({"thinking":{"type":"enabled"},"reasoning_effort":level})
            }
            _ => toggle(),
        }
    } else if hosted(host, MINIMAX) || starts(slug, &["minimax-m2", "minimax-m3"]) {
        match slug {
            "minimax-m4" if !off => plain(),
            s if s.starts_with("minimax-m3.1") => {
                if off {
                    json!({})
                } else {
                    plain()
                }
            }
            s if s.starts_with("minimax-m3") => thinking(if off { "disabled" } else { "adaptive" }),
            _ => json!({}),
        }
    } else if hosted(host, QWEN) {
        if !off && starts(slug, &["qwen3.8", "qwen4"]) {
            json!({"enable_thinking":true,"reasoning_effort":level})
        } else {
            json!({"enable_thinking":!off})
        }
    } else if on_host(host, "mistral.ai")
        || starts(
            slug,
            &["mistral-large-4", "mistral-medium-26", "mistral-medium-3"],
        )
    {
        match slug {
            s if s.starts_with("mistral-large-4") && !off => plain(),
            s if starts(s, &["mistral-medium-26", "mistral-medium-3"]) => {
                json!({"reasoning_effort":if off { "none" } else { level }})
            }
            _ => json!({}),
        }
    } else if on_host(host, "groq.com") && starts(slug, &["gpt-oss", "qwen3"]) {
        if off && slug.starts_with("gpt-oss") {
            json!({})
        } else {
            plain()
        }
    } else if (!off && on_host(host, "generativelanguage.googleapis.com"))
        || (starts(
            slug,
            &[
                "gemini-2.5",
                "gemini-3",
                "gemini-4",
                "o1",
                "o3",
                "o4",
                "gpt-5",
                "gpt-6",
                "grok-3-mini",
                "grok-4",
                "qwen3",
                "qwen4",
            ],
        ) && !(off && on_host(host, "generativelanguage.googleapis.com")))
    {
        plain()
    } else {
        json!({})
    }
}

fn mistral_id(ids: &mut BTreeMap<String, String>, value: &str) -> String {
    if let Some(id) = ids.get(value) {
        return id.clone();
    }
    let mut candidate: String = value
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(9)
        .collect();
    let take = 9 - candidate.chars().count();
    candidate.push_str(&data_encoding::HEXLOWER.encode(&Sha256::digest(value))[..take]);
    while ids.values().any(|id| *id == candidate) {
        candidate =
            data_encoding::HEXLOWER.encode(&Sha256::digest(format!("{candidate}x")))[..9].into();
    }
    ids.insert(value.into(), candidate.clone());
    candidate
}

fn cache_text(message: &mut Value) {
    let cache = json!({"type":"ephemeral"});
    let content = &mut message["content"];
    if let Some(text) = content.as_str().filter(|s| !s.is_empty()) {
        *content = json!([{"type":"text","text":text,"cache_control":cache}]);
    } else if let Some(last) = content.as_array_mut().and_then(|blocks| blocks.last_mut())
        && let Some(fields) = last.as_object_mut()
    {
        fields.entry("cache_control").or_insert(cache);
    }
}

fn text_content(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        text.into()
    } else {
        super::array(value)
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

// Normalize the outgoing copy only: users must be able to reopen their original transcript.
fn normalize(block: &mut Value) {
    let kind = block["type"].as_str().unwrap_or_default();
    let mut fixed = match kind {
        "input_text" | "output_text" if block["text"].is_string() => {
            json!({"type":"text","text":block["text"]})
        }
        "image_url"
            if block["image_url"]["url"]
                .as_str()
                .is_some_and(|s| !s.is_empty()) =>
        {
            return;
        }
        "image" | "image_url" | "input_image" => {
            let mut detail = &block["detail"];
            let url = if kind == "image" {
                let source = &block["source"];
                match (
                    source["type"].as_str(),
                    source["media_type"].as_str(),
                    source["data"].as_str(),
                ) {
                    (Some("url"), _, _) => source["url"].as_str().map(String::from),
                    (
                        Some("base64"),
                        Some(mime @ ("image/png" | "image/jpeg" | "image/gif" | "image/webp")),
                        Some(data),
                    ) if !data.is_empty() => Some(format!("data:{mime};base64,{data}")),
                    _ => None,
                }
            } else {
                let mut raw = &block["image_url"];
                while raw.is_object() {
                    detail = raw.get("detail").unwrap_or(detail);
                    if raw["url"].as_str().is_some_and(|s| !s.is_empty()) {
                        raw = &raw["url"];
                        break;
                    }
                    raw = &raw["image_url"];
                }
                raw.as_str().map(String::from)
            };
            if let Some(url) = url.filter(|s| !s.is_empty()) {
                let mut image = json!({"url":url});
                if matches!(detail.as_str(), Some("auto" | "low" | "high")) {
                    image["detail"] = detail.clone();
                }
                json!({"type":"image_url","image_url":image})
            } else {
                json!({"type":"text","text":"[harness] image not sent: missing or invalid image URL or source."})
            }
        }
        _ => return,
    };
    if let Some(cache) = block.get("cache_control") {
        fixed["cache_control"] = cache.clone();
    }
    *block = fixed;
}

pub(super) fn request(cfg: &Config, items: &[Value], prompt: &str, parameters: Value) -> Value {
    let url = reqwest::Url::parse(&cfg.api_base).ok();
    let host = url
        .as_ref()
        .and_then(reqwest::Url::host_str)
        .unwrap_or_default();
    let model = cfg.model.to_ascii_lowercase();
    let slug = model
        .rsplit('/')
        .next()
        .unwrap_or(&model)
        .split('@')
        .next()
        .unwrap_or(&model);
    let openrouter = on_host(host, "openrouter.ai");
    let mistral = on_host(host, "mistral.ai")
        || starts(
            slug,
            &["mistral", "codestral", "devstral", "ministral", "pixtral"],
        );
    let interleaved = on_host(host, "deepseek.com")
        || hosted(host, KIMI)
        || hosted(host, ZAI)
        || starts(slug, DEEPSEEK)
        || newer_model(slug, "deepseek-v", b'4')
        || newer_model(slug, "kimi-k", b'2')
        || newer_model(slug, "glm-", b'5')
        || starts(
            slug,
            &[
                "kimi-k2", "kimi-k3", "glm-4.5", "glm-4.6", "glm-4.7", "glm-5",
            ],
        );
    let setting = cfg.request.send_reasoning.as_ref();
    let sends = match setting {
        Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::String(s)) if matches!(s.as_str(), "off" | "never" | "false") => false,
        Some(Value::String(s)) if matches!(s.as_str(), "on" | "always" | "true") => true,
        _ => {
            interleaved
                || openrouter
                || hosted(host, MINIMAX)
                || hosted(host, QWEN)
                || newer_model(slug, "minimax-m", b'2')
                || newer_model(slug, "qwen", b'3')
                || slug.starts_with("qwq")
                || items.iter().any(|m| !m["reasoning_details"].is_null())
        }
    };
    let mut messages = vec![json!({"role":"system","content":prompt})];
    let mut ids = BTreeMap::new();
    for item in items {
        let mut message = item.clone();
        if let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) {
            parts.iter_mut().for_each(normalize);
        }
        match message["role"].as_str() {
            Some("assistant") => {
                let fields = message
                    .as_object_mut()
                    .expect("transcript items are objects");
                let has_calls =
                    !super::array(fields.get("tool_calls").unwrap_or(&Value::Null)).is_empty();
                if !sends {
                    for key in ["reasoning", "reasoning_content", "reasoning_details"] {
                        fields.remove(key);
                    }
                } else if interleaved && has_calls && !fields.contains_key("reasoning_content") {
                    let reasoning = fields
                        .get("reasoning")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    fields.insert("reasoning_content".into(), json!(reasoning));
                }
                if !has_calls
                    && fields
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .is_empty()
                    && !["reasoning", "reasoning_content", "reasoning_details"]
                        .iter()
                        .any(|k| fields.contains_key(*k))
                {
                    continue;
                }
                if message["content"].is_null() {
                    message["content"] = json!("");
                }
                if let Some(calls) = message["tool_calls"].as_array_mut().filter(|_| mistral) {
                    for call in calls {
                        if let Some(id) = call["id"].as_str() {
                            call["id"] = json!(mistral_id(&mut ids, id));
                        }
                    }
                }
            }
            Some("tool") => {
                message["content"] = json!(text_content(&message["content"]));
                if let Some(id) = message["tool_call_id"].as_str().filter(|_| mistral) {
                    message["tool_call_id"] = json!(mistral_id(&mut ids, id));
                }
            }
            Some("user") if mistral && messages.last().is_some_and(|m| m["role"] == "tool") => {
                messages.push(json!({"role":"assistant","content":"Done."}));
            }
            _ => (),
        }
        messages.push(message);
    }
    if openrouter && (model.contains("anthropic/") || slug.starts_with("claude-")) {
        cache_text(&mut messages[0]);
        if messages.len() > 1 {
            cache_text(messages.last_mut().expect("the system message is present"));
        }
    }
    let mut body = json!({"model":super::deployment(cfg),"messages":messages,"stream":cfg.stream,
        "tools":[{"type":"function","function":{"name":crate::shell::TOOL,
                "description":super::tool_description(),"parameters":parameters}}]});
    if cfg.stream {
        body["stream_options"] = json!({"include_usage":true});
    }
    if let Some(tokens) = cfg.max_output_tokens {
        let key = if starts(slug, &["o1", "o3", "o4", "gpt-5", "gpt-6"]) {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body[key] = json!(tokens);
    }
    let fields = body.as_object_mut().expect("request is an object");
    if let Some(level) = cfg.reasoning_effort.as_deref()
        && let Value::Object(fields_for_model) = effort(host, slug, level)
    {
        fields.extend(fields_for_model);
    }
    fields.extend(cfg.request.request_extra.clone());
    body
}

pub(super) fn decode(data: &Value, reply: &mut Reply) -> Result<()> {
    let choice = array(&data["choices"])
        .first()
        .context("missing Chat Completions choice")?;
    let mut message = choice["message"].clone();
    if !message.is_object() {
        bail!("missing assistant message");
    }
    reply.text = message["content"].as_str().unwrap_or_default().into();
    reply.incomplete = choice["finish_reason"] == "length";
    for call in message["tool_calls"].as_array_mut().into_iter().flatten() {
        if call.is_object() && call["id"].as_str().is_none_or(str::is_empty) {
            call["id"] = json!(format!("call_{}", uuid::Uuid::new_v4().simple()));
        }
        reply
            .calls
            .push(read_call(call, "id", &call["function"], "arguments")?);
    }
    reply.items.push(message);
    Ok(())
}
