//! Test the outgoing wire body without contacting a provider. This catches differences in
//! reasoning settings and tool-call formatting that a shared request type could otherwise hide.

use frabhand::{
    config::{Config, Provider, Settings},
    provider,
};
use serde_json::{Value, json};

const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

fn config(provider: Provider, api_base: &str, model: &str, effort: Option<&str>) -> Config {
    let settings = Settings {
        provider: Some(provider),
        api_base: Some(api_base.into()),
        model: Some(model.into()),
        ..Settings::default()
    };
    let mut config = Config::new(settings, Settings::default(), false).unwrap();
    config.reasoning_effort = effort.map(str::to_owned);
    config
}

fn body(config: &Config, items: &[Value]) -> Value {
    provider::request(
        config,
        items,
        "Test instructions",
        "00000000000040008000000000000001",
        false,
    )
}

#[test]
fn stale_plan_effort_never_emits_disabled_or_a_hosted_clock() {
    let mut cfg = config(
        Provider::OpenaiResponses,
        "https://api.openai.com/v1",
        "gpt-6.3-astra",
        Some("persistent"),
    );
    cfg.auth = frabhand::config::Auth::Chatgpt;
    cfg.request.reasoning_summary = Some("auto".into());
    let request = provider::request(&cfg, &[], "Test instructions", "session", true);
    assert_eq!(
        request["reasoning"],
        json!({"effort":"medium", "summary":"auto"})
    );
    assert!(
        !request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["type"] == "clock")
    );
    assert_eq!(cfg.reasoning_effort.as_deref(), Some("persistent"));
    cfg.reasoning_effort = Some("max".into());
    let request = provider::request(&cfg, &[], "Test instructions", "session", true);
    assert_eq!(request["reasoning"]["effort"], "max");
}

#[test]
fn fast_is_a_plan_only_override_independent_of_effort_and_manual_tiers() {
    let mut cfg = config(
        Provider::OpenaiResponses,
        "https://api.openai.com/v1",
        "gpt-6.3-astra",
        Some("high"),
    );
    let request = |cfg: &Config, plan| provider::request(cfg, &[], "", "s", plan);
    assert!(request(&cfg, true).get("service_tier").is_none());
    assert!(request(&cfg, false).get("service_tier").is_none());
    cfg.request.service_tier = Some("priority".into());
    assert_eq!(request(&cfg, true)["service_tier"], "priority");
    cfg.request.service_tier = Some("default".into());
    assert_eq!(request(&cfg, true)["service_tier"], "default");
    cfg.request.service_tier = None;
    cfg.chatgpt_fast = Some(true);
    let fast = request(&cfg, true);
    assert_eq!(fast["service_tier"], "priority");
    assert_eq!(fast["reasoning"]["effort"], "high");
    assert!(request(&cfg, false).get("service_tier").is_none());
    cfg.reasoning_effort = Some("max".into());
    assert_eq!(request(&cfg, true)["reasoning"]["effort"], "max");
    cfg.request.service_tier = Some("default".into());
    assert_eq!(request(&cfg, true)["service_tier"], "priority");
    assert_eq!(request(&cfg, false)["service_tier"], "default");
    cfg.chatgpt_fast = Some(false);
    assert_eq!(request(&cfg, true)["service_tier"], "default");
    cfg.request.service_tier = Some("priority".into());
    assert!(request(&cfg, true).get("service_tier").is_none());
    assert_eq!(request(&cfg, false)["service_tier"], "priority");
}

#[test]
fn effort_rejection_identifies_the_field_without_echoing_provider_text() {
    let error = provider::ApiError {
        status: 400,
        body: json!({"error": {"code":null, "type":"invalid_request_error",
            "param":"reasoning.effort", "message":"do not log server text"}}),
        retry_after: None,
    };
    assert_eq!(error.code(), Some("invalid_request_error"));
    let message = error.to_string();
    assert!(message.contains("reasoning.effort"));
    assert!(!message.contains("do not log"));
}

#[test]
fn wire_requests_preserve_the_selected_effort_for_each_provider() {
    for effort in EFFORTS {
        for model in ["gpt-5.6-sol", "gpt-6-astra", "gw-gpt-6-astra"] {
            let cfg = config(
                Provider::OpenaiResponses,
                "https://api.openai.com/v1",
                model,
                Some(effort),
            );
            assert_eq!(body(&cfg, &[])["reasoning"]["effort"], effort, "{model}");
        }
        for model in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-fable-5-2",
            "gw-claude-opus-5-5",
        ] {
            let cfg = config(
                Provider::Anthropic,
                "https://api.anthropic.com",
                model,
                Some(effort),
            );
            assert_eq!(
                body(&cfg, &[])["output_config"]["effort"],
                effort,
                "{model}"
            );
        }
        for (base, model) in [
            ("https://openrouter.ai/api/v1", "anthropic/claude-opus-5-5"),
            ("https://api.deepseek.com/v1", "deepseek-v4-pro"),
            ("https://api.moonshot.ai/v1", "kimi-k3.1-pro"),
            ("https://api.z.ai/api/paas/v4", "glm-5.3"),
            (
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "qwen3.8-max",
            ),
            ("https://api.mistral.ai/v1", "mistral-large-4"),
            ("https://api.mistral.ai/v1", "mistral-medium-3"),
            ("https://api.groq.com/openai/v1", "gpt-oss-120b"),
            (
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "gemini-4-carbon",
            ),
            (
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "gemini-4-neon",
            ),
            ("https://gateway.invalid/v1", "gpt-6-astra"),
            ("https://gateway.invalid/v1", "gemini-3-pro"),
        ] {
            let cfg = config(Provider::OpenaiChat, base, model, Some(effort));
            let request = body(&cfg, &[]);
            let actual = if base.contains("openrouter.ai") {
                &request["reasoning"]["effort"]
            } else {
                &request["reasoning_effort"]
            };
            assert_eq!(actual, effort, "{model} at {base}");
        }
    }
}

#[test]
fn minimax_uses_effort_only_on_supported_hosts_and_levels() {
    for model in ["MiniMax-M4", "MiniMax-M3.1-Flash"] {
        for host in ["api.minimax.io", "api.minimax.cn", "api.minimaxi.com"] {
            for effort in EFFORTS
                .into_iter()
                .map(Some)
                .chain([Some("off"), Some("none"), None])
            {
                let cfg = config(
                    Provider::OpenaiChat,
                    &format!("https://{host}/v1"),
                    model,
                    effort,
                );
                let request = body(&cfg, &[]);
                assert_eq!(
                    request["reasoning_effort"].as_str(),
                    effort.filter(|e| EFFORTS.contains(e)),
                    "{model} at {host}",
                );
                assert!(request.get("thinking").is_none());
            }
        }
    }
    let mut cfg = config(
        Provider::OpenaiChat,
        "https://api.minimax.io/v1",
        "MiniMax-M4",
        Some("xhigh"),
    );
    cfg.request
        .request_extra
        .insert("reasoning_effort".into(), json!("low"));
    assert_eq!(body(&cfg, &[])["reasoning_effort"], "low");
    cfg.set_model("minimax/minimax-m4".into());
    cfg.request.request_extra.clear();
    cfg.api_base = "https://openrouter.ai/api/v1".into();
    assert_eq!(body(&cfg, &[])["reasoning"], json!({"effort":"xhigh"}));
    cfg.api_base = "https://proxy.example/v1".into();
    assert!(body(&cfg, &[]).get("reasoning_effort").is_none());
}

#[test]
fn hosted_deepseek_uses_the_hosts_reasoning_protocol() {
    let model = "deepseek-v4-1-flash-1017";
    for effort in ["none", "off", "low", "high", "max"] {
        let mut cfg = config(
            Provider::OpenaiChat,
            "https://api.mistral.ai/v1",
            model,
            Some(effort),
        );
        let request = body(&cfg, &[]);
        assert!(request.get("thinking").is_none());
        assert_eq!(
            request["reasoning_effort"],
            if effort == "off" { "none" } else { effort }
        );
        cfg.request
            .request_extra
            .insert("reasoning_effort".into(), json!("high"));
        assert_eq!(body(&cfg, &[])["reasoning_effort"], "high");
    }
    for effort in ["none", "low", "high"] {
        for base in ["https://api.deepseek.com/v1", "https://gateway.example/v1"] {
            let cfg = config(Provider::OpenaiChat, base, model, Some(effort));
            let request = body(&cfg, &[]);
            let disabled = effort == "none";
            assert_eq!(
                request["thinking"]["type"],
                if disabled { "disabled" } else { "enabled" }
            );
            assert_eq!(
                request["reasoning_effort"].as_str(),
                (!disabled).then_some(effort)
            );
        }
        let cfg = config(
            Provider::OpenaiChat,
            "https://openrouter.ai/api/v1",
            model,
            Some(effort),
        );
        let request = body(&cfg, &[]);
        assert_eq!(request["reasoning"]["effort"], effort);
        assert!(request.get("thinking").is_none() && request.get("reasoning_effort").is_none());
    }
}

#[test]
fn interleaved_reasoning_survives_through_a_generic_gateway_for_new_model_generations() {
    let turns =
        [json!({"role":"assistant","content": "Answer", "reasoning_content": "Prior reasoning"})];
    for model in [
        "deepseek-v5-pro",
        "kimi-k4",
        "glm-6",
        "qwen5-max",
        "minimax-m4",
    ] {
        let cfg = config(
            Provider::OpenaiChat,
            "https://proxy.example/v1",
            model,
            Some("high"),
        );
        assert_eq!(
            body(&cfg, &turns)["messages"][1]["reasoning_content"],
            "Prior reasoning",
            "{model}"
        );
    }
    let cfg = config(
        Provider::OpenaiChat,
        "https://proxy.example/v1",
        "ordinary-chat",
        Some("high"),
    );
    assert!(
        body(&cfg, &turns)["messages"][1]
            .get("reasoning_content")
            .is_none()
    );
}

#[test]
fn mistral_uses_matching_tool_ids_and_bridges_tool_to_user_turns() {
    let long = "call_very_long_responses_id|with|pipes_123456";
    let turns = [
        json!({"role":"user","content":"hi"}),
        json!({"role":"assistant","content":"","tool_calls":[{"id":long,"type":"function",
            "function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}]}),
        json!({"role":"tool","tool_call_id":long,"content":"ok"}),
        json!({"role":"user","content":"next"}),
    ];
    let cfg = config(
        Provider::OpenaiChat,
        "https://api.mistral.ai/v1",
        "mistral-large-4",
        Some("high"),
    );
    let request = body(&cfg, &turns);
    let messages = request["messages"].as_array().unwrap();
    let id = messages[2]["tool_calls"][0]["id"].as_str().unwrap();
    assert_eq!(id.len(), 9);
    assert!(id.bytes().all(|b| b.is_ascii_alphanumeric()));
    assert_eq!(messages[3]["tool_call_id"], id);
    assert_eq!(messages[4], json!({"role":"assistant","content":"Done."}));
    assert_eq!(messages[5]["role"], "user");
}

#[test]
fn implicit_keys_are_scoped_to_provider_origins_including_address_overrides() {
    for (provider, own, key) in [
        (
            Provider::Anthropic,
            "https://api.anthropic.com/",
            "ANTHROPIC_API_KEY",
        ),
        (
            Provider::OpenaiResponses,
            "https://api.openai.com/v1/",
            "OPENAI_API_KEY",
        ),
        (Provider::OpenaiChat, "https://api.openai.com/v1/", ""),
    ] {
        let cfg = config(provider, own, "local", None);
        assert_eq!(cfg.api_key_env, key);
        let gateway = "https://gateway.example/v1";
        let target = Settings {
            api_base: Some(gateway.into()),
            ..Settings::default()
        };
        assert!(
            cfg.with_overrides(target.clone())
                .unwrap()
                .api_key_env
                .is_empty()
        );
        assert!(
            config(provider, gateway, "local", None)
                .api_key_env
                .is_empty()
        );
        let explicit = Settings {
            api_key_env: Some("OTHER_KEY".into()),
            ..target
        };
        assert_eq!(
            cfg.with_overrides(explicit).unwrap().api_key_env,
            "OTHER_KEY"
        );
    }
}

#[test]
fn responses_skips_unmatched_outputs_after_a_transcript_edit() {
    let cfg = config(
        Provider::OpenaiResponses,
        "https://example.org/v1",
        "local",
        None,
    );
    let call =
        |id: &str| json!({"type":"function_call","call_id":id,"name":"bash","arguments":"{}"});
    let output = |id: &str| json!({"type":"function_call_output","call_id":id,"output":id});
    let reasoning = json!({"type":"reasoning","encrypted_content":"mock"});
    let user = json!({"role":"user","content":"continue"});
    let mut items = vec![
        output("deleted"),
        output("early"),
        call("early"),
        reasoning.clone(),
        call("parallel"),
        output("parallel"),
        output("early"),
        output("parallel"),
        user.clone(),
    ];
    let expected = json!([
        call("early"),
        reasoning,
        call("parallel"),
        output("parallel"),
        output("early"),
        user
    ]);
    // An edit during a tool run goes straight to the next request. Resuming repairs history first.
    assert_eq!(body(&cfg, &items)["input"], expected);
    provider::repair(cfg.provider, &mut items);
    assert_eq!(body(&cfg, &items)["input"], expected);
    assert_eq!(items[0], output("deleted"));
}

#[test]
fn chat_normalizes_edited_content_without_mutating_the_transcript() {
    let cfg = config(
        Provider::OpenaiChat,
        "https://example.org/v1",
        "local",
        None,
    );
    let user = json!({"role":"user","content":[
        {"type":"input_text","text":"hello","cache_control":{"type":"ephemeral"}},
        {"type":"input_image","image_url":{"image_url":"https://example.org/i","detail":"low"}},
        {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}},
        {"type":"image_url"}, {"type":"output_text","text":"done"}
    ]});
    let sent = body(&cfg, std::slice::from_ref(&user));
    let parts = &sent["messages"][1]["content"];
    assert_eq!(
        parts[0],
        json!({"type":"text","text":"hello","cache_control":{"type":"ephemeral"}})
    );
    assert_eq!(
        parts[1]["image_url"],
        json!({"url":"https://example.org/i","detail":"low"})
    );
    assert_eq!(parts[2]["image_url"]["url"], "data:image/png;base64,AA==");
    assert_eq!(parts[3]["type"], "text");
    assert_eq!(parts[4]["type"], "text");
    assert_eq!(user["content"][0]["type"], "input_text");
}

#[test]
fn aimlapi_preset_configures_chat_and_its_own_key() {
    use frabhand::{config::Provider, services};
    assert!(services::names().any(|name| name == "aimlapi"));
    let preset = services::get("aimlapi")
        .unwrap()
        .settings(None, None, None)
        .unwrap();
    assert_eq!(preset.provider, Some(Provider::OpenaiChat));
    assert_eq!(
        preset.api_base.as_deref(),
        Some("https://api.aimlapi.com/v1")
    );
    assert_eq!(preset.api_key_env.as_deref(), Some("AIMLAPI_API_KEY"));
    assert_eq!(preset.model.as_deref(), Some("anthropic/claude-opus-5.5"));
}

#[test]
fn shell_contract_matches_the_platform_for_all_providers() {
    for provider in [
        Provider::OpenaiResponses,
        Provider::OpenaiChat,
        Provider::Anthropic,
        Provider::Copilot,
    ] {
        let (base, model, _) = provider.defaults();
        let cfg = config(provider, base, model, None);
        let request = body(&cfg, &[]);
        let tool = &request["tools"][0];
        let tool = tool.get("function").unwrap_or(tool);
        let description = tool["description"].as_str().unwrap();
        if cfg!(windows) {
            assert_eq!(tool["name"], "powershell");
            assert!(description.contains("PowerShell 7"));
            assert!(!description.contains("bash") && !description.contains("nohup"));
        } else {
            assert_eq!(tool["name"], "bash");
            assert!(description.contains("bash -lc"));
        }
        let schema = tool.get("parameters").unwrap_or(&tool["input_schema"]);
        assert_eq!(schema["required"], json!(["command", "description"]));
    }
}
