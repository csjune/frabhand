//! Use local catalog and provider replies to distinguish saved choices, live discovery, and
//! cached reasoning capabilities across connection switches.

use axum::{Json, Router, http::StatusCode, routing::get};
use frabhand::{config, connections, models, session::Session};
use reqwest::Client;
use serde_json::{Value, json};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

fn command(path: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_frabhand"));
    command
        .current_dir(path)
        .env("FRABHAND_HOME", path.join("home"))
        .env("NO_PROXY", "127.0.0.1");
    command
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

// Older profiles store the active connection both inline and in the named profile map.
fn save_profiles(home: &Path, active: &str, profiles: Value) {
    let mut document = profiles[active]["config"].clone();
    document["active_connection"] = json!(active);
    document["connections"] = profiles;
    frabhand::session::private_dir(home).unwrap();
    frabhand::session::write_json(&home.join("config.json"), &document).unwrap();
}

fn local(base: &str) -> Value {
    json!({"provider":"openai-chat","auth":"none","api_base":base,"model":"local"})
}

#[test]
fn explicit_model_survives_restart_but_startup_overrides_do_not() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let home = root.join("home");
    config::edit_document(&home, |settings| {
        settings.insert("model".into(), json!("original"));
        settings.insert("api_base".into(), json!("http://127.0.0.1:1/v1"));
        settings.insert("auth".into(), json!("none"));
        settings.insert("custom".into(), json!(42));
        Ok(())
    })
    .unwrap();
    let run = |args: &[&str], input: &[u8]| {
        let mut child = command(root)
            .arg("--line")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        stderr.into_owned()
    };
    run(&[], b"/model chosen\n");
    assert!(run(&["--model", "temporary"], b"").contains("temporary"));
    run(
        &["--api-base", "http://127.0.0.1:2/v1"],
        b"/model other-endpoint\n",
    );
    assert!(run(&[], b"").contains("chosen"));
    assert_eq!(config::document(&home).unwrap()["custom"], 42);
}

#[test]
fn terminal_selection_preserves_legacy_profile_data() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let mut saved = local("http://127.0.0.1:1/v1");
    saved["active_connection"] = json!("first");
    saved["connections"] = json!({
        "first":{"name":"First", "config":local("http://127.0.0.1:1/v1"), "models":["local", "other"]},
        "second":{"name":"Second", "config":local("http://127.0.0.1:2/v1"), "models":["saved"]}
    });
    saved["web_theme"] = json!("light");
    frabhand::session::private_dir(&home).unwrap();
    frabhand::session::write_json(&home.join("config.json"), &saved).unwrap();
    let mut cli = command(root.path())
        .arg("--line")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    cli.stdin
        .take()
        .unwrap()
        .write_all(b"/connection\n/model other\n")
        .unwrap();
    let output = cli.wait_with_output().unwrap();
    assert!(output.status.success());
    let list = String::from_utf8(output.stdout).unwrap();
    assert!(list.contains("first\tFirst") && list.contains("second\tSecond"));
    saved["model"] = json!("other");
    saved["connections"]["first"]["config"]["model"] = json!("other");
    assert_eq!(Value::Object(config::document(&home).unwrap()), saved);
}

#[test]
fn inactive_connection_cannot_replace_the_default_even_at_the_same_endpoint() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let profile = json!({"name":"Local","config":local("http://127.0.0.1:1/v1")});
    save_profiles(home, "new", json!({"old":profile,"new":profile}));
    let old = frabhand::connections::pick(home, "old", false).unwrap();
    let mut session = Session::create(home, home.to_owned(), old.clone()).unwrap();
    let next = frabhand::models::selection(home, old, Some("session-only"), None).unwrap();
    let before = config::document(home).unwrap();
    session.switch_choice(next, true, false).unwrap();
    assert_eq!(session.config.model, "session-only");
    assert_eq!(config::document(home).unwrap(), before);
}

#[tokio::test]
async fn saved_models_follow_connection_identity_and_live_refresh_bypasses_the_list() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = hits.clone();
    let base = serve(Router::new().route(
        "/v1/models",
        get(move || async move {
            requests.fetch_add(1, Ordering::SeqCst);
            Json(json!({"data":[{"id":"from-provider"}]}))
        }),
    ))
    .await;
    let endpoint = format!("{base}/v1");
    let cid = "first";
    let other_id = "second";
    save_profiles(
        &home,
        cid,
        json!({
            "first":{"name":"First", "config":local(&endpoint), "models":["z", "local"]},
            "second":{"name":"Second", "config":local(&endpoint), "models":["other-only"]}
        }),
    );
    assert_eq!(
        connections::list(&home).unwrap(),
        [
            ("first".into(), "First".into()),
            ("second".into(), "Second".into())
        ]
    );
    let cfg = config::Config::new(
        config::settings(&home).unwrap(),
        config::Settings::default(),
        false,
    )
    .unwrap();
    let session = Session::create(&home, root.clone(), cfg).unwrap();
    let stored = std::fs::read_to_string(session.dir.join("config.json")).unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["connection_id"], cid);
    assert!(stored.get("models").is_none());
    let http = Client::builder().no_proxy().build().unwrap();
    let store = frabhand::auth::Store::new(&home, http.clone());
    let (models, pinned) = models::offered(&home, &http, &store, &session.config)
        .await
        .unwrap();
    assert!(pinned);
    assert_eq!(models, [json!({"slug":"z"}), json!({"slug":"local"})]);
    let other = connections::pick(&home, other_id, false).unwrap();
    assert_eq!(
        connections::saved_models(&home, &other).unwrap(),
        ["other-only"]
    );

    let terminal = tokio::task::spawn_blocking({
        let root = root.clone();
        move || {
            let mut cli = command(&root)
                .arg("--line")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            cli.stdin.take().unwrap().write_all(b"/model\n").unwrap();
            cli.wait_with_output().unwrap()
        }
    })
    .await
    .unwrap();
    assert!(terminal.status.success());
    assert!(
        String::from_utf8(terminal.stdout)
            .unwrap()
            .contains("z\nlocal")
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let live = models::discover(&home, &http, &store, &session.config)
        .await
        .unwrap();
    assert_eq!(live[0]["slug"], "from-provider");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    config::edit_document(&home, |doc| {
        doc.insert("api_base".into(), json!(format!("{base}/moved/v1")));
        doc.get_mut("connections").unwrap()[cid]["models"] = json!(["new-pinned"]);
        Ok(())
    })
    .unwrap();
    let current = connections::pick(&home, cid, false).unwrap();
    assert_eq!(
        connections::saved_models(&home, &current).unwrap(),
        ["new-pinned"]
    );
    let (old, pinned) = models::offered(&home, &http, &store, &session.config)
        .await
        .unwrap();
    assert!(!pinned);
    assert_eq!(old[0]["slug"], "from-provider");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn malformed_saved_lists_are_ignored_and_discovery_errors_are_sanitized() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let base = serve(Router::new().route(
        "/v1/models",
        get(|| async { (StatusCode::NOT_FOUND, "fixture-private-response") }),
    ))
    .await;
    let cid = "fixture";
    save_profiles(
        &home,
        cid,
        json!({
            "fixture":{"name":"Local", "config":local(&format!("{base}/v1")), "models":"hand-edited"}
        }),
    );
    assert!(connections::pick(&home, "missing", false).is_err());
    let http = Client::builder().no_proxy().build().unwrap();
    let store = frabhand::auth::Store::new(&home, http.clone());
    let cfg = connections::pick(&home, cid, false).unwrap();
    let error = models::offered(&home, &http, &store, &cfg)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("unsupported (HTTP 404)"));
    assert!(!error.to_string().contains("fixture-private-response"));
    let cli = tokio::task::spawn_blocking(move || command(&root).arg("models").output().unwrap())
        .await
        .unwrap();
    assert!(!cli.status.success());
    assert!(cli.stdout.is_empty());
    let stderr = String::from_utf8(cli.stderr).unwrap();
    assert_eq!(stderr.trim(), error.to_string());
    assert!(!stderr.contains("fixture-private-response"));

    let variable = format!("MISSING_MODEL_KEY_{}", uuid::Uuid::new_v4().simple());
    save_profiles(
        &home,
        "anthropic",
        json!({"anthropic":{"name":"Anthropic",
        "config":{"provider":"anthropic","auth":"api_key","api_key_env":variable}}}),
    );
    let cfg = connections::pick(&home, "anthropic", false).unwrap();
    let error = models::discover(&home, &http, &store, &cfg)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("frabhand login anthropic"));
    assert!(error.to_string().contains(&variable));
}

#[test]
fn a_gateway_profile_keeps_its_saved_list_across_provider_routes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let base = "http://127.0.0.1:1";
    let cid = "gateway";
    save_profiles(
        &home,
        cid,
        json!({"gateway":{
            "name":"Gateway", "models":["claude-test","gpt-test"],
            "config":{"provider":"openai-responses","model":"claude-test","gateway":{"api_base":format!("{base}/v1")}}
        }}),
    );
    let cfg = config::Config::new(
        config::settings(&home).unwrap(),
        config::Settings::default(),
        false,
    )
    .unwrap();
    assert_eq!(cfg.provider, config::Provider::Anthropic);
    let mut session = Session::create(&home, root, cfg).unwrap();
    let info = session.info.clone();
    let saved = connections::saved_models(&home, &session.config).unwrap();
    assert_eq!(saved, ["claude-test", "gpt-test"]);
    let next = models::selection(&home, session.config.clone(), Some("gpt-test"), None).unwrap();
    session.switch_choice(next, true, false).unwrap();
    drop(session);
    let config = config::Config::new(
        config::settings(&home).unwrap(),
        config::Settings::default(),
        false,
    )
    .unwrap();
    let switched = frabhand::session::read_config(&home, &info).unwrap();
    assert_eq!(switched.provider, config::Provider::OpenaiResponses);
    assert_eq!(switched.api_base, format!("{base}/v1"));
    assert_eq!(connections::saved_models(&home, &switched).unwrap(), saved);
    assert_eq!(switched.model, "gpt-test");
    assert_eq!(config.model, "gpt-test");
    assert_eq!(config.provider, config::Provider::OpenaiResponses);
    let saved = config::document(&home).unwrap();
    assert_eq!(saved["connections"][cid]["config"]["model"], "gpt-test");
    assert_eq!(
        saved["connections"][cid]["models"],
        json!(["claude-test", "gpt-test"])
    );
}

#[tokio::test]
async fn offered_efforts_follow_the_connection_and_fit_when_switching_models() {
    use axum::routing::post;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let endpoint = serve(Router::new().route("/v1/chat/completions", post(|| async {
        Json(json!({"choices":[{"message":{"role":"assistant","content":"Ready"},"finish_reason":"stop"}]}))
    }))).await;
    let cid = "fixture";
    save_profiles(
        &home,
        cid,
        json!({"fixture":{
            "name":"Fixture","models":["fixture-first","fixture-toggle","fixture-fixed"],
            "config":{"provider":"openai-chat","auth":"none","api_base":format!("{endpoint}/v1"),
                      "model":"fixture-first","reasoning_effort":"medium"}
        }}),
    );
    std::fs::write(
        home.join("models.json"),
        json!({"efforts":{"127.0.0.1":{
            "fixture-first":"low high max","fixture-toggle":"none high","fixture-fixed":""
        }}})
        .to_string(),
    )
    .unwrap();

    let cli_root = root.clone();
    let rejected = tokio::task::spawn_blocking(move || {
        command(&cli_root)
            .args(["--effort", "medium", "-p", "Check this"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(rejected.status.code(), Some(2));
    assert!(
        String::from_utf8(rejected.stderr)
            .unwrap()
            .contains("low, high, max")
    );
    assert!(!home.join("sessions").exists());

    let mut cfg = config::Config::new(
        config::settings(&home).unwrap(),
        config::Settings::default(),
        false,
    )
    .unwrap();
    frabhand::models::fit_effort(&home, &mut cfg);
    assert_eq!(models::efforts(&home, &cfg), ["low", "high", "max"]);
    assert_eq!(cfg.reasoning_effort.as_deref(), Some("high"));
    let fixed = models::selection(&home, cfg.clone(), Some("fixture-fixed"), None).unwrap();
    assert!(models::efforts(&home, &fixed).is_empty());
    let mut session = Session::create(&home, root, cfg).unwrap();
    let next = models::selection(&home, session.config.clone(), None, Some("max")).unwrap();
    session.switch_choice(next, false, true).unwrap();
    let saved: Value =
        serde_json::from_slice(&std::fs::read(home.join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["reasoning_effort"], "max");
    assert_eq!(
        saved["connections"][cid]["config"]["reasoning_effort"],
        "max"
    );
    let next =
        models::selection(&home, session.config.clone(), Some("fixture-toggle"), None).unwrap();
    session.switch_choice(next, true, false).unwrap();
    assert_eq!(session.config.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(models::efforts(&home, &session.config), ["none", "high"]);
    assert_eq!(session.config.model, "fixture-toggle");
}

#[tokio::test]
async fn synced_efforts_survive_a_live_model_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let http = Client::builder().no_proxy().build().unwrap();
    let app = Router::new()
        .route("/catalog", get(|| async {
            Json(json!({"fixture":{"api":"https://svc.example/v1","models":{"m":{
                "limit":{"context":1000,"output":100},"reasoning_options":[{"type":"toggle"}]
            }}}}))
        }))
        .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"m"}]})) }));
    let app = app.route(
        "/catalog-without-efforts",
        get(|| async {
            Json(
                json!({"fixture":{"api":"https://svc.example/v1","models":{"m":{
                    "limit":{"context":1000,"output":100}
                }}}}),
            )
        }),
    );
    let endpoint = serve(app).await;
    let home = temp.path();
    assert_eq!(
        frabhand::models::sync(home, &http, Some(&format!("{endpoint}/catalog")))
            .await
            .unwrap(),
        1
    );
    let settings: config::Settings = serde_json::from_value(json!({
        "provider":"openai-chat","auth":"none","api_base":"https://svc.example/v1","model":"m"
    }))
    .unwrap();
    let cfg = config::Config::new(settings, config::Settings::default(), false).unwrap();
    assert_eq!(frabhand::models::efforts(home, &cfg), ["none", "high"]);
    frabhand::models::sync(
        home,
        &http,
        Some(&format!("{endpoint}/catalog-without-efforts")),
    )
    .await
    .unwrap();
    assert_eq!(frabhand::models::efforts(home, &cfg), ["none", "high"]);
    let mut local = cfg.clone();
    local.api_base = format!("{endpoint}/v1");
    let store = frabhand::auth::Store::new(home, http.clone());
    frabhand::models::discover(home, &http, &store, &local)
        .await
        .unwrap();
    assert_eq!(frabhand::models::efforts(home, &cfg), ["none", "high"]);
    assert_eq!(
        frabhand::models::efforts(home, &local),
        ["low", "medium", "high", "xhigh", "max"]
    );
}

#[test]
fn python_model_options_do_not_bleed_across_switches_or_resume() {
    let home = tempfile::tempdir().unwrap();
    let settings = json!({
        "model":"blue", "api_base":"http://127.0.0.1:1/v1", "auth":"none",
        "reasoning_effort":"medium", "context_window":64000, "max_output_tokens":8000,
        "request_extra":{"base":true},"service_tier":"default",
        "model_options":{
            "blue":{"context_window":12000,"max_output_tokens":1024,"reasoning_effort":"low",
                "request_extra":{"special":1},"service_tier":"priority"},
            "red":{"context_window":null}
        }
    });
    let build = |overrides| {
        config::Config::new(
            serde_json::from_value(settings.clone()).unwrap(),
            overrides,
            false,
        )
        .unwrap()
    };
    let cfg = build(Default::default());
    assert_eq!(cfg.context_window, Some(12000));
    assert_eq!(cfg.max_output_tokens, Some(1024));
    assert_eq!(cfg.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(cfg.request.service_tier.as_deref(), Some("priority"));
    assert_eq!(json!(cfg.request.request_extra), json!({"special":1}));
    let saved = serde_json::to_value(&cfg).unwrap();
    let resumed = serde_json::from_value(saved).unwrap();
    let next = frabhand::models::selection(home.path(), resumed, Some("red"), None).unwrap();
    assert_eq!(next.context_window, Some(64000));
    assert_eq!(next.max_output_tokens, Some(8000));
    assert_eq!(next.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(next.request.service_tier.as_deref(), Some("default"));
    assert_eq!(json!(next.request.request_extra), json!({"base":true}));
    let forced = build(config::Settings {
        reasoning_effort: Some("high".into()),
        ..Default::default()
    });
    assert_eq!(forced.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn advanced_profile_round_trip() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let mut data = local("http://127.0.0.1:1/v1");
    data["model_options"] = json!({"local":{"context_window":70000,"reasoning_effort":"low"}});
    data[frabhand::shell::TIMEOUT_KEY] = json!(60);
    let load = |data: &Value| {
        save_profiles(
            &home,
            "advanced",
            json!({"advanced":{"name":"Local","config":data}}),
        );
        connections::pick(&home, "advanced", false)
    };
    let cfg = load(&data).unwrap();
    assert_eq!(cfg.context_window, Some(70000));
    assert_eq!(cfg.bash_timeout_s, 60);
    assert_eq!(cfg.reasoning_effort.as_deref(), Some("low"));
    for invalid in [
        json!({"context_window":0}),
        json!({"api_base":"invalid"}),
        json!({"service_tier":"bad tier"}),
    ] {
        data["model_options"]["local"] = invalid;
        assert!(load(&data).is_err());
    }
}

#[test]
fn context_windows_follow_python_for_gateway_names_and_exact_cache_hits() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config::Config::new(Default::default(), Default::default(), false).unwrap();
    let lookup = |model: &str| {
        let mut candidate = cfg.clone();
        candidate.set_model(model.to_owned());
        models::catalog_window(home.path(), &candidate)
    };
    for line in include_str!("../docs/parity/context-windows.csv")
        .lines()
        .skip(1)
    {
        let mut row = line.split(',');
        let model = row.next().unwrap();
        let expected = row.next().unwrap().parse().unwrap();
        assert_eq!(lookup(model), Some(expected), "{model}");
    }
    assert_eq!(lookup("gpt-6.999-unknown"), None);
    frabhand::session::write_json(
        &home.path().join("models.json"),
        &json!({"models":{
            "gpt-6-astra":{"context_window":12345}, "bad/gpt-6-astra":{"context_window":0}
        }}),
    )
    .unwrap();
    assert_eq!(lookup("gpt-6-astra"), Some(12345));
    assert_eq!(lookup("vendor/gpt-6-astra"), Some(272000));
    assert_eq!(lookup("bad/gpt-6-astra"), Some(272000));
}

#[test]
fn effort_alone_does_not_persist_a_startup_model_or_change_an_unrelated_profile() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    frabhand::session::private_dir(&home).unwrap();
    let path = home.join("config.json");
    frabhand::session::write_json(&path, &json!({"model":"global","auth":"none","reasoning_effort":"high",
        "active_connection":"first","connections":{"first":{"config":{}},"second":{"config":{"model":"second"}}}
    })).unwrap();
    let mut cli = command(root.path())
        .args(["--line", "--model", "temporary"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    cli.stdin
        .take()
        .unwrap()
        .write_all(b"/effort low\n/new\n/status\n/exit\n")
        .unwrap();
    let result = cli.wait_with_output().unwrap();
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("\"reasoning_effort\": \"low\""));
    let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(saved["model"], "global");
    assert_eq!(saved["reasoning_effort"], "low");
    assert_eq!(
        saved["connections"]["first"]["config"]["reasoning_effort"],
        "low"
    );
    assert_eq!(
        saved["connections"]["second"]["config"],
        json!({"model":"second"})
    );
}

#[tokio::test]
async fn models_accepts_service_address_and_explicit_key_variable_after_subcommand() {
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/v1/models",
        get(|req: axum::http::HeaderMap| async move {
            assert!(req.contains_key("authorization"));
            Json(json!({"data":[{"id":"local-choice"}]}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let child = command(root.path())
        .args([
            "models",
            "--api-base",
            &url,
            "--api-key-env",
            "LOCAL_MODELS",
        ])
        .env("LOCAL_MODELS", "local-placeholder")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let result = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("local-choice"));
    server.abort();
}

#[test]
fn model_selection_preserves_explicit_effort_without_options_and_rereads_updated_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cfg = config::Config::new(Default::default(), Default::default(), false).unwrap();
    let cfg = frabhand::models::selection(home, cfg, Some("local-start"), Some("low")).unwrap();
    for value in [10000, 20000] {
        let data = json!({"models":{"local-next":{"context_window":value}}});
        frabhand::session::write_json(&home.join("models.json"), &data).unwrap();
        let next =
            frabhand::models::selection(home, cfg.clone(), Some("local-next"), None).unwrap();
        assert_eq!(next.context_window, Some(value));
        assert_eq!(next.reasoning_effort.as_deref(), Some("low"));
    }
}

#[test]
#[ignore = "manual benchmark with the same bundled catalog before and after a change"]
fn measure_catalog_selection() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    std::fs::write(
        home.join("models.json"),
        include_bytes!("../FreeHand/src/freehand/model-metadata.json"),
    )
    .unwrap();
    let cfg = config::Config::new(Default::default(), Default::default(), false).unwrap();
    let mut samples = [0u128; 11];
    for elapsed in &mut samples {
        let start = std::time::Instant::now();
        let selected =
            frabhand::models::selection(home, cfg.clone(), Some("gpt-6-astra"), None).unwrap();
        *elapsed = start.elapsed().as_micros();
        assert!(selected.context_window.is_some());
    }
    samples.sort_unstable();
    println!("selection: {} μs", samples[5]);
}

#[test]
fn fast_is_bound_to_the_chatgpt_model_and_honors_discovery() {
    use config::{Auth, Config, Settings};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut cfg = Config::new(
        Settings {
            model: Some("gpt-6.3-astra".into()),
            auth: Some(Auth::Chatgpt),
            ..Settings::default()
        },
        Settings::default(),
        false,
    )
    .unwrap();
    assert!(models::check_fast(root, &cfg).is_ok());
    cfg.chatgpt_fast = Some(true);
    cfg = models::selection(root, cfg, None, Some("high")).unwrap();
    assert_eq!(cfg.chatgpt_fast, Some(true));
    let changed = cfg
        .with_overrides(Settings {
            auth: Some(Auth::ApiKey),
            ..Settings::default()
        })
        .unwrap();
    assert_eq!(changed.chatgpt_fast, None);
    for auth in [Auth::ApiKey, Auth::None, Auth::Auto] {
        let mut other = cfg.clone();
        other.auth = auth;
        assert!(models::check_fast(root, &other).is_err());
    }
    std::fs::write(
        root.join("models.json"),
        json!({"models":{
            "gpt-6.3-astra":{"fast":false}, "next-model":{"fast":true}
        }})
        .to_string(),
    )
    .unwrap();
    assert!(models::check_fast(root, &cfg).is_err());
    cfg.set_model("next-model".into());
    assert_eq!(cfg.chatgpt_fast, None);
    assert!(models::check_fast(root, &cfg).is_ok());
    cfg.set_model("unknown".into());
    assert!(models::check_fast(root, &cfg).is_err());
}

#[test]
fn fast_defaults_off_even_for_supported_models_and_preserves_explicit_session_choices() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let mut cfg = config::Config::new(
        config::Settings {
            auth: Some(config::Auth::Chatgpt),
            model: Some("gpt-6.3-astra".into()),
            ..Default::default()
        },
        Default::default(),
        false,
    )
    .unwrap();
    assert!(!models::fast_enabled(home, &cfg));
    assert!(models::check_fast(home, &cfg).is_ok());
    let catalog = home.join("models.json");
    std::fs::write(
        &catalog,
        json!({"models":{
            "gpt-6.3-astra":{"fast":false}, "new-model":{"fast":true}
        }})
        .to_string(),
    )
    .unwrap();
    let mut session = Session::create(home, home.into(), cfg.clone()).unwrap();
    assert!(models::check_fast(home, &session.config).is_err());
    assert!(!models::fast_enabled(home, &session.config));
    assert_eq!(session.config.responses_service_tier(true), None);
    cfg = models::selection(home, cfg, Some("new-model"), None).unwrap();
    assert!(!models::fast_enabled(home, &cfg));
    assert!(models::check_fast(home, &cfg).is_ok());
    assert_eq!(cfg.responses_service_tier(false), None);
    session.switch_config(cfg).unwrap();
    let info = session.info.clone();
    drop(session);
    let mut session = Session::open(home, info.clone()).unwrap();
    assert_eq!(session.config.responses_service_tier(true), None);
    let mut enabled = session.config.clone();
    enabled.chatgpt_fast = Some(true);
    session.switch_config(enabled).unwrap();
    drop(session);
    let mut session = Session::open(home, info.clone()).unwrap();
    assert_eq!(
        session.config.responses_service_tier(true),
        Some("priority")
    );
    let mut disabled = session.config.clone();
    disabled.chatgpt_fast = Some(false);
    session.switch_config(disabled).unwrap();
    drop(session);
    let session = Session::open(home, info).unwrap();
    assert!(!models::fast_enabled(home, &session.config));
    assert_eq!(session.config.responses_service_tier(true), None);
}

#[test]
fn fast_line_commands_and_flag_do_not_call_the_provider_or_change_defaults() {
    let temp = tempfile::tempdir().unwrap();
    let run = |extra: &[&str], lines: &str| {
        let mut child = command(temp.path())
            .args(["--line", "--auth", "chatgpt", "--model", "gpt-6.3-astra"])
            .args(extra)
            .env_remove("OPENAI_API_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(lines.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        text.lines()
            .filter_map(|line| line.split_once("Fast: ").map(|(_, s)| s.to_owned()))
            .collect::<Vec<_>>()
    };
    let on = "on · increased usage";
    assert_eq!(
        run(
            &[],
            "/fast status\n/fast\n/fast on\n/fast off\n/fast status\n/quit\n"
        ),
        ["off", on, on, "off", "off"]
    );
    assert_eq!(
        run(&["--fast"], "/fast status\n/fast\n/quit\n"),
        [on, "off"]
    );
    assert_eq!(run(&[], "/fast status\n/quit\n"), ["off"]);
}

#[test]
fn persistent_effort_is_api_key_only_even_with_stale_plan_capabilities() {
    use config::{Auth, Config, Settings};
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let mut cfg = Config::new(
        Settings {
            model: Some("gpt-6.3-astra".into()),
            auth: Some(Auth::Chatgpt),
            ..Settings::default()
        },
        Settings::default(),
        false,
    )
    .unwrap();
    let catalog =
        json!({"models":{"gpt-6.3-astra":{"persistent":true},"next-model":{"persistent":true}}});
    std::fs::write(home.join("models.json"), catalog.to_string()).unwrap();
    let marker = json!({"active":"test","accounts":{"test":{"plan_usage":true,"refresh_token":""}},
        "api_keys":{"OPENAI_API_KEY":"placeholder","TEST_NAMED_EFFORT":"placeholder"}});
    std::fs::write(home.join("auth.json"), marker.to_string()).unwrap();
    for auth in [Auth::Chatgpt, Auth::Auto, Auth::None] {
        cfg.auth = auth;
        assert!(!models::efforts(home, &cfg).contains(&"persistent"));
        assert!(models::selection(home, cfg.clone(), None, Some("persistent")).is_err());
        assert!(
            models::selection(home, cfg.clone(), Some("next-model"), Some("persistent")).is_err()
        );
        cfg.reasoning_effort = Some("persistent".into());
        models::fit_effort(home, &mut cfg);
        assert_ne!(cfg.reasoning_effort.as_deref(), Some("persistent"));
    }
    cfg.auth = Auth::ApiKey;
    cfg.api_key_env = "UNSET_TEST_PERSISTENT_KEY".into();
    assert!(models::check_effort(home, &cfg, "persistent").is_err());
    cfg.api_key_env = "TEST_NAMED_EFFORT".into();
    for auth in [Auth::ApiKey, Auth::Auto] {
        cfg.auth = auth;
        assert_eq!(models::efforts(home, &cfg).last(), Some(&"persistent"));
        cfg = models::selection(home, cfg, None, Some("persistent")).unwrap();
        models::fit_effort(home, &mut cfg);
        assert_eq!(cfg.reasoning_effort.as_deref(), Some("persistent"));
    }
    for model in ["gpt-6.2-astra", "unknown"] {
        let other = models::selection(home, cfg.clone(), Some(model), None).unwrap();
        assert_ne!(other.reasoning_effort.as_deref(), Some("persistent"));
        assert!(models::check_effort(home, &other, "persistent").is_err());
    }
}

#[test]
fn reopening_a_plan_session_ignores_the_old_alias_without_touching_saved_settings() {
    use config::{Auth, Config, Settings};
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    for auth in [Auth::Chatgpt, Auth::ApiKey] {
        let cfg = Config::new(
            Settings {
                auth: Some(auth),
                model: Some("gpt-6.3-astra".into()),
                reasoning_effort: Some("persistent".into()),
                ..Settings::default()
            },
            Settings::default(),
            false,
        )
        .unwrap();
        let s = Session::create(home, home.into(), cfg).unwrap();
        let path = s.dir.join("config.json");
        let before = std::fs::read(&path).unwrap();
        let info = s.info.clone();
        drop(s);
        let resumed = Session::open(home, info).unwrap();
        assert_eq!(resumed.config.auth, auth);
        assert_eq!(
            resumed.config.reasoning_effort.as_deref() == Some("persistent"),
            auth == Auth::ApiKey
        );
        assert_eq!(std::fs::read(path).unwrap(), before);
    }
}

#[tokio::test]
async fn background_catalog_prefers_maker_then_plurality_and_keeps_long_rates() {
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = hits.clone();
    let url = serve(Router::new().route("/prices", get(move || {
        requests.fetch_add(1, Ordering::Relaxed);
        async { Json(json!({
            "maker":{"models":{
                "fresh":{"canonical_model_id":"maker/fresh","cost":{"input":2,"output":4,"tiers":[
                    {"tier":{"type":"context","size":5000},"input":8,"output":16}] }},
                "popular":{"cost":{"input":4,"output":8}}}},
            "shop":{"models":{"fresh":{"cost":{"input":7,"output":8}},"popular":{"cost":{"input":4,"output":8}}}},
            "vendor":{"models":{"vendor/fresh":{"cost":{"input":7,"output":8}},
                "popular":{"cost":{"input":5,"output":10}}}}
        })) }
    }))).await;
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    std::fs::write(
        home.join("config.json"),
        json!({"model_catalog_url":format!("{url}/prices")}).to_string(),
    )
    .unwrap();
    for _ in 0..3 {
        models::sync_later(home, Client::new());
    }
    let cache = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Ok(bytes) = std::fs::read(home.join("models.json")) {
                let v: Value = serde_json::from_slice(&bytes).unwrap();
                if v["catalog_synced"].is_number() {
                    break v;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 1);
    let rate = &cache["models"]["fresh"]["pricing"];
    assert_eq!(rate["input"], 2e-6);
    assert_eq!(rate["long"]["output"], 16e-6);
    assert_eq!(rate["long_above"], 5000);
    assert_eq!(cache["models"]["popular"]["pricing"]["input"], 4e-6);
}
