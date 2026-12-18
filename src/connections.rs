//! Named provider profiles and saved model lists. Retain compatibility with flat settings
//! while keeping model choices tied to the connection that actually supplied them.

use crate::config::{self, Auth, Config, Settings};
use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use std::path::Path;

const KEYS: &[&str] = &[
    "provider",
    "gateway",
    "reasoning_effort",
    "model",
    "api_base",
    "auth",
    "api_key_env",
    "request_extra",
    "context_window",
    "max_output_tokens",
    "image_max_bytes",
    "model_options",
    "accounts",
    "service_tier",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "retry_budget_s",
    "bash_timeout_s",
    "compaction",
    "shell_environment_policy",
];

fn flat(settings: &Map<String, Value>) -> Map<String, Value> {
    KEYS.iter()
        .filter_map(|key| Some(((*key).to_owned(), settings.get(*key)?.clone())))
        .collect()
}

pub(crate) fn active_id(document: &Map<String, Value>) -> &str {
    document
        .get("active_connection")
        .and_then(Value::as_str)
        .filter(|id| {
            document
                .get("connections")
                .and_then(|profiles| profiles.get(*id))
                .is_some_and(Value::is_object)
        })
        .unwrap_or("current")
}

fn profiles(document: &Map<String, Value>) -> (String, Map<String, Value>) {
    let mut profiles = document
        .get("connections")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let id = active_id(document);
    let profile = profiles
        .entry(id)
        .or_insert_with(|| json!({"name":"Current connection"}));
    if !profile.is_object() {
        *profile = json!({"name":"Current connection"});
    }
    profile["config"] = json!(flat(document));
    (id.to_owned(), profiles)
}

fn stored_models(profile: &Value) -> Option<Vec<&str>> {
    let models = profile["models"]
        .as_array()
        .filter(|rows| !rows.is_empty())?;
    models
        .iter()
        .map(|name| name.as_str().filter(|name| !name.trim().is_empty()))
        .collect()
}

pub fn list(home: &Path) -> Result<Vec<(String, String)>> {
    let (_, profiles) = profiles(&config::document(home)?);
    Ok(profiles
        .into_iter()
        .filter_map(|(id, profile)| Some((id, profile["name"].as_str()?.to_owned())))
        .collect())
}

fn profile_config(profile: &Value, id: &str, trusted: bool) -> Result<Config> {
    let mut settings: Settings = serde_json::from_value(profile["config"].clone())?;
    settings.connection_id = Some(id.to_owned());
    Config::new(settings, Settings::default(), trusted)
}

pub fn pick(home: &Path, id: &str, trusted: bool) -> Result<Config> {
    let (_, profiles) = profiles(&config::document(home)?);
    profile_config(
        profiles.get(id).context("unknown connection profile")?,
        id,
        trusted,
    )
}

pub fn identity(config: &Config) -> Value {
    if let Some(gateway) = &config.connection_gateway {
        return json!([config.connection_id, gateway]);
    }
    let auth = if config.auth == Auth::Auto && !config.allows_plan_auth() {
        Auth::ApiKey
    } else {
        config.auth
    };
    json!([
        config.connection_id,
        config.provider,
        config.api_base.trim_end_matches('/'),
        config.api_key_env,
        auth
    ])
}

// A connection's saved choices must not be reused when the session is routed to a different account or endpoint.
fn matching_profile(home: &Path, cfg: &Config) -> Option<Value> {
    let id = cfg.connection_id.as_deref()?;
    let (_, mut profiles) = profiles(&config::document(home).ok()?);
    let profile = profiles.remove(id)?;
    let current = profile_config(&profile, id, cfg.trusted).ok()?;
    (identity(cfg) == identity(&current)).then_some(profile)
}

pub fn label(home: &Path, cfg: &Config) -> Option<String> {
    let profile = matching_profile(home, cfg)?;
    Some(
        profile["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(cfg.connection_id.as_deref()?)
            .to_owned(),
    )
}

pub fn saved_models(home: &Path, cfg: &Config) -> Option<Vec<String>> {
    Some(
        stored_models(&matching_profile(home, cfg)?)?
            .into_iter()
            .map(str::to_owned)
            .collect(),
    )
}

// Check under the settings lock: a resumed session may predate a profile or endpoint change.
pub(crate) fn remember_choice(home: &Path, cfg: &Config, model: bool, effort: bool) -> Result<()> {
    config::edit_document_if(home, |document| {
        let (active, profiles) = profiles(document);
        let current = profile_config(&profiles[&active], &active, cfg.trusted)?;
        if identity(cfg) != identity(&current) {
            return Ok(false);
        }
        if model {
            document.insert("model".into(), json!(cfg.model));
        }
        if effort {
            document.insert("reasoning_effort".into(), json!(cfg.reasoning_effort));
        }
        Ok(true)
    })
}

pub(crate) fn sync_active(data: &mut Map<String, Value>) {
    let id = active_id(data).to_owned();
    let config = flat(data);
    if let Some(profile) = data
        .get_mut("connections")
        .and_then(|rows| rows.get_mut(&id))
        .and_then(Value::as_object_mut)
    {
        profile.insert("config".into(), Value::Object(config));
    }
}
