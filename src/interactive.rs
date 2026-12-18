//! Slash commands shared by line-based and full-screen interfaces. Session edits and exports
//! live here so different input widgets do not acquire different command semantics.

pub(crate) mod folders;
mod report;
use anyhow::{Context, Result, ensure};
use frabhand::{
    agent::Agent,
    config, context, mcp, models,
    session::{self, Session},
};
pub(crate) use report::report;
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{io::AsyncWriteExt, process::Command};

pub(crate) fn enter_session_folder(session: &Session) -> Result<()> {
    let folder = &session.info.cwd;
    ensure!(
        folder.is_absolute(),
        "Session folder must be an absolute path"
    );
    env::set_current_dir(folder)
        .with_context(|| format!("Cannot enter session folder: {}", folder.display()))
}

async fn switch_session(agent: &mut Agent, next: Session) -> Result<()> {
    // A missing or inaccessible folder must not close the active session or fire its end hook.
    if !frabhand::platform::paths_match(&next.info.cwd, &agent.session.info.cwd) {
        enter_session_folder(&next)?;
    }
    agent.session.end_terminal().await;
    std::mem::replace(&mut agent.session, next).close_terminal();
    agent.session.start_terminal().await;
    Ok(())
}

pub fn text(item: &Value) -> String {
    let content = &item["content"];
    content.as_str().map(str::to_owned).unwrap_or_else(|| {
        content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .collect::<String>()
    })
}

// Treat quotes only at the start of a path. A contraction like "don't" is not an
// unterminated shell string and must not swallow the rest of a natural-language prompt.
fn image_tokens(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        loop {
            text = text.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '@' | '('));
            let first = text.chars().next()?;
            if matches!(first, '\'' | '"') {
                text = &text[1..];
                if let Some((word, tail)) = text.split_once(first) {
                    text = tail;
                    return Some(word);
                }
                continue;
            }
            let mut escaped = false;
            let end = text
                .find(|ch: char| {
                    if std::mem::take(&mut escaped) {
                        return false;
                    }
                    escaped = ch == '\\';
                    ch.is_whitespace() && !matches!(ch, '\u{a0}' | '\u{202f}')
                })
                .unwrap_or(text.len());
            let (word, tail) = text.split_at(end);
            text = tail;
            return Some(word.trim_end_matches([',', '.', ')', ':', ';', '!', '?']));
        }
    })
}

pub fn include_images(cwd: &Path, text: &str, images: &mut Vec<PathBuf>) {
    if !text.as_bytes().contains(&b'.') {
        return;
    }
    let mut seen: std::collections::HashSet<_> = images.iter().cloned().collect();
    for token in image_tokens(text) {
        if !Path::new(token)
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "jpeg" | "jpg" | "gif" | "webp"
                )
            })
        {
            continue;
        }
        let path = frabhand::platform::expand_tilde(token).unwrap_or_else(|| cwd.join(token));
        let path = if !path.is_file() && token.contains("\\ ") {
            PathBuf::from(path.to_string_lossy().replace("\\ ", " "))
        } else {
            path
        };
        if seen.insert(path.clone()) && path.is_file() {
            images.push(path);
        }
    }
}

fn edit_settings(home: &Path, key: &str, value: Value) -> Result<()> {
    config::edit_document(home, |data| {
        data.insert(key.into(), value);
        Ok(())
    })
}

pub(crate) fn questions_command(
    home: &Path,
    arg: &str,
    session_default: Option<bool>,
) -> Result<String> {
    let enabled = match arg {
        "on" | "off" => {
            let enabled = arg == "on";
            edit_settings(home, "request_user_input", json!(enabled))?;
            enabled
        }
        "" | "status" => config::document(home)?
            .get("request_user_input")
            .and_then(Value::as_bool)
            .or(session_default)
            .unwrap_or(true),
        _ => anyhow::bail!("Use /questions on|off|status"),
    };
    Ok(format!(
        "Model questions: {}",
        if enabled { "on" } else { "off" }
    ))
}

pub(crate) const ANIMATIONS: [&str; 4] = ["original", "fast", "minimal", "off"];

pub(crate) fn preference(home: &Path, cmd: &str, arg: &str) -> Result<String> {
    let (key, values, fallback): (_, &[&str], _) = match cmd {
        "/context-animation" => ("context_animation", &ANIMATIONS, "original"),
        "/language" => ("language", &["en", "ko"], "en"),
        "/theme" => ("theme", &["auto", "light", "dark"], "auto"),
        "/thinking" => ("show_thinking", &["titles", "full", "off"], "titles"),
        "/mouse" | "/vim" => {
            let mut on = false;
            config::edit_document(home, |prefs| {
                let current = if cmd == "/mouse" {
                    prefs.get("mouse").and_then(Value::as_bool).unwrap_or(true)
                } else {
                    prefs.get("editor_mode").and_then(Value::as_str) == Some("vim")
                };
                on = match arg {
                    "on" => true,
                    "off" => false,
                    _ => !current,
                };
                if cmd == "/mouse" {
                    prefs.insert("mouse".into(), json!(on));
                } else {
                    prefs.insert(
                        "editor_mode".into(),
                        json!(if on { "vim" } else { "emacs" }),
                    );
                }
                Ok(())
            })?;
            return Ok(match (cmd, on) {
                ("/mouse", true) => "Mouse on: wheel scrolls, drag copies",
                ("/mouse", false) => "Mouse off: terminal selection, PgUp/PgDn scroll",
                (_, true) => "Vim keys on: Esc for normal mode, i to type",
                (_, false) => "Vim keys off",
            }
            .into());
        }
        _ => anyhow::bail!("unknown preference"),
    };
    let value = if arg.is_empty() { fallback } else { arg };
    ensure!(values.contains(&value), "use {cmd} {}", values.join("|"));
    edit_settings(home, key, json!(value))?;
    let label = match cmd {
        "/language" => "Language",
        "/theme" => "Theme",
        "/context-animation" => "Context animation",
        _ => "Thinking",
    };
    Ok(format!("{label}: {value}"))
}

pub(crate) fn copy_choices(items: &[Value], arg: &str) -> Result<Vec<(String, String)>> {
    let (code, number) = match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => (false, "1"),
        ["code"] => (true, "1"),
        [number] => (false, *number),
        ["code", number] => (true, *number),
        _ => anyhow::bail!("use /copy [code] [N]"),
    };
    let index = number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .context("use /copy [code] [N], counting from 1")?;
    let answer = items
        .iter()
        .rev()
        .filter(|item| item["role"] == "assistant")
        .map(text)
        .filter(|s| !s.is_empty())
        .nth(index)
        .context("no matching reply")?;
    if !code {
        return Ok(vec![(String::new(), answer)]);
    }
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let mut blocks = Vec::new();
    let mut lang = String::new();
    let mut block = None;
    for event in Parser::new(&answer) {
        match event {
            Event::Start(Tag::CodeBlock(pulldown_cmark::CodeBlockKind::Fenced(info))) => {
                lang = info.split_whitespace().next().unwrap_or("text").to_owned();
                block = Some(String::new())
            }
            Event::Text(s) => {
                if let Some(block) = &mut block {
                    block.push_str(&s);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(code) = block.take() {
                    blocks.push((
                        std::mem::take(&mut lang),
                        code.trim_end_matches('\n').to_owned(),
                    ));
                }
            }
            _ => (),
        }
    }
    ensure!(!blocks.is_empty(), "no code block in that reply");
    Ok(blocks)
}

/// Take only visible text; an auxiliary request must not replay tools, hidden instructions or images.
pub fn follow_up(agent: &Agent) -> impl std::future::Future<Output = Result<String>> + 'static {
    let session = &agent.session;
    let home = session.home().to_owned();
    let cfg = session.config.clone();
    let http = agent.http.clone();
    let store = agent.store.clone();
    let id = session.info.id.clone();
    let done = session.info.status == "done";
    let mut recent: Vec<_> = session
        .items
        .iter()
        .rev()
        .filter_map(|item| {
            let role = item["role"].as_str()?;
            if !matches!(role, "user" | "assistant") {
                return None;
            }
            let content = text(item);
            let body = if role == "user" {
                frabhand::instructions::user_text(&content)
            } else {
                &content
            };
            let body = body.trim();
            if body.is_empty() || body.starts_with("[harness]") {
                return None;
            }
            Some(json!({"role":role,"text":body.chars().take(2000).collect::<String>()}))
        })
        .take(6)
        .collect();
    recent.reverse();
    async move {
        ensure!(
            done && !recent.is_empty(),
            "Finish a turn before requesting the next prompt."
        );
        let history = frabhand::suggestion::prompt(&recent, "suggestion");
        let suggestion = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            frabhand::suggestion::complete(&home, cfg, &store, &http, "suggestion", &history, &id),
        )
        .await??;
        let suggestion: String = suggestion.chars().filter(|c| !c.is_control()).collect();
        let suggestion = suggestion.trim();
        ensure!(
            !suggestion.is_empty() && !suggestion.starts_with(['!', '/']),
            "No next prompt available."
        );
        Ok(suggestion.to_owned())
    }
}

pub async fn show_next(agent: &Agent) {
    let enabled = config::document(agent.session.home())
        .is_ok_and(|cfg| cfg.get("next_question") == Some(&json!(true)));
    if !enabled {
        return;
    }
    if let Ok(suggestion) = follow_up(agent).await {
        println!("Next: {suggestion}");
    }
}

pub(crate) fn switch_choice(
    session: &mut Session,
    cfg: config::Config,
    overrides: &mut config::Settings,
    model: bool,
    effort: bool,
) -> Result<()> {
    let fitted = model && session.config.reasoning_effort != cfg.reasoning_effort;
    session.switch_choice(cfg, model, effort)?;
    // Explicit startup flags win over saved defaults on /new. Replace only flags the user supplied.
    if model && overrides.model.is_some() {
        overrides.model = Some(session.config.model.clone());
    }
    if (effort || fitted) && overrides.reasoning_effort.is_some() {
        overrides
            .reasoning_effort
            .clone_from(&session.config.reasoning_effort);
    }
    Ok(())
}

// Line-mode consumers parse these two reports as JSON. Keep their existing schema even
// when the full-screen interface renders a table or a short summary.
pub async fn line_command(
    agent: &mut Agent,
    input: &str,
    overrides: &mut config::Settings,
) -> Result<Option<String>> {
    if input.starts_with(char::is_whitespace) {
        return Ok(None);
    }
    let name = input.split_whitespace().next();
    if matches!(name, Some("/status" | "/usage")) {
        let session = &agent.session;
        let mut report = json!({
            "model": session.config.model,
            "provider": session.config.provider,
            "reasoning_effort": session.config.reasoning_effort,
            "context": context::info(session),
            "usage": frabhand::usage::total(session)?,
        });
        if models::fast_enabled(session.home(), &session.config) {
            report["fast"] = json!(true);
        }
        return Ok(Some(serde_json::to_string_pretty(&report)?));
    }
    command(agent, input, overrides).await
}

pub(crate) fn effort_label(home: &Path, cfg: &config::Config, fallback: &str) -> String {
    let level = cfg.reasoning_effort.as_deref().unwrap_or(fallback);
    if models::fast_enabled(home, cfg) {
        format!("{level} fast")
    } else {
        level.to_owned()
    }
}

pub(crate) fn fast_command(
    home: &Path,
    cfg: &config::Config,
    arg: &str,
) -> Result<(Option<config::Config>, &'static str)> {
    let current = cfg.responses_service_tier(true) == Some("priority");
    let target = match arg {
        "" => Some(!current),
        "on" => Some(true),
        "off" => Some(false),
        "status" => None,
        _ => anyhow::bail!("Use /fast [on|off|status]"),
    };
    // Always allow a previously enabled session to opt out, even after sign-out.
    if !(target == Some(false) && cfg.chatgpt_fast == Some(true)) {
        models::check_fast(home, cfg)?;
    }
    let change = target.filter(|&on| on != current).map(|on| {
        let mut next = cfg.clone();
        next.chatgpt_fast = Some(on);
        next
    });
    let message = if target.unwrap_or(current) {
        "Fast: on · increased usage"
    } else {
        "Fast: off"
    };
    Ok((change, message))
}

pub async fn command(
    agent: &mut Agent,
    input: &str,
    overrides: &mut config::Settings,
) -> Result<Option<String>> {
    let (command, arg) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    let arg = arg.trim();
    let cwd = agent.session.info.cwd.clone();
    let home = agent.session.home().to_owned();
    let message = match command {
        "/fast" => {
            let (change, message) = fast_command(&home, &agent.session.config, arg)?;
            if let Some(config) = change {
                agent.session.switch_config(config)?;
            }
            message.into()
        }
        "/questions" => {
            questions_command(&home, arg, agent.session.config.runtime.request_user_input)?
        }
        "/next" => match arg {
            "" => format!("Next: {}", follow_up(agent).await?),
            "on" | "off" => {
                config::edit_document(&home, |settings| {
                    settings.insert("next_question".into(), json!(arg == "on"));
                    Ok(())
                })?;
                format!("Next prompt: {arg}")
            }
            "status" => {
                if config::document(&home)?.get("next_question") == Some(&json!(true)) {
                    "Next prompt: on".into()
                } else {
                    "Next prompt: off".into()
                }
            }
            _ => anyhow::bail!("Use /next [on|off|status]"),
        },
        "/auto-reset" => crate::codex_reset::command(&home, arg).await?,
        "/login" | "/logout" => crate::terminal_auth::command(agent, command, arg).await?,
        "/model" => {
            if arg.is_empty() {
                let (found, saved) =
                    models::offered(&home, &agent.http, &agent.store, &agent.session.config)
                        .await?;
                let list = found
                    .iter()
                    .take(if saved { found.len() } else { 40 })
                    .filter_map(|row| row["slug"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                format!(
                    "{}\n\nUse /model NAME to change models.\n{list}",
                    agent.session.config.model
                )
            } else {
                let cfg = models::selection(&home, agent.session.config.clone(), Some(arg), None)?;
                let before = effort_label(&home, &agent.session.config, "default");
                let after = effort_label(&home, &cfg, "default");
                switch_choice(&mut agent.session, cfg, overrides, true, false)?;
                let mut notice = format!("Model: {arg}");
                if before != after {
                    notice.push_str(&format!(" · effort {before} → {after}"));
                }
                notice
            }
        }
        "/connection" => {
            if arg.is_empty() {
                let rows = frabhand::connections::list(&home)?
                    .into_iter()
                    .map(|(id, name)| format!("{id}\t{name}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                format!("Use /connection ID to change the connection.\n{rows}")
            } else {
                let mut cfg =
                    frabhand::connections::pick(&home, arg, agent.session.config.trusted)?;
                frabhand::connections::preserve_session_policy(&agent.session.config, &mut cfg);
                models::fit_effort(&home, &mut cfg);
                if cfg.context_window.is_none() {
                    cfg.context_window = models::catalog_window(&home, &cfg);
                }
                let model = cfg.model.clone();
                agent.session.switch_config(cfg)?;
                format!("Connection: {arg} · {model}")
            }
        }
        "/effort" => {
            if arg.is_empty() {
                format!(
                    "Effort: {} · Available: {}",
                    effort_label(&home, &agent.session.config, "none"),
                    models::efforts(&home, &agent.session.config).join(", ")
                )
            } else {
                let arg = match arg {
                    "off" => "none",
                    "on" if models::efforts(&home, &agent.session.config) == ["none", "high"] => {
                        "high"
                    }
                    _ => arg,
                };
                models::check_effort(&home, &agent.session.config, arg)?;
                let mut cfg = agent.session.config.clone();
                cfg.reasoning_effort = Some(arg.into());
                switch_choice(&mut agent.session, cfg, overrides, false, true)?;
                format!(
                    "Effort: {}",
                    effort_label(&home, &agent.session.config, "none")
                )
            }
        }
        "/status" | "/usage" => report(
            command,
            &home,
            &agent.session.dir,
            &agent.session.info,
            &agent.session.config,
            &agent.store,
            (
                context::info(&agent.session)["estimated_input_tokens"].as_u64(),
                agent.session.context_window(),
            ),
        )?,
        "/project-name" => folders::project_name(&home, &cwd, arg)?,
        "/rename" => {
            ensure!(!arg.is_empty(), "use /rename TITLE");
            agent.session.rename(arg)?;
            format!("Renamed to {arg}")
        }
        "/new" | "/clear" => {
            let cfg = frabhand::config::Config::new(
                frabhand::config::settings(&home)?,
                overrides.clone(),
                agent.session.config.trusted,
            )?
            .interactive(true);
            let cfg = models::selection(&home, cfg, None, overrides.reasoning_effort.as_deref())?;
            switch_session(agent, Session::create_terminal(&home, cwd, cfg)?).await?;
            format!("New session {}", agent.session.info.id)
        }
        "/fork" | "/branch" => {
            let fork = agent.session.fork_at(agent.session.items.len())?;
            switch_session(agent, fork).await?;
            format!("Forked as {}", agent.session.info.id)
        }
        "/trash" => {
            ensure!(arg.is_empty(), "use /trash or frabhand sessions restore ID");
            let rows = session::trash_list(&home)?;
            if rows.is_empty() {
                "Trash is empty".into()
            } else {
                let mut list = String::from("Restore with: frabhand sessions restore ID");
                for row in rows {
                    let title = row.title.as_deref().unwrap_or("(untitled)");
                    list.push_str(&format!("\n{}\t{title}", row.id));
                }
                list
            }
        }
        "/resume" => {
            if arg.is_empty() {
                let current = &agent.session.info;
                let prefs = config::document(&home)?;
                let alias = prefs
                    .get("project_aliases")
                    .and_then(|v| folders::alias(v, &cwd));
                let header = format!(
                    "Current session: {}\t{}{}",
                    current.id,
                    current.title.as_deref().unwrap_or("(untitled)"),
                    alias.map(|name| format!(" · {name}")).unwrap_or_default()
                );
                let sessions = session::resumable(&home, Some(&cwd))?;
                std::iter::once(header)
                    .chain(
                        sessions
                            .iter()
                            .filter(|row| row.id != agent.session.info.id)
                            .take(40)
                            .map(|row| {
                                format!("{}\t{}", row.id, row.title.as_deref().unwrap_or_default())
                            }),
                    )
                    .chain(
                        crate::import::choices(&home, Some(&cwd))
                            .into_iter()
                            .take(40),
                    )
                    .collect::<Vec<_>>()
                    .join("\n")
            } else if let Some(id) = arg.strip_prefix(crate::import::PREFIX) {
                let (session, notice) =
                    crate::import::open(&home, id, agent.session.config.clone())?;
                switch_session(agent, session).await?;
                notice
            } else {
                let row = session::find(&home, &cwd, Some(arg))?;
                ensure!(
                    row.id != agent.session.info.id,
                    "Already in the current session."
                );
                switch_session(agent, Session::open(&home, row)?).await?;
                let mut notice = format!("Opened {}", agent.session.info.id);
                if agent.session.info.id.starts_with("freehand-") {
                    notice.push_str(&format!(
                        " · {} · {}",
                        agent.session.config.model,
                        frabhand::freehand::connection(&agent.session.config)
                    ));
                }
                notice
            }
        }
        "/context" => {
            let spec = env::var("VISUAL")
                .or_else(|_| env::var("EDITOR"))
                .unwrap_or_else(|_| frabhand::platform::default_editor().into());
            let (editor, parts) = frabhand::platform::parse_editor_command(&spec)
                .context("configure VISUAL or EDITOR")?;
            let before = agent.session.items.len();
            agent
                .session
                .edit_transcript(async |path| {
                    let status = Command::new(&editor)
                        .args(&parts)
                        .arg(path)
                        .status()
                        .await?;
                    ensure!(status.success(), "editor exited with {status}");
                    Ok(())
                })
                .await?;
            let after = agent.session.items.len();
            format!("Reloaded transcript · {before} → {after} items")
        }
        "/add-dir" | "/remove-dir" => folders::change(&home, &cwd, arg, command == "/remove-dir")?,
        "/mcp" => {
            let servers = mcp::servers(&home)?;
            if arg.is_empty() {
                servers.keys().cloned().collect::<Vec<_>>().join("\n")
            } else {
                crate::mcp_cli::server_tools(&home, agent.http.clone(), arg)
                    .await?
                    .iter()
                    .filter_map(|tool| tool["name"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "/language" | "/thinking" | "/theme" | "/mouse" | "/vim" | "/context-animation" => {
            preference(&home, command, arg)?
        }
        "/copy" => {
            clipboard(&copy_choices(&agent.session.replay_items()?, arg)?[0].1).await?;
            "Copied to the clipboard.".into()
        }
        "/export" => {
            let path = if arg.is_empty() {
                cwd.join(format!("freehand-{}.html", agent.session.info.id))
            } else if let Some(expanded) = frabhand::platform::expand_tilde(arg) {
                expanded
            } else {
                cwd.join(arg)
            };
            let markdown = path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
                ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
            });
            let export = crate::export::render(&agent.session, !markdown)?;
            session::write_atomic(&path, export.as_bytes())?;
            format!("Exported {}", path.display())
        }
        _ if input.starts_with('!') => {
            let (shell, share) = input
                .strip_prefix("!!")
                .map_or((&input[1..], true), |shell| (shell, false));
            ensure!(!shell.trim().is_empty(), "enter a shell command after !");
            return agent.shell(shell.trim(), share).await.map(Some);
        }
        _ => return Ok(None),
    };
    Ok(Some(message))
}

fn native_desktop(get: impl Fn(&str) -> bool) -> bool {
    cfg!(any(target_os = "macos", windows))
        || (get("DISPLAY")
            && !get("WAYLAND_DISPLAY")
            && !get("WSL_DISTRO_NAME")
            && !get("WSL_INTEROP"))
}

async fn native_copy(text: &str) -> bool {
    use std::{cell::Cell, time::Duration};
    // On X11, dropping the last handle relinquishes the selection. Both interactive
    // loops run on the main thread, which keeps it until the next copy or exit.
    thread_local! {
        static OWNER: Cell<Option<arboard::Clipboard>> = const { Cell::new(None) };
    }
    let (send, receive) = tokio::sync::oneshot::channel();
    let text = text.to_owned();
    // A stalled display must not block input or Tokio runtime shutdown.
    let _ = std::thread::Builder::new().spawn(move || {
        if let Ok(mut clipboard) = arboard::Clipboard::new()
            && !send.is_closed()
            && clipboard.set_text(text).is_ok()
        {
            let _ = send.send(clipboard);
        }
    });
    let Ok(Ok(clipboard)) = tokio::time::timeout(Duration::from_secs(2), receive).await else {
        return false;
    };
    OWNER.set(Some(clipboard));
    true
}

pub(crate) async fn clipboard(text: &str) -> Result<()> {
    // With SSH the receiving terminal, not the remote desktop, owns the clipboard.
    let present = |key: &str| env::var_os(key).is_some_and(|v| !v.is_empty());
    let remote = present("SSH_CONNECTION") || present("SSH_TTY");
    if !remote && native_desktop(present) && native_copy(text).await {
        return Ok(());
    }
    #[cfg(windows)]
    let choices = if !remote && let Ok(exe) = frabhand::shell::pwsh().await {
        let mut cmd = Command::new(exe);
        let script = "[Console]::InputEncoding=[Text.Encoding]::UTF8; Set-Clipboard -Value ([Console]::In.ReadToEnd())";
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script]);
        Some(cmd)
    } else { None }.into_iter();
    #[cfg(not(windows))]
    let choices = {
        let tools: &[(&str, &[&str])] = if remote {
            &[]
        } else if cfg!(target_os = "macos") {
            &[("pbcopy", &[])]
        } else {
            &[
                ("wl-copy", &[]),
                ("xclip", &["-selection", "clipboard"]),
                ("clip.exe", &[]),
            ]
        };
        tools.iter().map(|(program, args)| {
            let mut cmd = Command::new(program);
            cmd.args(*args);
            cmd
        })
    };
    for mut process in choices {
        let Ok(mut child) = process
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            continue;
        };
        let copy = async {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(text.as_bytes()).await?;
            }
            child.wait().await
        };
        if matches!(tokio::time::timeout(std::time::Duration::from_secs(2), copy).await,
            Ok(Ok(status)) if status.success())
        {
            return Ok(());
        }
    }
    use std::io::IsTerminal;
    let mut out = std::io::stdout().lock();
    ensure!(out.is_terminal(), "clipboard command is unavailable");
    crate::osc::Osc::Clipboard(text).send(&mut out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn native_copy_only_targets_a_local_x11_desktop() {
        let native = |vars: &[&str]| native_desktop(|key| vars.contains(&key));
        assert!(native(&["DISPLAY"]));
        assert!(!native(&[]));
        for key in ["WAYLAND_DISPLAY", "WSL_DISTRO_NAME", "WSL_INTEROP"] {
            assert!(!native(&["DISPLAY", key]));
        }
    }

    #[test]
    fn image_names_survive_prose_quotes_and_escaped_spaces() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        let files = ["a.png", "two words.jpg", "a b.gif", "c.WEBP"];
        for file in files {
            std::fs::write(cwd.join(file), b"placeholder").unwrap();
        }
        let mut images = Vec::new();
        let text = r#"Don't miss @a.png, "two words.jpg" and a\ b.gif or ('c.WEBP') ./a.png!"#;
        include_images(cwd, text, &mut images);
        assert_eq!(images, files.map(|name| cwd.join(name)));
    }

    #[test]
    fn terminal_preferences_toggle_or_set_explicitly_without_losing_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        preference(home, "/mouse", "").unwrap();
        assert_eq!(config::document(home).unwrap()["mouse"], false);
        for _ in 0..2 {
            preference(home, "/mouse", "on").unwrap();
            preference(home, "/vim", "on").unwrap();
        }
        preference(home, "/theme", "light").unwrap();
        preference(home, "/thinking", "full").unwrap();
        for mode in ANIMATIONS {
            preference(home, "/context-animation", mode).unwrap();
            assert_eq!(config::document(home).unwrap()["context_animation"], mode);
        }
        assert!(preference(home, "/context-animation", "invalid").is_err());
        assert_eq!(config::document(home).unwrap()["context_animation"], "off");
        assert!(preference(home, "/thinking", "invalid").is_err());
        let prefs = config::document(home).unwrap();
        assert_eq!(prefs["mouse"], true);
        assert_eq!(prefs["editor_mode"], "vim");
        assert_eq!(prefs["theme"], "light");
        assert_eq!(prefs["show_thinking"], "full");
        preference(home, "/vim", "off").unwrap();
        assert_eq!(config::document(home).unwrap()["editor_mode"], "emacs");
    }

    #[test]
    fn copy_code_accepts_a_reply_number_and_rejects_missing_blocks() {
        let items = [
            json!({"role":"assistant","content":"~~~rs\ncode\n~~~"}),
            json!({"role":"user","content":"ignore"}),
            json!({"role":"assistant","content":"last"}),
        ];
        assert_eq!(copy_choices(&items, "code 2").unwrap()[0].1.trim(), "code");
        assert!(copy_choices(&items, "code").is_err());
        assert!(copy_choices(&items, "0").is_err());
        assert_eq!(copy_choices(&items, "").unwrap()[0].1, "last");
    }
}
