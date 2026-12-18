//! Auxiliary title and follow-up generation. These requests do not add messages or tools to the
//! main conversation.

use crate::{auth, config::Config, provider};
use anyhow::{Result, ensure};
use reqwest::Client;
use serde_json::{Value, json};
use std::path::Path;

pub async fn complete(
    home: &Path,
    mut cfg: Config,
    store: &auth::Store,
    http: &Client,
    kind: &str,
    history: &str,
    session: &str,
) -> Result<String> {
    let prompt = if kind == "title" {
        "You name conversations. Given the start of one, reply with a title for it and nothing else: at most \
        six words, in the language the person writes in, without quotes, Markdown or a full stop. Do not call a tool."
    } else {
        "Suggest one short question or request that the user might type next. Write only the proposed message."
    };
    cfg.max_output_tokens = Some(192);
    cfg.reasoning_effort = Some("low".into());
    cfg.request.cache_instructions = Some(false);
    cfg.request.request_extra.clear();
    cfg.request.service_tier = None;
    cfg.chatgpt_fast = Some(false);
    cfg.request.reasoning_summary = None;
    cfg.mid_turn_steering = crate::config::SteeringSetting::Set(false);
    let billing = crate::usage::Auxiliary::start(home, &cfg, session).await?;
    let credential = store.credential(&cfg, false).await?;
    let input = provider::user_body(cfg.provider, history, &[]);
    let mut body = provider::request(
        &cfg,
        &[input],
        prompt,
        session,
        credential.kind == auth::Kind::Chatgpt,
    );
    if let Some(fields) = body.as_object_mut() {
        fields.remove("tool_choice");
        fields.insert("tools".into(), json!([]));
    }
    let reply = if cfg.provider == crate::config::Provider::Copilot {
        provider::send_copilot(home, body, |_| {}).await?
    } else {
        provider::send(http, &cfg, &credential, &body, session, |_| {}).await?
    };
    billing.record(home, &cfg, kind, &reply.usage)?;
    ensure!(
        reply.calls.is_empty() && !reply.incomplete,
        "incomplete suggestion"
    );
    let text: String = reply
        .text
        .trim()
        .lines()
        .next()
        .unwrap_or_default()
        .trim_matches(['"', '\'', '`'])
        .chars()
        .take(if kind == "title" { 80 } else { 300 })
        .collect();
    Ok(text)
}

pub fn prompt(rows: &[Value], kind: &str) -> String {
    if kind == "title" {
        let first = |role: &str, limit| -> String {
            rows.iter()
                .find(|row| row["role"] == role)
                .and_then(|row| row["text"].as_str())
                .unwrap_or_default()
                .trim()
                .chars()
                .take(limit)
                .collect()
        };
        let asked = first("user", 2000);
        let said = first("assistant", 1000);
        return if said.is_empty() {
            format!("The person wrote:\n{asked}")
        } else {
            format!("The person wrote:\n{asked}\n\nThe reply began:\n{said}")
        };
    }
    let selected: Vec<_> = rows
        .iter()
        .rev()
        .filter_map(|row| {
            let role = row["role"].as_str()?;
            let text = row["text"].as_str()?;
            matches!(role, "user" | "assistant").then(|| format!("{role}: {text}"))
        })
        .take(6)
        .collect();
    selected.into_iter().rev().collect::<Vec<_>>().join("\n\n")
}
