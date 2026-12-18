//! Provider presets for sign-in and connection setup. Centralize origin templates and key names
//! so sign-in and connection setup do not derive different endpoints for the same service.

use crate::config::{self, Auth, Provider, Settings};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{env, path::Path};

pub struct Service {
    pub name: &'static str,
    pub provider: Provider,
    pub key: &'static str,
    pub base: &'static str,
    pub model: &'static str,
}

use Provider::{Anthropic, OpenaiChat, OpenaiResponses};

const SERVICES: &[(&str, Provider, &str, &str, &str)] = &[
    (
        "openai",
        OpenaiResponses,
        "OPENAI_API_KEY",
        config::OPENAI_BASE,
        "gpt-6.1-sol",
    ),
    (
        "anthropic",
        Anthropic,
        "ANTHROPIC_API_KEY",
        "https://api.anthropic.com/v1",
        "claude-opus-5-5",
    ),
    (
        "openrouter",
        OpenaiChat,
        "OPENROUTER_API_KEY",
        "https://openrouter.ai/api/v1",
        "anthropic/claude-opus-5.5",
    ),
    (
        "aimlapi",
        OpenaiChat,
        "AIMLAPI_API_KEY",
        "https://api.aimlapi.com/v1",
        "anthropic/claude-opus-5.5",
    ),
    (
        "gemini",
        OpenaiChat,
        "GEMINI_API_KEY",
        "https://generativelanguage.googleapis.com/v1beta/openai",
        "gemini-4-neon",
    ),
    (
        "deepseek",
        OpenaiChat,
        "DEEPSEEK_API_KEY",
        "https://api.deepseek.com/v1",
        "deepseek-v4-pro",
    ),
    (
        "kimi",
        OpenaiChat,
        "MOONSHOT_API_KEY",
        "https://api.moonshot.ai/v1",
        "kimi-k3.1-pro",
    ),
    (
        "kimi-cn",
        OpenaiChat,
        "MOONSHOT_API_KEY",
        "https://api.moonshot.cn/v1",
        "kimi-k3.1-pro",
    ),
    (
        "qwen",
        OpenaiChat,
        "DASHSCOPE_API_KEY",
        "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        "qwen3.8-max",
    ),
    (
        "qwen-cn",
        OpenaiChat,
        "DASHSCOPE_API_KEY",
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "qwen3.8-max",
    ),
    (
        "zai",
        OpenaiChat,
        "ZAI_API_KEY",
        "https://api.z.ai/api/paas/v4",
        "glm-5.3",
    ),
    (
        "zhipu",
        OpenaiChat,
        "ZHIPU_API_KEY",
        "https://open.bigmodel.cn/api/paas/v4",
        "glm-5.3",
    ),
    (
        "minimax",
        OpenaiChat,
        "MINIMAX_API_KEY",
        "https://api.minimax.io/v1",
        "MiniMax-M3",
    ),
    (
        "minimax-cn",
        OpenaiChat,
        "MINIMAX_API_KEY",
        "https://api.minimax.cn/v1",
        "MiniMax-M3",
    ),
    (
        "xai",
        OpenaiChat,
        "XAI_API_KEY",
        "https://api.x.ai/v1",
        "grok-4.7",
    ),
    (
        "groq",
        OpenaiChat,
        "GROQ_API_KEY",
        "https://api.groq.com/openai/v1",
        "openai/gpt-oss-120b",
    ),
    (
        "mistral",
        OpenaiChat,
        "MISTRAL_API_KEY",
        "https://api.mistral.ai/v1",
        "mistral-large-4",
    ),
    (
        "bedrock",
        Anthropic,
        "AWS_BEARER_TOKEN_BEDROCK",
        "https://bedrock-runtime.{region}.amazonaws.com/anthropic",
        "global.anthropic.claude-opus-5-5",
    ),
    (
        "bedrock-openai",
        OpenaiChat,
        "AWS_BEARER_TOKEN_BEDROCK",
        "https://bedrock-runtime.{region}.amazonaws.com/openai/v1",
        "openai.gpt-oss-120b-1:0",
    ),
    (
        "azure",
        OpenaiResponses,
        "AZURE_OPENAI_API_KEY",
        "https://{resource}.openai.azure.com/openai/v1",
        "gpt-6.1-sol",
    ),
    (
        "azure-claude",
        Anthropic,
        "ANTHROPIC_FOUNDRY_API_KEY",
        "https://{resource}.services.ai.azure.com/anthropic",
        "claude-opus-5-5",
    ),
];

pub fn get(name: &str) -> Result<Service> {
    let &(name, provider, key, base, model) = SERVICES
        .iter()
        .find(|row| row.0 == name)
        .with_context(|| format!("unknown service {name:?}"))?;
    Ok(Service {
        name,
        provider,
        key,
        base,
        model,
    })
}

pub fn names() -> impl Iterator<Item = &'static str> {
    SERVICES.iter().map(|row| row.0)
}

pub fn key_names() -> impl Iterator<Item = &'static str> {
    SERVICES.iter().map(|row| row.2)
}

pub fn validate_key_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && !name.starts_with(|ch: char| ch.is_ascii_digit())
            && name
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_'),
        "invalid API key variable name"
    );
    Ok(())
}

fn label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-')
}

impl Service {
    pub fn settings(
        &self,
        region: Option<&str>,
        resource: Option<&str>,
        deployment: Option<&str>,
    ) -> Result<Settings> {
        let mut base = self.base.to_owned();
        if self.name.starts_with("bedrock") {
            let env_region = ["AWS_REGION", "AWS_DEFAULT_REGION"]
                .into_iter()
                .find_map(|key| env::var(key).ok());
            let region = region
                .or(env_region.as_deref())
                .unwrap_or("us-east-1")
                .trim();
            ensure!(
                label(region)
                    && region.matches('-').count() >= 2
                    && region
                        .rsplit('-')
                        .next()
                        .is_some_and(|code| code.bytes().all(|c| c.is_ascii_digit())),
                "use an AWS region such as us-east-1"
            );
            base = base.replace("{region}", region);
        }
        if self.name.starts_with("azure") {
            let resource = resource
                .context("pass --resource with your Azure resource name")?
                .trim();
            ensure!(label(resource), "invalid Azure resource name");
            base = base.replace("{resource}", resource);
        }
        Ok(Settings {
            provider: Some(self.provider),
            api_base: Some(base),
            api_key_env: Some(self.key.into()),
            auth: Some(Auth::ApiKey),
            model: Some(deployment.unwrap_or(self.model).into()),
            ..Settings::default()
        })
    }
}

pub fn configure(home: &Path, preset: &Settings) -> Result<()> {
    config::edit_document(home, |data| {
        for key in [
            "gateway",
            "accounts",
            "request_extra",
            "context_window",
            "max_output_tokens",
            "service_tier",
        ] {
            data.remove(key);
        }
        for (key, value) in [
            ("provider", json!(preset.provider)),
            ("api_base", json!(preset.api_base)),
            ("api_key_env", json!(preset.api_key_env)),
            ("model", json!(preset.model)),
            ("auth", json!(preset.auth)),
        ] {
            data.insert(key.into(), value);
        }
        Ok(())
    })
}
