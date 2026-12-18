//! Session-local model lists. The terminal owns discovery so a warmup, a picker and a
//! background refresh never make competing requests for the same connection.

use super::{Picker, PickerKind, Tone, View};
use anyhow::Result;
use frabhand::{agent::Agent, auth::Store, config::Config, connections, models};
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use serde_json::Value;
use std::{collections::HashMap, path::PathBuf, time::Duration};
use tokio::time::Instant;

const FRESH: Duration = Duration::from_secs(600);
type Discovery = (Value, Result<Vec<String>>);

#[derive(Default)]
struct Entry {
    cached: Option<(Instant, Vec<String>)>,
    loading: bool,
    manual: Vec<String>,
}

pub(super) struct ModelCache {
    home: PathBuf,
    http: reqwest::Client,
    store: Store,
    entries: HashMap<Value, Entry>,
    requests: FuturesUnordered<BoxFuture<'static, Discovery>>,
}

impl ModelCache {
    pub(super) fn new(agent: &Agent) -> Self {
        Self {
            home: agent.session.home().to_owned(),
            http: agent.http.clone(),
            store: agent.store.clone(),
            entries: HashMap::new(),
            requests: FuturesUnordered::new(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        // Detach rather than abort: a sign-in token rotation may already be in progress.
        self.requests.clear();
    }

    fn request(&mut self, cfg: &Config, key: &Value) -> &Entry {
        let entry = self.entries.entry(key.clone()).or_default();
        if !entry.loading
            && entry
                .cached
                .as_ref()
                .is_none_or(|(at, _)| at.elapsed() >= FRESH)
        {
            entry.loading = true;
            let (home, http, store) = (self.home.clone(), self.http.clone(), self.store.clone());
            let (cfg, key) = (cfg.clone(), key.clone());
            let task = tokio::spawn(async move {
                let rows = models::discover(&home, &http, &store, &cfg).await?;
                Ok(rows
                    .iter()
                    .filter_map(|row| row["slug"].as_str().map(str::to_owned))
                    .collect())
            });
            self.requests.push(Box::pin(async move {
                (key, task.await.unwrap_or_else(|error| Err(error.into())))
            }));
        }
        entry
    }

    pub(super) fn remember(&mut self, cfg: &Config) {
        let entry = self.entries.entry(connections::identity(cfg)).or_default();
        if !entry.manual.contains(&cfg.model) {
            entry.manual.push(cfg.model.clone());
        }
    }

    fn with_manual(&self, key: &Value, mut choices: Vec<String>) -> Vec<String> {
        if let Some(entry) = self.entries.get(key) {
            for name in &entry.manual {
                if !choices.contains(name) {
                    choices.push(name.clone());
                }
            }
        }
        choices
    }

    pub(super) fn warm(&mut self, cfg: &Config) {
        if connections::saved_models(&self.home, cfg).is_none() {
            self.request(cfg, &connections::identity(cfg));
        }
    }

    // Refresh by identity, not row number: discovery can reorder the list while the picker is open.
    fn replace_choices(picker: &mut Picker, choices: Vec<String>, view: &mut View) {
        let query = view.input.text().to_lowercase();
        let selected = picker
            .offered(&query)
            .get(picker.index)
            .map(|s| s.to_string());
        picker.choices = choices;
        let visible = picker.offered(&query);
        picker.index = selected
            .as_deref()
            .and_then(|old| visible.iter().position(|&s| s == old))
            .or_else(|| {
                if query.is_empty() {
                    visible.iter().position(|s| picker.is_current(s))
                } else {
                    None
                }
            })
            .unwrap_or_default();
        picker.update(view);
    }

    pub(super) fn refresh(&mut self, picker: &mut Picker, cfg: &Config, view: &mut View) {
        picker.model_source = self.source(cfg);
        picker.load_failed = false;
        if let Some(saved) = connections::saved_models(&self.home, cfg) {
            picker.loading = None;
            Self::replace_choices(
                picker,
                self.with_manual(&connections::identity(cfg), saved),
                view,
            );
            return;
        }
        let key = connections::identity(cfg);
        self.entries.entry(key.clone()).or_default().cached = None;
        self.request(cfg, &key);
        picker.loading = Some(key);
        picker.update(view);
    }

    fn source(&self, cfg: &Config) -> Option<String> {
        connections::label(&self.home, cfg)
            .map(|name| super::clean(&name).replace(char::is_control, " "))
    }

    pub(super) fn picker(&mut self, cfg: &Config, view: &mut View) -> Picker {
        let key = connections::identity(cfg);
        // Settings edits take effect even if discovery completed just before the edit.
        let choices = connections::saved_models(&self.home, cfg).or_else(|| {
            self.request(cfg, &key)
                .cached
                .as_ref()
                .map(|(_, rows)| rows.clone())
        });
        let loading = choices.is_none();
        let mut picker = Picker::new(
            PickerKind::Model,
            self.with_manual(&key, choices.unwrap_or_default()),
            view,
        );
        picker.model_source = self.source(cfg);
        picker.loading = loading.then_some(key);
        picker.focus_current(&cfg.model, view);
        picker
    }

    pub(super) async fn next(&mut self) -> Discovery {
        let Some((key, result)) = self.requests.next().await else {
            return std::future::pending().await;
        };
        let entry = self.entries.get_mut(&key).unwrap();
        entry.loading = false;
        if let Ok(choices) = &result {
            entry.cached = Some((Instant::now(), choices.clone()));
        }
        (key, result)
    }

    pub(super) fn finish(
        &self,
        picker: &mut Picker,
        (key, result): Discovery,
        cfg: &Config,
        view: &mut View,
    ) {
        // A refresh must not reorder an already visible list under the cursor.
        if picker.loading.as_ref() != Some(&key) {
            return;
        }
        picker.loading = None;
        picker.load_failed = result.is_err();
        let choices = result.unwrap_or_else(|error| {
            view.styled(&error.to_string(), Tone::Info);
            models::choices(&self.home, cfg)
        });
        Self::replace_choices(picker, self.with_manual(&key, choices), view);
    }
}
