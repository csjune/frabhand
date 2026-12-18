//! Normalize only the edited working set. A call and its result can live in different
//! messages, and both messages can also contain text or other parallel exchanges.
use crate::config::Provider;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

// Visit tool records in transcript order, pruning empty envelopes only if we removed a record.
fn retain_tools(
    provider: Provider,
    items: &mut Vec<Value>,
    mut keep: impl FnMut(bool, &Value) -> bool,
) {
    items.retain_mut(|item| match provider.transcript() {
        Provider::OpenaiResponses => match item["type"].as_str() {
            Some("function_call") => keep(true, &item["call_id"]),
            Some("function_call_output") => keep(false, &item["call_id"]),
            _ => true,
        },
        Provider::Anthropic => {
            let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) else {
                return true;
            };
            let was_empty = parts.is_empty();
            parts.retain(|part| match part["type"].as_str() {
                Some("tool_use") => keep(true, &part["id"]),
                Some("tool_result") => keep(false, &part["tool_use_id"]),
                _ => true,
            });
            was_empty || !parts.is_empty()
        }
        _ if item["role"] == "tool" => keep(false, &item["tool_call_id"]),
        _ => {
            let Some(calls) = item.get_mut("tool_calls").and_then(Value::as_array_mut) else {
                return true;
            };
            let was_empty = calls.is_empty();
            calls.retain(|call| keep(true, &call["id"]));
            if was_empty || !calls.is_empty() {
                return true;
            }
            let fields = item.as_object_mut().expect("message with tool_calls");
            fields.remove("tool_calls");
            match &item["content"] {
                Value::Null => false,
                Value::String(text) => !text.is_empty(),
                Value::Array(parts) => !parts.is_empty(),
                _ => true,
            }
        }
    });
}

pub(crate) fn normalize(provider: Provider, before: &[Value], edited: &mut Vec<Value>) -> bool {
    // A call that already lacked an answer may have been interrupted. Leave it to repair().
    let mut interrupted = HashSet::new();
    for item in before {
        super::update(provider, item, &mut interrupted);
    }
    let mut pending = HashMap::new();
    let mut matched = Vec::new();
    retain_tools(provider, edited, |call, field| {
        let index = matched.len();
        matched.push(false);
        if let Some(id) = field.as_str().filter(|id| !id.is_empty()) {
            if call {
                pending.insert(id.to_owned(), index);
            } else if let Some(start) = pending.remove(id) {
                matched[start] = true;
                matched[index] = true;
            }
        }
        true
    });
    for (id, index) in pending {
        matched[index] = interrupted.contains(id.as_str());
    }
    if matched.iter().all(|keep| *keep) {
        return false;
    }
    let mut matched = matched.into_iter();
    retain_tools(provider, edited, |_, _| {
        matched.next().expect("same tool order")
    });
    true
}
