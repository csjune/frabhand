//! Terminal sign-in prompts and credential commands. Keep prompts and secret input outside
//! the conversation so using a terminal command does not share a credential with the model.

use crate::{line, read_key};
use anyhow::{Context, Result};
use frabhand::{
    agent::Agent,
    config::{self, Auth, Config, Provider, Settings},
    services, vertex,
};
use serde_json::Value;
use std::env;

pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub fn choose(title: &str, choices: &[&str]) -> Result<Option<usize>> {
    println!("{title}");
    for (index, label) in choices.iter().enumerate() {
        println!("  {}. {}", index + 1, printable(label));
    }
    let Some(answer) = line("Choice (Enter cancels): ")?.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let index = answer
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .filter(|&n| n < choices.len())
        .context("choose one of the numbered options")?;
    Ok(Some(index))
}

fn has_credentials(credential_status: &Value, cfg: &Config) -> bool {
    match cfg.auth {
        Auth::None | Auth::Google => true,
        Auth::Chatgpt => credential_status["chatgpt"] == true,
        Auth::Auto if cfg.allows_plan_auth() && credential_status["chatgpt"] == true => true,
        _ => {
            env::var_os(&cfg.api_key_env).is_some_and(|key| !key.is_empty())
                || credential_status["api_keys_saved"]
                    .as_array()
                    .is_some_and(|keys| keys.iter().any(|key| key == &cfg.api_key_env))
        }
    }
}

pub async fn command(agent: &mut Agent, name: &str, arg: &str) -> Result<String> {
    if name == "/logout" {
        return logout(agent, arg).await;
    }
    let home = agent.session.home().to_owned();
    let prior = agent.store.status()?;
    let current = has_credentials(&prior, &agent.session.config);
    let mut service = arg;
    let mut named = !arg.is_empty();
    if service.is_empty() {
        let labels = [
            "Continue with ChatGPT",
            "Paste an OpenAI API key",
            "Paste an Anthropic API key",
            "Another service or gateway",
            "Continue with GitHub Copilot",
        ];
        let Some(index) = choose(
            if current {
                "Sign in"
            } else {
                "Set up frabhand"
            },
            &labels,
        )?
        else {
            return Ok("Sign-in cancelled.".into());
        };
        service = ["chatgpt", "openai", "anthropic", "other", "copilot"][index];
        if service == "other" {
            let mut services: Vec<_> = services::names()
                .filter(|s| !matches!(*s, "openai" | "anthropic"))
                .collect();
            services.extend(["vertex", "vertex-claude", "A gateway or a local server"]);
            let Some(index) = choose("Which service?", &services)? else {
                return Ok("Sign-in cancelled.".into());
            };
            service = services[index];
            named = true;
        }
    }
    let mut message = match service {
        "A gateway or a local server" => {
            return Ok("Set api_base and provider in config.json; \
            save its key with frabhand login --key-env NAME."
                .into());
        }
        "chatgpt" => {
            if tokio::select! {
                result = agent.store.login(1455, false, env::var_os("SSH_CONNECTION").is_some()) => { result?; true }
                _ = tokio::signal::ctrl_c() => false,
            } {
                if !current {
                    let defaults = Settings {
                        provider: Some(Provider::OpenaiResponses),
                        ..Settings::default()
                    };
                    services::configure(&home, &defaults)?;
                }
                "Signed in with ChatGPT.".into()
            } else {
                return Ok("Stopped waiting for the browser.".into());
            }
        }
        "copilot" => {
            if choose(
                "Keep the GitHub sign-in in a file?",
                &["Continue", "Cancel"],
            )? != Some(0)
            {
                return Ok("Copilot sign-in cancelled.".into());
            }
            frabhand::copilot::login(&home, true, false, true).await?;
            "Signed in with GitHub Copilot.".into()
        }
        "vertex" | "vertex-claude" => {
            let Some(project) = line("Google Cloud project: ")?.filter(|p| !p.is_empty()) else {
                return Ok("Sign-in cancelled.".into());
            };
            vertex::configure(&home, service == "vertex-claude", &project, "global")?;
            "Configured Vertex AI to use Application Default Credentials.".into()
        }
        _ => {
            let preset = services::get(service)?;
            let mut region = None;
            let mut resource = None;
            let mut deployment = None;
            if service.starts_with("bedrock") {
                region = line("AWS region (Enter uses the default): ")?.filter(|s| !s.is_empty());
            }
            if service.starts_with("azure") {
                resource = line("Azure resource name: ")?.filter(|s| !s.is_empty());
                deployment =
                    line("Model deployment (Enter uses the default): ")?.filter(|s| !s.is_empty());
            }
            let config = preset.settings(
                region.as_deref(),
                resource.as_deref(),
                deployment.as_deref(),
            )?;
            let key = read_key(preset.key)?;
            agent.store.save_key(preset.key, Some(key.trim())).await?;
            let prefer = named
                || !current
                || (agent.session.config.api_key_env != preset.key
                    && choose(
                        "Use this service for new sessions?",
                        &["Yes", "Keep the current default"],
                    )? == Some(0));
            if prefer {
                services::configure(&home, &config)?;
            }
            format!("{} API key saved.", preset.name)
        }
    };
    if !current && agent.session.items.is_empty() {
        let cfg = Config::new(
            config::settings(&home)?,
            Settings::default(),
            agent.session.config.trusted,
        )?
        .interactive(true);
        if has_credentials(&agent.store.status()?, &cfg) || cfg.provider == Provider::Copilot {
            agent.session.switch_config(cfg)?;
            message.push_str(&format!(
                " This session now uses {}.",
                agent.session.config.model
            ));
        }
    }
    Ok(message)
}

async fn logout(agent: &Agent, arg: &str) -> Result<String> {
    let status = agent.store.status()?;
    let mut found = Vec::new();
    if status["chatgpt"] == true {
        found.push("chatgpt");
    }
    found.extend(
        status["api_keys_saved"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    );
    if found.is_empty() {
        return Ok("No saved credential to remove. Environment keys are not changed.".into());
    }
    let selection = if arg == "all" {
        found
    } else if !arg.is_empty() {
        let name = services::get(arg).ok().map_or(arg, |service| service.key);
        if !found.contains(&name) {
            return Ok("No matching saved credential.".into());
        }
        vec![name]
    } else if found.len() > 1 {
        let mut choices = found.clone();
        choices.push("All of them");
        match choose(
            "Remove which credential? (Environment keys are not changed.)",
            &choices,
        )? {
            None => return Ok("Sign-out cancelled.".into()),
            Some(index) if index == found.len() => found,
            Some(index) => vec![found[index]],
        }
    } else {
        found
    };
    for name in selection {
        if name == "chatgpt" {
            agent.store.logout().await?;
        } else {
            agent.store.save_key(name, None).await?;
        }
    }
    Ok("Removed saved credentials. Environment keys were not changed.".into())
}
