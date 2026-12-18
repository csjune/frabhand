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
