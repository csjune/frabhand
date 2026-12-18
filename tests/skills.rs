//! Make personal and project sources compete in a temporary workspace to test precedence and
//! ensure that project trust controls which files can influence a command.

use std::{fs, path::Path, process::Command};

fn write(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn skill_and_command_precedence_obey_project_trust() {
    use frabhand::commands::{expand, skills};
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let home = cwd.join("home");
    write(
        &home,
        "skills/docs/SKILL.md",
        "---\nname: docs\ndescription: 'Personal notes'\n---\nDo it.",
    );
    write(
        &cwd,
        ".agents/skills/docs/SKILL.md",
        "---\nname: docs\ndescription: Agent source\n---\nDo it.",
    );
    write(
        &cwd,
        ".freehand/skills/docs/SKILL.md",
        "---\nname: docs\ndescription: >-\n  Project\n  docs\ndisable-model-invocation: yes\n---\nDo it.",
    );
    write(&home, "commands/notes.md", "Write personal notes.\n");
    write(
        &cwd,
        ".freehand/commands/notes.md",
        "---\ndescription: For this project\n---\nWrite notes about $ARGUMENTS.\n",
    );
    write(
        &cwd,
        ".freehand/commands/retry.md",
        "Do not shadow a control command.",
    );
    let untrusted = skills(&home, &cwd, false);
    let trusted = skills(&home, &cwd, true);
    assert_eq!(untrusted[0].description, "Personal notes");
    assert!(untrusted[0].model_invocation);
    assert_eq!(trusted[0].description, "Project docs");
    assert!(!trusted[0].model_invocation);
    assert_eq!(
        expand(&home, &cwd, false, "/notes topic").unwrap(),
        "Write personal notes.\n\ntopic"
    );
    assert_eq!(
        expand(&home, &cwd, true, "/NOTES topic").unwrap(),
        "Write notes about topic."
    );
    let skill = expand(&home, &cwd, true, "/docs topic").unwrap();
    assert!(skill.contains(&trusted[0].path.display().to_string()));
    assert!(skill.ends_with("\n\ntopic"));
    assert!(expand(&home, &cwd, true, "/retry").is_none());
    assert!(
        expand(&home, &cwd, false, "/review focus on tests")
            .unwrap()
            .ends_with("focus on tests")
    );

    let run = |flags: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_frabhand"))
            .current_dir(&cwd)
            .env("FRABHAND_HOME", &home)
            .args(flags)
            .arg("skills")
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(!run(&[]).contains("Project docs"));
    assert!(run(&["--trust-project"]).contains("Project docs"));
}

#[test]
fn commands_do_not_shadow_session_controls_or_drop_the_end_of_a_file() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    for name in [
        "model",
        "fork",
        "status",
        "login",
        "mcp",
        "auto-reset",
        "resume",
    ] {
        write(home, &format!("commands/{name}.md"), "unrelated");
        assert!(frabhand::commands::expand(home, home, false, &format!("/{name}")).is_none());
    }
    write(
        home,
        "commands/long.md",
        &format!("{} $ARGUMENTS", "가".repeat(95000)),
    );
    let text = frabhand::commands::expand(home, home, false, "/long end").unwrap();
    assert_eq!(text.chars().count(), 95004);
    assert!(text.ends_with(" end"));
}

#[test]
fn inline_skills_are_explicit_ordered_unique_and_respect_command_precedence() {
    use frabhand::commands::expand;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let home = cwd.join("home");
    for name in ["audit", "deploy", "model", "fast", "notes", "x-y"] {
        write(&home, &format!("skills/{name}/SKILL.md"), "demo");
    }
    write(&home, "commands/notes.md", "custom");
    write(
        cwd,
        ".agents/skills/local/SKILL.md",
        "private to the project",
    );
    for text in [
        "/audit then /deploy and /audit",
        "/audit\n/deploy",
        "확인 /Audit, /deploy /audit",
    ] {
        let expanded = expand(&home, cwd, false, text).unwrap();
        assert_eq!(expanded.matches("Use the `audit` skill").count(), 1);
        assert_eq!(expanded.matches("Use the `deploy` skill").count(), 1);
        assert!(expanded.find("Use the `audit`") < expanded.find("Use the `deploy`"));
    }
    let text = "이것도 /x-y 확인";
    assert!(
        expand(&home, cwd, false, text)
            .unwrap()
            .starts_with(&format!("{text}\n\nUse the `x-y`"))
    );
    assert_eq!(
        expand(&home, cwd, false, "/notes /audit").unwrap(),
        "custom\n\n/audit"
    );
    assert!(expand(&home, cwd, false, "see /notes /model /fast /local /review").is_none());
    assert!(
        expand(&home, cwd, true, "see /local")
            .unwrap()
            .contains("Use the `local`")
    );
}

#[test]
fn paths_code_and_shell_examples_never_invoke_skills() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    write(home, "skills/deploy/SKILL.md", "demo");
    for text in [
        "see /deploy/bin a/deploy /deploy.rs /deploy-test /deploy한글",
        "show `run /deploy now`",
        "``code ` /deploy ` ``",
        "unfinished ` /deploy",
        "example\n~~~~\n```\n /deploy\n~~~~",
        "example\n```sh\n /deploy",
        "!echo /deploy",
    ] {
        assert!(
            frabhand::commands::expand(home, home, false, text).is_none(),
            "{text}"
        );
    }
    let outside = "example\n```sh\n /deploy\n```\nthen /deploy";
    assert_eq!(
        frabhand::commands::expand(home, home, false, outside)
            .unwrap()
            .matches("Use the `deploy`")
            .count(),
        1
    );
}

#[test]
fn instruction_fallbacks_are_ordered_per_directory_and_ignore_unsafe_names() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let cwd = root.join("sub");
    let home = root.join("home");
    let files = || frabhand::instructions::project_files(&home, &cwd, root).unwrap();
    write(root, "CLAUDE.md", "default");
    write(&cwd, "RULES.md", "second");
    write(&cwd, "FIRST.md", "first");
    write(&cwd, ".hidden", "hidden");
    assert_eq!(files(), [root.join("CLAUDE.md")]);
    write(&home, "config.json", r#"{"instruction_fallbacks":false}"#);
    assert_eq!(files(), [root.join("CLAUDE.md")]);
    write(&home, "config.json", r#"{"instruction_fallbacks":[]}"#);
    assert!(files().is_empty());
    let mut names = vec![
        "../CLAUDE.md",
        "sub/FIRST.md",
        ".",
        "..",
        ".hidden",
        "a\\b",
        "",
        "/tmp/invalid",
    ];
    let save = |names: &[&str]| {
        let mut config = serde_json::json!({"instruction_fallbacks":names});
        config["instruction_fallbacks"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(5));
        write(&home, "config.json", &config.to_string());
    };
    save(&names);
    assert!(files().is_empty());
    names.extend(["FIRST.md", "RULES.md", "RULES.md", "CLAUDE.md"]);
    save(&names);
    assert_eq!(files(), [root.join("CLAUDE.md"), cwd.join("FIRST.md")]);
    write(&cwd, "AGENTS.md", "takes precedence");
    assert_eq!(files(), [root.join("CLAUDE.md"), cwd.join("AGENTS.md")]);
}

#[test]
fn front_matter_keeps_legacy_names_and_explicit_invocation_rules() {
    use frabhand::commands::{available, expand, skills};
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    write(
        home,
        "skills/simple/SKILL.md",
        "---\nname:other\ndescription: Label: value\ndisable-model-invocation: YES\n---\nSteps",
    );
    write(home, "skills/no-meta/SKILL.md", "# plain file");
    write(
        home,
        "commands/example.md",
        "---\r\ndescription: >-\r\n  long\r\n  label\r\n---\r\nRun $ARGUMENTS",
    );
    let found = skills(home, home, false);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].name, "no-meta");
    assert_eq!(found[1].name, "other");
    assert_eq!(found[1].description, "Label: value");
    assert!(!found[1].model_invocation);
    assert_eq!(
        available(home, home, false)["example"].description,
        "long label"
    );
    assert_eq!(
        expand(home, home, false, "/example now").unwrap(),
        "Run now"
    );
}

#[test]
fn yaml_front_matter_handles_quoted_scalars_comments_and_nested_metadata() {
    use frabhand::commands::{available, skills};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    write(
        home,
        "skills/folder/SKILL.md",
        r#"---
name: 'audit' # directory name differs
description: "First\nsecond: # literal"
metadata:
  name: ignored
  labels: [a, b]
disable-model-invocation: true # manual only
---
steps"#,
    );
    write(
        home,
        "commands/check.md",
        "---\ndescription: 'It''s ready: yes' # note\n---\nBody",
    );
    let found = skills(home, home, false);
    assert_eq!(found[0].name, "audit");
    assert_eq!(found[0].description, "First second: # literal");
    assert!(!found[0].model_invocation);
    assert_eq!(
        available(home, home, false)["check"].description,
        "It's ready: yes"
    );
}

#[test]
fn legacy_fields_do_not_discard_multiline_descriptions_or_manual_only_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    for (name, value) in [
        ("name:other", "1"),
        ("name: null", "'YES'"),
        ("name: 001", "true"),
    ] {
        write(
            home,
            "skills/folder/SKILL.md",
            &format!(
                "---\n{name}\ndescription: |-\n  One\n  Two\ndisable-model-invocation: {value} # manual\n---\nBody"
            ),
        );
        let found = frabhand::commands::skills(home, home, false);
        assert_eq!(found[0].name, name.split_once(':').unwrap().1.trim());
        assert_eq!(found[0].description, "One Two");
        assert!(!found[0].model_invocation);
    }
}

#[test]
fn broken_settings_only_allow_primary_project_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "config.json", "{");
    write(root, "CLAUDE.md", "optional");
    write(root, "sub/AGENTS.md", "primary");
    let files = frabhand::instructions::project_files(root, &root.join("sub"), root).unwrap();
    assert_eq!(files, [root.join("sub/AGENTS.md")]);
}

#[test]
fn shared_skills_are_default_only_and_an_unclosed_header_is_manual() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, ".agents/skills/shared/SKILL.md", "shared");
    write(
        root,
        ".agents/skills/dup/SKILL.md",
        "---\ndescription: shared source\n---",
    );
    write(
        root,
        ".frabhand/skills/dup/SKILL.md",
        "---\ndescription: managed source\n---",
    );
    let list = |profile: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_frabhand"));
        cmd.current_dir(root)
            .env("HOME", root)
            .env_remove("FRABHAND_HOME")
            .env_remove("CRABHAND_HOME");
        if let Some(profile) = profile {
            cmd.args(["--profile", profile]);
        }
        let out = cmd.args(["--trust-project", "skills"]).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let shared = list(None);
    assert!(shared.contains("shared") && shared.contains("managed source"));
    assert!(!shared.contains("shared source"));
    assert!(!list(Some("private")).contains("shared"));
    for len in [40_000, 66_000] {
        write(
            root,
            "skills/bounded/SKILL.md",
            &format!("---\n# {}\n---\nbody", "x".repeat(len)),
        );
        let found = frabhand::commands::skills(root, root, false);
        assert_eq!(found[0].model_invocation, len == 40_000);
    }
}
