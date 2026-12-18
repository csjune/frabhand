//! CLI entry point and session selection. Keep options and presentation outside the runtime so the same
//! agent runtime can serve terminal, headless, and ACP callers.

mod acp;
#[cfg(unix)]
mod acp_mcp;
mod cli;
mod codex_reset;
mod data_home;
mod export;
mod import;
mod interactive;
mod limits;
mod maintenance;
mod mcp_cli;
#[cfg(unix)]
mod mcp_persistent;
mod osc;
mod prevent_sleep;
mod terminal;
mod terminal_auth;
mod terminal_rewind;
#[cfg(any(test, windows))]
mod windows_update;
#[cfg(windows)]
use windows_update::sweep_old_exes;

use anyhow::{Context, Result, bail};
use clap::Parser;
use cli::{Action, Args, ContextAction, Sessions};
use frabhand::{
    agent::Agent,
    auth::{self, Store},
    commands,
    config::{self, Config, Provider, Settings},
    services,
    session::{self, Session},
};
use serde_json::{Value, json};
use std::{
    env,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

const APP_NAME: &str = env!("CARGO_PKG_NAME");

fn read_key(name: &str) -> Result<String> {
    let mut key = if io::stdin().is_terminal() {
        rpassword::prompt_password(format!("{name}: "))?
    } else {
        let mut key = String::new();
        io::stdin().read_line(&mut key)?;
        key
    };
    key.truncate(key.trim_end().len());
    anyhow::ensure!(!key.trim().is_empty(), "API key may not be empty");
    Ok(key)
}

fn emit(event: Value, json_mode: bool, interactive: bool) {
    if json_mode {
        println!("{event}");
        let _ = io::stdout().flush();
        return;
    }
    match event["type"].as_str() {
        Some("retry") if event["layer"] == "usage_limit" => {
            let seconds = event["wait_s"].as_f64().unwrap_or_default().ceil();
            eprintln!("ChatGPT usage limit. Retrying in {seconds:.0}s (Ctrl-C cancels).");
        }
        Some("retry") => eprintln!(
            "Retrying in {}s: {}",
            event["wait_s"],
            event["reason"].as_str().unwrap_or_default()
        ),
        Some("image_warning") => {
            eprintln!("{}", event["message"].as_str().unwrap_or_default())
        }
        Some("tool_start") => eprintln!("[tool] {}", event["name"].as_str().unwrap_or_default()),
        Some("text") if interactive => println!("{}", event["text"].as_str().unwrap_or_default()),
        _ => (),
    }
}

fn line(label: &str) -> Result<Option<String>> {
    Ok(read_input(label)?.map(|input| input.trim().to_owned()))
}

fn read_input(label: &str) -> Result<Option<String>> {
    if io::stdin().is_terminal() {
        print!("{label}");
        io::stdout().flush()?;
    }
    let mut input = String::new();
    if io::stdin().read_line(&mut input)? == 0 {
        return Ok(None);
    }
    Ok(Some(input.trim_end().into()))
}

#[derive(Debug)]
struct MissingApiCredentials(String);

impl std::fmt::Display for MissingApiCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            return write!(
                f,
                "Name the key variable for this address with --api-key-env."
            );
        }
        write!(f, "Not signed in. Set ${} or run `frabhand login`.", self.0)
    }
}

impl std::error::Error for MissingApiCredentials {}

fn select_session(
    home: &Path,
    cwd: &Path,
    args: &Args,
    overrides: &Settings,
) -> Result<Option<session::Info>> {
    if let Some(id) = args.resume.as_deref().filter(|id| !id.is_empty()) {
        return session::find(home, cwd, Some(id)).map(Some);
    }
    if !args.latest && args.resume.is_none() && !args.resume_pending {
        return Ok(None);
    }
    let sessions = session::resumable(home, Some(cwd))?;
    if args.resume.is_some() && args.print.is_none() && !args.resume_pending {
        for (index, row) in sessions.iter().enumerate() {
            eprintln!(
                "{}  {}  {}",
                index + 1,
                row.id,
                row.title.as_deref().unwrap_or_default()
            );
        }
        let imports = import::choices(home, Some(cwd));
        for (index, row) in imports.iter().enumerate() {
            eprintln!("{}  {row}", sessions.len() + index + 1);
        }
        let answer = line("Session number or ID: ")?
            .filter(|value| !value.is_empty())
            .context("no session selected")?;
        let picked = answer
            .parse::<usize>()
            .ok()
            .and_then(|index| index.checked_sub(1));
        if let Some(row) = picked.and_then(|index| sessions.get(index)) {
            return Ok(Some(row.clone()));
        }
        let selected = picked
            .and_then(|n| n.checked_sub(sessions.len()))
            .and_then(|index| imports.get(index))
            .and_then(|row| row.split_whitespace().next())
            .unwrap_or(&answer);
        if let Some(prefix) = selected.strip_prefix(import::PREFIX) {
            anyhow::ensure!(
                !args.switch_connection && !args.fork,
                "import before switching or forking"
            );
            let cfg =
                Config::new(config::settings(home)?, overrides.clone(), false)?.interactive(true);
            let (session, notice) = import::open(home, prefix, cfg)?;
            eprintln!("{notice}");
            return Ok(Some(session.info));
        }
        return session::find(home, cwd, Some(&answer)).map(Some);
    }
    let selected = sessions.into_iter().next();
    if selected.is_none() {
        anyhow::ensure!(
            args.print.is_some() && !args.fork,
            "no Rust sessions in this working directory yet"
        );
        eprintln!("No earlier session in this directory; starting a new one.");
    }
    Ok(selected)
}

fn enable_fast(home: &Path, cfg: &mut Config, args: &Args) -> Result<()> {
    if args.fast {
        frabhand::models::check_fast(home, cfg)?;
        cfg.chatgpt_fast = Some(true);
    }
    Ok(())
}

fn find_config(
    home: &Path,
    cwd: &Path,
    args: &Args,
    overrides: Settings,
    store: &Store,
) -> Result<Session> {
    if let Some(selected) = select_session(home, cwd, args, &overrides)? {
        let mut s = Session::open(home, selected)?;
        anyhow::ensure!(
            !args.resume_pending || s.info.unfinished,
            "this session has no unfinished turn"
        );
        let bound: Vec<_> = [
            (overrides.provider.is_some(), "--provider"),
            (overrides.api_base.is_some(), "--api-base"),
            (overrides.api_key_env.is_some(), "--api-key-env"),
            (overrides.auth.is_some(), "--auth"),
        ]
        .into_iter()
        .filter_map(|(set, flag)| set.then_some(flag))
        .collect();
        if args.switch_connection {
            anyhow::ensure!(
                !bound.is_empty(),
                "--switch-connection needs connection options"
            );
            let mut cfg = s.config.with_overrides(overrides)?;
            frabhand::models::fit_effort(home, &mut cfg);
            enable_fast(home, &mut cfg, args)?;
            if cfg.context_window.is_none() {
                cfg.context_window = frabhand::models::catalog_window(home, &cfg);
            }
            if !store.has_api_credentials(&cfg)? {
                return Err(MissingApiCredentials(cfg.api_key_env).into());
            }
            if !args.image.is_empty() {
                frabhand::provider::user(cfg.provider, "", &args.image, Some(cfg.image_budget()))?;
            }
            if args.fork {
                s = s.fork_at(s.items.len())?;
            }
            if args.print.is_some() || args.resume_pending {
                s.begin_switch(cfg)?;
            } else {
                s.switch_config(cfg)?;
            }
        } else {
            if (args.print.is_some() || args.resume_pending)
                && !store.has_api_credentials(&s.config)?
            {
                return Err(MissingApiCredentials(s.config.api_key_env.clone()).into());
            }
            if args.fork {
                s = s.fork_at(s.items.len())?;
            }
            if !bound.is_empty() {
                eprintln!("Ignored for a resumed session: {}.", bound.join(", "));
            }
            // A one-off model must not reroute a gateway or change the stored transcript format.
            if let Some(model) = overrides.model.filter(|model| model != &s.config.model) {
                let gateway = s.config.connection_gateway.take();
                s.config = frabhand::models::selection(home, s.config, Some(&model), None)?;
                s.config.connection_gateway = gateway;
            }
            if let Some(effort) = overrides.reasoning_effort {
                frabhand::models::check_effort(home, &s.config, &effort)?;
                s.config.reasoning_effort = Some(effort);
            }
            if let Some(resume) = overrides.auto_resume_usage_limit {
                s.config.auto_resume_usage_limit = resume;
            }
            if let Some(steering) = overrides.mid_turn_steering {
                s.config.mid_turn_steering = steering;
            }
            if let Some(stream) = overrides.stream {
                s.config.stream = stream;
            }
            enable_fast(home, &mut s.config, args)?;
            s.config.validate()?;
        }
        return Ok(s);
    }
    anyhow::ensure!(
        !args.switch_connection,
        "--switch-connection requires an existing session"
    );
    if overrides.provider == Some(Provider::OpenaiChat)
        && (overrides.api_base.is_none() || overrides.model.is_none())
    {
        bail!("--provider openai-chat needs --api-base and --model");
    }
    let decision = config::project_trust(home, cwd)?;
    let project = commands::git_root(cwd).unwrap_or_else(|| cwd.to_owned());
    let has_instructions = !frabhand::instructions::project_files(home, cwd, &project)?.is_empty()
        || commands::skill_dirs(home, cwd, true)
            .iter()
            .skip(commands::skill_dirs(home, cwd, false).len())
            .any(|dir| dir.is_dir());
    let trusted = if decision.is_none()
        && !args.trust_project
        && args.print.is_none()
        && has_instructions
        && io::stdin().is_terminal()
    {
        let answer = line("Trust this project's instructions and skills? [Y/n] ")?;
        if let Some(answer) = answer {
            let trusted = answer.is_empty()
                || answer.eq_ignore_ascii_case("y")
                || answer.eq_ignore_ascii_case("yes");
            config::set_project_trust(home, cwd, trusted)?;
            trusted
        } else {
            // EOF isn't an Enter keypress or a permanent trust decision.
            false
        }
    } else {
        args.trust_project || decision == Some(true)
    };
    if !trusted && has_instructions && args.print.is_some() {
        eprintln!(
            "Project instructions and skills are disabled. Use --trust-project to include them."
        );
    }
    let mut cfg =
        Config::new(config::settings(home)?, overrides, trusted)?.interactive(args.print.is_none());
    if let Some(effort) = &args.effort {
        frabhand::models::check_effort(home, &cfg, effort)?;
    } else {
        frabhand::models::fit_effort(home, &mut cfg);
    }
    enable_fast(home, &mut cfg, args)?;
    if args.print.is_some() && !store.has_api_credentials(&cfg)? {
        return Err(MissingApiCredentials(cfg.api_key_env).into());
    }
    if args.print.is_none() {
        Session::create_terminal(home, cwd.into(), cfg)
    } else {
        Session::create(home, cwd.into(), cfg)
    }
}

async fn send_turn(
    agent: &mut Agent,
    input: Option<(&str, &[PathBuf])>,
    json_mode: bool,
    interactive: bool,
) -> Result<()> {
    let was_resumed = !agent.session.items.is_empty();
    let path = agent.session.dir.clone();
    let mut streamed = String::new();
    let mut started = false;
    let mut report_event = |mut event: Value| {
        started |= event["type"] == "session";
        if json_mode {
            match event["type"].as_str() {
                Some("session") => {
                    event["schema"] = json!(1);
                    event["path"] = json!(path);
                    event["version"] = json!(env!("FRABHAND_BUILD_VERSION"));
                    event["resumed"] = json!(was_resumed);
                }
                Some("text_delta") => {
                    streamed.push_str(event["text"].as_str().unwrap_or_default());
                    event = json!({"type":"text","delta":event["text"]});
                }
                Some("reasoning_delta") => {
                    event = json!({"type":"reasoning","delta":event["text"]})
                }
                Some("text") => {
                    let text = event["text"].as_str().unwrap_or_default();
                    let remainder = text.strip_prefix(streamed.as_str()).unwrap_or(text);
                    if remainder.is_empty() {
                        return;
                    }
                    event = json!({"type":"text","delta":remainder});
                }
                Some("model_call") => streamed.clear(),
                Some("tool_end") => {
                    let event = event.as_object_mut().unwrap();
                    event.remove("args");
                    event.remove("output_file");
                }
                Some("compaction") => {
                    if let Some(id) = event["archive"].as_str() {
                        event["archive"] =
                            json!(path.join("context-archives").join(format!("{id}.json")));
                    }
                }
                Some("tool_output") => return,
                _ => (),
            }
        }
        emit(event, json_mode, interactive);
    };
    let result = if interactive {
        agent
            .run_steerable(
                input,
                &mut report_event,
                async { tokio::signal::ctrl_c().await.context("listen for Ctrl-C") },
                frabhand::agent::Steering::default().with_image_warnings(true),
            )
            .await
    } else {
        agent.run(input, &mut report_event).await
    };
    let stats = frabhand::usage::total(&agent.session)?;
    let usage = json!({"model_calls":agent.session.info.calls,"billed_calls":stats.calls,
        "unpriced_calls":stats.unpriced_calls,"tool_calls":agent.session.info.tool_calls,
        "input_tokens":stats.input_tokens,"cached_tokens":stats.cached_tokens,
        "cache_write_tokens":stats.cache_write_tokens,
        "output_tokens":stats.output_tokens,"cost_usd":stats.cost_usd});
    let failed = result.is_err();
    let report = |summary: &str| {
        let status = match agent.session.info.status.as_str() {
            _ if failed && !started => "error",
            "done" | "idle" | "running" if failed => "error",
            "done" if was_resumed && input.is_some() => "replied",
            status => status,
        };
        json!({"type":"result","status":status,"summary":summary,
        "session":path,"model":agent.session.config.model,"usage":usage})
    };
    match result {
        Ok(summary) => {
            if json_mode {
                emit(report(&summary), true, false);
            } else if !interactive {
                println!("{summary}");
            }
            Ok(())
        }
        Err(error) => {
            if json_mode {
                if started {
                    emit(report(&error.to_string()), true, false);
                } else {
                    startup_error(
                        "invalid_request",
                        "Could not prepare the input for this session.",
                    );
                }
            }
            Err(error)
        }
    }
}

fn emit_output(output: Option<&Path>, text: &str) -> Result<()> {
    if let Some(path) = output {
        return session::write_atomic(path, text.as_bytes());
    }
    io::stdout().lock().write_all(text.as_bytes())?;
    Ok(())
}

fn visit_requests(file: &Path, mut visit: impl FnMut(usize, &Value) -> Result<()>) -> Result<()> {
    let mut number = 0;
    session::visit_trace(file, |event| {
        if event["type"] == "request" {
            number += 1;
            visit(number, event)?;
        }
        Ok(())
    })
}

fn show_skills(home: &Path, cwd: &Path, trusted: bool) {
    let skills = commands::skills(home, cwd, trusted);
    if skills.is_empty() {
        println!("No skills. Put each skill in its own directory with a SKILL.md file in:");
        for root in commands::skill_dirs(home, cwd, trusted) {
            println!("  {}", root.display());
        }
    }
    for skill in skills {
        let description: String = skill.description.chars().take(100).collect();
        println!(
            "{}  {description}\n    {}",
            skill.name,
            skill.path.display()
        );
    }
    if !trusted {
        println!("Project skills are disabled. Use --trust-project to include them.");
    }
}

fn expand(home: &Path, agent: &Agent, text: &str) -> String {
    commands::expand(
        home,
        &agent.session.info.cwd,
        agent.session.config.trusted,
        text,
    )
    .unwrap_or_else(|| text.to_owned())
}

fn startup_error(code: &str, summary: &str) {
    emit(
        json!({"type":"result","status":"error","error_code":code,"summary":summary}),
        true,
        false,
    );
}

fn startup_failure(error: &anyhow::Error) -> (&'static str, &'static str) {
    if let Some(lookup) = error.downcast_ref::<session::SessionLookupError>() {
        (
            lookup.1,
            "No single session matches. See `frabhand sessions --all`.",
        )
    } else if error.is::<session::SessionBusy>() {
        ("session_busy", "Another process is using this session.")
    } else if error.is::<MissingApiCredentials>() {
        (
            "credentials",
            "Not signed in. Check the connection or run `frabhand login`.",
        )
    } else if error.is::<frabhand::models::UnsupportedEffort>()
        || error.to_string().starts_with("--")
    {
        ("invalid_request", "Check the model and command options.")
    } else {
        (
            "invalid_settings",
            "Could not start the task. Check the session and settings.",
        )
    }
}

async fn run(args: Args, reported: &mut bool) -> Result<ExitCode> {
    if args.syntax_licenses {
        let mut out = io::stdout().lock();
        writeln!(out, "{}", two_face::acknowledgement::url())?;
        for license in two_face::acknowledgement::listing().for_syntaxes() {
            writeln!(out, "\n{}\n{}", license.rel_path.display(), license.text)?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    // A retired launcher must not silently become a billable first message.
    if args.command.is_none() && args.initial.as_deref() == Some("web") {
        eprintln!("The web interface has been removed. Run `frabhand` for the terminal.");
        return Ok(ExitCode::from(2));
    }
    if args.fork && !args.latest && args.resume.is_none() {
        bail!("--fork requires --resume or --continue");
    }
    let base = config::home()?;
    let home = data_home::profile(&base, args.profile.as_deref())?;
    let cwd = frabhand::platform::canonicalize(&env::current_dir()?)?;
    let mut overrides = Settings {
        provider: args.provider,
        api_base: args.api_base.clone(),
        api_key_env: args.api_key_env.clone(),
        auth: args.auth,
        model: args.model.clone(),
        reasoning_effort: args.effort.clone(),
        stream: args.no_stream.then_some(false),
        mid_turn_steering: args.steer.then_some(config::SteeringSetting::Set(true)),
        auto_resume_usage_limit: args.no_auto_resume.then_some(false),
        ..Settings::default()
    };
    let http = auth::client()?;
    let store = Store::new(&home, http.clone());
    match args.command {
        Some(Action::Import { source }) => import::run(&home, source, overrides)?,
        Some(Action::Profiles) => data_home::list(&base, &home)?,
        Some(Action::Language { code }) => {
            config::edit_document(&home, |prefs| {
                prefs.insert("language".into(), json!(code));
                Ok(())
            })?;
            println!("{code}");
        }
        Some(Action::Migrate {
            from,
            include_settings,
            include_auth,
        }) => {
            data_home::migrate(&from, &home, include_settings, include_auth)?;
        }
        Some(Action::AutoReset { action }) if action == "watch-once" => {
            println!("{}", codex_reset::watch_once(&home).await?);
        }
        Some(Action::AutoReset { action }) => {
            println!("{}", codex_reset::command(&home, &action).await?)
        }
        Some(Action::Login {
            service,
            key_env,
            region,
            resource,
            deployment,
            project,
            location,
            port,
            no_browser,
            new_account,
            allow_plaintext,
            default,
        }) => {
            if let Some(name) = key_env {
                services::validate_key_name(&name)?;
                let key = read_key(&name)?;
                store.save_key(&name, Some(key.trim())).await?;
                println!("Saved {name}.");
            } else if service == "chatgpt" {
                if project.is_some()
                    || region.is_some()
                    || resource.is_some()
                    || deployment.is_some()
                {
                    bail!("cloud location options require their corresponding service");
                }
                store.login(port, new_account, no_browser).await?;
                if default {
                    services::configure(
                        &home,
                        &Settings {
                            provider: Some(Provider::OpenaiResponses),
                            ..Settings::default()
                        },
                    )?;
                }
            } else if service == "copilot" {
                frabhand::copilot::login(&home, allow_plaintext, no_browser, default).await?;
                println!("Signed in to GitHub Copilot.");
            } else if matches!(service.as_str(), "vertex" | "vertex-claude") {
                let google_project = [
                    "GOOGLE_CLOUD_PROJECT",
                    "CLOUDSDK_CORE_PROJECT",
                    "GCLOUD_PROJECT",
                ]
                .into_iter()
                .find_map(|key| env::var(key).ok().filter(|s| !s.trim().is_empty()));
                frabhand::vertex::configure(
                    &home,
                    service == "vertex-claude",
                    &project
                        .or(google_project)
                        .context("use --project with login vertex or login vertex-claude")?,
                    location.as_deref().unwrap_or("global"),
                )?;
                println!(
                    "Configured Vertex AI. Set up credentials with `gcloud auth application-default login`."
                );
            } else {
                if allow_plaintext || project.is_some() || new_account {
                    bail!("the supplied sign-in option does not apply to an API key service");
                }
                let service = services::get(&service)?;
                let preset = service.settings(
                    region.as_deref(),
                    resource.as_deref(),
                    deployment.as_deref(),
                )?;
                let existing = store.status()?;
                let had_credential = existing["chatgpt"] == true
                    || existing["api_keys_saved"]
                        .as_array()
                        .is_some_and(|keys| !keys.is_empty())
                    || services::key_names()
                        .any(|name| env::var_os(name).is_some_and(|value| !value.is_empty()));
                let key = read_key(service.key)?;
                store.save_key(service.key, Some(key.trim())).await?;
                if default || !had_credential {
                    services::configure(&home, &preset)?;
                }
                println!("Saved {}.", service.key);
            }
        }
        Some(Action::Logout { service, key_env }) => {
            if let Some(name) = key_env {
                services::validate_key_name(&name)?;
                store.save_key(&name, None).await?;
            } else if service == "copilot" {
                let result = frabhand::copilot::invoke(&home, "logout", json!({}), |_| {}).await?;
                frabhand::copilot::remember(&home, &result)?;
            } else if service == "chatgpt" {
                store.logout().await?;
            } else {
                store.save_key(services::get(&service)?.key, None).await?;
            }
        }
        Some(Action::Acp) => {
            Box::pin(acp::serve(home, overrides, args.trust_project, store, http)).await?
        }
        Some(Action::Skills) => show_skills(
            &home,
            &cwd,
            args.trust_project || config::project_trusted(&home, &cwd)?,
        ),
        Some(Action::Mcp { action }) => {
            if !Box::pin(mcp_cli::run(&home, http, action)).await? {
                return Ok(ExitCode::FAILURE);
            }
        }
        Some(Action::Status) => {
            if args.provider == Some(Provider::Copilot) {
                let result = frabhand::copilot::invoke(&home, "status", json!({}), |_| {}).await?;
                println!("Copilot authenticated: {}", result["authenticated"] == true);
            } else {
                let mut status = store.status()?;
                let names = maintenance::credential_names(&status);
                if !names.is_empty() {
                    status["api_keys_available"] = json!(names);
                }
                println!("{}", serde_json::to_string_pretty(&status)?);
            }
        }
        Some(Action::Models {
            api_base,
            api_key_env,
            provider,
            sync,
            catalog_url,
        }) => {
            if sync {
                let count = frabhand::models::sync(&home, &http, catalog_url.as_deref()).await?;
                println!("Synced {count} model entries.");
                return Ok(ExitCode::SUCCESS);
            }
            let mut overrides = overrides;
            overrides.provider = provider.or(overrides.provider);
            overrides.api_base = api_base.or(overrides.api_base);
            overrides.api_key_env = api_key_env.or(overrides.api_key_env);
            let cfg = Config::new(config::settings(&home)?, overrides, false)?;
            let models = match frabhand::models::discover(&home, &http, &store, &cfg).await {
                Ok(models) => models,
                Err(problem) => {
                    eprintln!("{problem}");
                    return Ok(ExitCode::FAILURE);
                }
            };
            for model in models {
                let id = model["slug"].as_str().unwrap_or_default();
                let display = if cfg.provider == Provider::Copilot {
                    id
                } else {
                    model["display_name"].as_str().unwrap_or(id)
                };
                if display == id {
                    println!("{id}");
                } else {
                    println!("{id}  ({display})");
                }
            }
        }
        Some(Action::Doctor) => {
            let cfg = Config::new(config::settings(&home)?, overrides, false)?;
            if !maintenance::doctor(&home, &cwd, &cfg, &store.status()?).await {
                return Ok(ExitCode::FAILURE);
            }
        }
        Some(Action::Check {
            service,
            provider,
            api_base,
            api_key_env,
            model,
            effort,
        }) => {
            let mut settings = config::settings(&home)?;
            if let Some(name) = service {
                let resource = env::var("AZURE_OPENAI_RESOURCE").ok();
                settings = services::get(&name)?.settings(None, resource.as_deref(), None)?;
            }
            let mut cfg = Config::new(
                settings,
                Settings {
                    provider: provider.or(overrides.provider),
                    api_base: api_base.or(overrides.api_base),
                    api_key_env: api_key_env.or(overrides.api_key_env),
                    model: model.or(overrides.model),
                    reasoning_effort: Some(effort),
                    ..overrides
                },
                false,
            )?;
            cfg.auto_resume_usage_limit = false;
            cfg.runtime.compaction = None;
            cfg.max_turns = Some(4);
            Box::pin(maintenance::check(&home, cfg, store, http)).await?;
        }
        Some(Action::Storage) => println!("{:#}", maintenance::storage(&home)?),
        Some(Action::ExportSettings) => println!("{:#}", maintenance::settings_export(&home)?),
        Some(Action::Gc {
            days,
            older_than,
            dry_run,
        }) => {
            let days = if let Some(value) = older_than {
                value
                    .strip_suffix('d')
                    .context("use --older-than 30d")?
                    .parse::<f64>()?
            } else {
                days
            };
            maintenance::collect_trash(&home, days, dry_run)?;
        }
        Some(Action::Update { manifest_path }) => {
            let manifest_path = manifest_path
                .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"));
            let source = manifest_path
                .parent()
                .filter(|_| manifest_path.is_file())
                .context(
                    "Rust checkout unavailable; use update --manifest-path PATH/TO/Cargo.toml",
                )?;
            if !run_cargo_update(source)? {
                return Ok(ExitCode::FAILURE);
            }
        }
        Some(Action::Sessions {
            action: None | Some(Sessions::List),
            all,
            limit,
        }) => {
            let sessions = session::list(&home, if all { None } else { Some(&cwd) })?;
            if sessions.is_empty() {
                println!(
                    "{}",
                    if all {
                        "No sessions yet."
                    } else {
                        "No sessions here yet."
                    }
                );
            }
            for s in sessions.into_iter().take(limit) {
                println!(
                    "{}\t{}\t{}\t{}",
                    s.id,
                    s.status,
                    s.cwd.display(),
                    s.title.as_deref().unwrap_or("")
                );
            }
        }
        Some(Action::Sessions {
            action: Some(action),
            all,
            limit,
        }) => match action {
            Sessions::Search { query, outputs } => {
                let project = (!all).then_some(cwd.as_path());
                println!(
                    "{:#}",
                    maintenance::search(&home, project, &query, outputs, limit)?
                );
            }
            Sessions::List => unreachable!("list handled with the command default"),
            Sessions::Export {
                id,
                json,
                html,
                output,
            } => {
                let s = Session::open(&home, session::find(&home, &cwd, Some(&id))?)?;
                let data = if json {
                    serde_json::to_string_pretty(&s.history_items()?)? + "\n"
                } else if html
                    || output
                        .as_ref()
                        .and_then(|p| p.extension()?.to_str())
                        .is_some_and(|ext| {
                            ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm")
                        })
                {
                    export::render(&s, true)?
                } else {
                    export::render(&s, false)?
                };
                emit_output(output.as_deref(), &data)?;
                if let Some(path) = output {
                    println!("Exported to {}", path.display());
                }
            }
            Sessions::Delete { id, yes } => {
                let s = Session::open(&home, session::find(&home, &cwd, Some(&id))?)?;
                let id = s.info.id.clone();
                if yes
                    || line(&format!("Move {id} to Trash? [y/N] "))?
                        .is_some_and(|answer| answer.eq_ignore_ascii_case("y"))
                {
                    s.trash()?;
                    println!("Moved {id} to Rust session trash.");
                }
            }
            Sessions::Rename { id, title } => {
                let mut s = Session::open(&home, session::find(&home, &cwd, Some(&id))?)?;
                anyhow::ensure!(!title.trim().is_empty(), "session title must not be empty");
                s.rename(&title)?;
            }
            Sessions::Fork { id } => {
                let s = Session::open(&home, session::find(&home, &cwd, Some(&id))?)?;
                println!("{}", s.fork_at(s.items.len())?.info.id);
            }
            Sessions::Trash => {
                for row in session::trash_list(&home)? {
                    println!("{}\t{}", row.id, row.title.as_deref().unwrap_or_default());
                }
            }
            Sessions::Restore { id } => {
                session::restore_trashed(&home, &id)?;
                println!("Restored {id}.");
            }
        },
        Some(Action::Context {
            session: id,
            action,
        }) => {
            use frabhand::context;
            let mut target = Session::open(&home, session::find(&home, &cwd, id.as_deref())?)?;
            match action {
                ContextAction::Info => {
                    println!("{}", serde_json::to_string_pretty(&context::info(&target))?)
                }
                ContextAction::Trim { keep_turns } => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&context::trim(&mut target, keep_turns)?)?
                    );
                }
                ContextAction::Restore { archive } => {
                    context::restore(&mut target, &archive)?;
                    println!("Restored context archive {archive}.");
                }
            }
        }
        Some(Action::Trace {
            id,
            request,
            verify,
            output,
        }) => {
            let s = session::find(&home, &cwd, id.as_deref())?;
            let dir = home.join("sessions").join(s.id);
            let file = dir.join("trace.jsonl");
            if let Some(number) = request {
                let mut selected = None;
                // Still validate the rest of the file before emitting anything.
                visit_requests(&file, |index, row| {
                    if index == number {
                        selected = Some(session::trace_body(&dir, row).into_owned());
                    }
                    Ok(())
                })?;
                let body = selected.context("no such request")?;
                emit_output(
                    output.as_deref(),
                    &(serde_json::to_string_pretty(&body)? + "\n"),
                )?;
            } else if verify {
                let mut verified = 0;
                let mut legacy = 0;
                visit_requests(&file, |number, row| {
                    if session::verify_request(&dir, number, row)? {
                        verified += 1;
                    } else {
                        legacy += 1;
                    }
                    Ok(())
                })?;
                println!("Verified {verified} requests. {legacy} older entries have no digest.");
            } else {
                let mut out = io::BufWriter::new(io::stdout().lock());
                session::visit_trace(&file, |row| {
                    serde_json::to_writer(&mut out, row)?;
                    out.write_all(b"\n")?;
                    Ok(())
                })?;
                out.flush()?;
            }
        }
        Some(Action::Stats {
            all,
            days,
            by_model,
        }) => println!(
            "{}",
            serde_json::to_string_pretty(&maintenance::stats(&home, &cwd, all, days, by_model)?)?
        ),
        None => {
            let mut stdin_task = String::new();
            let mut task = args.print.as_deref().map(str::trim);
            if task == Some("-") {
                io::stdin().read_to_string(&mut stdin_task)?;
                task = Some(stdin_task.trim());
            }
            if task == Some("") {
                let problem =
                    "No task: give it after -p, or use `-p -` and write it to standard input.";
                if args.json {
                    startup_error("empty_task", problem);
                }
                eprintln!("{problem}");
                return Ok(ExitCode::from(2));
            }
            let prepared = find_config(&home, &cwd, &args, overrides.clone(), &store);
            if args.json
                && let Err(error) = &prepared
            {
                let (code, message) = startup_failure(error);
                startup_error(code, message);
                eprintln!("{message}");
                return Ok(ExitCode::from(2));
            }
            let session = match prepared {
                Err(error) if error.is::<frabhand::models::UnsupportedEffort>() => {
                    eprintln!("{error}");
                    return Ok(ExitCode::from(2));
                }
                Err(error) if args.print.is_some() && error.is::<session::SessionLookupError>() => {
                    eprintln!("{error} (see `frabhand sessions --all`).");
                    return Ok(ExitCode::from(2));
                }
                Err(error) if error.is::<MissingApiCredentials>() => {
                    eprintln!("{error}");
                    return Ok(ExitCode::from(2));
                }
                result => result?,
            };
            if session.info.id.starts_with("freehand-") && !args.json {
                eprintln!(
                    "Imported session · {} · {}",
                    session.config.model,
                    frabhand::freehand::connection(&session.config)
                );
            }
            let mut agent = Agent {
                session,
                store,
                http,
            };
            let _codex_reset =
                (!args.resume_pending && task.is_none() && (args.tui || io::stdin().is_terminal()))
                    .then(|| codex_reset::start(&home));
            let mut sleep = prevent_sleep::PreventSleep::load(&home);
            let mut images = args.image;
            if !args.resume_pending && task.is_none() {
                if !frabhand::platform::paths_match(&agent.session.info.cwd, &cwd) {
                    // Explicit --image paths are relative to the caller, not to the resumed project.
                    for image in &mut images {
                        *image = cwd.join(&*image);
                    }
                    interactive::enter_session_folder(&agent.session)?;
                }
                if let Some(fresh) = args.tui_handoff {
                    anyhow::ensure!(
                        args.resume.as_ref() == Some(&agent.session.info.id),
                        "invalid terminal handoff"
                    );
                    agent.session.continue_terminal(fresh);
                } else {
                    agent.session.start_terminal().await;
                }
            }
            if args.resume_pending || task.is_some() {
                sleep.update_cli(true);
                let prompt = task.map(|text| expand(&home, &agent, text));
                let input = prompt.as_deref().map(|text| (text, images.as_slice()));
                let result = Box::pin(send_turn(&mut agent, input, args.json, false)).await;
                sleep.update_cli(false);
                *reported = args.json;
                if args.switch_connection {
                    agent.session.finish_switch(result.is_ok())?;
                }
                if result.is_err() && agent.session.info.status == "interrupted" {
                    return Ok(ExitCode::from(130));
                }
                result?;
            } else if args.tui
                || (!args.line && io::stdin().is_terminal() && io::stdout().is_terminal())
            {
                let restart = Box::pin(terminal::run(
                    home,
                    agent,
                    images,
                    args.initial,
                    &mut overrides,
                    sleep,
                    &cwd,
                ))
                .await?;
                if let Some(mut restart) = restart {
                    // The old screen, session lock and sleep guard are gone before the new process starts.
                    drop(_codex_reset);
                    restart.env("FRABHAND_HOME", &base);
                    if let Some(profile) = args.profile {
                        restart.arg("--profile").arg(profile);
                    }
                    #[cfg(windows)]
                    return replace_terminal(restart, base, args.tui_handoff_file);
                    #[cfg(not(windows))]
                    return replace_terminal(restart);
                }
            } else {
                eprintln!(
                    "{APP_NAME} · {} · {} · /exit to leave",
                    agent.session.info.cwd.display(),
                    agent.session.config.model
                );
                if !args.trust_project
                    && !agent.session.config.trusted
                    && !frabhand::instructions::project_files(
                        &home,
                        &agent.session.info.cwd,
                        commands::git_root(&agent.session.info.cwd)
                            .as_deref()
                            .unwrap_or(&agent.session.info.cwd),
                    )?
                    .is_empty()
                {
                    eprintln!(
                        "Project instructions are disabled. Use --trust-project to include them in a new session."
                    );
                }
                if agent.session.info.unfinished {
                    eprintln!("Unfinished turn: use /retry or enter a new message.");
                }
                let mut initial = args.initial;
                loop {
                    sleep.update_cli(false);
                    let input = match initial.take() {
                        Some(text) => text,
                        None => match read_input("› ")? {
                            Some(text) => text,
                            None => break,
                        },
                    };
                    if input.starts_with('/')
                        && input.split_whitespace().next() == Some("/prevent-sleep")
                    {
                        let arg = input["/prevent-sleep".len()..].trim();
                        sleep.update_cli(false);
                        match sleep.command(&home, arg) {
                            Ok(message) => println!("{message}"),
                            Err(error) => eprintln!("Error: {error:#}"),
                        }
                        continue;
                    }
                    if input.is_empty() {
                        continue;
                    }
                    match input.as_str() {
                        "/exit" | "/quit" => break,
                        "/skills" => {
                            show_skills(
                                &home,
                                &agent.session.info.cwd,
                                agent.session.config.trusted,
                            );
                            continue;
                        }
                        "/help" => {
                            for &(_, name, about) in terminal::layout::COMMANDS {
                                if name != "/rewind" {
                                    println!("{name}  {about}");
                                }
                            }
                            println!("/exit  leave");
                            for (name, command) in commands::available(
                                &home,
                                &agent.session.info.cwd,
                                agent.session.config.trusted,
                            ) {
                                println!("/{name}  {}", command.description);
                            }
                            continue;
                        }
                        _ => {}
                    }
                    if input.starts_with('!') || input == "/next" {
                        sleep.update_cli(true);
                    }
                    let previous = agent.session.info.id.clone();
                    match Box::pin(interactive::line_command(
                        &mut agent,
                        &input,
                        &mut overrides,
                    ))
                    .await
                    {
                        Ok(Some(response)) => {
                            if previous != agent.session.info.id && !images.is_empty() {
                                images.clear();
                                eprintln!(
                                    "Session changed. Previous images detached; attach them again to send here."
                                );
                            }
                            println!("{response}");
                            continue;
                        }
                        Err(error) => {
                            eprintln!("Error: {error:#}");
                            continue;
                        }
                        Ok(None) => (),
                    }
                    let retry = input == "/retry";
                    let input = if input.starts_with(char::is_whitespace) {
                        input
                    } else {
                        expand(&home, &agent, &input)
                    };
                    if !retry {
                        interactive::include_images(&agent.session.info.cwd, &input, &mut images);
                    }
                    let message = (!retry).then_some((input.as_str(), images.as_slice()));
                    sleep.update_cli(true);
                    match Box::pin(send_turn(&mut agent, message, false, true)).await {
                        Ok(_) => interactive::show_next(&agent).await,
                        Err(error) => eprintln!("Error: {error:#}"),
                    }
                    images.clear();
                }
                agent.session.end_terminal().await;
                agent.session.close_terminal();
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(windows))]
fn replace_terminal(mut command: std::process::Command) -> Result<ExitCode> {
    use std::os::unix::process::CommandExt;
    Err(command.exec()).context("Cannot reload frabhand; use --resume to reopen the session")
}

#[cfg(windows)]
#[derive(serde::Serialize, serde::Deserialize)]
struct ReloadSpec {
    program: PathBuf,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    home: PathBuf,
}

#[cfg(windows)]
impl ReloadSpec {
    fn from_command(command: &std::process::Command, home: PathBuf) -> Result<Self> {
        let args = command
            .get_args()
            .map(|arg| {
                arg.to_str()
                    .map(str::to_owned)
                    .context("non-UTF-8 reload argument")
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            program: PathBuf::from(command.get_program()),
            args,
            cwd: command.get_current_dir().map(Path::to_path_buf),
            home,
        })
    }

    fn into_command(self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.program);
        command.args(&self.args).env("FRABHAND_HOME", &self.home);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        command
    }
}

#[cfg(windows)]
unsafe extern "system" fn ignore_ctrl_c(ctrl_type: u32) -> i32 {
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    i32::from(matches!(ctrl_type, CTRL_C_EVENT | CTRL_BREAK_EVENT))
}

#[cfg(windows)]
fn protect_waiting_parent() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    // SAFETY: registers a process-local handler not inherited by child processes so console
    // Ctrl-C / Ctrl-Break during a reloaded child cannot prematurely kill this waiting root.
    unsafe {
        SetConsoleCtrlHandler(Some(ignore_ctrl_c), 1);
    }
}

#[cfg(windows)]
fn take_reload_spec(path: &Path) -> Option<ReloadSpec> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let _ = std::fs::write(path, b"");
    serde_json::from_slice(&bytes).ok()
}

#[cfg(windows)]
fn replace_terminal(
    mut command: std::process::Command,
    home: PathBuf,
    handoff_file: Option<PathBuf>,
) -> Result<ExitCode> {
    if let Some(path) = handoff_file {
        let spec = ReloadSpec::from_command(&command, home)?;
        std::fs::write(&path, serde_json::to_vec(&spec)?)
            .context("Cannot hand off reload to parent process")?;
        return Ok(ExitCode::SUCCESS);
    }
    protect_waiting_parent();
    let handoff = tempfile::Builder::new()
        .prefix("frabhand-reload-")
        .tempfile()?
        .into_temp_path();
    loop {
        let _ = std::fs::write(&handoff, b"");
        let exe = Path::new(command.get_program()).to_path_buf();
        if !command.get_args().any(|arg| arg == "--tui-handoff-file")
            && terminal::reload::supports_handoff_file(&exe)
        {
            command.arg("--tui-handoff-file").arg(&handoff);
        }
        let exe_dir = exe.parent().map(Path::to_owned);
        // Keep the invoking console attached until the replacement (and any chained reloads) exit.
        let status = command
            .status()
            .context("Cannot reload frabhand; use --resume to reopen the session")?;
        if let Some(dir) = exe_dir {
            sweep_old_exes(&dir);
        }
        if status.success()
            && let Some(next) = take_reload_spec(&handoff)
        {
            command = next.into_command();
            continue;
        }
        return Ok(if status.success() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
}

fn run_cargo_update(source: &Path) -> Result<bool> {
    let install = || {
        let status = std::process::Command::new("cargo")
            .args(["install", "--locked", "--force", "--path"])
            .arg(source)
            .status()
            .context("start cargo install")?;
        Ok(status.success())
    };
    #[cfg(windows)]
    if let Some(dir) =
        cargo_install_bin_dir().and_then(|p| frabhand::platform::canonicalize(&p).ok())
    {
        return windows_update::run(&dir, install);
    }
    install()
}

#[cfg(windows)]
fn cargo_install_bin_dir() -> Option<PathBuf> {
    if let Some(root) = env::var_os("CARGO_INSTALL_ROOT").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(root).join("bin"));
    }
    if let Some(home) = env::var_os("CARGO_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(home).join("bin"));
    }
    frabhand::platform::home_dir().map(|home| home.join(".cargo").join("bin"))
}

fn main() -> ExitCode {
    let args = Args::parse();
    let json = args.json && (args.print.is_some() || args.resume_pending);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let mut reported = false;
    // Keep the top-level future off the 1 MiB default Windows main-thread stack.
    match runtime.block_on(Box::pin(run(args, &mut reported))) {
        Ok(code) => code,
        Err(error) if json && !reported => {
            let (code, message) = startup_failure(&error);
            startup_error(code, message);
            eprintln!("{message}");
            ExitCode::from(2)
        }
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(all(test, windows))]
mod windows_reload_tests {
    use super::*;

    #[test]
    fn windows_reload_handoff_round_trip_and_old_exe_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        let handoff = dir.path().join("handoff.json");
        let mut cmd = std::process::Command::new(dir.path().join("frabhand.exe"));
        cmd.current_dir(&work).args([
            "--tui",
            "--resume",
            "abc123",
            "--tui-handoff",
            "false",
            "--profile",
            "work",
        ]);
        let code = replace_terminal(cmd, home.clone(), Some(handoff.clone())).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        let spec = take_reload_spec(&handoff).expect("reload spec written");
        assert_eq!(spec.program, dir.path().join("frabhand.exe"));
        assert_eq!(spec.cwd.as_deref(), Some(work.as_path()));
        assert_eq!(spec.home, home);
        assert!(spec.args.contains(&"--profile".to_owned()));
        assert!(take_reload_spec(&handoff).is_none());

        let rebuilt = spec.into_command();
        assert_eq!(rebuilt.get_current_dir(), Some(work.as_path()));
        assert_eq!(
            rebuilt
                .get_envs()
                .find(|(k, _)| *k == "FRABHAND_HOME")
                .and_then(|(_, v)| v),
            Some(home.as_os_str())
        );

        let keep_exe = dir.path().join("frabhand.exe");
        let keep_other = dir.path().join("other.exe.old");
        let retired = dir.path().join(format!(
            "frabhand-retired-{}.exe.old",
            uuid::Uuid::new_v4().simple()
        ));
        let pending = dir.path().join(format!(
            "frabhand-pending-{}.exe.old",
            uuid::Uuid::new_v4().simple()
        ));
        for file in [&keep_exe, &keep_other, &retired, &pending] {
            std::fs::write(file, b"demo").unwrap();
        }
        sweep_old_exes(dir.path());
        assert!(keep_exe.exists());
        assert!(keep_other.exists());
        assert!(!retired.exists());
        assert!(pending.exists());
    }
}
