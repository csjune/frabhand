//! Keep per-turn state transitions together for new, resumed and queued work.
use super::*;

impl View {
    pub(super) fn return_unsent(
        &mut self,
        queue: &mut VecDeque<Queued>,
        picker: Option<&mut Picker>,
    ) {
        let input = picker.map_or(&mut self.input, |p| &mut p.draft);
        if !queue.is_empty() {
            let mut restored = Composer::default();
            restored.set(
                &queue
                    .drain(..)
                    .map(|q| q.draft)
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            input.prepend(restored);
        }
        if let Some(draft) = self.sending.take() {
            input.prepend(draft);
        }
    }
    pub(super) fn start_turn(&mut self) {
        self.reset_confirmation();
        self.cancelling = false;
        self.cleared_draft = None;
        self.next_prompt = None;
        self.history_draft = Composer::default();
        self.status("");
        self.turn = Some(Instant::now());
        self.shown_frame = 0;
        self.phase_start = Instant::now();
        self.stream_chars = 0;
        self.retry = None;
        self.dirty = true;
    }
    pub(super) fn finish_turn(&mut self, result: &Result<String>) {
        self.status("");
        self.reset_confirmation();
        self.cancelling = false;
        self.flush_summary();
        if result.is_err() {
            self.commit_live(None);
        } else {
            self.expire_untouched();
            self.live.clear();
        }
        self.commit_steers(self.steering.len());
        if let Some(at) = self.tool_at.take()
            && let Some(Scrollback::Commands(group)) = self.lines.get_mut(at)
        {
            group.stop();
            self.invalidate_history();
        }
        if let Some(started) = self.turn.take() {
            self.gap(self.in_reply());
            match result {
                Ok(_) => self.styled(
                    &format!(
                        "✓ Worked for {}",
                        layout::duration(started.elapsed().as_secs())
                    ),
                    Tone::Receipt,
                ),
                Err(e) if e.to_string() == "interrupted by user" => {
                    self.styled(
                        "Interrupted · tell the model what to do instead",
                        Tone::Failed,
                    );
                }
                Err(e) => self.styled(&format!("Error: {e:#}"), Tone::Failed),
            }
        }
        self.retry = None;
        self.compacting = false;
    }
}

fn apply_preferences(config: &mut Config, prefs: &Value) {
    if let Some(enabled) = prefs["request_user_input"].as_bool() {
        config.runtime.request_user_input = Some(enabled);
    }
    if let Some(enabled) = prefs["progress_updates"].as_bool() {
        config.runtime.progress_updates = Some(enabled);
    }
}

pub(super) fn begin(
    mut agent: Agent,
    prompt: Option<String>,
    images: Vec<PathBuf>,
    output: Events,
) -> Active {
    let (cancel, stop) = oneshot::channel();
    let dir = agent.session.dir.clone();
    let config = agent.session.config.clone();
    let live_steering = config.can_steer();
    let (steer, steering) = Steering::interactive(&agent.session.config);
    let (ask, questions) = mpsc::unbounded_channel();
    let shell = UserShell::new(&agent.session);
    // Snapshot the preferences once; an in-flight tool must retain its result channel.
    let prefs = settings(agent.session.home());
    let handle = tokio::spawn(async move {
        let previous = (
            agent.session.config.runtime.request_user_input,
            agent.session.config.runtime.progress_updates,
        );
        apply_preferences(&mut agent.session.config, &prefs);
        let result = agent
            .run_steerable(
                prompt.as_deref().map(|p| (p, images.as_slice())),
                |event| output.push(event),
                async { stop.await.context("terminal disconnected") },
                steering
                    .with_questions(ask)
                    .with_usage()
                    .with_image_warnings(true),
            )
            .await;
        (
            agent.session.config.runtime.request_user_input,
            agent.session.config.runtime.progress_updates,
        ) = previous;
        (agent, result)
    });
    Active {
        questions,
        dir,
        config,
        pending: None,
        chose_model: false,
        chose_effort: false,
        handle,
        cancel: Some(cancel),
        steer,
        live_steering,
        shell,
    }
}

#[test]
fn question_preference_only_changes_on_a_new_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let mut cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let set = |arg| crate::interactive::questions_command(home, arg, Some(false));
    assert_eq!(set("status").unwrap(), "Model questions: off");
    set("on").unwrap();
    apply_preferences(&mut cfg, &settings(home));
    set("off").unwrap();
    assert_eq!(cfg.runtime.request_user_input, Some(true));
    assert!(set("bad").is_err());
    apply_preferences(&mut cfg, &settings(home));
    assert_eq!(cfg.runtime.request_user_input, Some(false));
    apply_preferences(&mut cfg, &serde_json::json!({"progress_updates":true}));
    assert_eq!(cfg.runtime.request_user_input, Some(false));
    assert_eq!(cfg.runtime.progress_updates, Some(true));
}
