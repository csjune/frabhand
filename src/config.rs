//! Settings and their resolution into a session configuration. Resolve overrides and trust at
//! the boundary so a running turn can use one configuration consistently.

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::{env, fs, path::PathBuf};

pub const OPENAI_BASE: &str = "https://api.openai.com/v1";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
    #[default]
    OpenaiResponses,
    OpenaiChat,
    Anthropic,
    Copilot,
}

impl Provider {
    pub fn transcript(self) -> Self {
        if self == Self::Copilot {
            Self::OpenaiChat
        } else {
            self
        }
    }

    fn key_for(self, address: &str, named: Option<String>) -> String {
        if let Some(name) = named.filter(|n| !n.is_empty()) {
            return name;
        }
        let (own, _, key) = self.defaults();
        let address = address.trim_end_matches('/');
        if (self != Self::OpenaiChat && address == own)
            || (self == Self::Anthropic && address == "https://api.anthropic.com")
        {
            key.to_owned()
        } else {
            String::new()
        }
    }

    pub fn defaults(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::OpenaiResponses => (OPENAI_BASE, "gpt-6.1-sol", "OPENAI_API_KEY"),
            Self::OpenaiChat => (OPENAI_BASE, "gpt-6.2-sol", "OPENAI_API_KEY"),
            Self::Copilot => (crate::copilot::BASE, "auto", "COPILOT_GITHUB_TOKEN"),
            Self::Anthropic => (
                "https://api.anthropic.com/v1",
                "claude-opus-5-5",
                "ANTHROPIC_API_KEY",
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    #[default]
    Auto,
    Chatgpt,
    ApiKey,
    Google,
    None,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(untagged)]
pub enum SteeringSetting {
    Set(bool),
    Mode(SteeringMode),
    #[default]
    Unset,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SteeringMode {
    Auto,
    On,
    Off,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub provider: Option<Provider>,
    pub model: Option<String>,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub auth: Option<Auth>,
    pub reasoning_effort: Option<String>,
    pub auto_resume_usage_limit: Option<bool>,
    pub stream: Option<bool>,
    pub mid_turn_steering: Option<SteeringSetting>,
    pub retry_budget_s: Option<f64>,
    #[cfg_attr(windows, serde(rename = "shell_timeout_s"))]
    pub bash_timeout_s: Option<u64>,
    pub max_turns: Option<usize>,
    pub max_output_tokens: Option<u64>,
    pub context_window: Option<usize>,
    #[serde(deserialize_with = "null_default")]
    pub model_options: std::collections::BTreeMap<String, ModelOptions>,
    #[serde(flatten)]
    pub request: RequestSettings,
    #[serde(flatten)]
    pub retry: RetrySettings,
    #[serde(flatten)]
    pub runtime: RuntimeSettings,
    pub gateway: Option<Gateway>,
    #[serde(skip)]
    pub connection_id: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Gateway {
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub model_providers: std::collections::BTreeMap<String, Provider>,
    pub api_base: String,
    pub anthropic_api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub accounts: std::collections::BTreeMap<String, String>,
}

impl Gateway {
    fn route(&self, model: &str) -> (Provider, &str) {
        let base = self.api_base.trim_end_matches('/');
        let explicit = self.model_providers.get(model).or_else(|| {
            self.model_providers
                .iter()
                .filter(|(key, _)| {
                    key.strip_suffix('*')
                        .is_some_and(|prefix| model.starts_with(prefix))
                })
                .max_by_key(|(key, _)| key.len())
                .map(|(_, provider)| provider)
        });
        let provider = explicit.copied().unwrap_or_else(|| {
            let name = model.to_ascii_lowercase();
            let slug = name.split('@').next().unwrap_or_default().rsplit('/').next().unwrap_or_default();
            static CHAT: std::sync::LazyLock<regex_automata::meta::Regex> = std::sync::LazyLock::new(|| {
                regex_automata::meta::Regex::new(concat!(
                    r"(?:^|[-._])(?:deepseek|kimi|moonshot|qwen|qwq|glm|chatglm|minimax|grok|gpt-oss|",
                    r"llama|gemma|phi|mistral|mixtral|codestral|devstral|ministral|pixtral)(?:$|[-._:0-9])"
                )).unwrap()
            });
            if name.contains("claude-") {
                Provider::Anthropic
            } else if name.contains("gemini-") || CHAT.is_match(slug) {
                Provider::OpenaiChat
            } else {
                Provider::OpenaiResponses
            }
        });
        if provider == Provider::Anthropic {
            (
                provider,
                self.anthropic_api_base
                    .as_deref()
                    .unwrap_or_else(|| base.strip_suffix("/v1").unwrap_or(base)),
            )
        } else {
            (provider, base)
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RequestSettings {
    pub service_tier: Option<String>,
    pub reasoning_summary: Option<String>,
    pub parallel_tool_calls: Option<bool>,
    pub prompt_cache_key: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_instructions: Option<bool>,
    pub keep_reasoning_items: Option<bool>,
    pub send_reasoning: Option<serde_json::Value>,
    #[serde(deserialize_with = "null_default")]
    pub request_extra: serde_json::Map<String, serde_json::Value>,
    #[serde(deserialize_with = "null_default")]
    pub accounts: std::collections::BTreeMap<String, String>,
}

fn null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RetrySettings {
    pub request_max_retries: Option<u32>,
    pub stream_max_retries: Option<u32>,
    pub stream_idle_timeout_ms: Option<u64>,
    pub unbounded_connection_retries: Option<bool>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RuntimeSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_user_input: Option<bool>,
    pub cache_keepalive_s: Option<u64>,
    pub cache_keepalive_max: Option<u64>,
    pub progress_updates: Option<bool>,
    pub status_line: Option<bool>,
    pub max_cost_usd: Option<f64>,
    pub pricing_per_token: Option<serde_json::Value>,
    pub compaction: Option<crate::context::Compaction>,
    pub shell_environment_policy: Option<crate::tool::Environment>,
    pub tool_output_max_chars: Option<usize>,
    pub image_max_bytes: Option<usize>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelOptions {
    pub image_max_bytes: Option<usize>,
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<u64>,
    pub reasoning_effort: Option<String>,
    pub request_extra: Option<serde_json::Map<String, serde_json::Value>>,
    pub service_tier: Option<String>,
}

impl ModelOptions {
    fn validate(&self) -> Result<()> {
        if self
            .image_max_bytes
            .is_some_and(|n| !(1024..=crate::attachments::OUTPUT_MAX).contains(&n))
        {
            bail!("invalid model image byte limit");
        }
        if self
            .context_window
            .is_some_and(|n| !(1..=100_000_000).contains(&n))
            || self
                .max_output_tokens
                .is_some_and(|n| !(1..=100_000_000).contains(&n))
        {
            bail!("invalid model token limit");
        }
        if let Some(effort) = self.reasoning_effort.as_deref()
            && !matches!(
                effort,
                "none" | "low" | "medium" | "high" | "xhigh" | "max" | "persistent"
            )
        {
            bail!("invalid model reasoning effort");
        }
        if self.service_tier.as_ref().is_some_and(|tier| {
            tier.is_empty() || tier.chars().count() > 100 || tier.contains(char::is_whitespace)
        }) {
            bail!("invalid model service tier");
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    pub provider: Provider,
    pub model: String,
    pub api_base: String,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default)]
    address_bound_key: bool,
    pub auth: Auth,
    // Session override only. Don't change a connection's configured service tier or API-key billing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chatgpt_fast: Option<bool>,
    pub reasoning_effort: Option<String>,
    pub auto_resume_usage_limit: bool,
    pub stream: bool,
    #[serde(default)]
    pub mid_turn_steering: SteeringSetting,
    pub retry_budget_s: Option<f64>,
    #[cfg_attr(windows, serde(rename = "shell_timeout_s"))]
    pub bash_timeout_s: u64,
    pub max_turns: Option<usize>,
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub context_window: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_gateway: Option<Gateway>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub model_options: std::collections::BTreeMap<String, ModelOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_defaults: Option<ModelOptions>,
    pub trusted: bool,
    #[serde(flatten)]
    pub request: RequestSettings,
    #[serde(flatten)]
    pub retry: RetrySettings,
    #[serde(flatten)]
    pub runtime: RuntimeSettings,
}

impl Config {
    pub(crate) fn upgrade_key(&mut self) {
        // Earlier releases always serialized the provider default, even on an unrelated host.
        if !self.address_bound_key {
            if self.api_key_env.is_empty() || self.api_key_env == self.provider.defaults().2 {
                self.api_key_env = self.provider.key_for(&self.api_base, None);
            }
            self.address_bound_key = true;
        }
    }

    pub fn interactive(mut self, defaults: bool) -> Self {
        if defaults {
            self.runtime.progress_updates.get_or_insert(true);
            self.request
                .reasoning_summary
                .get_or_insert_with(|| "auto".into());
        }
        self
    }

    pub fn new(mut settings: Settings, overrides: Settings, trusted: bool) -> Result<Self> {
        if overrides.provider.is_some() && overrides.provider != settings.provider {
            settings.api_base = None;
            settings.api_key_env = None;
            settings.model = None;
            settings.auth = None;
            settings.request = RequestSettings::default();
            settings.context_window = None;
            settings.max_output_tokens = None;
            settings.model_options.clear();
        }
        if let Some(gw) = &settings.gateway
            && gw.model_providers.iter().any(|(k, p)| {
                k.is_empty()
                    || k.trim() != k
                    || k.chars().count() > 1000
                    || k.contains(char::is_control)
                    || k.strip_suffix('*').unwrap_or(k).contains('*')
                    || *p == Provider::Copilot
            })
        {
            bail!(
                "gateway.model_providers expects model IDs or trailing * prefixes and HTTP providers"
            );
        }
        let gateway = settings
            .gateway
            .as_ref()
            .filter(|gateway| overrides.provider.is_none() && !gateway.api_base.is_empty());
        let connection_gateway = gateway
            .filter(|_| {
                overrides.api_base.is_none()
                    && overrides.api_key_env.is_none()
                    && overrides.auth.is_none()
            })
            .cloned();
        if let Some(gateway) = gateway {
            let model = overrides
                .model
                .as_ref()
                .or(settings.model.as_ref())
                .map(String::as_str)
                .unwrap_or("gpt-6.1-sol");
            let (provider, base) = gateway.route(model);
            settings.provider = Some(provider);
            settings.api_base = Some(base.into());
            settings.api_key_env = gateway.api_key_env.clone().filter(|name| !name.is_empty());
            settings.auth = Some(Auth::ApiKey);
            settings.request.accounts.clone_from(&gateway.accounts);
        }
        let provider = overrides.provider.or(settings.provider).unwrap_or_default();
        let (base, model, _) = provider.defaults();
        let configured = settings.api_base.as_deref().unwrap_or(base);
        let api_base = overrides.api_base.unwrap_or_else(|| configured.to_owned());
        let same_address = configured.trim_end_matches('/') == api_base.trim_end_matches('/');
        let named = overrides
            .api_key_env
            .or_else(|| settings.api_key_env.filter(|_| same_address));
        let api_key_env = provider.key_for(&api_base, named);
        let explicit_effort = overrides.reasoning_effort.clone();
        let mut config = Self {
            model_options: settings.model_options,
            model_defaults: None,
            provider,
            model: overrides
                .model
                .or(settings.model)
                .unwrap_or_else(|| model.into()),
            api_base,
            api_key_env,
            address_bound_key: true,
            auth: overrides.auth.or(settings.auth).unwrap_or_default(),
            chatgpt_fast: None,
            reasoning_effort: overrides
                .reasoning_effort
                .or(settings.reasoning_effort)
                .or_else(|| Some("high".into())),
            auto_resume_usage_limit: overrides
                .auto_resume_usage_limit
                .or(settings.auto_resume_usage_limit)
                .unwrap_or(true),
            stream: overrides.stream.or(settings.stream).unwrap_or(true),
            mid_turn_steering: overrides
                .mid_turn_steering
                .or(settings.mid_turn_steering)
                .unwrap_or_default(),
            retry_budget_s: settings.retry_budget_s,
            bash_timeout_s: settings.bash_timeout_s.unwrap_or(120).max(1),
            max_turns: settings.max_turns.map(|limit| limit.max(1)),
            max_output_tokens: settings.max_output_tokens,
            context_window: settings.context_window,
            connection_id: settings.connection_id,
            connection_gateway,
            trusted,
            request: settings.request,
            retry: settings.retry,
            runtime: settings.runtime,
        };
        config.model_defaults = Some(ModelOptions {
            image_max_bytes: config.runtime.image_max_bytes,
            context_window: config.context_window,
            max_output_tokens: config.max_output_tokens,
            reasoning_effort: config.reasoning_effort.clone(),
            request_extra: Some(config.request.request_extra.clone()),
            service_tier: config.request.service_tier.clone(),
        });
        config.apply_model_options();
        if explicit_effort.is_some() {
            config.reasoning_effort = explicit_effort;
        }
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.model_options.len() > 200 {
            bail!("model_options takes at most 200 models");
        }
        for (name, options) in &self.model_options {
            if name.trim().is_empty() || name.chars().count() > 1000 {
                bail!("invalid model ID in model_options");
            }
            options.validate()?;
        }
        let url = reqwest::Url::parse(&self.api_base).context("invalid API base URL")?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.host().is_none()
        {
            bail!("API base must be an HTTP(S) URL without credentials, query, or fragment");
        }
        if !self.api_key_env.is_empty() {
            crate::services::validate_key_name(&self.api_key_env)?;
        }
        if self.provider == Provider::Copilot
            && (self.auth != Auth::Auto
                || self.api_base.trim_end_matches('/') != crate::copilot::BASE
                || self.api_key_env != "COPILOT_GITHUB_TOKEN"
                || self.max_output_tokens.is_some())
        {
            bail!(
                "Copilot requires the official SDK without custom endpoints, authentication or output limits"
            );
        }
        if self.auth == Auth::Google {
            crate::vertex::validate(&url, self.provider, &self.model)?;
        }
        if self.auth == Auth::Chatgpt && !self.allows_plan_auth() {
            bail!("ChatGPT sign-in may only be used with the official OpenAI Responses API");
        }
        if self
            .retry_budget_s
            .is_some_and(|x| !x.is_finite() || x < 0.0)
        {
            bail!("retry_budget_s must be non-negative and finite");
        }
        if self
            .runtime
            .max_cost_usd
            .is_some_and(|x| !x.is_finite() || x < 0.0)
        {
            bail!("max_cost_usd must be non-negative and finite");
        }
        if self
            .runtime
            .cache_keepalive_s
            .is_some_and(|seconds| seconds >= 300)
        {
            bail!("cache_keepalive_s must be less than 300 seconds");
        }
        Ok(())
    }

    pub fn with_overrides(&self, overrides: Settings) -> Result<Self> {
        let model_changed = overrides
            .model
            .as_ref()
            .is_some_and(|model| model != &self.model);
        let mut settings: Settings = serde_json::from_value(serde_json::to_value(self)?)?;
        settings.connection_id.clone_from(&self.connection_id);
        if let Some(defaults) = &self.model_defaults {
            settings.context_window = defaults.context_window;
            if !self.model_options.is_empty() {
                settings.max_output_tokens = defaults.max_output_tokens;
                settings
                    .reasoning_effort
                    .clone_from(&defaults.reasoning_effort);
                settings
                    .request
                    .service_tier
                    .clone_from(&defaults.service_tier);
                settings.request.request_extra = defaults.request_extra.clone().unwrap_or_default();
            }
        } else if model_changed {
            settings.context_window = None;
        }
        Self::new(settings, overrides, self.trusted)
    }

    pub fn set_model(&mut self, model: String) {
        if self.model != model {
            self.chatgpt_fast = None;
        }
        if let Some(gateway) = &self.connection_gateway {
            let (provider, base) = gateway.route(&model);
            self.provider = provider;
            self.api_base = base.to_owned();
            self.api_key_env = provider.key_for(base, gateway.api_key_env.clone());
        }
        self.model = model;
        self.apply_model_options();
    }

    // Resolve against the connection, not against the previously selected model.
    fn apply_model_options(&mut self) {
        let defaults = self.model_defaults.as_ref();
        self.context_window = defaults.and_then(|d| d.context_window);
        if self.model_options.is_empty() {
            return;
        }
        let options = self.model_options.get(&self.model);
        self.context_window = options
            .and_then(|o| o.context_window)
            .or(self.context_window);
        self.max_output_tokens = options
            .and_then(|o| o.max_output_tokens)
            .or_else(|| defaults.and_then(|d| d.max_output_tokens));
        self.reasoning_effort = options
            .and_then(|o| o.reasoning_effort.clone())
            .or_else(|| defaults.and_then(|d| d.reasoning_effort.clone()));
        self.request.service_tier = options
            .and_then(|o| o.service_tier.clone())
            .or_else(|| defaults.and_then(|d| d.service_tier.clone()));
        self.request.request_extra = options
            .and_then(|o| o.request_extra.as_ref())
            .or_else(|| defaults.and_then(|d| d.request_extra.as_ref()))
            .cloned()
            .unwrap_or_default();
    }

    pub fn image_budget(&self) -> usize {
        self.model_options
            .get(&self.model)
            .and_then(|options| options.image_max_bytes)
            .or(self.runtime.image_max_bytes)
            .filter(|n| *n > 0)
            .unwrap_or(crate::attachments::OUTPUT_MAX)
            .min(crate::attachments::OUTPUT_MAX)
    }

    pub fn can_steer(&self) -> bool {
        if self.provider != Provider::OpenaiResponses || !self.stream {
            return false;
        }
        match self.mid_turn_steering {
            SteeringSetting::Set(v) => v,
            SteeringSetting::Mode(SteeringMode::On) => true,
            SteeringSetting::Mode(SteeringMode::Off) => false,
            SteeringSetting::Mode(SteeringMode::Auto) | SteeringSetting::Unset => {
                let model = self
                    .model
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let major = model
                    .strip_prefix("gpt-")
                    .and_then(|s| s.split(['-', '.']).next());
                self.allows_plan_auth()
                    && major
                        .and_then(|s| s.parse::<u32>().ok())
                        .is_some_and(|n| n >= 6)
            }
        }
    }

    pub fn responses_service_tier(&self, plan: bool) -> Option<&str> {
        let configured = self.request.service_tier.as_deref();
        match (plan, self.chatgpt_fast) {
            (true, Some(true)) => Some("priority"),
            (true, Some(false)) if configured == Some("priority") => None,
            _ => configured,
        }
    }

    pub(crate) fn supports_hosted_clock(&self) -> bool {
        self.allows_plan_auth()
            && self.connection_gateway.is_none()
            && self.model == "gpt-6.3-astra"
            && matches!(self.auth, Auth::Auto | Auth::ApiKey)
    }

    pub fn allows_plan_auth(&self) -> bool {
        self.provider == Provider::OpenaiResponses
            && self.api_base.trim_end_matches('/') == OPENAI_BASE
    }

    pub fn stream_idle_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(
            self.retry.stream_idle_timeout_ms.unwrap_or(300_000).max(1),
        )
    }
}

pub fn home() -> Result<PathBuf> {
    let nonempty = |key: &str| env::var_os(key).filter(|p| !p.is_empty());
    if let Some(path) = ["FRABHAND_HOME", "CRABHAND_HOME"]
        .into_iter()
        .find_map(nonempty)
    {
        return Ok(std::path::absolute(path)?);
    }
    default_home()
}

pub(crate) fn default_home() -> Result<PathBuf> {
    let nonempty = |key: &str| env::var_os(key).filter(|p| !p.is_empty());
    let home = ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(nonempty)
        .map(PathBuf::from)
        .context("set FRABHAND_HOME or HOME first")?;
    let base = home.join(".frabhand");
    let legacy = home.join(".crabhand");
    // Existing sessions may contain absolute transcript paths. Reuse the old home in place.
    if !base.try_exists()? && legacy.is_dir() {
        return Ok(std::path::absolute(legacy)?);
    }
    Ok(std::path::absolute(base)?)
}

pub fn settings(home: &std::path::Path) -> Result<Settings> {
    let mut document = document(home)?;
    // The user's terminal command must never become the model's boolean session setting.
    if document.get("status_line").is_some_and(|v| !v.is_boolean()) {
        document.remove("status_line");
    }
    let connection_id = crate::connections::active_id(&document).to_owned();
    let mut settings: Settings = serde_json::from_value(serde_json::Value::Object(document))
        .with_context(|| format!("read {}", home.join("config.json").display()))?;
    settings.connection_id = Some(connection_id);
    Ok(settings)
}

pub fn project_trusted(home: &std::path::Path, cwd: &std::path::Path) -> Result<bool> {
    Ok(project_trust(home, cwd)? == Some(true))
}

pub fn project_trust(home: &std::path::Path, cwd: &std::path::Path) -> Result<Option<bool>> {
    let project = crate::commands::git_root(cwd)
        .unwrap_or_else(|| crate::platform::strip_verbatim(cwd.to_owned()));
    let doc = document(home)?;
    let Some(projects) = doc.get("projects").and_then(serde_json::Value::as_object) else {
        return Ok(None);
    };
    let lookup = projects
        .get(project.to_string_lossy().as_ref())
        .or_else(|| {
            projects
                .iter()
                .find(|(key, _)| crate::platform::paths_match(std::path::Path::new(key), &project))
                .map(|(_, value)| value)
        });
    Ok(lookup.and_then(|value| match value.as_str() {
        Some("trusted") => Some(true),
        Some("untrusted") => Some(false),
        _ => None,
    }))
}

pub fn set_project_trust(
    home: &std::path::Path,
    cwd: &std::path::Path,
    decision: bool,
) -> Result<()> {
    let project = crate::commands::git_root(cwd)
        .unwrap_or_else(|| crate::platform::strip_verbatim(cwd.to_owned()));
    edit_document(home, |data| {
        let projects = data
            .entry("projects")
            .or_insert_with(|| serde_json::json!({}));
        let projects = projects
            .as_object_mut()
            .context("projects setting must be an object")?;
        projects.insert(
            project.to_string_lossy().into_owned(),
            serde_json::json!(if decision { "trusted" } else { "untrusted" }),
        );
        Ok(())
    })
}

// A Windows replacement can briefly deny sharing. Do not interpret that as an empty profile.
#[cfg(any(windows, test))]
fn read_replacing<T>(mut read: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for delay in [5, 10, 20, 40] {
        match read() {
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {
                std::thread::sleep(std::time::Duration::from_millis(delay))
            }
            result => return result,
        }
    }
    read()
}

#[test]
fn windows_config_retries_sharing_conflicts_only() {
    let mut n = 0;
    let v = read_replacing(|| {
        n += 1;
        if n == 1 {
            Err(std::io::Error::from_raw_os_error(32))
        } else {
            Ok(42)
        }
    });
    assert_eq!(v.unwrap(), 42);
    let _: std::io::Result<()> = read_replacing(|| {
        n += 1;
        Err(std::io::Error::from_raw_os_error(2))
    });
    assert_eq!(n, 3);
}

pub fn document(home: &std::path::Path) -> Result<serde_json::Map<String, serde_json::Value>> {
    let path = home.join("config.json");
    #[cfg(windows)]
    let bytes = read_replacing(|| fs::read(&path));
    #[cfg(not(windows))]
    let bytes = fs::read(&path);
    match bytes {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

// Lock the full read-modify-write so a concurrent command does not silently drop unrelated settings.
pub fn edit_document(
    home: &std::path::Path,
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<()>,
) -> Result<()> {
    edit_document_if(home, |data| edit(data).map(|()| true))
}

pub(crate) fn edit_document_if(
    home: &std::path::Path,
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<bool>,
) -> Result<()> {
    use crate::session::{private_dir, private_file, write_json};
    private_dir(home)?;
    let lock = private_file(&home.join("config.lock"), false)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut data = document(home)?;
    if edit(&mut data)? {
        crate::connections::sync_active(&mut data);
        write_json(&home.join("config.json"), &data)?;
    }
    Ok(())
}

#[test]
fn editor_schema_covers_flattened_settings_and_model_overrides() {
    use serde_json::{Value, json};
    let schema: Value = serde_json::from_str(include_str!("../docs/config.schema.json")).unwrap();
    let fields = &schema["properties"];
    let mut config = Config::new(Default::default(), Default::default(), false).unwrap();
    config.runtime.request_user_input = Some(true);
    config.request.cache_instructions = Some(false);
    for group in [
        json!(config.request),
        json!(config.runtime),
        json!(config.retry),
    ] {
        for key in group.as_object().unwrap().keys() {
            assert!(fields[key].is_object(), "Undocumented setting: {key}");
        }
    }
    for key in json!(ModelOptions::default()).as_object().unwrap().keys() {
        assert!(
            fields["model_options"]["additionalProperties"]["properties"][key].is_object(),
            "Missing {key}"
        );
    }
    assert_eq!(fields["request_user_input"]["default"], true);
    assert!(fields["cache_instructions"].get("default").is_none());
    for key in ["cache_instructions", "request_user_input"] {
        assert_eq!(fields[key]["type"], "boolean");
        assert!(serde_json::from_value::<Settings>(json!({key:"true"})).is_err());
    }
}

#[test]
fn gateway_exact_and_longest_prefix_before_family_defaults() {
    use serde_json::json;
    let build = |rules| {
        Config::new(
            serde_json::from_value(json!({"gateway":{"api_base":"https://example.invalid/v1",
        "model_providers":rules}}))
            .unwrap(),
            Default::default(),
            false,
        )
    };
    let mut cfg = build(
        json!({"custom-*":"openai-chat","custom-a*":"anthropic","custom-ab":"openai-responses"}),
    )
    .unwrap();
    for (id, expected) in [
        ("custom-ab", Provider::OpenaiResponses),
        ("custom-aa", Provider::Anthropic),
        ("custom-b", Provider::OpenaiChat),
        ("ns/gw-Qwen3@x", Provider::OpenaiChat),
        ("deepseek-v3", Provider::OpenaiChat),
        ("philosophy", Provider::OpenaiResponses),
        ("gpt-oss-20b", Provider::OpenaiChat),
    ] {
        cfg.set_model(id.into());
        assert_eq!(cfg.provider, expected, "{id}");
    }
    assert!(build(json!({"*x":"openai-chat"})).is_err());
    assert!(build(json!({"valid":"copilot"})).is_err());
}
