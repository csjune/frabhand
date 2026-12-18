//! Retry only the provider exchange. Tool execution and session saves live in the caller.
use super::{Agent, Steering, delta_event, keepalive::Keepalive};
use crate::{
    auth::Kind,
    context, progress,
    provider::{self, ApiError, Delta, Refusal, Reply, StreamInterrupted},
    session::now,
    usage,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::Duration;

impl Agent {
    pub(super) async fn model_call(
        &mut self,
        turn: usize,
        event: &mut impl FnMut(Value),
        steering: &mut Steering,
        summary: Option<(&[Value], u64)>,
    ) -> Result<(Reply, Option<Keepalive>)> {
        let mut cfg = self.session.config.clone();
        if let Some((_, cap)) = summary {
            cfg.request.cache_instructions = Some(false);
            cfg.max_output_tokens = Some(cap);
            for key in [
                "tools",
                "tool_choice",
                "parallel_tool_calls",
                "messages",
                "input",
                "system",
                "instructions",
                "max_tokens",
                "max_completion_tokens",
                "max_output_tokens",
                "response_format",
                "text",
            ] {
                cfg.request.request_extra.remove(key);
            }
        }
        let mut refreshed = false;
        let mut force_refresh = false;
        let mut regular = 0_u32;
        let mut streams = 0_u32;
        let mut lost_connections = 0_u32;
        let mut without_stream_options = false;
        let mut usage_waited = 0.0;
        let mut total_waited = 0.0;
        let mut usage_retries = 0;
        let mut initial_auth = None;
        loop {
            self.check_cost()?;
            let saved = steering.save(&mut self.session)?;
            if saved > 0 {
                event(json!({"type":"steer_saved", "count":saved}));
            }
            let credential = self.store.credential(&cfg, force_refresh).await?;
            force_refresh = false;
            // Auto auth can change after the effort was selected. Check the actual credential on every retry.
            if cfg.reasoning_effort.as_deref() == Some("persistent")
                && !(cfg.supports_hosted_clock() && credential.kind == Kind::ApiKey)
            {
                bail!("Persistent requires a supported model and an OpenAI Responses API key.");
            }
            let identity = (credential.kind, credential.subject.as_deref());
            let first =
                initial_auth.get_or_insert_with(|| (identity.0, identity.1.map(str::to_owned)));
            if (first.0, first.1.as_deref()) != identity {
                bail!(
                    "authentication method or account changed during retry; resume the session manually"
                );
            }
            let (items, prompt) = summary.map_or(
                (self.session.items.as_slice(), self.session.prompt.as_str()),
                |(items, _)| (items, context::SUMMARY_SYSTEM),
            );
            let interactive_prompt = (summary.is_none()
                && cfg.runtime.progress_updates == Some(true))
            .then(|| format!("{prompt}{}", progress::PROMPT));
            let prompt = interactive_prompt.as_deref().unwrap_or(prompt);
            let mut body = provider::request(
                &cfg,
                items,
                prompt,
                &self.session.info.id,
                credential.kind == Kind::Chatgpt,
            );
            if summary.is_none()
                && steering.questions.is_some()
                && cfg.runtime.request_user_input != Some(false)
            {
                super::questions::advertise(cfg.provider, &mut body);
            }
            if summary.is_some()
                && let Some(fields) = body.as_object_mut()
            {
                if fields
                    .get("reasoning")
                    .is_some_and(|v| v.get("experimental").is_some())
                {
                    fields.remove("reasoning");
                }
                fields.remove("tool_choice");
                fields.insert("tools".into(), json!([]));
            }
            if without_stream_options && let Some(fields) = body.as_object_mut() {
                fields.remove("stream_options");
            }
            self.session.prepare_and_trace_request(
                turn,
                &mut body,
                if summary.is_some() {
                    "compaction"
                } else {
                    "turn"
                },
            )?;
            if summary.is_none() {
                event(json!({"type":"model_call", "turn":turn}));
            }
            let mut relay = |delta: Delta<'_>| {
                if summary.is_none() {
                    event(delta_event(delta));
                }
            };
            let started = tokio::time::Instant::now();
            let transport = if !steering.http_only && steering.rx.is_some() {
                match provider::ws::send(&cfg, &credential, &body, steering, &mut relay).await {
                    Err(error)
                        if !error.is::<ApiError>()
                            && !error.is::<Refusal>()
                            && !error.is::<StreamInterrupted>() =>
                    {
                        steering.http_only = true;
                        event(
                            json!({"type":"transport_fallback","reason":"WebSocket unavailable; continuing over HTTP"}),
                        );
                        continue;
                    }
                    result => result,
                }
            } else if cfg.provider == crate::config::Provider::Copilot {
                let home = self
                    .session
                    .dir
                    .parent()
                    .and_then(std::path::Path::parent)
                    .context("missing Freehand home")?;
                provider::send_copilot(home, body.clone(), &mut relay).await
            } else {
                provider::send(
                    &self.http,
                    &cfg,
                    &credential,
                    &body,
                    &self.session.info.id,
                    &mut relay,
                )
                .await
            };
            let error = match transport {
                Ok(reply) => {
                    if reply.exhausted {
                        // Charge the response, but never checkpoint or dispatch partial output.
                        let used = usage::record(&mut self.session, &reply.usage);
                        self.session.trace(&json!({"type":"response","call":turn,"model":cfg.model,
                            "output":[],"usage":reply.usage,"accounting":used,"time":now(),"context_full":true}))?;
                        self.session.save()?;
                        return Err(ApiError {
                            status: 400,
                            body: json!({"code":"context_window_exceeded"}),
                            retry_after: None,
                        }
                        .into());
                    }
                    if let Some(limit) = reply.prompt_limit {
                        self.session.record_copilot_window(limit);
                    }
                    if summary.is_some() {
                        let used = usage::record(&mut self.session, &reply.usage);
                        self.session.trace(
                            &json!({"type":"response","call":turn,"purpose":"compaction",
                            "output":reply.items,"usage":reply.usage,"model":cfg.model,"accounting":used,"time":now()}),
                        )?;
                        self.session.save()?;
                    }
                    let keepalive = if summary.is_none() && !reply.calls.is_empty() {
                        Keepalive::new(&self.session, body, credential, started, &reply.usage)
                    } else {
                        None
                    };
                    return Ok((reply, keepalive));
                }
                Err(error) => error,
            };
            self.session
                .trace(&json!({"type":"error", "call":turn, "message":error.to_string()}))?;
            let api = error.downcast_ref::<ApiError>();
            if cfg.reasoning_effort.as_deref() == Some("persistent")
                && credential.kind == Kind::ApiKey
                && let Some(api) = api
            {
                if api.code() == Some("reasoning_deadline_exceeded") {
                    bail!("The Persistent reasoning deadline expired.");
                }
                if matches!(api.status, 200 | 400 | 422) && {
                    let body = api.body.to_string().to_ascii_lowercase();
                    ["clock", "persistent", "reasoning_deadline"]
                        .iter()
                        .any(|s| body.contains(s))
                } {
                    bail!("Persistent reasoning was rejected by the service.");
                }
            }
            if !without_stream_options
                && body.get("stream_options").is_some()
                && api.is_some_and(|api| {
                    api.status == 400 && api.body.to_string().contains("stream_options")
                })
            {
                without_stream_options = true;
                continue;
            }
            if api.is_some_and(|e| e.status == 401)
                && credential.kind == Kind::None
                && cfg.api_key_env.is_empty()
            {
                bail!(
                    "HTTP 401: the server asked for an API key and none was sent. Name one with --api-key-env."
                );
            }
            if api.is_some_and(|e| e.status == 401)
                && matches!(credential.kind, Kind::Chatgpt | Kind::Google)
                && !refreshed
            {
                force_refresh = true;
                refreshed = true;
                continue;
            }
            // Wait for subscription limits separately from ordinary retryable HTTP errors or API-key quota failures.
            if let Some(limit) = api.filter(|e| e.plan_limit()) {
                if limit.status == 429
                    && credential.kind == Kind::Chatgpt
                    && cfg.auto_resume_usage_limit
                    && let Some(wait) =
                        usage::plan(limit, now(), usage_waited, total_waited, cfg.retry_budget_s)
                {
                    usage_retries += 1;
                    self.session.info.status = "waiting_usage_limit".into();
                    self.session.save()?;
                    event(
                        json!({"type":"retry", "layer":"usage_limit", "reason":"ChatGPT plan usage limit reached",
                            "wait_s":wait.seconds, "retry_at":now()+wait.seconds, "scheduled":wait.scheduled,
                            "attempt":usage_retries,"status":429}),
                    );
                    tokio::time::sleep(Duration::from_secs_f64(wait.seconds)).await;
                    usage_waited += wait.seconds;
                    total_waited += wait.seconds;
                    self.session.info.status = "running".into();
                    continue;
                }
                return Err(error);
            }
            if api.is_some_and(ApiError::permanent) {
                return Err(error);
            }
            let req_error = error.downcast_ref::<reqwest::Error>();
            let stream_failure = error.is::<StreamInterrupted>()
                || api.is_some_and(|e| {
                    e.status == 200
                        && !matches!(
                            e.code(),
                            Some("server_overloaded" | "policy_capacity_unavailable")
                        )
                });
            let request_failure = api.is_some_and(|e| {
                matches!(e.status, 408 | 409 | 500..=599)
                    || e.status == 429
                        && (e.retry_after.is_some()
                            || matches!(e.code(), Some("rate_limit_exceeded" | "rate_limit_error")))
            }) || req_error
                .is_some_and(|e| e.is_timeout() || e.is_connect() || e.is_body());
            let is_remote = reqwest::Url::parse(&cfg.api_base).ok().is_some_and(|url| {
                url.host_str().is_some_and(|host| {
                    !host.eq_ignore_ascii_case("localhost")
                        && !host
                            .trim_matches(['[', ']'])
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|address| address.is_loopback())
                })
            });
            let has_lost_connection = is_remote
                && cfg.retry.unbounded_connection_retries.unwrap_or(true)
                && req_error.is_some_and(|e| e.is_connect() && !e.is_timeout());
            let (layer, used, limit) = if stream_failure {
                (
                    "stream",
                    &mut streams,
                    Some(cfg.retry.stream_max_retries.unwrap_or(5).min(100)),
                )
            } else if request_failure
                && regular < cfg.retry.request_max_retries.unwrap_or(4).min(100)
            {
                (
                    "request",
                    &mut regular,
                    Some(cfg.retry.request_max_retries.unwrap_or(4).min(100)),
                )
            } else if has_lost_connection {
                ("connection", &mut lost_connections, None)
            } else {
                return Err(error);
            };
            if limit.is_some_and(|limit| *used >= limit) {
                return Err(error);
            }
            let wait = api.and_then(|error| error.retry_after).unwrap_or_else(|| {
                if layer == "connection" {
                    (5.0 * 2_f64.powi((*used).min(4) as i32)).min(60.0)
                } else {
                    (0.2 * 2_f64.powi((*used).min(10) as i32)).min(60.0)
                }
            });
            if wait > 24.0 * 3600.0
                || cfg
                    .retry_budget_s
                    .is_some_and(|budget| wait + total_waited > budget)
            {
                return Err(error);
            }
            *used = used.saturating_add(1);
            event(
                json!({"type":"retry", "layer":layer, "reason":error.to_string(), "wait_s":wait,
                "retry_at":now()+wait,"attempt":*used,"max_retries":limit,
                "status":error.downcast_ref::<ApiError>().map(|api| api.status),
                "waiting_for_network":layer=="connection"}),
            );
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
            total_waited += wait;
        }
    }
}
