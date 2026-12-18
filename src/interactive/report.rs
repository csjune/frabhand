use anyhow::Result;
use frabhand::{
    auth::Store,
    commands,
    config::{Auth, Config, Provider},
    mcp,
    session::Info,
    usage,
};
use std::path::Path;

fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut text = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            text.push(',');
        }
        text.push(c);
    }
    text
}

pub(crate) fn report(
    command: &str,
    home: &Path,
    dir: &Path,
    info: &Info,
    cfg: &Config,
    store: &Store,
    context: (Option<u64>, Option<usize>),
) -> Result<String> {
    let usage = usage::combined(dir, info.usage.clone())?;
    let cached = if usage.input_tokens == 0 {
        String::new()
    } else {
        format!(
            " ({:.0}% cached)",
            100. * usage.cached_tokens as f64 / usage.input_tokens as f64
        )
    };
    let plan = store.signs_with_plan(cfg);
    let mut tokens = format!(
        "in {}{cached} · out {}",
        count(usage.input_tokens),
        count(usage.output_tokens)
    );
    if usage.cost_usd > 0. {
        tokens.push_str(&format!(" · ${:.2}", usage.cost_usd));
    }
    if usage.unpriced_calls > 0 && !plan {
        tokens.push_str(" · pricing incomplete");
    }
    let plural = |n| if n == 1 { "" } else { "s" };
    if command == "/usage" {
        let mut result = format!(
            "This session: {} model call{} · {tokens}",
            info.calls,
            plural(info.calls)
        );
        if plan {
            result.push_str("\nYour ChatGPT plan's usage: https://chatgpt.com/settings/usage");
        }
        return Ok(result);
    }
    let (account, credentials) = if plan {
        (
            "Using ChatGPT plan · Manage usage: https://chatgpt.com/settings/usage",
            "ChatGPT",
        )
    } else if cfg.provider == Provider::Copilot {
        ("GitHub Copilot", "GitHub Copilot")
    } else if cfg.auth == Auth::Google {
        ("Google", "Google")
    } else if cfg.auth == Auth::None {
        ("No authentication", "none")
    } else if store.has_api_credentials(cfg)? {
        ("Using API key", "API key")
    } else {
        ("Not signed in", "none: /login")
    };
    let provider = serde_json::to_value(cfg.provider)?;
    let effort = super::effort_label(home, cfg, "none");
    let model = format!(
        "{} · {effort} · {}",
        cfg.model,
        provider.as_str().unwrap_or_default()
    );
    let (estimated, window) = context;
    let used = info.last_context_tokens.or(estimated);
    let prefix = if info.last_context_tokens.is_some() {
        ""
    } else {
        "≈"
    };
    let mut context = used.map_or_else(
        || "not measured".into(),
        |n| format!("{prefix}{} tokens", count(n)),
    );
    if let Some(max) = window.filter(|&w| w > 0) {
        context.push_str(&format!(" of {}", count(max as u64)));
        if let Some(n) = used {
            context.push_str(&format!(" ({:.0}%)", n as f64 * 100. / max as f64));
        }
    }
    let edits = info
        .receipts
        .values()
        .flat_map(|receipt| &receipt.changes)
        .filter(|change| matches!(change.kind.as_str(), "edit" | "model_edit" | "recovery"))
        .count();
    let calls = format!(
        "model calls {} · tool calls {} · context edits {edits}",
        info.calls, info.tool_calls
    );
    let servers = mcp::servers(home).map_or_else(
        |_| "MCP servers unavailable".into(),
        |map| format!("{} MCP server{}", map.len(), plural(map.len())),
    );
    let skills = commands::skills(home, &info.cwd, cfg.trusted).len();
    let extras = format!(
        "{servers} (/mcp) · {skills} skill{} (/skills)",
        plural(skills)
    );
    let dir = frabhand::platform::strip_verbatim(dir.to_owned());
    let path = frabhand::platform::home_dir()
        .and_then(|root| {
            let root = frabhand::platform::canonicalize(&root).unwrap_or(root);
            dir.strip_prefix(root).ok().map(Path::to_owned)
        })
        .map_or_else(
            || dir.display().to_string(),
            |relative| format!("~/{}", relative.display()),
        );
    Ok([
        ("Model", model.as_str()),
        ("Account", account),
        ("Credentials", credentials),
        ("Context", &context),
        ("This session", &calls),
        ("Tokens", &tokens),
        ("Extras", &extras),
        ("Session", &path),
    ]
    .map(|(key, value)| format!("{key:<15}{value}"))
    .join("\n"))
}
