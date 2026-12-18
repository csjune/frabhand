//! Opt-in scheduler for earned Codex reset credits. Codex owns authentication and redemption;
//! frabhand retains consent and retry state so restarting it does not create a new redemption attempt.

use crate::limits::Codex;
use anyhow::{Context, Result, ensure};
use frabhand::{config, session};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path, time::Duration};
use tokio::{task::JoinHandle, time::timeout};
use uuid::Uuid;

const SETTING: &str = "rust_codex_auto_reset_account";
const FILE: &str = "codex-reset-automation.json";
const READ: &str = "account/rateLimits/read";
const REDEEM: &str = "account/rateLimitResetCredit/consume";
// Schedule against the earned credit's expiry, not the usage window's natural reset.
const LEAD_S: i64 = 300;
const POLL: Duration = Duration::from_secs(60);
const RPC_TIMEOUT: Duration = Duration::from_secs(15);
static CONFIG_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Credit {
    id: String,
    expires_at: Option<i64>,
    reset_type: String,
    status: String,
}

fn available(limits: &Value) -> Vec<Credit> {
    let summary = &limits["rateLimitResetCredits"];
    if summary["availableCount"].as_i64().unwrap_or(0) <= 0 {
        return Vec::new();
    }
    // A count alone cannot identify which credit will expire. Never let the server pick one for us.
    summary["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| Credit::deserialize(row).ok())
        .filter(|credit| {
            credit.status == "available"
                && credit.reset_type == "codexRateLimits"
                && !credit.id.trim().is_empty()
                && credit.id.len() <= 1024
        })
        .collect()
}

pub(crate) fn summary(limits: &Value, now: i64) -> Option<Value> {
    let count = limits["rateLimitResetCredits"]["availableCount"].as_u64()?;
    let expires = available(limits)
        .into_iter()
        .filter_map(|credit| credit.expires_at)
        .filter(|expires| *expires > now)
        .min();
    Some(json!({"available":count,"next_expiry":expires}))
}

fn identity(account: &Value, limits: &Value) -> Result<String> {
    ensure!(
        account["account"]["type"] == "chatgpt",
        "Sign in to the Codex CLI with ChatGPT first."
    );
    let workspace = limits["accountId"]
        .as_str()
        .filter(|id| !id.trim().is_empty());
    let user = account["userId"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .map(|id| ("id", id))
        .or_else(|| {
            account["account"]["email"]
                .as_str()
                .filter(|email| !email.trim().is_empty())
                .map(|email| ("email", email))
        });
    let (Some(workspace), Some(user)) = (workspace, user) else {
        anyhow::bail!("Codex did not identify the active ChatGPT account and workspace.");
    };
    // Bind consent to both the user and the workspace without storing either identifier directly.
    session::fingerprint(&json!([workspace, user]))
}

async fn inspect_client(mut codex: Codex) -> Result<(Codex, String, Value)> {
    let account = codex
        .result("account/read", Some(json!({"refreshToken":false})))
        .await?;
    ensure!(
        account["account"]["type"] == "chatgpt",
        "Sign in to the Codex CLI with ChatGPT first."
    );
    // Keep this app-server connection for redemption so it uses the same Codex login context.
    let limits = codex.result(READ, None).await?;
    let binding = identity(&account, &limits)?;
    Ok((codex, binding, limits))
}

async fn inspect() -> Result<(Codex, String, Value)> {
    timeout(RPC_TIMEOUT, async {
        inspect_client(Codex::connect().await?).await
    })
    .await
    .context("Codex did not reply in time.")?
}

fn binding(home: &Path) -> Result<Option<String>> {
    Ok(config::document(home)?
        .get(SETTING)
        .and_then(Value::as_str)
        .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_owned))
}

pub(crate) async fn set_enabled(home: &Path, enabled: bool) -> Result<()> {
    let account = if enabled {
        Some(inspect().await?.1)
    } else {
        None
    };
    config::edit_document(home, |data| {
        if let Some(account) = account {
            data.insert(SETTING.into(), json!(account));
        } else {
            data.remove(SETTING);
        }
        Ok(())
    })?;
    CONFIG_CHANGED.notify_one();
    Ok(())
}

pub(crate) async fn command(home: &Path, action: &str) -> Result<String> {
    match action.trim() {
        "on" => set_enabled(home, true).await?,
        "off" => set_enabled(home, false).await?,
        "" | "status" => (),
        _ => anyhow::bail!("Use /auto-reset on, off or status."),
    }
    let Some(enrolled) = binding(home)? else {
        return Ok(
            "Codex auto-reset: off. Use /auto-reset on to spend earned reset credits \
            in the last 5 minutes before they expire for the current Codex account and workspace."
                .into(),
        );
    };
    let mut message = String::from("Codex auto-reset: on · last 5 minutes before credit expiry");
    if matches!(action.trim(), "" | "status") {
        match inspect().await {
            Ok((_, account, _)) if account != enrolled => {
                message.push_str(" · paused: different Codex account or workspace");
            }
            Ok((_, _, limits)) => {
                let now = session::now() as i64;
                if let Some(info) = summary(&limits, now) {
                    message.push_str(&format!(" · {} available", info["available"]));
                    if let Some(expiry) = info["next_expiry"].as_i64() {
                        message.push_str(&format!(" · next expires in {}s", expiry - now));
                    }
                } else {
                    message.push_str(" · no reset credit details reported by Codex");
                }
            }
            Err(error) => message.push_str(&format!(" · unable to verify account: {error}")),
        }
    }
    if let Some(outcome) = state(home)["last"]["outcome"].as_str() {
        message.push_str(&format!(" · last result: {outcome}"));
    }
    message.push_str(". Keep a terminal running. Use /auto-reset off to disable.");
    Ok(message)
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Outcome {
    Reset,
    AlreadyRedeemed,
    NothingToReset,
    NoCredit,
}

#[derive(Deserialize, Serialize)]
struct Attempt {
    key: String,
    expires: i64,
    outcome: Option<Outcome>,
}

#[derive(Default, Deserialize, Serialize)]
struct Ledger {
    attempts: BTreeMap<String, Attempt>,
    last: Option<(String, Outcome, i64)>,
}

impl Ledger {
    fn open(home: &Path) -> Result<Self> {
        match fs::read(home.join(FILE)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.into()),
        }
    }

    fn save(&self, home: &Path) -> Result<()> {
        session::write_json(&home.join(FILE), self)
    }
}

pub(crate) fn state(home: &Path) -> Value {
    let account = binding(home).ok().flatten();
    let last = Ledger::open(home)
        .ok()
        .and_then(|ledger| ledger.last)
        .filter(|(bound, _, _)| Some(bound) == account.as_ref())
        .map(|(_, outcome, at)| json!({"outcome":outcome,"at":at}));
    json!({"enabled":account.is_some(),"last":last})
}

fn select(credits: Vec<Credit>, now: i64, done: impl Fn(&str) -> bool) -> Option<(i64, String)> {
    credits
        .into_iter()
        .filter_map(|credit| Some((credit.expires_at?, credit.id)))
        .filter(|(expires, id)| *expires > now && !done(id))
        .min()
}

fn attempt_id(account: &str, credit: &str) -> String {
    // Both inputs are strings, so the canonical JSON fingerprint cannot fail.
    session::fingerprint(&json!([account, credit])).expect("string pair is serializable")
}

fn five_hours(limits: &Value, now: i64) -> Option<(i64, f64)> {
    let snapshot = limits["rateLimitsByLimitId"]
        .get("codex")
        .filter(|v| v.is_object())
        .unwrap_or(&limits["rateLimits"]);
    ["primary", "secondary"].into_iter().find_map(|name| {
        let window = &snapshot[name];
        let end = window["resetsAt"].as_i64()?;
        let used = window["usedPercent"].as_f64()?;
        (window["windowDurationMins"] == 300
            && (0.0..=100.0).contains(&used)
            && end > now
            && end <= now + 300 * 60)
            .then_some((end, 100.0 - used))
    })
}

pub(crate) async fn watch_once(home: &Path) -> Result<String> {
    let guard = session::private_file(&home.join("codex-reset-once.lock"), false)?;
    guard
        .try_lock_exclusive()
        .context("A one-shot reset watcher is already running.")?;
    let enrolled = binding(home)?.context("Enable auto-reset for your Codex account first.")?;
    let mut current = inspect().await?;
    let now = session::now() as i64;
    ensure!(
        current.1 == enrolled,
        "The enrolled account or workspace changed."
    );
    let (end, left) = five_hours(&current.2, now).context("No active five-hour limit.")?;
    let (_, credit) =
        select(available(&current.2), now, |_| false).context("No available reset credit.")?;
    let id = attempt_id(&enrolled, &credit);
    let prior = Ledger::open(home)?;
    ensure!(
        !prior.attempts.contains_key(&id),
        "The next credit was already submitted."
    );
    println!("Watching this five-hour window only · {left}% left · one reset at 5% or below.");
    loop {
        let now = session::now() as i64;
        if now >= end || current.1 != enrolled || binding(home)?.as_deref() != Some(&enrolled) {
            return Ok("Stopped: window ended or account setting changed.".into());
        }
        let ledger = Ledger::open(home)?;
        if ledger.last != prior.last || ledger.attempts.contains_key(&id) {
            return Ok("Stopped: reset already attempted.".into());
        }
        if let Some((window, remaining)) = five_hours(&current.2, now) {
            if window != end {
                return Ok("Stopped: five-hour window changed.".into());
            }
            if remaining <= 5.0 {
                let Some((_, selected)) = select(available(&current.2), now, |c| c != credit)
                else {
                    return Ok("Stopped: selected credit no longer available.".into());
                };
                check_for(home, &enrolled, current, Some(&selected)).await?;
                let ledger = Ledger::open(home)?;
                let result = ledger.attempts.get(&id).and_then(|attempt| attempt.outcome);
                return Ok(format!("One-shot reset finished: {result:?}"));
            }
        }
        drop(current);
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            if session::now() as i64 >= end || binding(home)?.as_deref() != Some(&enrolled) {
                return Ok("Stopped: window ended or auto-reset disabled.".into());
            }
            if let Ok(inspection) = inspect().await {
                current = inspection;
                break;
            }
        }
    }
}

async fn check(
    home: &Path,
    enrolled: &str,
    inspection: (Codex, String, Value),
) -> Result<Duration> {
    check_for(home, enrolled, inspection, None).await
}

async fn check_for(
    home: &Path,
    enrolled: &str,
    inspection: (Codex, String, Value),
    once: Option<&str>,
) -> Result<Duration> {
    let (mut codex, account, limits) = inspection;
    if account != enrolled || binding(home)?.as_deref() != Some(enrolled) {
        return Ok(POLL);
    }
    let lock = session::private_file(&home.join("codex-reset-submission.lock"), false)?;
    lock.try_lock_exclusive()
        .context("Codex reset already in progress")?;
    let mut ledger = Ledger::open(home)?;
    let now = session::now() as i64;
    let Some((expires, credit)) = select(available(&limits), now, |id| {
        once.is_some_and(|wanted| wanted != id)
            || ledger
                .attempts
                .get(&attempt_id(&account, id))
                .is_some_and(|row| row.outcome.is_some())
    }) else {
        return Ok(POLL);
    };
    let wait = expires - now - LEAD_S;
    // Poll for account or credit changes, but wake sooner if the redemption window is about to open.
    if once.is_some() {
        ensure!(
            five_hours(&limits, now).is_some_and(|(_, left)| left <= 5.0),
            "Not at 5% remaining"
        );
    } else if wait > 0 {
        return Ok(POLL.min(Duration::from_secs(wait as u64)));
    }
    ledger.attempts.retain(|_, row| row.expires > now);
    ensure!(
        ledger.attempts.len() < 1024,
        "Too many pending Codex reset attempts."
    );
    let id = attempt_id(&account, &credit);
    let entry = ledger
        .attempts
        .entry(id.clone())
        .or_insert_with(|| Attempt {
            key: Uuid::new_v4().to_string(),
            expires,
            outcome: None,
        });
    entry.expires = expires;
    let key = entry.key.clone();
    // Keep the same request key if Codex times out or frabhand is stopped after submission.
    ledger.save(home)?;
    // The credit may have expired or consent may have been withdrawn while we saved the attempt.
    if session::now() >= expires as f64 || binding(home)?.as_deref() != Some(enrolled) {
        return Ok(POLL);
    }
    let result = timeout(
        RPC_TIMEOUT,
        codex.result(
            REDEEM,
            Some(json!({
                "creditId":credit,"idempotencyKey":key,
            })),
        ),
    )
    .await
    .context("Codex reset did not reply in time.")??;
    let outcome: Outcome = serde_json::from_value(result["outcome"].clone())?;
    ledger
        .attempts
        .get_mut(&id)
        .expect("attempt was just saved")
        .outcome = Some(outcome);
    ledger.last = Some((account, outcome, session::now() as i64));
    ledger.save(home)?;
    if matches!(outcome, Outcome::Reset | Outcome::AlreadyRedeemed) {
        let _ = timeout(RPC_TIMEOUT, codex.result(READ, None)).await;
    }
    Ok(POLL)
}

pub(crate) struct Worker(JoinHandle<()>);

impl Drop for Worker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) fn start(home: &Path) -> Worker {
    let home = home.to_owned();
    Worker(tokio::spawn(async move {
        let mut leader = None;
        loop {
            let delay = if let Ok(Some(account)) = binding(&home) {
                // Terminals can share one home; only one should redeem credits.
                if leader.is_none() {
                    leader =
                        session::private_file(&home.join("codex-reset-automation.lock"), false)
                            .ok()
                            .filter(|file| file.try_lock_exclusive().is_ok());
                }
                if leader.is_some() {
                    match inspect().await {
                        Ok(inspection) => check(&home, &account, inspection).await.unwrap_or(POLL),
                        Err(_) => POLL,
                    }
                } else {
                    POLL
                }
            } else {
                leader = None;
                POLL
            };
            tokio::select! {
                _ = tokio::time::sleep(delay) => (),
                _ = CONFIG_CHANGED.notified() => (),
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};
    use tokio::process::Command;

    fn limits(expires: i64) -> Value {
        json!({"accountId":"workspace-a","rateLimits":{},"rateLimitResetCredits":{"availableCount":1,
            "credits":[{"id":"credit-a","expiresAt":expires,"status":"available","resetType":"codexRateLimits"}]}})
    }

    fn account(id: &str) -> Value {
        json!({"account":{"type":"chatgpt"},"userId":id})
    }

    #[test]
    fn only_available_credits_with_known_future_expiry_are_eligible() {
        let mut value = limits(600);
        let rows = value["rateLimitResetCredits"]["credits"]
            .as_array_mut()
            .unwrap();
        for (id, at, kind, status) in [
            ("expired", Some(100), "codexRateLimits", "available"),
            ("undated", None, "codexRateLimits", "available"),
            ("unknown", Some(160), "unknown", "available"),
            ("spent", Some(160), "codexRateLimits", "redeemed"),
            ("first", Some(400), "codexRateLimits", "available"),
        ] {
            rows.push(json!({"id":id,"expiresAt":at,"resetType":kind,"status":status}));
        }
        assert_eq!(
            select(available(&value), 100, |_| false),
            Some((400, "first".into()))
        );
        assert_eq!(
            select(available(&value), 100, |id| id == "first"),
            Some((600, "credit-a".into()))
        );
        assert_eq!(
            summary(&value, 100),
            Some(json!({"available":1,"next_expiry":400}))
        );
        value["rateLimitResetCredits"]["credits"] = Value::Null;
        assert_eq!(select(available(&value), 100, |_| false), None);
        assert_eq!(
            summary(&value, 100),
            Some(json!({"available":1,"next_expiry":null}))
        );
    }

    #[tokio::test]
    async fn one_shot_uses_only_the_specified_credit_and_the_five_hour_limit() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let now = session::now() as i64;
        let enrolled = identity(&account("user-a"), &limits(now + 600)).unwrap();
        config::edit_document(home, |data| {
            data.insert(SETTING.into(), json!(enrolled));
            Ok(())
        })
        .unwrap();
        for used in [94, 95, 100] {
            let mut test = fake(home, now + 800, "user-a", "reset").await;
            test.2["rateLimits"] = json!({
                "primary":{"windowDurationMins":10080,"usedPercent":100,"resetsAt":now+300},
                "secondary":{"windowDurationMins":300,"usedPercent":used,"resetsAt":now+300}});
            let result = check_for(home, &enrolled, test, Some("credit-a")).await;
            assert_eq!(result.is_err(), used < 95);
        }
        assert_eq!(
            rpc_log(home)
                .iter()
                .filter(|row| row["method"] == REDEEM)
                .count(),
            1
        );
    }

    #[test]
    fn binds_to_the_chatgpt_user_and_workspace() {
        let binding = identity(&account("user-a"), &limits(600)).unwrap();
        assert_ne!(binding, identity(&account("user-b"), &limits(600)).unwrap());
        let mut different = limits(600);
        different["accountId"] = json!("workspace-b");
        assert_ne!(binding, identity(&account("user-a"), &different).unwrap());
        assert!(identity(&json!({"account":{"type":"apiKey"}}), &limits(600)).is_err());
        assert!(identity(&account("user-a"), &json!({})).is_err());
    }

    #[test]
    fn mock_app_server() {
        let Some(path) = std::env::var_os("FRABHAND_TEST_CODEX_RPC_LOG") else {
            return;
        };
        let expires: i64 = std::env::var("FRABHAND_TEST_CODEX_EXPIRY")
            .unwrap()
            .parse()
            .unwrap();
        let user = std::env::var("FRABHAND_TEST_CODEX_USER").unwrap();
        let redeem = std::env::var("FRABHAND_TEST_CODEX_REDEEM").unwrap();
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        println!();
        for line in std::io::stdin()
            .lock()
            .lines()
            .map_while(std::result::Result::ok)
        {
            let request: Value = serde_json::from_str(&line).unwrap();
            let method = request["method"].as_str().unwrap();
            writeln!(log, "{request}").unwrap();
            let result = match method {
                "initialize" => json!({}),
                "initialized" => continue,
                "account/read" => account(&user),
                READ => limits(expires),
                REDEEM => {
                    assert_eq!(request["params"]["creditId"], "credit-a");
                    assert!(
                        Uuid::parse_str(request["params"]["idempotencyKey"].as_str().unwrap())
                            .is_ok()
                    );
                    if redeem == "disconnect" {
                        return;
                    }
                    json!({"outcome":redeem})
                }
                _ => panic!("unexpected RPC"),
            };
            println!("{}", json!({"id":request["id"],"result":result}));
        }
    }

    async fn fake(home: &Path, expires: i64, user: &str, outcome: &str) -> (Codex, String, Value) {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "codex_reset::tests::mock_app_server",
                "--nocapture",
            ])
            .env("FRABHAND_TEST_CODEX_RPC_LOG", home.join("rpc.jsonl"))
            .env("FRABHAND_TEST_CODEX_EXPIRY", expires.to_string())
            .env("FRABHAND_TEST_CODEX_USER", user)
            .env("FRABHAND_TEST_CODEX_REDEEM", outcome);
        timeout(RPC_TIMEOUT, async {
            inspect_client(Codex::open_command(command).await?).await
        })
        .await
        .unwrap()
        .unwrap()
    }

    fn rpc_log(home: &Path) -> Vec<Value> {
        fs::read_to_string(home.join("rpc.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn never_redeems_when_disabled_too_early_or_on_another_account() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        assert_eq!(state(home), json!({"enabled":false,"last":null}));
        let now = session::now() as i64;
        let enrolled = identity(&account("user-a"), &limits(now + 100)).unwrap();
        check(
            home,
            &enrolled,
            fake(home, now + 100, "user-a", "reset").await,
        )
        .await
        .unwrap();
        config::edit_document(home, |data| {
            data.insert(SETTING.into(), json!(enrolled));
            Ok(())
        })
        .unwrap();
        check(
            home,
            &enrolled,
            fake(home, now + 900, "user-a", "reset").await,
        )
        .await
        .unwrap();
        check(
            home,
            &enrolled,
            fake(home, now + 100, "user-b", "reset").await,
        )
        .await
        .unwrap();
        assert!(!rpc_log(home).iter().any(|row| row["method"] == REDEEM));
        assert!(!home.join(FILE).exists());
    }

    #[tokio::test]
    async fn retries_with_the_same_key_and_refreshes_after_success() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let expires = session::now() as i64 + 240;
        let enrolled = identity(&account("user-a"), &limits(expires)).unwrap();
        config::edit_document(home, |data| {
            data.insert(SETTING.into(), json!(enrolled));
            Ok(())
        })
        .unwrap();
        let test = fake(home, expires, "user-a", "disconnect").await;
        assert!(check(home, &enrolled, test).await.is_err());
        let test = fake(home, expires, "user-a", "alreadyRedeemed").await;
        check(home, &enrolled, test).await.unwrap();
        assert_eq!(state(home)["last"]["outcome"], "alreadyRedeemed");
        let log = rpc_log(home);
        assert_eq!(log.last().unwrap()["method"], READ);
        let attempts: Vec<_> = log
            .iter()
            .filter(|value| value["method"] == REDEEM)
            .collect();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["params"], attempts[1]["params"]);
        let test = fake(home, expires, "user-a", "reset").await;
        check(home, &enrolled, test).await.unwrap();
        assert_eq!(
            rpc_log(home)
                .iter()
                .filter(|value| value["method"] == REDEEM)
                .count(),
            2
        );
    }
}
