//! Turn orchestration shared by all front ends. Persistence, provider retries, and tool execution
//! are separate checkpoints to keep a retry from replaying effects that have already happened.

pub mod questions;
mod request;
pub use crate::tool::UserShell;
use crate::{
    auth::Store,
    context, hooks, instructions, progress,
    provider::{self, ApiError, Delta, Outcome, Refusal},
    session::{Session, now, private_dir},
    tool, usage,
};
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

pub struct Agent {
    pub session: Session,
    pub store: Store,
    pub http: Client,
}

fn continued_deadline(previous: Option<Value>, items: &[Value]) -> Result<Value> {
    let latest = provider::latest_deadline(items);
    if let (Some(known), Some(replacement)) = (&previous, latest)
        && known["deadline"] != replacement["deadline"]
    {
        bail!("The Persistent deadline changed during the task.");
    }
    latest
        .cloned()
        .or(previous)
        .context("No Persistent deadline returned. Check whether this connection supports it.")
}

#[test]
fn deadline_is_required_before_tools_and_cannot_be_extended_by_a_continuation() {
    let call = json!({"type":"function_call","name":"bash","call_id":"call"});
    let cutoff = json!({"type":"reasoning_deadline","deadline":"2026-01-01T00:00:00Z"});
    let later = json!({"type":"reasoning_deadline","deadline":"2026-01-02T00:00:00Z"});
    assert!(continued_deadline(None, std::slice::from_ref(&call)).is_err());
    let first = continued_deadline(None, &[cutoff.clone(), call]).unwrap();
    assert_eq!(
        continued_deadline(Some(first.clone()), &[]).unwrap(),
        cutoff
    );
    assert!(continued_deadline(Some(first), std::slice::from_ref(&later)).is_err());
    assert_eq!(
        continued_deadline(None, std::slice::from_ref(&later)).unwrap(),
        later
    );
}

fn first_title(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default();
    if line.chars().nth(80).is_none() {
        return line.to_owned();
    }
    let mut short: String = line.chars().take(79).collect();
    if let Some(index) = short
        .rfind(' ')
        .filter(|i| short[..*i].chars().count() > 40)
    {
        short.truncate(index);
    }
    format!("{}…", short.trim_end_matches([' ', ',', ';', ':', '-']))
}

#[test]
fn fallback_title_is_a_single_line_with_a_word_or_unicode_boundary() {
    assert_eq!(first_title(" 안녕\nworld"), "안녕");
    assert_eq!(
        first_title(&"가".repeat(81)),
        format!("{}…", "가".repeat(79))
    );
    assert_eq!(
        first_title(&format!("{}: {}", "a".repeat(55), "b".repeat(60))),
        format!("{}…", "a".repeat(55))
    );
}

fn delta_event(delta: Delta<'_>) -> Value {
    match delta {
        Delta::Text(text) => json!({"type":"text_delta","text":text}),
        Delta::Reasoning(text) => json!({"type":"reasoning_delta","text":text}),
    }
}

#[derive(Default)]
pub struct Steering {
    questions: Option<tokio::sync::mpsc::UnboundedSender<questions::Pending>>,
    rx: Option<tokio::sync::mpsc::Receiver<String>>,
    pub(crate) queued: Vec<String>,
    http_only: bool,
    hosted_clock: Option<bool>,
    report_usage: bool,
    image_warnings: bool,
}

impl Steering {
    pub fn with_questions(
        mut self,
        sender: tokio::sync::mpsc::UnboundedSender<questions::Pending>,
    ) -> Self {
        self.questions = Some(sender);
        self
    }

    /// The terminal updates its meter between tool calls, while the agent owns the session.
    pub fn with_usage(mut self) -> Self {
        self.report_usage = true;
        self
    }

    pub fn with_image_warnings(mut self, enabled: bool) -> Self {
        self.image_warnings = enabled;
        self
    }

    pub fn interactive(
        config: &crate::config::Config,
    ) -> (tokio::sync::mpsc::Sender<String>, Self) {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        (
            tx,
            Self {
                rx: Some(rx),
                http_only: !config.can_steer(),
                ..Self::default()
            },
        )
    }

    pub(crate) async fn receive(&mut self) {
        let Some(rx) = &mut self.rx else {
            std::future::pending().await
        };
        if let Some(text) = rx.recv().await {
            self.queued.push(text);
        } else {
            self.rx = None;
        }
    }

    fn drain(&mut self) {
        if let Some(rx) = &mut self.rx {
            while let Ok(text) = rx.try_recv() {
                self.queued.push(text);
            }
        }
    }

    fn close(&mut self) {
        if let Some(rx) = &mut self.rx {
            rx.close();
        }
        self.drain();
    }

    pub(crate) fn consumed(&mut self, used: &[usize]) {
        self.queued = std::mem::take(&mut self.queued)
            .into_iter()
            .enumerate()
            .filter_map(|(index, text)| (!used.contains(&index)).then_some(text))
            .collect();
    }

    fn save(&mut self, session: &mut Session) -> Result<usize> {
        self.drain();
        let count = self.queued.len();
        if count > 0 {
            session.items.extend(
                self.queued
                    .drain(..)
                    .map(|text| provider::user_body(session.config.provider, &text, &[])),
            );
            session.save()?;
        }
        Ok(count)
    }
}

fn content_schema_error(message: &str) -> bool {
    if ![
        "missing field",
        "invalid type",
        "unknown variant",
        "unknown field",
    ]
    .iter()
    .any(|diagnostic| message.contains(diagnostic))
    {
        return false;
    }
    message
        .split(|c: char| !c.is_ascii_alphanumeric() && !"._[]".contains(c))
        .any(|field| {
            let Some(path) = field
                .strip_prefix("messages")
                .or_else(|| field.strip_prefix("input"))
            else {
                return false;
            };
            let path = path.strip_suffix(".content").unwrap_or(path);
            path.strip_prefix('.')
                .or_else(|| path.strip_prefix('[')?.strip_suffix(']'))
                .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn rejects_compaction(error: &ApiError) -> bool {
    let message = error.body.to_string().to_ascii_lowercase();
    match error.status {
        400 => !message.contains("effort"),
        422 => content_schema_error(&message),
        200 if matches!(
            error.code(),
            Some("validation_error" | "invalid_request_error")
        ) =>
        {
            content_schema_error(&message)
                || [
                    "no tool call found",
                    "tool_result",
                    "tool_use_id",
                    "tool_call_id",
                ]
                .iter()
                .any(|key| message.contains(key))
        }
        _ => false,
    }
}

#[test]
fn schema_rejection_is_specific_to_message_content() {
    assert!(content_schema_error(
        "messages[4]: unknown variant `unsupported_attachment`"
    ));
    assert!(content_schema_error("input.0.content: missing field `url`"));
    assert!(!content_schema_error(
        "messages[0].tools: unknown field `name`"
    ));
    assert!(!content_schema_error("input[0]: too long"));
}

impl Agent {
    pub const SHARED_SHELL: &str = "[harness] The user ran this shell command:\n";

    pub fn shell_note(command: &str, result: &str) -> String {
        format!("{}{command}\n\n{result}", Self::SHARED_SHELL)
    }

    pub fn record_shell(&mut self, note: &str) -> Result<()> {
        self.session.reload_items()?;
        self.session
            .items
            .push(provider::note(self.session.config.provider, note));
        self.session.save()
    }

    pub async fn shell(&mut self, command: &str, share: bool) -> Result<String> {
        let result = UserShell::new(&self.session).run(command, |_| {}).await?;
        if share {
            self.record_shell(&Self::shell_note(command, &result))?;
        }
        Ok(result)
    }

    pub async fn run(
        &mut self,
        input: Option<(&str, &[PathBuf])>,
        event: impl FnMut(Value),
    ) -> Result<String> {
        self.run_with_cancel(input, event, async {
            tokio::signal::ctrl_c().await.context("listen for Ctrl-C")
        })
        .await
    }

    pub async fn run_with_cancel(
        &mut self,
        input: Option<(&str, &[PathBuf])>,
        event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
    ) -> Result<String> {
        self.run_steerable(input, event, cancelled, Steering::default())
            .await
    }

    pub async fn run_steerable(
        &mut self,
        input: Option<(&str, &[PathBuf])>,
        mut event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
        steering: Steering,
    ) -> Result<String> {
        let input = if let Some((text, images)) = input {
            let cfg = &self.session.config;
            let item = if images.is_empty() {
                provider::user_body(cfg.provider, text, &[])
            } else {
                let (provider, limit) = (cfg.provider, cfg.image_budget());
                let paths = images.to_vec();
                let message = text.to_owned();
                let warn = steering.image_warnings;
                let (item, warnings) = tokio::task::spawn_blocking(move || {
                    if warn {
                        Ok(provider::user_with_warnings(
                            provider, &message, &paths, limit,
                        ))
                    } else {
                        provider::user(provider, &message, &paths, Some(limit))
                            .map(|item| (item, Vec::new()))
                    }
                })
                .await??;
                for message in warnings {
                    event(json!({"type":"image_warning", "message":message}));
                }
                item
            };
            Some((text, item))
        } else {
            None
        };
        self.run_item_with_steering(input, event, cancelled, steering)
            .await
    }

    pub async fn run_item(
        &mut self,
        input: Option<(&str, Value)>,
        event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
    ) -> Result<String> {
        self.run_item_with_steering(input, event, cancelled, Steering::default())
            .await
    }

    pub async fn run_item_with_steering(
        &mut self,
        input: Option<(&str, Value)>,
        mut event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
        mut steering: Steering,
    ) -> Result<String> {
        let cfg = self.session.config.clone();
        let started = std::time::Instant::now();
        let mut changes = Vec::new();
        let mut step = 0;
        let mut event = |item: Value| {
            if let Some(change) = crate::session::ContextChange::from_event(&item, step) {
                changes.push(change);
            }
            if item["type"] == "tool_end" {
                step += 1;
            }
            event(item);
        };
        self.session.reload_items()?;
        // Measure the saved transcript before adding this question to both sides of the recovery backup.
        let changed = self.session.transcript_backup.as_ref().map(|old| {
            context::edit::event(
                "between turns",
                old.tokens_before,
                &old.items,
                &self.session.items,
            )
        });
        provider::repair(cfg.provider, &mut self.session.items);
        let continuing = input.is_none();
        let first = input.is_some() && self.session.awaiting_first_question();
        if let Some((text, mut user)) = input {
            if first {
                let context = instructions::context_block(
                    self.session.home(),
                    &self.session.info.cwd,
                    cfg.trusted,
                    &self.session.acp_mcp_names,
                )?;
                instructions::prepend(&mut user, &context);
            }
            if let Some(backup) = &mut self.session.transcript_backup {
                backup.items.push(user.clone());
            }
            self.session.items.push(user);
            if self.session.info.title.is_none() {
                self.session.info.title = Some(first_title(text));
            }
        } else if !self.session.info.unfinished {
            bail!("this session has no unfinished turn");
        }
        // Save the pending turn before any provider call so an interruption leaves something to resume.
        self.session.info.unfinished = true;
        self.session.info.status = "running".into();
        self.session.save()?;
        event(json!({"type":"session", "id":self.session.info.id}));
        let mut estimate = self.session.info.last_context_tokens;
        if let Some(change) = changed {
            estimate = change["estimated_tokens_after"].as_u64();
            event(change);
        }
        if first && self.session.info.calls == 0 && !self.session.terminal_started {
            hooks::run(&self.session, "on_session_start", Value::Null).await;
        }
        let mut partial = String::new();
        let mut stopped = false;
        let mut relay = |item: Value| {
            match item["type"].as_str() {
                Some("text_delta") => partial.push_str(item["text"].as_str().unwrap_or_default()),
                Some("model_call" | "retry" | "text" | "tool_start") => partial.clear(),
                _ => (),
            }
            event(item);
        };
        let result = tokio::select! {
            result = self.turn(&mut relay, &mut steering, estimate, continuing) => result,
            interrupted = cancelled => match interrupted {
                Ok(()) => {
                    stopped = true;
                    Err(anyhow::anyhow!("interrupted by user"))
                }
                Err(error) => Err(error),
            },
        };
        if stopped && !partial.trim().is_empty() {
            let text = partial.trim();
            let reply = match cfg.provider {
                crate::config::Provider::OpenaiResponses => {
                    json!({"type":"message", "role":"assistant",
                    "content":[{"type":"output_text","text":text}]})
                }
                crate::config::Provider::Anthropic => json!({"role":"assistant",
                    "content":[{"type":"text","text":text}]}),
                _ => json!({"role":"assistant", "content":text}),
            };
            if let Some(previous) = &mut self.session.transcript_backup {
                previous.items.push(reply.clone());
            }
            self.session.items.push(reply);
        }
        steering.close();
        let api_error = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<ApiError>());
        let usage_limit = api_error.is_some_and(ApiError::plan_limit);
        let context_full = api_error.is_some_and(ApiError::context_full);
        let refused = result.as_ref().is_err_and(|e| e.is::<Refusal>());
        let cost_limit = result.as_ref().is_err_and(|e| e.is::<usage::CostLimit>());
        self.session.info.status = if result.is_ok() {
            "done"
        } else if stopped {
            "interrupted"
        } else if usage_limit {
            "stopped_usage_limit"
        } else if context_full {
            "context_full"
        } else if refused {
            "stopped_refusal"
        } else if cost_limit {
            "stopped_max_cost"
        } else {
            "error"
        }
        .into();
        provider::repair(cfg.provider, &mut self.session.items);
        let waiting_message = !steering.queued.is_empty();
        steering.save(&mut self.session)?;
        self.session.info.unfinished =
            (result.is_err() && !refused && !cost_limit) || waiting_message;
        // A rewind or transcript edit can invalidate positional indices. Anchor the receipt to
        // the final stored item (normally the unique turn note) instead of assuming a turn count.
        if !self.session.items.is_empty() {
            let receipt = crate::session::Receipt {
                seconds: started.elapsed().as_secs(),
                status: self.session.info.status.clone(),
                changes,
            };
            self.session.record_receipt(receipt)?;
        }
        self.session.save()?;
        hooks::run(
            &self.session,
            "post_turn",
            json!({
                "status": self.session.info.status, "summary":result.as_ref().ok(),
            }),
        )
        .await;
        if context_full {
            return result.context(
                "context window is full; inspect or trim the session with `frabhand context`",
            );
        }
        result
    }

    async fn turn(
        &mut self,
        event: &mut impl FnMut(Value),
        steering: &mut Steering,
        mut estimate: Option<u64>,
        continuing: bool,
    ) -> Result<String> {
        let cfg = self.session.config.clone();
        let hosted = cfg.reasoning_effort.as_deref() == Some("persistent")
            && cfg.supports_hosted_clock()
            && !self.store.signs_with_plan(&cfg);
        if cfg.reasoning_effort.as_deref() == Some("persistent") {
            steering.hosted_clock = Some(hosted);
        }
        let mut deadline = if hosted && continuing {
            provider::latest_deadline(&self.session.items).cloned()
        } else {
            None
        };
        let logs = self.session.dir.join("outputs");
        let mut text = String::new();
        let mut empty_replies = 0;
        let mut compacted: Option<context::PendingSummary> = None;
        let mut progress = cfg
            .runtime
            .progress_updates
            .unwrap_or(false)
            .then(progress::Reminder::new);
        let max_turns = cfg.max_turns.unwrap_or(usize::MAX);
        for _ in 0..max_turns {
            self.observe_edit("before the call", &mut estimate, 0, event)?;
            if deadline.is_some()
                && provider::latest_deadline(&self.session.items) != deadline.as_ref()
            {
                bail!(
                    "The edited transcript changed the Persistent deadline. Restore it to continue."
                );
            }
            self.check_cost()?;
            if compacted.is_none() {
                compacted = self.compact(false, event).await?;
                self.check_cost()?;
            }
            if let Some(note) = progress.as_mut().and_then(progress::Reminder::note) {
                self.session.items.push(provider::note(cfg.provider, note));
                self.session.save()?;
            }
            self.session.info.calls += 1;
            let turn = self.session.info.calls;
            let mut reply = match self.model_call(turn, event, steering, None).await {
                Ok(reply) => reply,
                Err(error) => {
                    let Some(api) = error.downcast_ref::<ApiError>() else {
                        return Err(error);
                    };
                    if api.status == 400
                        && api
                            .body
                            .to_string()
                            .to_ascii_lowercase()
                            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                            .any(|s| matches!(s, "effort" | "reasoning_effort"))
                    {
                        return Err(error);
                    }
                    if api.context_full() {
                        if compacted.is_none()
                            && let Some(summary) = self.compact(true, event).await?
                        {
                            compacted = Some(summary);
                            continue;
                        }
                    } else if compacted.is_some()
                        && self.session.transcript_backup.is_some()
                        && self.recover(api, event)?
                    {
                        continue;
                    } else if rejects_compaction(api)
                        && let Some(mut summary) = compacted.take()
                    {
                        if !summary.stripped_images && self.recover(api, event)? {
                            summary.stripped_images = true;
                            compacted = Some(summary);
                            continue;
                        }
                        // Retrying the restored history would pay for the very same summary again.
                        let before = self.session.items.len();
                        context::rollback_compaction(&mut self.session, summary)?;
                        event(json!({"type":"context_edit","reason":"compaction_revert",
                            "before":before,"after":self.session.items.len(),"when":"provider recovery"}));
                        return Err(error.context(
                            "The service rejected the compacted conversation. \
                            Restored the original and stopped to avoid repeated summary charges.",
                        ));
                    } else if self.recover(api, event)? {
                        continue;
                    }
                    return Err(error);
                }
            };
            compacted = None;
            self.session.info.rejected_compaction = None;
            self.session.transcript_backup = None;
            let used = usage::record(&mut self.session, &reply.usage);
            self.session.info.last_context_tokens = reply
                .imported_tokens
                .or_else(|| (used.input_tokens > 0).then_some(used.input_tokens));
            estimate = self.session.info.last_context_tokens;
            if steering.report_usage {
                event(
                    json!({"type":"meter", "tokens":reply.imported_tokens.unwrap_or(used.input_tokens),
                    "window": self.session.context_window(), "cost": self.session.info.usage.cost_usd}),
                );
            }
            self.session
                .trace(&json!({"type":"response","call":turn,"model":cfg.model,
                "output":reply.items,"usage":reply.usage,"accounting":used,"time":now()}))?;
            if hosted {
                deadline = Some(continued_deadline(deadline, &reply.items)?);
            }
            if !reply.steers.is_empty() {
                event(json!({"type":"text", "text":reply.text, "steers":reply.steers}));
            } else if !reply.text.is_empty() {
                event(json!({"type":"text", "text":reply.text}));
            }
            let outcome = reply.outcome();
            if !reply.transformations.is_empty() {
                self.session.trace(
                    &json!({"type":"input_transformations","entries":reply.transformations}),
                )?;
                let keep_new = hosted
                    || (outcome != Outcome::Empty
                        && cfg.request.keep_reasoning_items != Some(false));
                reply.prune_removed(&mut self.session.items, keep_new);
            }
            if outcome == Outcome::Empty {
                empty_replies += 1;
                self.session.items.extend(
                    reply
                        .items
                        .into_iter()
                        .filter(|item| hosted || item["role"] == "user"),
                );
                self.session.save()?;
                if empty_replies >= 3 {
                    bail!(
                        "the model returned no assistant text or tool calls in 3 consecutive responses"
                    );
                }
                event(
                    json!({"type":"retry","layer":"empty","reason":"the model sent an empty reply",
                    "wait_s":0.2,"retry_at":now()+0.2,"attempt":empty_replies,"max_retries":2,"status":null}),
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            empty_replies = 0;
            if let Some(progress) = progress.as_mut() {
                progress.observe(&reply.text);
            }
            if !hosted && cfg.request.keep_reasoning_items == Some(false) {
                provider::strip_reasoning(cfg.provider, &mut reply.items);
            }
            // Only consecutive pieces of the final answer belong in stdout and post_turn.
            if outcome == Outcome::Tools || !reply.steers.is_empty() {
                text.clear();
            }
            if outcome != Outcome::Tools {
                text.push_str(&reply.text);
            }
            let mut unsent = reply.items.len();
            self.session.items.extend(reply.items);
            self.session
                .checkpoint_tools(if reply.calls.is_empty() { 0 } else { unsent })?;
            let mut appended_images = 0;
            for (index, call) in reply.calls.iter().enumerate() {
                private_dir(&logs)?;
                let path = logs.join(format!("{turn}-{}.txt", index + 1));
                self.session.info.tool_calls += 1;
                event(json!({"type":"tool_start", "name":call.name, "args":call.args}));
                let result = if let Some(questions) = &steering.questions
                    && call.name == "request_user_input"
                {
                    questions::ask(questions, &call.args, || {
                        self.session.publish_question_wait()
                    })
                    .await
                    .unwrap_or_else(|e| format!("request_user_input: {e}"))
                } else {
                    tool::run(call, &self.session, &path, |text| {
                        event(json!({"type":"tool_output","text":text}))
                    })
                    .await
                };
                if let Some(count) = self.observe_edit("mid-turn", &mut estimate, unsent, event)? {
                    appended_images = if count == 0 {
                        0
                    } else {
                        appended_images + count
                    };
                }
                let output = provider::tool_result(cfg.provider, &call.id, &result);
                if let Some(previous) = &mut self.session.transcript_backup {
                    previous.items.push(output.clone());
                }
                self.session.items.push(output);
                unsent += 1;
                let last = index + 1 == reply.calls.len();
                // Keep the editable prefix on disk while tools run. On the final checkpoint,
                // screenshots follow the reasoning, calls and results they were added to inspect.
                if last && appended_images != 0 {
                    self.session.finish_image_edits(appended_images, unsent)?;
                }
                self.session
                    .checkpoint_tools(if last { 0 } else { unsent })?;
                event(
                    json!({"type":"tool_end", "name":call.name, "args":call.args, "result":result,
                    "output_file":path}),
                );
            }
            if cfg.runtime.status_line.unwrap_or(true) {
                let totals = &self.session.info.usage;
                let elapsed = (now() - self.session.info.created).max(0.0) / 60.0;
                let context = self
                    .session
                    .context_window()
                    .map(|window| format!(" / {}", grouped(window as u64)))
                    .unwrap_or_default();
                let cost = if totals.unpriced_calls == 0 {
                    format!(" | ${:.2}", totals.cost_usd)
                } else {
                    String::new()
                };
                let mut occupied = reply.imported_tokens.unwrap_or(used.input_tokens);
                if cfg.provider == crate::config::Provider::Copilot && !reply.calls.is_empty() {
                    // Newly produced tool results enter the next disposable SDK session, not this bill.
                    let start = self.session.items.len() - unsent;
                    occupied = occupied
                        .saturating_add(context::estimate(&self.session.items[start..]) as u64);
                }
                let note = format!(
                    "[harness] turn {turn} | context {}{context} tokens | total in {} (cached {}) \
                    out {}{cost} | {elapsed:.1} min elapsed",
                    grouped(occupied),
                    grouped(totals.input_tokens),
                    grouped(totals.cached_tokens),
                    grouped(totals.output_tokens)
                );
                self.session.items.push(provider::note(cfg.provider, &note));
                self.session.save()?;
            }
            if outcome == Outcome::Final {
                steering.drain();
                if steering.queued.is_empty() {
                    self.session.accept_items()?;
                    return Ok(text);
                }
                text.clear();
            }
        }
        bail!("max_turns={max_turns} reached")
    }

    fn check_cost(&self) -> Result<()> {
        usage::check_budget(
            &self.session.dir,
            &self.session.info.usage,
            self.session.config.runtime.max_cost_usd,
        )
    }

    fn observe_edit(
        &mut self,
        when: &str,
        estimate: &mut Option<u64>,
        unsent: usize,
        event: &mut impl FnMut(Value),
    ) -> Result<Option<usize>> {
        if let Some((change, appended)) = self.session.reload_with(|before, after| {
            (
                context::edit::event(when, *estimate, before, after),
                context::edit::appended_images(before, after),
            )
        })? {
            if crate::image_blobs::capture(&mut self.session)? {
                self.session.checkpoint_tools(unsent)?;
            }
            *estimate = change["estimated_tokens_after"].as_u64();
            event(change);
            return Ok(Some(appended));
        }
        Ok(None)
    }

    fn recover(&mut self, error: &ApiError, event: &mut impl FnMut(Value)) -> Result<bool> {
        if !matches!(error.status, 200 | 400 | 422) {
            return Ok(false);
        }
        let message = error.body.to_string().to_ascii_lowercase();
        let before = self.session.items.len();
        let content_error = error.status == 422 && content_schema_error(&message);
        let image_rejected = message.contains("invalid_image")
            || message.contains("invalid image")
            || message.contains("input_image image_url normalization error")
            || (message.contains("image data")
                && (message.contains("decode") || message.contains("invalid")))
            || (error.status != 200
                && message
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|word| matches!(word, "image" | "vision" | "multimodal")));
        let (kind, reason) = if (content_error
            || [
                "transcript",
                "tool_call",
                "tool use",
                "tool_result",
                "invalid message",
            ]
            .iter()
            .any(|key| message.contains(key)))
            && self.session.transcript_backup.is_some()
        {
            self.session.revert_edit();
            provider::repair(self.session.config.provider, &mut self.session.items);
            (
                "transcript_revert",
                "the provider rejected an edited transcript; restored the last accepted history",
            )
        } else if image_rejected && provider::strip_images(&mut self.session.items) {
            (
                "image_strip",
                "the provider rejected an attachment; removed image parts",
            )
        } else if error.status == 400
            && !message.contains("effort")
            && ["reasoning", "encrypted", "thinking", "signature", "thought"]
                .iter()
                .any(|key| message.contains(key))
            && provider::strip_reasoning(self.session.config.provider, &mut self.session.items)
        {
            (
                "reasoning_strip",
                "the provider rejected earlier reasoning; removed reasoning parts",
            )
        } else {
            return Ok(false);
        };
        self.session.items.push(provider::note(
            self.session.config.provider,
            &format!("[harness] {reason}."),
        ));
        self.session.save()?;
        self.session.trace(&json!({"type":kind,"message":reason}))?;
        event(json!({"type":"context_edit","reason":kind,"before":before,
            "after":self.session.items.len(),"when":"provider recovery"}));
        Ok(true)
    }

    async fn compact(
        &mut self,
        overflow: bool,
        event: &mut impl FnMut(Value),
    ) -> Result<Option<context::PendingSummary>> {
        let cfg = &self.session.config;
        let options = cfg.runtime.compaction.clone().unwrap_or_default();
        let (limit, keep) = options.limits(&self.session);
        let before = context::estimate(&self.session.items)
            + self.session.prompt.chars().count().div_ceil(4);
        if !overflow && limit.is_none_or(|limit| before <= limit) {
            return Ok(None);
        }
        let Some(cut) = context::prepare(&self.session, keep) else {
            return Ok(None);
        };
        let original = self.session.items.clone();
        let input = context::summary_input(&original[..cut]);
        let key = crate::session::fingerprint(&(cfg.provider, &cfg.api_base, &cfg.model, &input))?;
        if self.session.info.rejected_compaction.as_ref() == Some(&key) {
            return Ok(None);
        }
        let items = [provider::user_body(cfg.provider, &input, &[])];
        let cap =
            cfg.max_output_tokens
                .unwrap_or(16_384)
                .min(self.session.context_window().map_or(u64::MAX, |window| {
                    window.saturating_sub(
                        context::estimate(&items)
                            + context::SUMMARY_SYSTEM.len().div_ceil(4)
                            + 1_024,
                    ) as u64
                }));
        if cap < 256 {
            event(
                json!({"type":"compaction_failed","error":"not enough context space to generate a summary"}),
            );
            return Ok(None);
        }
        let reason = if overflow {
            "overflow"
        } else if options.enabled {
            "threshold"
        } else {
            "fallback"
        };
        event(json!({"type":"compaction_start","tokens_before":before,"reason":reason}));
        self.session.info.calls += 1;
        let turn = self.session.info.calls;
        let mut steering = Steering::default();
        let result = self
            .model_call(turn, event, &mut steering, Some((&items, cap)))
            .await;
        let reply = match result {
            Ok(reply) if reply.outcome() == Outcome::Final => reply,
            _ => {
                event(
                    json!({"type":"compaction_failed","error":"could not obtain a complete summary"}),
                );
                return Ok(None);
            }
        };
        match context::compact(&mut self.session, cut, &reply.text, &original) {
            Ok(mut result) => {
                result["type"] = json!("compaction");
                result["reason"] = json!(reason);
                result["tokens_before"] = json!(before);
                result["estimated_tokens_after"] = result["estimated_input_tokens"].clone();
                result["old_items"] = json!(original.len());
                result["new_items"] = json!(self.session.items.len());
                result["fallback"] = json!(!options.enabled);
                event(result);
                Ok(Some(context::PendingSummary {
                    len: self.session.items.len(),
                    key,
                    stripped_images: false,
                }))
            }
            Err(error) => {
                event(json!({"type":"compaction_failed","error":error.to_string()}));
                Ok(None)
            }
        }
    }
}

fn grouped(value: u64) -> String {
    let value = value.to_string();
    let mut out = String::new();
    for (index, digit) in value.chars().enumerate() {
        if index > 0 && (value.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Settings};
    use axum::{
        Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post,
    };
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn persistent_effort_uses_plan_credentials_and_preserves_the_saved_choice() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/responses",
            post(|Json(req): Json<Value>| async move {
                if req["reasoning"]["effort"] != "disabled" {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"param":"reasoning.effort"}})),
                    );
                }
                (
                    StatusCode::OK,
                    Json(
                        json!({"status":"completed","output":[{"type":"message","role":"assistant",
                "content":[{"text":"done"}]}]}),
                    ),
                )
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let home = tempfile::tempdir().unwrap();
        let cfg = Config::new(
            Settings {
                api_base: Some(api_base),
                auth: Some(crate::config::Auth::None),
                reasoning_effort: Some("persistent".into()),
                ..Settings::default()
            },
            Settings::default(),
            false,
        )
        .unwrap();
        let http = Client::builder().no_proxy().build().unwrap();
        let mut store = Store::new(home.path(), http.clone());
        store.fake_chatgpt = true;
        let session = Session::create(home.path(), home.path().into(), cfg).unwrap();
        let mut agent = Agent {
            session,
            store,
            http,
        };
        let answer = agent
            .run_with_cancel(Some(("test", &[])), |_| {}, std::future::pending())
            .await
            .unwrap();
        assert_eq!(answer, "done");
        let saved = crate::session::read_config(home.path(), &agent.session.info).unwrap();
        assert_eq!(saved.reasoning_effort.as_deref(), Some("persistent"));
        // A resumed session can outlive the login from which the effort was selected.
        agent.store.fake_chatgpt = false;
        let err = agent
            .run_with_cancel(Some(("test", &[])), |_| {}, std::future::pending())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("requires ChatGPT"));
        server.abort();
    }

    #[tokio::test]
    async fn plan_limit_polls_then_waits_for_a_reported_reset_without_rerunning_bash() {
        type Requests = Arc<Mutex<Vec<Value>>>;
        async fn fake(
            State(requests): State<Requests>,
            Json(req): Json<Value>,
        ) -> impl IntoResponse {
            let mut requests = requests.lock().unwrap();
            requests.push(req);
            match requests.len() {
                1 => (
                    StatusCode::OK,
                    Json(
                        json!({"status":"completed","output":[{"type":"function_call","call_id":"first","name":"bash",
                    "arguments":"{\"command\":\"echo once >> count.txt\"}"}]}),
                    ),
                ),
                2 => (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"type":"usage_limit_reached"}})),
                ),
                3 => (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"type":"usage_limit_reached","resets_in_seconds":125}})),
                ),
                _ => (
                    StatusCode::OK,
                    Json(
                        json!({"status":"completed","output":[{"type":"message","role":"assistant",
                            "content":[{"text":"done"}]}]}),
                    ),
                ),
            }
        }
        let requests = Requests::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
        let router = Router::new()
            .route("/v1/responses", post(fake))
            .with_state(requests.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let folder = tempfile::tempdir().unwrap();
        let cfg = Config::new(
            Settings::default(),
            Settings {
                api_base: Some(api_base),
                ..Settings::default()
            },
            false,
        )
        .unwrap();
        let http = Client::builder().no_proxy().build().unwrap();
        let mut store = Store::new(folder.path(), http.clone());
        store.fake_chatgpt = true;
        let session = Session::create(folder.path(), folder.path().into(), cfg).unwrap();
        let mut agent = Agent {
            session,
            store,
            http,
        };
        let mut waits = Vec::new();
        let mut paused_at = None;
        let result = agent
            .run_with_cancel(
                Some(("count", &[])),
                |event| {
                    if event["layer"] == "usage_limit" {
                        let seconds = event["wait_s"].as_f64().unwrap();
                        waits.push((seconds, event["scheduled"].as_bool().unwrap()));
                        tokio::time::pause();
                        paused_at = Some((tokio::time::Instant::now(), seconds));
                    } else if event["type"] == "model_call"
                        && let Some((start, seconds)) = paused_at.take()
                    {
                        assert!(start.elapsed() >= Duration::from_secs_f64(seconds));
                        tokio::time::resume();
                    }
                },
                std::future::pending(),
            )
            .await
            .unwrap();
        assert_eq!(result, "done");
        assert_eq!(waits, vec![(60.0, false), (125.0, true)]);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[1], requests[2]);
        assert_eq!(requests[2], requests[3]);
        assert_eq!(
            std::fs::read_to_string(folder.path().join("count.txt")).unwrap(),
            "once\n"
        );
        server.abort();
    }

    #[tokio::test]
    async fn blocking_question_publishes_a_temporary_status_without_retiring_the_tool_checkpoint() {
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route("/v1/responses", post(|Json(body): Json<Value>| async move {
            let answered = body["input"].as_array().unwrap().iter().any(|i| i["type"] == "function_call_output");
            let item = if answered {
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]})
            } else {
                json!({"type":"function_call","name":"request_user_input","call_id":"q",
                    "arguments":json!({"questions":[{"title":"Which?"}],"wait":true}).to_string()})
            };
            Json(json!({"status":"completed","output":[item]}))
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cfg = Config::new(
            Settings {
                api_base: Some(api_base),
                auth: Some(crate::config::Auth::None),
                ..Default::default()
            },
            Default::default(),
            false,
        )
        .unwrap();
        let http = Client::builder().no_proxy().build().unwrap();
        for cancel in [false, true] {
            let session = Session::create(home.path(), home.path().into(), cfg.clone()).unwrap();
            let dir = session.dir.clone();
            let id = session.info.id.clone();
            let status = || {
                crate::session::find(home.path(), home.path(), Some(&id))
                    .unwrap()
                    .status
            };
            let mut agent = Agent {
                session,
                store: Store::new(home.path(), http.clone()),
                http: http.clone(),
            };
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut resumed = false;
            let run = agent.run_steerable(
                Some(("ask", &[])),
                |event| {
                    if event["type"] == "tool_end" {
                        assert_eq!(status(), "running");
                        resumed = true;
                    }
                },
                async {
                    let q: questions::Pending = rx.recv().await.unwrap();
                    assert_eq!(status(), "waiting_user_input");
                    assert!(dir.join("pending-tools.json").is_file());
                    if cancel {
                        return Ok(());
                    }
                    q.answer(Some(vec!["A".into()])).unwrap();
                    std::future::pending().await
                },
                Steering::default().with_questions(tx),
            );
            let result = tokio::time::timeout(Duration::from_secs(5), run)
                .await
                .unwrap();
            if cancel {
                assert_eq!(result.unwrap_err().to_string(), "interrupted by user");
                assert_eq!(status(), "interrupted");
            } else {
                assert_eq!(result.unwrap(), "done");
                assert_eq!(status(), "done");
            }
            assert_eq!(resumed, !cancel);
            assert!(!dir.join("pending-tools.json").exists());
        }
        server.abort();
    }

    #[tokio::test]
    async fn cancellation_keeps_only_visible_reply_text_and_holds_the_lock_until_saved() {
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let router = Router::new().route("/v1/responses", post(|| async {
            use futures_util::{StreamExt, stream};
            let data = concat!(
                "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"summary\"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"visible\"}\n\n"
            );
            let stream = stream::iter([Ok::<_, std::io::Error>(data)]).chain(stream::pending());
            ([("content-type", "text/event-stream")], axum::body::Body::from_stream(stream))
        }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let config = Config::new(
            Settings {
                api_base: Some(base),
                ..Settings::default()
            },
            Settings::default(),
            false,
        )
        .unwrap();
        let http = Client::builder().no_proxy().build().unwrap();
        let session = Session::create(home.path(), home.path().into(), config).unwrap();
        let id = session.info.id.clone();
        let dir = session.dir.clone();
        let mut agent = Agent {
            session,
            store: Store::new(home.path(), http.clone()),
            http,
        };
        let stop = tokio::sync::Notify::new();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            agent.run_with_cancel(
                Some(("test", &[])),
                |event| {
                    if event["type"] == "text_delta" {
                        assert!(crate::session::lock(&dir).is_err());
                        stop.notify_one();
                    }
                },
                async {
                    stop.notified().await;
                    Ok(())
                },
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.to_string(), "interrupted by user");
        assert!(crate::session::lock(&dir).is_err());
        drop(agent);
        let stored = crate::session::find(home.path(), home.path(), Some(&id)).unwrap();
        let reopened = Session::open(home.path(), stored).unwrap();
        assert_eq!(reopened.items.len(), 2);
        let key = crate::session::receipt_key(&reopened.items).unwrap();
        assert_eq!(reopened.info.receipts[&key].status, "interrupted");
        assert_eq!(reopened.items[1]["content"][0]["text"], "visible");
        server.abort();
    }

    #[tokio::test]
    async fn plan_limit_can_be_cancelled_and_does_not_wait_if_disabled_or_over_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        let requests = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/v1/responses",
                post(|State(requests): State<Arc<AtomicUsize>>| async move {
                    requests.fetch_add(1, Ordering::Relaxed);
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error":{"type":"usage_limit_reached"}})),
                    )
                }),
            )
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (auto_resume, budget, expected_status) in [
            (true, None, "interrupted"),
            (false, None, "stopped_usage_limit"),
            (true, Some(59.0), "stopped_usage_limit"),
        ] {
            requests.store(0, Ordering::Relaxed);
            let home = tempfile::tempdir().unwrap();
            let cfg = Config::new(
                Settings {
                    api_base: Some(api_base.clone()),
                    auto_resume_usage_limit: Some(auto_resume),
                    retry_budget_s: budget,
                    ..Settings::default()
                },
                Settings::default(),
                false,
            )
            .unwrap();
            let http = Client::builder().no_proxy().build().unwrap();
            let mut store = Store::new(home.path(), http.clone());
            store.fake_chatgpt = true;
            let session = Session::create(home.path(), home.path().into(), cfg).unwrap();
            let mut agent = Agent {
                session,
                store,
                http,
            };
            let notify = Notify::new();
            let mut waits = 0;
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                agent.run_with_cancel(
                    Some(("test", &[])),
                    |event| {
                        if event["layer"] == "usage_limit" {
                            waits += 1;
                            notify.notify_one();
                        }
                    },
                    async {
                        notify.notified().await;
                        Ok(())
                    },
                ),
            )
            .await
            .expect("usage limit test timed out")
            .unwrap_err();
            assert_eq!(requests.load(Ordering::Relaxed), 1);
            assert_eq!(waits, usize::from(expected_status == "interrupted"));
            if expected_status == "interrupted" {
                assert_eq!(result.to_string(), "interrupted by user");
            } else {
                assert!(
                    result
                        .downcast_ref::<ApiError>()
                        .is_some_and(ApiError::plan_limit)
                );
            }
            let id = agent.session.info.id.clone();
            drop(agent);
            let persisted = crate::session::find(home.path(), home.path(), Some(&id)).unwrap();
            assert_eq!(persisted.status, expected_status);
            assert!(persisted.unfinished);
        }
        server.abort();
    }
}
