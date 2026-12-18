use super::*;
use crate::{cli::Args, terminal::tests::model_agent};
use clap::Parser;

#[test]
fn reload_accepts_upgrades_but_not_downgrades_or_plain_rebuilds() {
    let dev = "0.1.0-dev+abcdef0.999";
    for (running, installed, expected) in [
        (dev, dev, false),
        (dev, "0.1.0-dev+0123456.1000", true),
        (dev, "0.1.0-dev+0123456.998", false),
        (dev, "0.1.0-dev+0123456.999", false),
        (dev, "0.1.0-dev+abcdef0.1000", false),
        (dev, "0.1.0-dev+0123456", false),
        ("0.1.0-dev+0123456", dev, false),
        (dev, "0.1.0-dev+0123456.invalid", false),
        (dev, "0.1.0-dev+0123456.18446744073709551616", false),
        (dev, "0.1.0-dev", false),
        (dev, "0.1.0", true),
        ("0.1.0", dev, false),
        ("0.1.0", "0.1.0+different", false),
        ("0.1.10", "0.1.9", false),
        ("0.1.9", "0.1.10", true),
    ] {
        assert_eq!(
            newer(&running.parse().unwrap(), &installed.parse().unwrap()),
            expected,
            "{running} -> {installed}"
        );
    }
}

#[test]
fn reload_defers_for_drafts_attachments_and_active_turns() {
    let temp = tempfile::tempdir().unwrap();
    let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
    let mut view = View::new(&agent);
    assert!(view.reload_ready());
    view.input.set(" ");
    assert!(!view.reload_ready());
    view.clear_draft();
    assert!(!view.reload_ready());
    view.cleared_draft = None;
    view.input.attach(temp.path().join("test.png"), None);
    assert!(!view.reload_ready());
    view.input = Default::default();
    view.start_turn();
    assert!(!view.reload_ready());
    view.finish_turn(&Ok(String::new()));
    assert!(view.reload_ready());
}

#[test]
fn idle_suggestion_allows_reload_but_typed_and_accepted_drafts_do_not() {
    let temp = tempfile::tempdir().unwrap();
    let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
    let mut view = View::new(&agent);
    view.next_prompt = Some("suggested follow-up".into());
    assert!(view.reload_ready());
    view.input.set("my draft");
    assert!(!view.reload_ready());
    view.input.set("");
    assert!(view.reload_ready());
    view.input.set(&view.next_prompt.take().unwrap());
    assert!(!view.reload_ready());
}

#[test]
fn reload_resumes_by_id_without_side_effecting_startup_arguments() {
    let root = tempfile::tempdir().unwrap();
    let mut agent = model_agent(root.path(), "http://127.0.0.1:1/v1");
    let session = &mut agent.session;
    session.config.model = "test-override".into();
    session.config.stream = false;
    let config = session.dir.join("config.json");
    let before = fs::read(&config).unwrap();
    let cmd = command(Path::new("frabhand"), session, root.path()).unwrap();
    let args =
        Args::try_parse_from(std::iter::once(cmd.get_program()).chain(cmd.get_args())).unwrap();
    assert_eq!(args.resume.as_ref(), Some(&session.info.id));
    assert!(
        args.tui && !args.fork && !args.resume_pending && !args.latest && !args.switch_connection
    );
    assert_eq!(args.tui_handoff, Some(false));
    assert!(args.initial.is_none() && args.image.is_empty() && args.print.is_none());
    assert_eq!(args.model.as_deref(), Some("test-override"));
    assert_eq!(fs::read(config).unwrap(), before);
    assert_eq!(cmd.get_current_dir(), Some(root.path()));
    assert!(
        !cmd.get_args()
            .any(|arg| arg == "--api-base" || arg == "--auth")
    );
}

#[tokio::test]
async fn reload_checks_the_stamp_again_after_input_and_honors_opt_out() {
    let root = tempfile::tempdir().unwrap();
    let agent = model_agent(root.path(), "http://127.0.0.1:1/v1");
    let mut watcher = Watcher::new(root.path()).unwrap();
    watcher.pending = Some(tokio::spawn(async { Some(Version::new(999, 0, 0)) }));
    while !watcher.pending.as_ref().unwrap().is_finished() {
        tokio::task::yield_now().await;
    }
    watcher.busy();
    assert!(watcher.poll(&agent.session, root.path()).is_none());
    watcher.next = Instant::now();
    assert!(watcher.poll(&agent.session, root.path()).unwrap().is_ok());
    // The same file must not trigger another restart.
    watcher.next = Instant::now();
    assert!(watcher.poll(&agent.session, root.path()).is_none());
    fs::write(root.path().join("config.json"), r#"{"auto_reload":false}"#).unwrap();
    assert!(Watcher::new(root.path()).is_none());
}

#[tokio::test]
async fn reload_skips_missing_files_and_scripts_even_with_the_argument_marker() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("frabhand");
    assert!(Stamp::read(&path).is_none());
    fs::write(
        &path,
        format!("#!/bin/sh\n# {HANDOFF}\necho frabhand 999.0.0\n"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let stamp = Stamp::read(&path).unwrap();
    assert!(probe(path, stamp).await.is_none());
}
