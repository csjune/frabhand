//! The session owner applies a background title, never the worker that called the provider.
use super::{Agent, Duration, settings};
use frabhand::{
    context,
    session::{self, Session},
    suggestion,
};
use serde_json::json;
use std::collections::HashSet;
use tokio::task::JoinSet;

#[derive(Default)]
pub(super) struct Pending {
    jobs: JoinSet<Option<Title>>,
    // A failed or unfinished auxiliary call must not bill every subsequent turn. Starting
    // a new terminal gives an unnamed session one more chance after a successful turn.
    attempted: HashSet<String>,
}

pub(super) struct Title {
    session: String,
    question: String,
    text: String,
}

impl Title {
    pub fn apply(self, current: &mut Session) {
        let home = current.home();
        if settings(home)["session_titles"] != "auto" {
            return;
        }
        if current.info.id == self.session {
            self.save(current);
        } else if let Ok(info) = session::find(home, &current.info.cwd, Some(&self.session))
            && info.id == self.session
            && let Ok(mut original) = Session::open(home, info)
        {
            // Reopen under the session lock, never via stale metadata or a path in trash.
            self.save(&mut original);
        }
    }

    fn save(self, target: &mut Session) {
        // A full rewind can replace the first question while a title request is still in flight.
        if target
            .items
            .iter()
            .find(|item| context::user_start(item))
            .is_some_and(|item| Session::turn_text(item) == self.question)
        {
            let _ = target.set_generated_title(&self.text);
        }
    }
}

impl Pending {
    pub fn running(&self) -> bool {
        !self.jobs.is_empty()
    }

    pub fn start(&mut self, agent: &Agent) {
        let session = &agent.session;
        let info = &session.info;
        if info.title_set_by_user
            || info.title_source.is_some()
            || info.status != "done"
            || self.attempted.contains(&info.id)
            || settings(session.home())["session_titles"] != "auto"
        {
            return;
        }
        let Some(question) = session.items.iter().find(|item| context::user_start(item)) else {
            return;
        };
        let asked = Session::turn_text(question);
        if asked.trim().is_empty() {
            return;
        }
        let reply = session
            .items
            .iter()
            .filter(|item| item["role"] == "assistant")
            .map(crate::interactive::text)
            .find(|s| !s.trim().is_empty())
            .unwrap_or_default();
        let history = suggestion::prompt(
            &[
                json!({"role":"user", "text":asked}),
                json!({"role":"assistant", "text":reply}),
            ],
            "title",
        );
        let id = info.id.clone();
        let home = session.home().to_owned();
        let cfg = session.config.clone();
        let store = agent.store.clone();
        let http = agent.http.clone();
        self.attempted.insert(id.clone());
        self.jobs.spawn(async move {
            let request = suggestion::complete(&home, cfg, &store, &http, "title", &history, &id);
            let text = tokio::time::timeout(Duration::from_secs(15), request)
                .await
                .ok()?
                .ok()?;
            Some(Title {
                session: id,
                question: asked,
                text,
            })
        });
    }

    pub async fn receive(&mut self) -> Title {
        while let Some(result) = self.jobs.join_next().await {
            if let Ok(Some(title)) = result {
                return title;
            }
        }
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frabhand::config::Config;
    use serde_json::json;

    #[test]
    fn late_title_respects_session_identity_current_preference_and_user_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
        let mut s = Session::create(home, home.to_owned(), cfg).unwrap();
        s.items.push(json!({"role":"user", "content":"first"}));
        s.save().unwrap();
        let setting = |mode| {
            session::write_json(&home.join("config.json"), &json!({"session_titles":mode})).unwrap()
        };
        let id = s.info.id.clone();
        let result = |id: &str| Title {
            session: id.into(),
            question: "first".into(),
            text: "generated".into(),
        };
        setting("auto");
        result("other session").apply(&mut s);
        assert!(s.info.title.is_none());
        setting("off");
        result(&id).apply(&mut s);
        assert!(s.info.title.is_none());
        setting("auto");
        let mut other = Session::create(home, home.to_owned(), s.config.clone()).unwrap();
        result(&id).apply(&mut other);
        assert!(
            session::find(home, home, Some(&id))
                .unwrap()
                .title
                .is_none()
        );
        let updated = s.info.updated;
        result(&id).apply(&mut s);
        assert_eq!(s.info.updated, updated);
        assert_eq!(s.info.title_source, Some(session::TitleSource::Generated));
        s.rename("manual").unwrap();
        result(&id).apply(&mut s);
        assert_eq!(s.info.title.as_deref(), Some("manual"));
        assert!(s.info.title_set_by_user && s.info.title_source.is_none());
        drop(s);
        result(&id).apply(&mut other);
        let row = session::find(home, home, Some(&id)).unwrap();
        assert_eq!(row.title.as_deref(), Some("manual"));
        let mut original = Session::open(home, row).unwrap();
        original.info.title_set_by_user = false;
        original.items.clear();
        original.save().unwrap();
        drop(original);
        result(&id).apply(&mut other);
        let row = session::find(home, home, Some(&id)).unwrap();
        assert_eq!(row.title.as_deref(), Some("manual"));
        Session::open(home, row).unwrap().trash().unwrap();
        result(&id).apply(&mut other);
        assert!(!home.join("sessions").join(&id).exists());
        assert_eq!(
            session::trash_list(home).unwrap()[0].title.as_deref(),
            Some("manual")
        );
        assert!(other.info.title.is_none());
    }
}
