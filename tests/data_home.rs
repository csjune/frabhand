use std::{fs, path::Path, process::Command};
fn cli(root: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_frabhand"));
    c.current_dir(root)
        .env_remove("FRABHAND_HOME")
        .env_remove("CRABHAND_HOME")
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("FREEHAND_HOME", root.join("legacy"));
    c
}

#[test]
fn home_uses_existing_sessions_without_moving_or_merging_directories() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let legacy = path.join(".crabhand");
    let current = path.join(".frabhand");
    let check = |cmd: &mut Command, expected: &Path| {
        let out = cmd.arg("profiles").output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).lines().next().unwrap(),
            format!("Home: {}", expected.display())
        );
    };
    fs::create_dir(&legacy).unwrap();
    check(&mut cli(path), &legacy);
    assert!(!current.exists());
    fs::create_dir(&current).unwrap();
    check(&mut cli(path), &current);
    let mut cmd = cli(path);
    check(cmd.env("CRABHAND_HOME", &legacy), &legacy);
    check(
        cli(path)
            .env("CRABHAND_HOME", &legacy)
            .env("FRABHAND_HOME", &current),
        &current,
    );
}

#[test]
fn independent_by_default_and_explicit_non_destructive_import() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let from = path.join("legacy");
    fs::create_dir_all(from.join("rust-sessions/example")).unwrap();
    fs::write(from.join("rust-sessions/example/title"), "first").unwrap();
    fs::write(from.join("config.json"), "{}").unwrap();
    let out = cli(path).arg("profiles").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains(".frabhand"));
    assert!(!path.join(".frabhand").exists());
    let run = |name| {
        cli(path)
            .args(["--profile", name, "migrate", "--from", "legacy"])
            .output()
            .unwrap()
    };
    assert!(!run("../escape").status.success());
    assert!(run("work").status.success());
    let dest = path.join(".frabhand/profiles/work");
    assert_eq!(
        fs::read_to_string(dest.join("sessions/example/title")).unwrap(),
        "first"
    );
    assert!(!dest.join("config.json").exists());
    assert!(!run("work").status.success());
    let out = cli(path)
        .args([
            "--profile",
            "home",
            "migrate",
            "--from",
            "legacy",
            "--include-settings",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(path.join(".frabhand/profiles/home/config.json").is_file());
    assert!(from.join("rust-sessions/example/title").is_file());
}

#[cfg(unix)]
#[test]
fn failed_migration_does_not_publish_a_partial_home() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    fs::create_dir_all(path.join("legacy/rust-sessions")).unwrap();
    std::os::unix::fs::symlink(path, path.join("legacy/rust-sessions/redirect")).unwrap();
    assert!(
        !cli(path)
            .args(["migrate", "--from", "legacy"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!path.join(".frabhand").exists());
}

#[test]
fn storage_counts_files_once_and_does_not_descend_into_profiles() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let home = path.join(".frabhand");
    for file in [
        "sessions/a/outputs/1.txt",
        "sessions/b/images/new",
        "sessions/b/image-blobs/1",
        "sessions/a/trace.jsonl",
        "sessions/a/session.json",
        "snapshots/commit",
        "trash/old",
        "profiles/unused/file",
    ] {
        let dest = home.join(file);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(dest, "abc").unwrap();
    }
    let out = cli(path).arg("storage").output().unwrap();
    assert!(out.status.success());
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["total"], 21);
    assert_eq!(report["images"], 6);
    assert_eq!(report["outputs"], 3);
    assert_eq!(report["sessions"], 3);
    assert!(
        cli(path)
            .args(["gc", "--dry-run", "--older-than", "30d"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !cli(path)
            .args(["gc", "--older-than", "bad"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn settings_export_only_copies_portable_scalars() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let home = path.join(".frabhand");
    fs::create_dir(&home).unwrap();
    fs::write(
        home.join("config.json"),
        serde_json::json!({"model":"test", "max_cost_usd":0.5,
        "api_base":"localhost", "gateway":{},"request_extra":{},"shell_environment_policy":{},
        "hook":true,"future_setting":123, "stream":{"not":"bool"}})
        .to_string(),
    )
    .unwrap();
    let out = cli(path).arg("export-settings").output().unwrap();
    assert!(out.status.success());
    let settings: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        settings,
        serde_json::json!({"model":"test","max_cost_usd":0.5})
    );
}

#[test]
fn search_is_scoped_and_output_requires_opt_in() {
    use frabhand::{config::Config, session::Session};
    use serde_json::{Value, json};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().canonicalize().unwrap();
    let home = path.join(".frabhand");
    for folder in [path.clone(), path.join("other")] {
        let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
        let mut s = Session::create(&home, folder, cfg).unwrap();
        s.items = vec![
            json!({"role":"user","content":"대화 Test"}),
            json!({"role":"assistant","content":"answer"}),
        ];
        s.save().unwrap();
        fs::create_dir(s.dir.join("outputs")).unwrap();
        fs::write(s.dir.join("outputs/1-1.txt"), "command-line-only").unwrap();
    }
    let search = |opts: &[&str]| {
        let out = cli(&path)
            .args(["sessions", "search"])
            .args(opts)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(!String::from_utf8_lossy(&out.stdout).contains("command-line-only"));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["matches"]
            .as_array()
            .unwrap()
            .clone()
    };
    assert_eq!(search(&["대화 test"]).len(), 1);
    assert_eq!(search(&["ANSWER", "--all"]).len(), 2);
    assert_eq!(search(&["answer", "--all", "--limit", "1"]).len(), 1);
    assert!(search(&["command-line-only"]).is_empty());
    assert_eq!(
        search(&["command-line-only", "--outputs"])[0]["source"],
        "output"
    );
}

#[test]
fn ui_language_belongs_to_the_active_profile_only() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let set = |language| {
        cli(path)
            .args(["--profile", "work", "language", language])
            .output()
            .unwrap()
    };
    assert!(set("ko").status.success());
    assert!(!set("unknown").status.success());
    let work = cli(path)
        .args(["--profile", "work", "export-settings"])
        .output()
        .unwrap();
    let prefs: serde_json::Value = serde_json::from_slice(&work.stdout).unwrap();
    assert_eq!(prefs["language"], "ko");
    assert!(!path.join(".frabhand/config.json").exists());
}

#[test]
fn imported_transcript_binding_is_local_even_after_trash_recovery() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().canonicalize().unwrap();
    let legacy = path.join("legacy");
    let original = legacy.join("rust-sessions/one/transcript.json");
    let copied = path.join(".frabhand/sessions/one/transcript.json");
    for folder in ["rust-sessions", "rust-trash"] {
        let dir = legacy.join(folder).join("one");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("prompt.md"), original.to_string_lossy().as_bytes()).unwrap();
        fs::write(
            dir.join("connection-change.json"),
            serde_json::json!({"prompt":original}).to_string(),
        )
        .unwrap();
    }
    assert!(
        cli(&path)
            .arg("migrate")
            .arg("--from")
            .arg(&legacy)
            .output()
            .unwrap()
            .status
            .success()
    );
    for folder in ["sessions", "trash"] {
        let old = legacy.join(format!("rust-{folder}/one/prompt.md"));
        assert_eq!(fs::read_to_string(old).unwrap(), original.to_string_lossy());
        let dir = path.join(".frabhand").join(folder).join("one");
        assert_eq!(
            fs::read_to_string(dir.join("prompt.md")).unwrap(),
            copied.to_string_lossy()
        );
        let data: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("connection-change.json")).unwrap()).unwrap();
        assert_eq!(data["prompt"], serde_json::json!(copied));
    }
}
