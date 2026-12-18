//! Token and cost accounting plus waits for recoverable plan limits. Keep pricing and retry timing
//! shared rather than deriving different totals or deadlines in individual front ends.

use crate::{
    config::Config,
    provider::ApiError,
    session::{self, Session},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::{fs, path::Path, sync::LazyLock};

const MIN_POLL_S: f64 = 60.0;
const MAX_USAGE_WAIT_S: f64 = 5.0 * 3600.0 + 5.0 * 60.0;
static PRICING: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("pricing.json")).expect("bundled pricing is valid")
});

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Total {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: f64,
    pub unpriced_calls: u64,
    pub calls: u64,
}

pub(crate) fn base_model(model: &str) -> String {
    let model = model
        .split('@')
        .next()
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default();
    let lower = model.to_ascii_lowercase();
    if PRICING.get(&lower).is_some() {
        return lower;
    }
    for family in [
        "claude-",
        "gemini-",
        "deepseek-",
        "kimi-",
        "qwen",
        "glm-",
        "minimax-",
        "grok-",
    ] {
        if let Some(index) = lower.find(family) {
            return lower[index..].to_owned();
        }
    }
    PRICING
        .as_object()
        .into_iter()
        .flat_map(|table| table.keys())
        .filter(|key| {
            lower
                .strip_suffix(key.as_str())
                .is_some_and(|prefix| prefix.ends_with('-'))
        })
        .max_by_key(|key| key.len())
        .cloned()
        .unwrap_or_else(|| model.to_owned())
}

fn tokens(raw: &Value, key: &str) -> u64 {
    raw[key].as_u64().unwrap_or_default()
}

fn cached_rate<'a>(cache: &'a Value, model: &str, base: &str) -> Option<&'a Value> {
    let price = |name: &str| {
        cache["models"][name]
            .get("pricing")
            .filter(|price| price.is_object())
    };
    if let Some(exact) = price(model) {
        return Some(exact);
    }
    let mut slug = model
        .split('@')
        .next()?
        .rsplit('/')
        .next()?
        .split(':')
        .next()?;
    while !slug.is_empty() {
        if let Some(rate) = price(slug).or_else(|| price(&slug.to_ascii_lowercase())) {
            return Some(rate);
        }
        let Some((_, suffix)) = slug.split_once('-') else {
            break;
        };
        slug = suffix;
    }
    price(base).or_else(|| price(&base.to_ascii_lowercase()))
}

pub(crate) fn rate_cost(rate: &Value, usage: &Total) -> f64 {
    let input = rate["input"].as_f64().unwrap_or_default();
    let regular = usage
        .input_tokens
        .saturating_sub(usage.cached_tokens)
        .saturating_sub(usage.cache_write_tokens);
    regular as f64 * input
        + usage.cached_tokens as f64 * rate["cached_input"].as_f64().unwrap_or_default()
        + usage.cache_write_tokens as f64 * rate["cache_write"].as_f64().unwrap_or(input)
        + usage.output_tokens as f64 * rate["output"].as_f64().unwrap_or_default()
}

/// Price historical tool totals at base API rates, not as one long-context request.
pub struct ReportPrices(Value);

impl ReportPrices {
    pub fn load(home: &Path) -> Self {
        Self(
            fs::read(home.join("models.json"))
                .ok()
                .and_then(|raw| serde_json::from_slice(&raw).ok())
                .unwrap_or_default(),
        )
    }

    /// Standard reference prices, not negotiated connection rates or long-context charges.
    pub fn standard(&self, model: &str) -> Option<&Value> {
        let base = base_model(model);
        PRICING
            .get(model)
            .or_else(|| PRICING.get(&base))
            .or_else(|| cached_rate(&self.0, model, &base))
    }

    pub fn apply(&self, model: &str, total: &mut Total) {
        let price = self.standard(model).filter(|rate| {
            ["input", "output", "cached_input"]
                .iter()
                .all(|field| rate[*field].as_f64().is_some())
        });
        if let Some(rate) = price {
            total.cost_usd = rate_cost(rate, total);
            total.unpriced_calls = 0;
        } else {
            total.unpriced_calls = total.calls;
        }
    }
}

pub(crate) fn record(session: &mut Session, raw: &Value) -> Total {
    let current = priced(session.home(), &session.config, raw);
    session.info.usage.add(&current);
    current
}

pub(crate) fn price(session: &Session, input_tokens: u64) -> Option<Value> {
    price_for(session.home(), &session.config, input_tokens)
}

fn price_for(home: &Path, config: &Config, input_tokens: u64) -> Option<Value> {
    let model = &config.model;
    let base = base_model(model);
    let price = config
        .runtime
        .pricing_per_token
        .clone()
        .or_else(|| PRICING.get(&base).cloned())
        .or_else(|| {
            let cache: Value =
                serde_json::from_slice(&fs::read(home.join("models.json")).ok()?).ok()?;
            cached_rate(&cache, model, &base).cloned()
        })?;
    if price["long"].is_object() && input_tokens > price["long_above"].as_u64().unwrap_or(272_000) {
        Some(price["long"].clone())
    } else {
        Some(price)
    }
}

fn priced(home: &Path, config: &Config, raw: &Value) -> Total {
    let mut current = from_wire(raw);
    // Gateways may omit usage entirely (e.g. after rejecting stream_options). A known
    // price without a measurement isn't a zero-cost call. Explicit zero counts are valid.
    let measured = [
        "input_tokens",
        "prompt_tokens",
        "output_tokens",
        "completion_tokens",
    ]
    .iter()
    .any(|key| raw[*key].is_u64());
    let amount = |v: &Value| v.as_f64().filter(|n| n.is_finite() && *n >= 0.0);
    let byok = (raw["is_byok"] == true && config.runtime.pricing_per_token.is_none())
        .then(|| amount(&raw["cost_details"]["upstream_inference_cost"]))
        .flatten()
        .map(|n| n + amount(&raw["cost"]).unwrap_or_default())
        .filter(|n| n.is_finite());
    let cost = byok
        .or_else(|| {
            measured
                .then(|| price_for(home, config, current.input_tokens))
                .flatten()
                .map(|rate| rate_cost(&rate, &current))
        })
        .or_else(|| {
            raw["cost_usd"]
                .as_f64()
                .or_else(|| raw["cost"].as_f64())
                .filter(|n| *n >= 0.0)
        });
    current.cost_usd = cost.unwrap_or_default();
    current.unpriced_calls = u64::from(cost.is_none());
    current
}

#[derive(Debug)]
pub(crate) enum CostLimit {
    Reached(f64),
    Unknown(f64),
}

impl std::fmt::Display for CostLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reached(cap) => write!(f, "max_cost_usd={cap} reached"),
            Self::Unknown(cap) => write!(
                f,
                "Cannot enforce max_cost_usd={cap}: past spending is unknown. \
                Start a new session with known pricing and a remaining budget."
            ),
        }
    }
}
impl std::error::Error for CostLimit {}

pub(crate) fn check_budget(dir: &Path, usage: &Total, cap: Option<f64>) -> Result<()> {
    let Some(cap) = cap else { return Ok(()) };
    let total = combined(dir, usage.clone())?;
    if total.unpriced_calls > 0 {
        return Err(CostLimit::Unknown(cap).into());
    }
    if total.cost_usd >= cap {
        return Err(CostLimit::Reached(cap).into());
    }
    Ok(())
}

#[derive(Deserialize)]
struct AuxiliaryRow {
    accounting: Total,
}

// TUI suggestions run in a separate task. Keep them
// out of the foreground call sequence, transcript and response cache, but not out of the budget.
pub const AUXILIARY_LOG: &str = "auxiliary-usage.jsonl";

pub fn combined(dir: &Path, mut total: Total) -> Result<Total> {
    let file = match fs::File::open(dir.join(AUXILIARY_LOG)) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(total),
        Err(e) => return Err(e.into()),
    };
    for line in BufReader::new(file).lines() {
        let row: AuxiliaryRow = serde_json::from_str(&line?)?;
        total.add(&row.accounting);
    }
    Ok(total)
}

pub fn total(session: &Session) -> Result<Total> {
    combined(&session.dir, session.info.usage.clone())
}

pub(crate) struct Auxiliary {
    dir: std::path::PathBuf,
    _guard: fs::File,
}

impl Auxiliary {
    pub async fn start(home: &Path, cfg: &Config, id: &str) -> Result<Self> {
        ensure!(
            Path::new(id).file_name() == Some(id.as_ref()),
            "invalid session ID"
        );
        let dir = home.join("sessions").join(id);
        let guard = session::private_file(&dir.join("auxiliary.lock"), false)?;
        loop {
            match fs2::FileExt::try_lock_exclusive(&guard) {
                Ok(()) => break,
                Err(e) if crate::platform::is_lock_contended(&e) => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
        let info: session::Info = serde_json::from_slice(&fs::read(dir.join("session.json"))?)?;
        ensure!(
            info.status == "done" && info.id == id,
            "session no longer idle"
        );
        check_budget(&dir, &info.usage, cfg.runtime.max_cost_usd)?;
        Ok(Self { dir, _guard: guard })
    }

    pub fn record(&self, home: &Path, cfg: &Config, purpose: &str, raw: &Value) -> Result<()> {
        let accounting = priced(home, cfg, raw);
        let mut bytes = serde_json::to_vec(&serde_json::json!({
            "type":"response", "purpose":purpose,"model":cfg.model,"time":session::now(),"accounting":accounting
        }))?;
        bytes.push(b'\n');
        let mut file = session::private_file(&self.dir.join(AUXILIARY_LOG), false)?;
        file.seek(SeekFrom::End(0))?;
        file.write_all(&bytes)?;
        Ok(())
    }
}

pub fn from_wire(raw: &Value) -> Total {
    let cached = tokens(raw, "cache_read_input_tokens");
    let written = tokens(raw, "cache_creation_input_tokens");
    Total {
        input_tokens: tokens(raw, "input_tokens")
            .saturating_add(cached)
            .saturating_add(written)
            .max(tokens(raw, "prompt_tokens")),
        cached_tokens: cached
            .max(tokens(&raw["input_tokens_details"], "cached_tokens"))
            .max(tokens(&raw["prompt_tokens_details"], "cached_tokens")),
        cache_write_tokens: written
            .max(tokens(&raw["input_tokens_details"], "cache_write_tokens"))
            .max(tokens(&raw["prompt_tokens_details"], "cache_write_tokens")),
        output_tokens: tokens(raw, "output_tokens").max(tokens(raw, "completion_tokens")),
        reasoning_tokens: tokens(&raw["output_tokens_details"], "reasoning_tokens").max(tokens(
            &raw["completion_tokens_details"],
            "reasoning_tokens",
        )),
        calls: 1,
        ..Total::default()
    }
}

impl Total {
    pub fn add(&mut self, value: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(value.input_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(value.cached_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(value.cache_write_tokens);
        self.output_tokens = self.output_tokens.saturating_add(value.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(value.reasoning_tokens);
        self.cost_usd += value.cost_usd;
        self.unpriced_calls = self.unpriced_calls.saturating_add(value.unpriced_calls);
        self.calls = self.calls.saturating_add(value.calls);
    }
}

#[derive(Debug, PartialEq)]
pub struct Wait {
    pub seconds: f64,
    pub scheduled: bool,
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok())
}

pub fn plan(
    error: &ApiError,
    now: f64,
    usage_waited: f64,
    total_waited: f64,
    budget: Option<f64>,
) -> Option<Wait> {
    let mut hints = Vec::new();
    hints.extend(error.retry_after);
    for data in [&error.body, &error.body["error"]] {
        hints.extend(number(&data["resets_at"]).map(|t| t - now));
        hints.extend(number(&data["resets_in_seconds"]));
        hints.extend(number(&data["retry_after_ms"]).map(|t| t / 1000.0));
    }
    let hint = hints
        .into_iter()
        .filter(|x| x.is_finite() && *x >= 0.0)
        .reduce(f64::max);
    let seconds = hint.unwrap_or(MIN_POLL_S).max(MIN_POLL_S);
    let remaining = (MAX_USAGE_WAIT_S - usage_waited)
        .min(budget.map_or(f64::INFINITY, |limit| limit - total_waited));
    (seconds <= remaining).then_some(Wait {
        seconds,
        scheduled: hint.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chooses_server_schedule_and_bounds_unknown_resets() {
        let mut e = ApiError {
            status: 429,
            retry_after: Some(100.0),
            body: json!({"error":{"resets_at":1500}}),
        };
        assert_eq!(
            plan(&e, 1000.0, 0.0, 0.0, None),
            Some(Wait {
                seconds: 500.0,
                scheduled: true
            })
        );
        assert_eq!(plan(&e, 1000.0, 0.0, 20.0, Some(510.0)), None);
        e.retry_after = None;
        e.body = json!({"error":{"resets_at":990,"retry_after_ms":"NaN"}});
        assert_eq!(
            plan(&e, 1000.0, 0.0, 0.0, None),
            Some(Wait {
                seconds: 60.0,
                scheduled: false
            })
        );
        assert_eq!(
            plan(&e, 1000.0, MAX_USAGE_WAIT_S, MAX_USAGE_WAIT_S, None),
            None
        );
        e.body = json!({"error":{"resets_in_seconds": 604800}});
        assert_eq!(plan(&e, 1000.0, 0.0, 0.0, None), None);
    }

    #[tokio::test]
    async fn auxiliary_lock_waits_for_contended_holder() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
        let mut s = session::Session::create(home, home.to_owned(), cfg.clone()).unwrap();
        s.info.status = "done".into();
        s.save().unwrap();
        let id = s.info.id.clone();
        let lock_path = s.dir.join("auxiliary.lock");
        let holder = session::private_file(&lock_path, false).unwrap();
        fs2::FileExt::lock_exclusive(&holder).unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            drop(holder);
        });
        let aux = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            Auxiliary::start(home, &cfg, &id),
        )
        .await
        .unwrap()
        .unwrap();
        release.await.unwrap();
        drop(aux);
    }
}

#[test]
fn known_unit_prices_need_usage_or_an_explicit_cost() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    cfg.runtime.pricing_per_token = Some(serde_json::json!({"input":1,"output":2}));
    let bill = |raw: Value| priced(dir.path(), &cfg, &raw);
    for raw in [
        Value::Null,
        serde_json::json!({}),
        serde_json::json!({"input_tokens":null}),
    ] {
        assert_eq!(bill(raw).unpriced_calls, 1);
    }
    assert_eq!(bill(serde_json::json!({"cost_usd":0.17})).cost_usd, 0.17);
    assert_eq!(
        bill(serde_json::json!({"prompt_tokens":0,"completion_tokens":0})).unpriced_calls,
        0
    );
    assert_eq!(
        bill(serde_json::json!({"input_tokens":1,"output_tokens":2})).cost_usd,
        5.0
    );
}

#[test]
fn byok_cost_and_longest_gateway_price() {
    use serde_json::json;
    let home = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let raw = json!({"input_tokens":2,"is_byok":true,"cost":0.25,"cost_details":{"upstream_inference_cost":1}});
    assert_eq!(priced(home.path(), &cfg, &raw).cost_usd, 1.25);
    cfg.runtime.pricing_per_token = Some(json!({"input":1}));
    assert_eq!(priced(home.path(), &cfg, &raw).cost_usd, 2.);
    let data =
        json!({"models":{"new-model":{"pricing":{"input":1}},"model":{"pricing":{"input":2}}}});
    assert_eq!(
        cached_rate(&data, "ns/team-NEW-model@work", "model").unwrap()["input"],
        1
    );
}
