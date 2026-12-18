//! Drive the SDK bridge with a fake subprocess so history and tool ownership can be
//! checked without signing in to Copilot or contacting its backend.

#![cfg(unix)]
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

#[test]
fn sdk_adapter_preserves_editable_history_and_leaves_tools_to_rust() {
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().canonicalize().unwrap();
    let adapter = root.join("mock-sdk");
    fs::write(&adapter, r#"#!/bin/bash
set -eu
[[ $* == '-I -u -m freehand.copilot_bridge' ]]
[[ -z ${COPILOT_PROVIDER_TYPE+x} && -z ${COPILOT_API_URL+x} ]]
read -r input
if [[ $input == *'"operation":"models"'* ]]; then
  echo '{"result":{"models":[{"slug":"offline-model"}]}}'
elif [[ $input == *'"operation":"login"'* ]]; then
  [[ $input == *'"allow_plaintext":true'* ]]
  echo '{"result":{"authenticated":true,"login":"example"}}'
elif [[ $input == *'"operation":"call"'* ]]; then
  [[ $input == *'"tools":[{"description":'* ]]
  if [[ $input == *'"role":"tool"'* ]]; then
    [[ $input == *'rust-output'* ]]
    [[ $input == *'context 150,'*' / 180,000 tokens | total in 30 '* ]]
    echo '{"result":{"_provider_context_window":200000,"usage":{"input_tokens":12,
      "output_tokens":1},"status":"completed","output":{"role":"assistant","content":"offline reply"}}}' | tr -d '\n'
    echo
  else
    printf '%s' '{"result":{"_provider_context_window":180000,"_provider_context_tokens":150000,'
    printf '%s' '"usage":{"input_tokens":30},"status":"completed","output":{"role":"assistant","content":"",'
    printf '%s' '"tool_calls":[{"id":"t1","type":"function","function":{"name":"bash",'
    echo '"arguments":"{\"command\":\"echo rust-output\"}"}}]}}}'
  fi
else
  exit 10
fi
"#).unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    let cmd = |root: &Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_frabhand"));
        cmd.current_dir(root)
            .env("FRABHAND_HOME", root.join("home"))
            .env("FREEHAND_COPILOT_PYTHON", &adapter)
            .env("COPILOT_PROVIDER_TYPE", "ignored")
            .env("COPILOT_API_URL", "https://example.test");
        cmd
    };
    let out = cmd(root).args(["login", "copilot"]).output().unwrap();
    assert!(!out.status.success());
    assert!(!root.join("home/copilot-status.json").exists());
    let out = cmd(root)
        .args(["login", "copilot", "--allow-plaintext", "--default"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = cmd(root).arg("models").output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"offline-model\n");
    let out = cmd(root).args(["-p", "reply"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"offline reply\n");
    let home = root.join("home");
    let info = frabhand::session::find(&home, root, None).unwrap();
    let mut resumed = frabhand::session::Session::open(&home, info).unwrap();
    assert_eq!(resumed.info.usage.input_tokens, 42);
    assert_eq!(resumed.context_window(), Some(200000));
    assert_ne!(resumed.config.context_window, Some(200000));
    resumed.config.context_window = Some(100000);
    assert_eq!(resumed.context_window(), Some(100000));
    resumed.config.context_window = None;
    resumed.config.model = "another".into();
    assert_eq!(resumed.context_window(), None);
    drop(resumed);
    let out = cmd(root)
        .args(["--api-base", "https://example.test", "-p", "no"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires the official SDK"));
}
