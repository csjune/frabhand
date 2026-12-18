//! OSC 7501 Program Status Protocol, revision 0.4. Only the full-screen TUI owns a root record.
use crate::osc::Osc;
use base64::{Engine, engine::general_purpose::STANDARD};
use frabhand::session::Info;
use std::{
    io::Write,
    time::{Duration, Instant},
};
use termstate_core::{Capabilities, Kind, Message, State, parse_body};

pub(super) const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

fn label(info: &Info) -> &str {
    // An unmarked title is a preview of the first prompt, not a session name.
    if !info.title_set_by_user && info.title_source.is_none() {
        return "";
    }
    let name = info.title.as_deref().unwrap_or_default().trim();
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return "";
    }
    &name[..name.floor_char_boundary(192)]
}

pub(super) struct Reporter<W: Write> {
    out: W,
    query: Option<Instant>,
    caps: Option<Capabilities>,
    session: String,
    title: String,
    state: State,
    sent: bool,
    herdr_unnamed: Option<&'static str>,
    tab_set: bool,
}

impl<W: Write> Reporter<W> {
    pub(super) fn new(out: W, info: &Info, enabled: Option<bool>) -> Self {
        // Win32 console input cannot reliably distinguish reply bytes from typed keys. The
        // protocol explicitly allows sending reports without a query on such terminals.
        Self::start(out, info, enabled.or_else(|| cfg!(windows).then_some(true)))
    }

    fn start(mut out: W, info: &Info, enabled: Option<bool>) -> Self {
        let query = enabled.is_none();
        if query {
            let _ = Osc::ProgramStatus("?").send(&mut out);
        }
        Self {
            out,
            query: query.then(Instant::now),
            caps: (enabled == Some(true)).then(Capabilities::default),
            session: info.id.clone(),
            title: label(info).to_owned(),
            state: State::Idle,
            sent: false,
            herdr_unnamed: None,
            tab_set: false,
        }
    }

    pub(super) fn enable_herdr_title(&mut self, unnamed: &'static str) {
        self.herdr_unnamed = Some(unnamed);
    }

    // Herdr displays OSC 2 in the tab, independently of the OSC 7501 status label.
    fn set_tab_title(&mut self, unnamed: &str) {
        let mut title = format!("{} · ", crate::APP_NAME);
        if self.title.is_empty() {
            title.push_str(unnamed);
            if let Some(id) = self.session.get(self.session.len().saturating_sub(6)..)
                && id.len() == 6
                && id.bytes().all(|b| b.is_ascii_hexdigit())
            {
                title.push(' ');
                title.push_str(id);
            }
        } else {
            title.push_str(&self.title);
        }
        let _ = Osc::Title(&title).send(&mut self.out);
        self.tab_set = true;
    }

    pub(super) fn querying(&self) -> bool {
        self.query.is_some()
    }

    // During a turn the agent owns the session; keep the last safe label until it returns.
    pub(super) fn update(&mut self, info: Option<&Info>, blocked: bool, reply: Option<String>) {
        if let Some(started) = self.query {
            if started.elapsed() >= QUERY_TIMEOUT {
                self.query = None;
                return;
            }
            if let Some(reply) = reply {
                self.query = None;
                let Some(body) = reply.strip_prefix("7501;") else {
                    return;
                };
                let Ok(Message::Feature(caps)) = parse_body(body.as_bytes()) else {
                    return;
                };
                self.caps = Some(caps);
            }
        } else if self.caps.is_none() {
            return;
        }
        let mut changed = false;
        let state = if let Some(info) = info {
            let title = label(info);
            if self.title != title {
                title.clone_into(&mut self.title);
                changed = true;
            }
            if self.session != info.id {
                self.session.clone_from(&info.id);
                self.tab_set = false;
                State::Idle
            } else {
                self.state
            }
        } else if blocked {
            State::Blocked
        } else {
            State::Working
        };
        if let Some(unnamed) = self.herdr_unnamed
            && self.caps.is_some()
            && (changed || !self.tab_set)
        {
            self.set_tab_title(unnamed);
        }
        if changed || self.state != state || !self.sent {
            self.report(state);
        }
    }

    pub(super) fn finish(&mut self, result: &anyhow::Result<String>) {
        self.report(match result {
            Ok(_) => State::Done,
            Err(e) if e.to_string() == "interrupted by user" => State::Idle,
            Err(_) => State::Error,
        });
    }

    fn report(&mut self, state: State) {
        self.state = state;
        let Some(caps) = &self.caps else { return };
        if !caps.supports_state(state) {
            self.clear();
            return;
        }
        // Keep app before kind on the wire; termstate-core's encoder orders them differently.
        let mut body = format!("state={}:app=frabhand", state.as_str());
        if state == State::Blocked && caps.supports_kind(Kind::Question) {
            body.push_str(":kind=question");
        }
        if !self.title.is_empty() {
            body.push_str(":title=");
            STANDARD.encode_string(&self.title, &mut body);
        }
        let _ = Osc::ProgramStatus(&body).send(&mut self.out);
        self.sent = true;
    }

    fn clear(&mut self) {
        if self.sent {
            let _ = Osc::ProgramStatus("state=clear").send(&mut self.out);
            self.sent = false;
        }
    }
}

impl<W: Write> Drop for Reporter<W> {
    fn drop(&mut self) {
        self.clear();
        if self.tab_set {
            let _ = Osc::Title("").send(&mut self.out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::tests::model_agent;
    use frabhand::session::TitleSource;

    const QUERY: &[u8] = b"\x1b]7501;?\x1b\\";
    const CLEAR: &[u8] = b"\x1b]7501;state=clear\x1b\\";

    fn session() -> Info {
        let dir = tempfile::tempdir().unwrap();
        model_agent(dir.path(), "http://127.0.0.1:1/v1")
            .session
            .info
            .clone()
    }

    #[test]
    fn direct_reports_only_transitions_and_clears_the_shell() {
        let mut info = session();
        info.title = Some("private prompt".into());
        let mut out = Vec::new();
        {
            let mut status = Reporter::new(&mut out, &info, Some(true));
            status.update(Some(&info), false, None);
            status.update(None, false, None);
            status.update(None, false, None);
            status.update(None, true, None);
            status.update(None, true, None);
            status.update(None, false, None);
            status.finish(&Ok("private reply".into()));
            status.update(Some(&info), false, None);
            status.update(None, false, None);
            status.finish(&Err(anyhow::anyhow!("interrupted by user")));
            status.update(None, false, None);
            status.finish(&Err(anyhow::anyhow!("private detail")));
            info.id.push('2');
            status.update(Some(&info), false, None);
        }
        let states = [
            "idle", "working", "blocked", "working", "done", "working", "idle", "working", "error",
            "idle",
        ];
        let mut expected = String::new();
        for state in states {
            let extra = if state == "blocked" {
                ":kind=question"
            } else {
                ""
            };
            expected.push_str(&format!(
                "\x1b]7501;state={state}:app=frabhand{extra}\x1b\\"
            ));
        }
        expected.push_str("\x1b]7501;state=clear\x1b\\");
        assert_eq!(out, expected.as_bytes());
    }

    #[test]
    fn opt_out_and_unanswered_queries_never_touch_other_records() {
        let info = session();
        for enabled in [Some(false), None] {
            let mut out = Vec::new();
            {
                let mut status = Reporter::start(&mut out, &info, enabled);
                status.update(Some(&info), false, None);
                status.update(None, false, None);
                status.finish(&Ok(String::new()));
                if let Some(sent) = &mut status.query {
                    *sent -= Duration::from_secs(3);
                }
                status.update(Some(&info), false, Some("7501;?".into()));
            }
            assert_eq!(out, if enabled.is_none() { QUERY } else { b"" });
        }
    }

    #[test]
    fn query_replays_current_state_and_respects_advertised_capabilities() {
        let info = session();
        for reply in [
            "7501;?",
            "7501;?:extra=test:states=idle:states=blocked:kinds=permission",
        ] {
            let mut out = Vec::new();
            {
                let mut status = Reporter::start(&mut out, &info, None);
                status.update(None, false, None);
                status.update(None, true, Some(reply.into()));
                status.finish(&Ok(String::new()));
            }
            assert!(out.starts_with(QUERY));
            assert!(out.ends_with(CLEAR));
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("state=blocked:app=frabhand"));
            assert!(!text.contains("state=working"));
            assert_eq!(text.contains("kind=question"), reply == "7501;?");
            assert_eq!(text.contains("state=done"), reply == "7501;?");
            assert_eq!(text.matches("state=clear").count(), 1);
        }
    }

    #[test]
    fn negotiated_reports_keep_the_original_wire_format() {
        let mut info = session();
        info.title_set_by_user = true;
        for name in ["", "a", "abcde", "한글 제목", &"한".repeat(64)] {
            info.title = Some(name.into());
            let title = if name.is_empty() {
                String::new()
            } else {
                format!(":title={}", STANDARD.encode(name))
            };
            for (reply, kind) in [
                ("7501;?", ":kind=question"),
                ("7501;?:kinds=permission,auth", ""),
            ] {
                let mut out = Vec::new();
                {
                    let mut status = Reporter::start(&mut out, &info, None);
                    status.update(Some(&info), false, Some(reply.into()));
                    status.update(None, false, None);
                    status.update(None, true, None);
                    status.finish(&Ok(String::new()));
                    status.finish(&Err(anyhow::anyhow!("error")));
                }
                let mut expected = QUERY.to_vec();
                for state in ["idle", "working", "blocked", "done", "error"] {
                    let extra = if state == "blocked" { kind } else { "" };
                    expected.extend_from_slice(
                        format!("\x1b]7501;state={state}:app=frabhand{extra}{title}\x1b\\")
                            .as_bytes(),
                    );
                }
                expected.extend_from_slice(CLEAR);
                assert_eq!(out, expected);
            }
        }
    }

    #[test]
    fn non_feature_or_invalid_replies_do_not_enable_reporting() {
        let info = session();
        for reply in [
            "11;rgb:0/0/0",
            "7501;state=done",
            "7501;?:keylongerthansixteen=1",
        ] {
            let mut out = Vec::new();
            {
                let mut status = Reporter::start(&mut out, &info, None);
                status.update(Some(&info), false, Some(reply.into()));
                status.update(None, false, None);
            }
            assert_eq!(out, QUERY);
        }
    }

    #[test]
    fn herdr_tab_follows_named_and_unnamed_sessions_without_repeating_on_turns() {
        let mut info = session();
        info.id = "session-123abc".into();
        info.title = Some("private preview".into());
        let mut out = Vec::new();
        {
            let mut status = Reporter::start(&mut out, &info, None);
            status.enable_herdr_title("새 세션");
            status.update(Some(&info), false, None);
            assert_eq!(status.out.as_slice(), QUERY);
            status.update(Some(&info), false, Some("7501;?".into()));
            info.id = "session-456def".into();
            status.update(Some(&info), false, None);
            info.title = Some("자동 제목".into());
            info.title_source = Some(TitleSource::Generated);
            status.update(Some(&info), false, None);
            status.update(None, false, None);
            status.update(None, true, None);
            status.finish(&Ok("private reply".into()));
            status.update(Some(&info), false, None);
            info.title = Some("Imported".into());
            info.title_source = Some(TitleSource::Imported);
            status.update(Some(&info), false, None);
            info.title = Some("bad\x1b]2;injected\x07".into());
            status.update(Some(&info), false, None);
        }
        let wire = String::from_utf8(out).unwrap();
        assert!(!wire.contains("private") && !wire.contains("injected"));
        let commands = crate::osc::tests::decode(wire.as_bytes());
        let tabs: Vec<_> = commands
            .iter()
            .filter_map(|(body, _)| body.strip_prefix("2;"))
            .collect();
        assert_eq!(
            tabs,
            [
                "frabhand · 새 세션 123abc",
                "frabhand · 새 세션 456def",
                "frabhand · 자동 제목",
                "frabhand · Imported",
                "frabhand · 새 세션 456def",
                ""
            ]
        );
    }

    #[test]
    fn herdr_does_not_set_or_clear_a_tab_without_active_reporting() {
        let info = session();
        for enabled in [Some(false), None] {
            let mut out = Vec::new();
            {
                let mut status = Reporter::start(&mut out, &info, enabled);
                status.enable_herdr_title("New session");
                status.update(Some(&info), false, None);
            }
            assert_eq!(out, if enabled.is_none() { QUERY } else { b"" });
        }
    }

    #[test]
    fn session_names_are_bounded_and_repeated_but_previews_and_controls_are_not() {
        let mut info = session();
        info.title = Some(format!("a{}", "한".repeat(80)));
        assert!(label(&info).is_empty());
        info.title_source = Some(TitleSource::Generated);
        assert_eq!(label(&info), format!("a{}", "한".repeat(63)));
        info.title_source = Some(TitleSource::Imported);
        info.title = Some("한글".into());
        let mut out = Vec::new();
        {
            let mut status = Reporter::new(&mut out, &info, Some(true));
            status.update(Some(&info), false, None);
            status.update(None, false, None);
            status.finish(&Ok(String::new()));
            info.title_source = None;
            info.title_set_by_user = true;
            info.title = Some("renamed".into());
            status.update(Some(&info), false, None);
            info.title = Some("bad\x1b]0;title\x07".into());
            status.update(Some(&info), false, None);
        }
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text.matches(&format!(":title={}", STANDARD.encode("한글")))
                .count(),
            3
        );
        assert!(text.contains(&format!(":title={}", STANDARD.encode("renamed"))));
        assert_eq!(text.matches(":title=").count(), 4);
        assert!(text.ends_with("state=done:app=frabhand\x1b\\\x1b]7501;state=clear\x1b\\"));
    }
}
