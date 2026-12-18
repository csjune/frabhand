//! Optional zero-output Anthropic requests while Bash runs. Never rebuild a prefix from
//! the live transcript: adding the latest tool use would turn a cache hit into a write.
use crate::{auth::Credential, config::Provider, provider, session::Session, usage};
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep_until, timeout};

pub(super) struct Keepalive {
    body: Value,
    credential: Credential,
    started: Instant,
    interval: Duration,
    tokens: u64,
    savings: f64,
    read_cost: f64,
    remaining: u64,
}

impl Keepalive {
    pub(super) fn new(
        session: &Session,
        mut body: Value,
        credential: Credential,
        started: Instant,
        raw: &Value,
    ) -> Option<Self> {
        let cfg = &session.config;
        let seconds = cfg.runtime.cache_keepalive_s?;
        let remaining = cfg.runtime.cache_keepalive_max.unwrap_or(200).min(200);
        if cfg.provider != Provider::Anthropic
            || !(1..300).contains(&seconds)
            || remaining == 0
            || cfg.runtime.max_cost_usd.is_some_and(|cap| cap > 0.0)
            || body["cache_control"]["type"] != "ephemeral"
            || body["cache_control"].get("ttl").is_some()
        {
            return None;
        }
        let used = usage::from_wire(raw);
        let tokens = used.cached_tokens.checked_add(used.cache_write_tokens)?;
        let rate = usage::price(session, used.input_tokens)?;
        let read = rate["cached_input"].as_f64()?;
        let write = rate["cache_write"]
            .as_f64()
            .or_else(|| rate["input"].as_f64())?;
        if tokens == 0 || read <= 0.0 || write <= read {
            return None;
        }
        let savings = tokens as f64 * (write - read);
        let read_cost = tokens as f64 * read
            + used.input_tokens.saturating_sub(tokens) as f64 * rate["input"].as_f64()?;
        if read_cost >= savings || read_cost <= 0.0 {
            return None;
        }
        body["max_tokens"] = json!(0);
        body["stream"] = json!(false);
        Some(Self {
            body,
            credential,
            started,
            interval: Duration::from_secs(seconds),
            tokens,
            savings,
            read_cost,
            remaining,
        })
    }

    pub(super) async fn refresh(
        &mut self,
        session: &Session,
        http: &Client,
        charges: &mut Vec<Value>,
    ) {
        while self.remaining > 0 && self.read_cost < self.savings {
            sleep_until(self.started + self.interval).await;
            if self.started.elapsed() >= Duration::from_secs(300) {
                break;
            }
            self.started = Instant::now();
            // If Bash wins the select during a request its billing is unknown. Don't repeat it.
            let remaining = std::mem::take(&mut self.remaining);
            let request = provider::send(
                http,
                &session.config,
                &self.credential,
                &self.body,
                &session.info.id,
                |_| {},
            );
            let Ok(Ok(reply)) = timeout(Duration::from_secs(30), request).await else {
                break;
            };
            let used = usage::from_wire(&reply.usage);
            charges.push(reply.usage);
            if used.cached_tokens < self.tokens
                || used.cache_write_tokens != 0
                || used.output_tokens != 0
            {
                break;
            }
            let Some(rate) = usage::price(session, used.input_tokens) else {
                break;
            };
            self.savings -= usage::rate_cost(&rate, &used);
            self.remaining = remaining - 1;
        }
        self.remaining = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::Kind,
        config::{Config, Settings},
    };
    use axum::{Json, Router, extract::State, routing::post};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn opt_in_reuses_prefix_without_output_and_stops_after_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings: Settings = serde_json::from_value(json!({
            "provider": "anthropic",
            "auth": "none",
            "api_base": format!("http://{}", listener.local_addr().unwrap()),
            "pricing_per_token": {
                "input": 0.01,
                "cached_input": 0.001,
                "cache_write": 0.0125,
                "output": 0.03
            }
        }))
        .unwrap();
        let cfg = Config::new(settings, Settings::default(), false).unwrap();
        let mut session = Session::create(tmp.path(), tmp.path().into(), cfg).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/v1/messages",
                post(
                    |State(hits): State<Arc<AtomicUsize>>, Json(body): Json<Value>| async move {
                        assert_eq!(body["max_tokens"], 0);
                        assert_eq!(body["stream"], false);
                        assert_eq!(body["messages"][0]["content"], "prefix");
                        let count = hits.fetch_add(1, Ordering::SeqCst);
                        if count == 0 {
                            Json(json!({"content":[],"usage":{"cache_read_input_tokens":100}}))
                        } else {
                            Json(json!({"content":[],"usage":{"cache_creation_input_tokens":100}}))
                        }
                    },
                ),
            )
            .with_state(hits.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let make = |session: &Session| {
            Keepalive::new(
                session,
                json!({
                    "messages": [{"role": "user", "content": "prefix"}],
                    "cache_control": {"type": "ephemeral"}
                }),
                Credential {
                    kind: Kind::None,
                    token: None,
                    subject: None,
                },
                Instant::now(),
                &json!({"cache_read_input_tokens": 100}),
            )
        };
        assert!(make(&session).is_none());
        session.config.runtime.cache_keepalive_s = Some(240);
        session.config.runtime.max_cost_usd = Some(1.0);
        assert!(make(&session).is_none());
        session.config.runtime.max_cost_usd = None;
        session.config.runtime.cache_keepalive_max = Some(0);
        assert!(make(&session).is_none());
        session.config.runtime.cache_keepalive_max = Some(5);
        let mut plan = make(&session).unwrap();
        assert_eq!(plan.interval, Duration::from_secs(240));
        plan.interval = Duration::from_millis(10);
        let http = Client::builder().no_proxy().build().unwrap();
        let mut charges = Vec::new();
        timeout(
            Duration::from_secs(3),
            plan.refresh(&session, &http, &mut charges),
        )
        .await
        .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(charges.len(), 2);
        assert_eq!(plan.remaining, 0);
        server.abort();
    }

    #[test]
    fn rejects_interval_at_or_above_five_minutes() {
        let invalid: Settings = serde_json::from_value(json!({"cache_keepalive_s": 300})).unwrap();
        assert!(Config::new(invalid, Settings::default(), false).is_err());
        let disabled: Settings = serde_json::from_value(json!({"cache_keepalive_s": 0})).unwrap();
        assert!(Config::new(disabled, Settings::default(), false).is_ok());
    }
}
