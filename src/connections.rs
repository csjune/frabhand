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
    crate::shell::TIMEOUT_KEY,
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

pub struct Alternative {
    pub name: String,
    pub config: Config,
    pub models: Option<Vec<String>>,
}

/// Read all saved routes from one settings snapshot. A malformed profile must not hide the others.
pub fn alternatives(home: &Path, current: &Config) -> Result<Vec<Alternative>> {
    let doc = config::document(home)?;
    if !doc.contains_key("connections") {
        return Ok(Vec::new());
    }
    let (_, profiles) = profiles(&doc);
    Ok(profiles
        .into_iter()
        .filter_map(|(id, p)| {
            if id == current.connection_id.as_deref().unwrap_or("current")
                || id.chars().any(char::is_control)
            {
                return None;
            }
            let cfg = profile_config(&p, &id, current.trusted)
                .ok()?
                .interactive(true);
            let name = p["name"].as_str().unwrap_or(&id).to_string();
            let rows =
                stored_models(&p).map(|names| names.into_iter().map(str::to_string).collect());
            Some(Alternative {
                name,
                config: cfg,
                models: rows,
            })
        })
        .collect())
}

/// Move only the route; never relax the conversation's cost, command or project policy.
pub fn preserve_session_policy(current: &Config, target: &mut Config) {
    target.auto_resume_usage_limit = current.auto_resume_usage_limit;
    // A route can impose a stricter ceiling of its own. None means unlimited, not zero.
    target.max_turns = current.max_turns.into_iter().chain(target.max_turns).min();
    target.stream = current.stream;
    target.runtime.request_user_input = current.runtime.request_user_input;
    target.request.cache_instructions = current.request.cache_instructions;
    target.mid_turn_steering = current.mid_turn_steering;
    target.trusted = current.trusted;
    target.runtime.max_cost_usd = current
        .runtime
        .max_cost_usd
        .into_iter()
        .chain(target.runtime.max_cost_usd)
        .reduce(f64::min);
    target.runtime.status_line = current.runtime.status_line;
    target.runtime.progress_updates = current.runtime.progress_updates;
    target.runtime.tool_output_max_chars = current.runtime.tool_output_max_chars;
    target
        .runtime
        .shell_environment_policy
        .clone_from(&current.runtime.shell_environment_policy);
    target.bash_timeout_s = current.bash_timeout_s;
    if identity(current) == identity(target) && target.runtime.pricing_per_token.is_none() {
        target
            .runtime
            .pricing_per_token
            .clone_from(&current.runtime.pricing_per_token);
    }
}

pub fn routed_model(
    home: &Path,
    current: &Config,
    mut target: Config,
    model: &str,
) -> Result<Config> {
    preserve_session_policy(current, &mut target);
    if target.model_options.is_empty() && current.reasoning_effort.is_some() {
        target
            .reasoning_effort
            .clone_from(&current.reasoning_effort);
    }
    crate::models::selection(home, target, Some(model), None)
}
