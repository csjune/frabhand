//! Transcript conversion between provider formats. Pass through a common message representation
//! so switching providers does not require a bespoke conversion for every pair.

use crate::config::Provider;
use anyhow::{Context, Result};
use serde_json::{Value, json};

fn text(value: &Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| {
        super::array(value)
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    })
}

fn image(part: &Value) -> Option<String> {
    if let Some(url) = part["image_url"]
        .as_str()
        .or_else(|| part["image_url"]["url"].as_str())
    {
        return Some(url.into());
    }
    let source = &part["source"];
    if source["type"] == "url" {
        return source["url"].as_str().map(str::to_owned);
    }
    Some(format!(
        "data:{};base64,{}",
        source["media_type"].as_str()?,
        source["data"].as_str()?
    ))
}

fn as_responses_content(value: &Value, role: &str) -> Vec<Value> {
    let kind = if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    if let Some(value) = value.as_str() {
        return vec![json!({"type":kind,"text":value})];
    }
    super::array(value)
        .iter()
        .filter_map(|part| {
            if let Some(text) = part["text"].as_str() {
                return Some(json!({"type":kind,"text":text}));
            }
            (role == "user")
                .then(|| image(part))
                .flatten()
                .map(|url| json!({"type":"input_image","image_url":url}))
        })
        .collect()
}

fn message(output: &mut Vec<Value>, role: &str, content: Vec<Value>) {
    if !content.is_empty() {
        output.push(json!({"type":"message","role":role,"content":content}));
    }
}

// The intermediate representation keeps provider switches from depending on every pair of wire formats.
fn neutral(provider: Provider, items: &[Value]) -> Result<Vec<Value>> {
    let mut output = Vec::new();
    for item in items {
        if provider == Provider::OpenaiResponses {
            if matches!(
                item["type"].as_str(),
                Some("message" | "function_call" | "function_call_output")
            ) {
                output.push(item.clone());
            }
            continue;
        }
        let role = item["role"].as_str().unwrap_or_default();
        if role == "tool" {
            output.push(json!({"type":"function_call_output","call_id":item["tool_call_id"],"output":text(&item["content"])}));
            continue;
        }
        if provider == Provider::Anthropic {
            let mut content = Vec::new();
            for part in super::array(&item["content"]) {
                match part["type"].as_str() {
                    Some("tool_use") => {
                        message(&mut output, role, std::mem::take(&mut content));
                        output.push(
                            json!({"type":"function_call","call_id":part["id"],"name":part["name"],
                            "arguments":serde_json::to_string(&part["input"])?}),
                        );
                    }
                    Some("tool_result") => {
                        message(&mut output, role, std::mem::take(&mut content));
                        output.push(
                            json!({"type":"function_call_output","call_id":part["tool_use_id"],
                            "output":text(&part["content"])}),
                        );
                    }
                    _ => content.extend(as_responses_content(&json!([part]), role)),
                }
            }
            message(&mut output, role, content);
        } else {
            message(
                &mut output,
                role,
                as_responses_content(&item["content"], role),
            );
            for call in super::array(&item["tool_calls"]) {
                output.push(json!({"type":"function_call","call_id":call["id"],"name":call["function"]["name"],
                    "arguments":call["function"]["arguments"]}));
            }
        }
    }
    Ok(output)
}

fn chat(items: &[Value]) -> Vec<Value> {
    let mut output: Vec<Value> = Vec::new();
    for item in items {
        match item["type"].as_str() {
            Some("message") => {
                let role = if item["role"] == "assistant" {
                    "assistant"
                } else {
                    "user"
                };
                let parts = super::array(&item["content"]);
                let content = if parts.iter().any(|p| p["type"] == "input_image") {
                    json!(
                        parts
                            .iter()
                            .filter_map(|part| {
                                if let Some(url) = image(part) {
                                    Some(json!({"type":"image_url","image_url":{"url":url}}))
                                } else {
                                    part["text"]
                                        .as_str()
                                        .map(|text| json!({"type":"text","text":text}))
                                }
                            })
                            .collect::<Vec<_>>()
                    )
                } else {
                    json!(text(&item["content"]))
                };
                output.push(json!({"role":role,"content":content}));
            }
            Some("function_call") => {
                let append = output
                    .last()
                    .is_some_and(|last| last["role"] == "assistant");
                if !append {
                    output.push(json!({"role":"assistant","content":""}));
                }
                let last = output
                    .last_mut()
                    .expect("an assistant message was inserted");
                if !last["tool_calls"].is_array() {
                    last["tool_calls"] = json!([]);
                }
                last["tool_calls"].as_array_mut().expect("tool call list").push(json!({
                    "type":"function","id":item["call_id"],"function":{"name":item["name"],"arguments":item["arguments"]}
                }));
            }
            Some("function_call_output") => output
                .push(json!({"role":"tool","tool_call_id":item["call_id"],
                "content":text(&item["output"])})),
            _ => (),
        }
    }
    output
}

fn anthropic(items: &[Value]) -> Result<Vec<Value>> {
    let mut output: Vec<Value> = Vec::new();
    for item in items {
        let (role, blocks) = match item["type"].as_str() {
            Some("message") => {
                let role = if item["role"] == "assistant" {
                    "assistant"
                } else {
                    "user"
                };
                let content: Vec<_> = super::array(&item["content"]).iter().filter_map(|part| {
                    if let Some(text) = part["text"].as_str() {
                        return Some(json!({"type":"text","text":text}));
                    }
                    let url = image(part)?;
                    if let Some((kind, data)) = url.strip_prefix("data:").and_then(|url| url.split_once(";base64,")) {
                        Some(json!({"type":"image","source":{"type":"base64","media_type":kind,"data":data}}))
                    } else if url.starts_with("https://") || url.starts_with("http://")
                        || url.starts_with(crate::image_blobs::PREFIX) {
                        Some(json!({"type":"image","source":{"type":"url","url":url}}))
                    } else { None }
                }).collect();
                (role, content)
            }
            Some("function_call") => (
                "assistant",
                vec![
                    json!({"type":"tool_use","id":item["call_id"],"name":item["name"],
                "input":serde_json::from_str::<Value>(item["arguments"].as_str().unwrap_or("{}"))
                    .context("invalid saved tool arguments")?}),
                ],
            ),
            Some("function_call_output") => (
                "user",
                vec![json!({"type":"tool_result","tool_use_id":item["call_id"],
                "content":text(&item["output"])})],
            ),
            _ => continue,
        };
        if blocks.is_empty() {
            continue;
        }
        let group_calls = item["type"] == "function_call";
        let group_results = item["type"] == "function_call_output";
        if let Some(last) = output.last_mut().filter(|last| {
            last["role"] == role
                && (group_calls
                    || (group_results
                        && super::array(&last["content"])
                            .iter()
                            .all(|block| block["type"] == "tool_result")))
        }) {
            last["content"]
                .as_array_mut()
                .expect("converted content is an array")
                .extend(blocks);
        } else {
            output.push(json!({"role":role,"content":blocks}));
        }
    }
    Ok(output)
}

pub fn convert(items: &[Value], from: Provider, to: Provider) -> Result<Vec<Value>> {
    if from.transcript() == to.transcript() {
        return Ok(items.to_vec());
    }
    let neutral = neutral(from.transcript(), items)?;
    match to.transcript() {
        Provider::OpenaiResponses => Ok(neutral),
        Provider::Anthropic => anthropic(&neutral),
        _ => Ok(chat(&neutral)),
    }
}
