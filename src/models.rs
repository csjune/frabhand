//! Model discovery and cached capability metadata. Separate an offered model list from known
//! limits and effort choices so a refresh does not discard unrelated metadata.

use crate::{
    auth::Store,
    config::{self, Auth, Config, Provider},
    connections,
    session::{self, now},
    usage,
};
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Url};
use serde_json::{Map, Value, json};
use std::{fs, path::Path, sync::LazyLock, time::Duration};

const DEFAULT_CATALOG: &str = "https://models.dev/api.json";
const LEVELS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];
const SERVICE_HOSTS: &[(&str, &str)] = &[
    ("api.openai.com", "openai"),
    ("chatgpt.com", "openai"),
    ("api.anthropic.com", "anthropic"),
    ("generativelanguage.googleapis.com", "google"),
    ("api.x.ai", "xai"),
    ("api.groq.com", "groq"),
    ("api.mistral.ai", "mistral"),
    ("amazonaws.com", "amazon-bedrock"),
    ("openai.azure.com", "azure"),
    ("services.ai.azure.com", "azure-cognitive-services"),
    ("services.ai.azure.com", "azure"),
    ("aiplatform.googleapis.com", "google-vertex"),
    ("aiplatform.googleapis.com", "google-vertex-anthropic"),
];
static BUNDLED: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../FreeHand/src/freehand/model-metadata.json"))
        .expect("bundled model data is valid")
});

fn cached(home: &Path) -> Value {
    fs::read(home.join("models.json"))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn read_efforts(value: &Value) -> Option<Vec<&'static str>> {
    value
        .as_str()?
        .split_whitespace()
        .map(|level| LEVELS.iter().copied().find(|&known| known == level))
        .collect()
}

fn known_efforts(cache: &Value, cfg: &Config) -> Option<Vec<&'static str>> {
    let url = Url::parse(&cfg.api_base).ok()?;
    let host = url.host_str()?;
    let services: Vec<_> = SERVICE_HOSTS
        .iter()
        .filter(|(suffix, _)| {
            host == *suffix
                || host
                    .strip_suffix(suffix)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
        .map(|(_, name)| *name)
        .chain(std::iter::once(host))
        .collect();
    let plain = cfg.model.split('@').next().unwrap_or_default();
    let default = format!("{plain}@default");
    let names = [
        cfg.model.as_str(),
        plain,
        plain.rsplit('/').next().unwrap_or(plain),
        &default,
    ];
    for table in [&cache["efforts"], &BUNDLED["efforts"]] {
        for service in &services {
            if let Some(levels) = names
                .iter()
                .find_map(|name| read_efforts(&table[service][name]))
            {
                return Some(levels);
            }
        }
    }
    None
}

fn chatgpt_connection(home: &Path, cfg: &Config) -> bool {
    cfg.allows_plan_auth()
        && cfg.connection_gateway.is_none()
        && (cfg.auth == Auth::Chatgpt
            || (cfg.auth == Auth::Auto && Store::signs_with_plan_at(home, cfg)))
}

fn supports_persistent(home: &Path, cache: &Value, cfg: &Config) -> bool {
    if !chatgpt_connection(home, cfg) {
        return cfg.supports_hosted_clock() && Store::has_key_at(home, cfg);
    }
    // An explicit capability from the plan takes precedence over the offline default.
    cache["models"][&cfg.model]["persistent"]
        .as_bool()
        .unwrap_or(cfg.model == "gpt-6.3-astra")
}

fn fast_capability(row: &Value) -> Option<bool> {
    let speeds = row["additional_speed_tiers"].as_array();
    let tiers = row["service_tiers"].as_array();
    if speeds.is_none() && tiers.is_none() {
        return None;
    }
    Some(
        speeds.is_some_and(|s| s.iter().any(|v| v == "fast"))
            || tiers.is_some_and(|s| s.iter().any(|v| v == "priority" || v["id"] == "priority")),
    )
}

#[test]
fn fast_model_discovery_distinguishes_missing_from_explicitly_unsupported() {
    assert_eq!(fast_capability(&json!({})), None);
    assert_eq!(
        fast_capability(&json!({"additional_speed_tiers": ["fast"]})),
        Some(true)
    );
    assert_eq!(
        fast_capability(&json!({"service_tiers": [{"id":"priority"}]})),
        Some(true)
    );
    assert_eq!(
        fast_capability(&json!({"service_tiers": ["default"]})),
        Some(false)
    );
    assert_eq!(
        fast_capability(&json!({"additional_speed_tiers": []})),
        Some(false)
    );
}

pub fn fast_enabled(home: &Path, cfg: &Config) -> bool {
    cfg.responses_service_tier(true) == Some("priority") && chatgpt_connection(home, cfg)
}

pub fn check_fast(home: &Path, cfg: &Config) -> Result<()> {
    ensure!(
        chatgpt_connection(home, cfg),
        "Fast requires a ChatGPT connection."
    );
    let advertised = cached(home)["models"][&cfg.model]["fast"].as_bool();
    ensure!(
        supports_fast(&cfg.model, advertised),
        "Fast is unavailable for this model."
    );
    Ok(())
}

pub(crate) fn supports_fast(model: &str, advertised: Option<bool>) -> bool {
    // Previously cached models have no speed metadata until the next discovery.
    advertised.unwrap_or(matches!(
        model,
        "gpt-6.3-astra"
            | "gpt-6.2-astra"
            | "gpt-6.2-sol"
            | "gpt-6.1-terra"
            | "gpt-6.1-sol"
            | "gpt-6-astra"
            | "gpt-6-sol"
            | "gpt-6-luna"
            | "gpt-5.6-sol"
            | "gpt-5.6-terra"
            | "gpt-5.6-luna"
    ))
}

fn available_efforts(home: &Path, cache: &Value, cfg: &Config) -> Vec<&'static str> {
    let mut levels = known_efforts(cache, cfg).unwrap_or_else(|| LEVELS[1..].to_vec());
    if supports_persistent(home, cache, cfg) {
        levels.push("persistent");
    }
    levels
}

pub fn efforts(home: &Path, cfg: &Config) -> Vec<&'static str> {
    available_efforts(home, &cached(home), cfg)
}

#[derive(Debug)]
pub struct UnsupportedEffort(String);

impl std::fmt::Display for UnsupportedEffort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnsupportedEffort {}

pub fn check_effort(home: &Path, cfg: &Config, effort: &str) -> Result<(), UnsupportedEffort> {
    validate_effort(cfg, effort, &efforts(home, cfg))
}

fn validate_effort(cfg: &Config, effort: &str, levels: &[&str]) -> Result<(), UnsupportedEffort> {
    if levels.contains(&effort) {
        Ok(())
    } else if levels.is_empty() {
        Err(UnsupportedEffort(format!(
            "The reasoning effort of {} cannot be set.",
            cfg.model
        )))
    } else {
        Err(UnsupportedEffort(format!(
            "{} takes the reasoning effort {}.",
            cfg.model,
            levels.join(", ")
        )))
    }
}

pub fn fit_effort(home: &Path, cfg: &mut Config) {
    fit_cached_effort(home, &cached(home), cfg);
}

fn fit_cached_effort(home: &Path, cache: &Value, cfg: &mut Config) {
    // Persistent has no rank among the ordinary levels. Only consult auth for this choice.
    if cfg.reasoning_effort.as_deref() == Some("persistent") {
        if supports_persistent(home, cache, cfg) {
            return;
        }
        cfg.reasoning_effort = None;
    }
    let Some(offered) = known_efforts(cache, cfg) else {
        return;
    };
    let current = cfg.reasoning_effort.as_deref().unwrap_or("high");
    if offered.contains(&current) {
        return;
    }
    let target = LEVELS
        .iter()
        .position(|&level| level == current)
        .unwrap_or(3);
    let best = LEVELS
        .iter()
        .enumerate()
        .filter(|(_, level)| offered.contains(level) && (**level != "none" || offered.len() == 1))
        .min_by_key(|(position, _)| (position.abs_diff(target), std::cmp::Reverse(*position)));
    if let Some((_, level)) = best {
        cfg.reasoning_effort = Some((*level).into());
    }
}

static WINDOWS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("context-windows.json"))
        .expect("bundled context windows are valid")
});

pub(crate) fn apply_catalog(home: &Path, cfg: &mut Config) {
    if cfg.context_window.is_none() {
        apply_cached_catalog(&cached(home), cfg);
    }
}

fn apply_cached_catalog(cache: &Value, cfg: &mut Config) {
    if cfg.context_window.is_none() {
        cfg.context_window = configured_window(cache, cfg);
    }
}

pub fn catalog_window(home: &Path, cfg: &Config) -> Option<usize> {
    configured_window(&cached(home), cfg)
}

fn configured_window(cache: &Value, cfg: &Config) -> Option<usize> {
    // Copilot auto routes dynamically; an unrelated catalog entry called auto is not its limit.
    if cfg.provider == Provider::Copilot && cfg.model == "auto" {
        return None;
    }
    cached_window(cache, &cfg.model)
}

fn cached_window(cache: &Value, model: &str) -> Option<usize> {
    let base = usage::base_model(model);
    // A provider's live limit belongs to the exact ID, never to another provider's alias.
    window(&cache["models"][model]["context_window"])
        .or_else(|| window(&WINDOWS[model]))
        .or_else(|| window(&WINDOWS[&base]))
        .or_else(|| window(&WINDOWS[base.to_lowercase()]))
        .or_else(|| window(&BUNDLED["models"][model]["context_window"]))
        .or_else(|| window(&BUNDLED["models"][&base]["context_window"]))
}

/// Prepare a selection without changing the session that owns the current turn.
pub fn selection(
    home: &Path,
    mut cfg: Config,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<Config> {
    if let Some(model) = model {
        let model = model.trim();
        ensure!(
            !model.is_empty() && model.len() <= 256,
            "invalid model name"
        );
        cfg.set_model(model.into());
    }
    // The next selection will pick up catalog refreshes.
    let cache = cached(home);
    apply_cached_catalog(&cache, &mut cfg);
    if let Some(effort) = effort {
        let levels = available_efforts(home, &cache, &cfg);
        validate_effort(&cfg, effort, &levels)?;
        cfg.reasoning_effort = Some(effort.into());
    } else {
        fit_cached_effort(home, &cache, &mut cfg);
    }
    cfg.validate()?;
    Ok(cfg)
}

pub fn choices(home: &Path, cfg: &Config) -> Vec<String> {
    if let Some(saved) = connections::saved_models(home, cfg) {
        return saved;
    }
    let host = Url::parse(&cfg.api_base)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    let mut names = std::collections::BTreeSet::new();
    if let Some(host) = host
        && let Some(models) = BUNDLED["efforts"][host].as_object()
    {
        names.extend(models.keys().cloned());
    }
    names.remove(&cfg.model);
    std::iter::once(cfg.model.clone()).chain(names).collect()
}

fn window(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .filter(|&value| value > 0 && value <= 100_000_000)
}

fn save(
    home: &Path,
    updates: &Map<String, Value>,
    efforts: Option<Map<String, Value>>,
) -> Result<()> {
    session::private_dir(home)?;
    let lock = session::private_file(&home.join("config.lock"), false)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut cache = cached(home);
    let known = &mut cache["models"];
    if !known.is_object() {
        *known = json!({});
    }
    for (slug, entry) in updates {
        if !known[slug].is_object() {
            known[slug] = json!({});
        }
        if let (Some(target), Some(entry)) = (known[slug].as_object_mut(), entry.as_object()) {
            target.extend(entry.clone());
        }
    }
    cache["fetched"] = json!(now());
    if let Some(efforts) = efforts {
        if !efforts.is_empty() {
            cache["efforts"] = Value::Object(efforts);
        }
        cache["catalog_synced"] = json!(now());
    }
    session::write_json(&home.join("models.json"), &cache)
}

#[derive(Debug)]
pub struct DiscoveryError(String);

impl DiscoveryError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    fn unknown() -> Self {
        Self::new(concat!(
            "Could not load models. This service may not support model discovery. ",
            "A model ID can still be entered manually."
        ))
    }
}

impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DiscoveryError {}

impl From<reqwest::Error> for DiscoveryError {
    fn from(error: reqwest::Error) -> Self {
        let status = error.status().map(|status| status.as_u16());
        if error.is_timeout() || matches!(status, Some(408 | 504)) {
            return Self::new("Connection check timed out. Try again later.");
        }
        match status {
            Some(401) => {
                Self::new("Authentication failed (HTTP 401). Check the API key or sign in again.")
            }
            Some(403) => {
                Self::new("Access denied (HTTP 403). Check this credential's permissions.")
            }
            Some(status @ (404 | 405)) => Self::new(format!(
                concat!(
                    "Model list endpoint not found or unsupported (HTTP {}). ",
                    "A model ID can still be entered manually."
                ),
                status,
            )),
            Some(status) => Self::new(format!(
                "The service could not list models (HTTP {status}). Try again later."
            )),
            None if error.is_request() || error.is_body() => Self::new(
                "Could not reach the service. Check the address, network and TLS certificates.",
            ),
            None => Self::unknown(),
        }
    }
}

// Saved lists provide a stable picker; an explicit refresh can bypass the list to discover changes upstream.
pub async fn offered(
    home: &Path,
    http: &Client,
    store: &Store,
    cfg: &Config,
) -> Result<(Vec<Value>, bool), DiscoveryError> {
    if let Some(saved) = connections::saved_models(home, cfg) {
        return Ok((
            saved.into_iter().map(|slug| json!({"slug":slug})).collect(),
            true,
        ));
    }
    discover(home, http, store, cfg)
        .await
        .map(|models| (models, false))
}

pub async fn discover(
    home: &Path,
    http: &Client,
    store: &Store,
    cfg: &Config,
) -> Result<Vec<Value>, DiscoveryError> {
    if cfg.provider == Provider::Copilot {
        let data = crate::copilot::invoke(home, "models", json!({}), |_| {})
            .await
            .map_err(|_| DiscoveryError::unknown())?;
        return data["models"]
            .as_array()
            .cloned()
            .ok_or_else(DiscoveryError::unknown);
    }
    if cfg.auth == Auth::Google {
        return Err(DiscoveryError::new(
            "Vertex AI does not list its models here. Enter a model ID manually.",
        ));
    }
    let anthropic = cfg.provider == Provider::Anthropic && cfg.connection_gateway.is_none();
    let credential = store.credential(cfg, false).await.map_err(|_| {
        let message = if anthropic && crate::services::validate_key_name(&cfg.api_key_env).is_ok() {
            format!(
                "No Anthropic API key: `frabhand login anthropic` saves one (or set ${}).",
                cfg.api_key_env
            )
        } else {
            "Credentials are unavailable. Check the key variable or sign in again.".into()
        };
        DiscoveryError::new(message)
    })?;
    let base = cfg
        .connection_gateway
        .as_ref()
        .map_or(cfg.api_base.as_str(), |gateway| &gateway.api_base)
        .trim_end_matches('/');
    let suffix = if anthropic && !base.ends_with("/v1") {
        "/v1/models"
    } else {
        "/models"
    };
    let mut request = http
        .get(format!("{base}{suffix}"))
        .timeout(Duration::from_secs(5));
    if anthropic {
        request = request
            .header("anthropic-version", "2023-06-01")
            .query(&[("limit", "1000")]);
        if let Some(key) = credential.token {
            request = request.header("x-api-key", key);
        }
    } else if let Some(key) = credential.token {
        request = request.bearer_auth(key);
    }
    let data: Value = request.send().await?.error_for_status()?.json().await?;
    let mut models = Vec::new();
    let mut updates = Map::new();
    let source = data["models"]
        .as_array()
        .or_else(|| data["data"].as_array())
        .ok_or_else(DiscoveryError::unknown)?;
    for row in source {
        let Some(slug) = row["slug"]
            .as_str()
            .or_else(|| row["id"].as_str())
            .filter(|slug| !slug.is_empty())
        else {
            continue;
        };
        let mut entry = json!({"display_name":row["display_name"].as_str().or_else(|| row["name"].as_str()).unwrap_or(slug)});
        if let Some(size) = [
            "context_window",
            "context_length",
            "max_model_len",
            "input_token_limit",
            "max_input_tokens",
        ]
        .iter()
        .find_map(|key| window(&row[key]))
        .or_else(|| window(&row["top_provider"]["context_length"]))
        {
            entry["context_window"] = json!(size);
        }
        for key in ["input_modalities", "visibility"] {
            if let Some(value) = row.get(key).filter(|v| !v.is_null()) {
                entry[key] = value.clone();
            }
        }
        if cfg.allows_plan_auth() && credential.kind == crate::auth::Kind::Chatgpt {
            if let Some(levels) = row["supported_reasoning_levels"].as_array() {
                entry["persistent"] = json!(
                    levels
                        .iter()
                        .any(|v| v == "persistent" || v["effort"] == "persistent")
                );
            }
            if let Some(fast) = fast_capability(row) {
                entry["fast"] = json!(fast);
            }
        }
        updates.insert(slug.into(), entry.clone());
        if row["visibility"]
            .as_str()
            .is_none_or(|visibility| visibility == "list")
        {
            entry["slug"] = json!(slug);
            models.push(entry);
        }
    }
    if !updates.is_empty() {
        save(home, &updates, None).map_err(|_| DiscoveryError::unknown())?;
    }
    Ok(models)
}

// Reserve attempts under the same short lock as model discovery. No file lock covers network I/O.
fn reserve_catalog(home: &Path) -> Result<bool> {
    let settings = config::document(home)?;
    match settings.get("model_catalog_url") {
        Some(v) if v.as_str().is_none_or(|url| url.trim().is_empty()) => return Ok(false),
        // Isolated homes do not start unsolicited network requests. A configured URL opts in.
        None if config::default_home().ok().as_deref() != Some(home) => return Ok(false),
        _ => (),
    }
    let lock = session::private_file(&home.join("config.lock"), false)?;
    fs2::FileExt::try_lock_exclusive(&lock)?;
    let mut cache = cached(home);
    let time = now();
    for (key, seconds) in [("catalog_synced", 86_400.), ("catalog_tried", 3_600.)] {
        if cache[key]
            .as_f64()
            .is_some_and(|t| (0.0..seconds).contains(&(time - t)))
        {
            return Ok(false);
        }
    }
    cache["catalog_tried"] = json!(time);
    session::write_json(&home.join("models.json"), &cache)?;
    Ok(true)
}

pub fn sync_later(home: &Path, http: Client) {
    let home = home.to_owned();
    tokio::spawn(async move {
        if reserve_catalog(&home).unwrap_or(false) {
            let _ = tokio::time::timeout(Duration::from_secs(10), sync(&home, &http, None)).await;
        }
    });
}

#[derive(Default)]
struct Offers {
    maker: bool,
    prices: Vec<(Value, usize)>,
}

impl Offers {
    fn add(&mut self, maker: bool, price: &Value) {
        if maker && !self.maker {
            self.prices.clear();
            self.maker = true;
        }
        if maker == self.maker {
            if let Some((_, count)) = self.prices.iter_mut().find(|(p, _)| p == price) {
                *count += 1;
            } else {
                self.prices.push((price.clone(), 1));
            }
        }
    }
}

pub async fn sync(home: &Path, http: &Client, override_url: Option<&str>) -> Result<usize> {
    let settings = config::document(home)?;
    let target = override_url.or_else(|| match settings.get("model_catalog_url") {
        None => Some(DEFAULT_CATALOG),
        Some(value) => value.as_str(),
    });
    let Some(target) = target.filter(|url| !url.trim().is_empty()) else {
        return Ok(0);
    };
    let target = Url::parse(target).context("invalid catalog URL")?;
    ensure!(
        matches!(target.scheme(), "http" | "https")
            && target.username().is_empty()
            && target.password().is_none(),
        "catalog URL must use HTTP(S) and omit credentials"
    );
    let data: Value = http
        .get(target)
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut updates = Map::new();
    let mut efforts = Map::new();
    let mut prices = std::collections::HashMap::<&str, Offers>::new();
    for (name, provider) in data.as_object().into_iter().flatten() {
        let host = provider["api"]
            .as_str()
            .and_then(|api| Url::parse(api).ok());
        let service = host.as_ref().and_then(Url::host_str).unwrap_or(name);
        for (slug, row) in provider["models"].as_object().into_iter().flatten() {
            if let Some(mut levels) = catalog_efforts(&row["reasoning_options"]) {
                let models = efforts
                    .entry(service.to_owned())
                    .or_insert_with(|| json!({}));
                if let Some(existing) = read_efforts(&models[slug]) {
                    levels.retain(|level| existing.contains(level));
                }
                models[slug] = json!(levels.join(" "));
            }
            let fields = catalog_entry(row);
            if fields.is_empty() || slug.is_empty() {
                continue;
            }
            if let Some(price) = fields.get("pricing") {
                let maker = row["canonical_model_id"]
                    .as_str()
                    .and_then(|id| id.split('/').next())
                    == Some(name);
                prices.entry(slug).or_default().add(maker, price);
                if let Some((_, alias)) = slug.rsplit_once('/')
                    && !alias.is_empty()
                {
                    prices.entry(alias).or_default().add(maker, price);
                }
            }
            merge_catalog(
                updates.entry(slug.clone()).or_insert_with(|| json!({})),
                &fields,
            );
        }
    }
    let mut aliases = Map::new();
    for (slug, entry) in &updates {
        let Some((_, alias)) = slug.rsplit_once('/') else {
            continue;
        };
        if !alias.is_empty()
            && !updates.contains_key(alias)
            && let Some(fields) = entry.as_object()
        {
            merge_catalog(aliases.entry(alias).or_insert_with(|| json!({})), fields);
        }
    }
    updates.extend(aliases);
    for (slug, offers) in prices {
        // On a tie keep the first listing, not the last reseller encountered.
        if let Some((price, _)) = offers
            .prices
            .into_iter()
            .rev()
            .max_by_key(|(_, count)| *count)
            && let Some(entry) = updates.get_mut(slug)
        {
            entry["pricing"] = price;
        }
    }
    if !updates.is_empty() || !efforts.is_empty() {
        save(home, &updates, Some(efforts))?;
    }
    Ok(updates.len())
}

fn catalog_efforts(options: &Value) -> Option<Vec<&'static str>> {
    let options = options.as_array()?;
    let mut levels = Vec::new();
    let mut known = options.is_empty();
    let mut toggle = false;
    for option in options {
        match option["type"].as_str() {
            Some("effort") if option["values"].is_array() => {
                known = true;
                levels.extend(
                    option["values"]
                        .as_array()?
                        .iter()
                        .filter_map(Value::as_str),
                );
            }
            Some("toggle") => {
                known = true;
                toggle = true;
            }
            _ => (),
        }
    }
    let mut levels: Vec<_> = LEVELS
        .iter()
        .copied()
        .filter(|level| levels.contains(level))
        .collect();
    if toggle {
        if !levels.contains(&"none") {
            levels.insert(0, "none");
        }
        if levels == ["none"] {
            levels.push("high");
        }
    }
    known.then_some(levels)
}

fn catalog_entry(row: &Value) -> Map<String, Value> {
    let mut fields = Map::new();
    for (target, source) in [
        ("context_window", "context"),
        ("max_output_tokens", "output"),
    ] {
        if let Some(size) = window(&row["limit"][source]) {
            fields.insert(target.into(), json!(size));
        }
    }
    if let Some(name) = row["name"].as_str().filter(|s| !s.is_empty()) {
        fields.insert("display_name".into(), json!(name));
    }
    if let Some(inputs) = row["modalities"]["input"].as_array() {
        let mut values: Vec<_> = inputs
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        values.sort_unstable();
        values.dedup();
        if !values.is_empty() {
            fields.insert("input_modalities".into(), json!(values));
        }
    }
    if let Some(reasoning) = row["reasoning"].as_bool() {
        fields.insert("reasoning".into(), json!(reasoning));
    }
    let cost = &row["cost"];
    if let Some(mut price) = catalog_price(cost) {
        let mut tiers = cost["tiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t["tier"]["type"] == "context" && t["tier"]["size"].is_u64());
        if let Some(tier) = tiers.next()
            && tiers.next().is_none()
            && let Some(long) = catalog_price(tier)
        {
            price["long"] = long;
            price["long_above"] = tier["tier"]["size"].clone();
        }
        fields.insert("pricing".into(), price);
    }
    fields
}

fn catalog_price(cost: &Value) -> Option<Value> {
    let input = cost["input"].as_f64()?;
    let output = cost["output"].as_f64()?;
    let read = cost["cache_read"].as_f64().unwrap_or_default();
    let write = cost["cache_write"].as_f64().unwrap_or(input);
    [input,output,read,write].iter().all(|v| *v >= 0.).then(|| json!({
        "input":input/1e6,"output":output/1e6,"cached_input":read/1e6,"cache_write":write/1e6,
    }))
}

fn merge_catalog(target: &mut Value, entry: &Map<String, Value>) {
    for (key, value) in entry {
        target[key] = match (key.as_str(), target.get(key)) {
            ("context_window" | "max_output_tokens", Some(existing)) => {
                json!(
                    existing
                        .as_u64()
                        .unwrap_or(u64::MAX)
                        .min(value.as_u64().unwrap_or(u64::MAX))
                )
            }
            ("reasoning", Some(existing)) => {
                json!(existing == &Value::Bool(true) && value == &Value::Bool(true))
            }
            ("input_modalities", Some(Value::Array(existing))) => {
                let intersection: Vec<_> = existing
                    .iter()
                    .filter(|v| value.as_array().is_some_and(|row| row.contains(v)))
                    .collect();
                json!(intersection)
            }
            _ => value.clone(),
        };
    }
}

#[test]
fn disabled_catalog_and_retry_window_do_not_schedule_downloads() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    fs::write(home.join("config.json"), r#"{"model_catalog_url":null}"#).unwrap();
    assert!(!reserve_catalog(home).unwrap());
    fs::write(
        home.join("config.json"),
        r#"{"model_catalog_url":"http://127.0.0.1/"}"#,
    )
    .unwrap();
    assert!(reserve_catalog(home).unwrap());
    assert!(!reserve_catalog(home).unwrap());
    for (age, due) in [(3700., false), (86_500., true)] {
        session::write_json(
            &home.join("models.json"),
            &json!({"catalog_synced":now()-age}),
        )
        .unwrap();
        assert_eq!(reserve_catalog(home).unwrap(), due);
    }
}
