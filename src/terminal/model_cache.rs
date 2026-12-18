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
    pub(super) home: PathBuf,
    http: reqwest::Client,
    pub(super) store: Store,
    entries: HashMap<Value, Entry>,
    permits: std::sync::Arc<tokio::sync::Semaphore>,
    requests: FuturesUnordered<BoxFuture<'static, Discovery>>,
}

impl ModelCache {
    pub(super) fn new(agent: &Agent) -> Self {
        Self {
            home: agent.session.home().to_owned(),
            http: agent.http.clone(),
            store: agent.store.clone(),
            entries: HashMap::new(),
            permits: std::sync::Arc::new(tokio::sync::Semaphore::new(8)),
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
            let permits = self.permits.clone();
            let task = tokio::spawn(async move {
                let _permit = permits.acquire().await?;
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
        picker.prices = Some(frabhand::usage::ReportPrices::load(&self.home));
        if let Some(routes) = &mut picker.routes {
            let group = &mut routes.groups[routes.tab];
            let key = connections::identity(&group.config);
            if let Some(saved) = connections::saved_models(&self.home, &group.config) {
                group.models = self.with_manual(&key, saved);
                group.loading = false;
            } else {
                self.entries.entry(key.clone()).or_default().cached = None;
                self.request(&group.config, &key);
                group.loading = true;
            }
            group.failed = false;
            routes.rebuild();
            picker.show_group(view);
            return;
        }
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
        picker.prices = Some(frabhand::usage::ReportPrices::load(&self.home));
        picker.loading = loading.then_some(key);
        let alternatives = connections::alternatives(&self.home, cfg).unwrap_or_default();
        let mut groups = vec![];
        for connections::Alternative {
            name: label,
            config: other,
            models: saved,
        } in alternatives
        {
            if !self.store.has_api_credentials(&other).unwrap_or(false) {
                continue;
            }
            let key = connections::identity(&other);
            let rows = saved.or_else(|| {
                self.request(&other, &key)
                    .cached
                    .as_ref()
                    .map(|(_, v)| v.clone())
            });
            groups.push(Group {
                config: other,
                name: super::clean(&label).replace(char::is_control, " "),
                loading: rows.is_none(),
                failed: false,
                models: self.with_manual(&key, rows.unwrap_or_default()),
            });
        }
        if !groups.is_empty() {
            let name = picker
                .model_source
                .clone()
                .unwrap_or_else(|| "Current connection".to_owned());
            picker.model_source = Some(name.clone());
            groups.insert(
                0,
                Group {
                    config: cfg.clone(),
                    name,
                    models: picker.choices.clone(),
                    loading,
                    failed: false,
                },
            );
            let mut routes = Routes {
                groups,
                ..Default::default()
            };
            routes.rebuild();
            picker.routes = Some(Box::new(routes));
        }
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
        if picker.routes.is_some() {
            let query = view.input.text().to_lowercase();
            let selected = (!query.is_empty())
                .then(|| {
                    picker
                        .offered(&query)
                        .get(picker.index)
                        .map(|s| s.to_string())
                })
                .flatten();
            if let Some(routes) = &mut picker.routes
                && let Some(group) = routes
                    .groups
                    .iter_mut()
                    .find(|g| g.loading && connections::identity(&g.config) == key)
            {
                group.loading = false;
                group.failed = result.is_err();
                group.models = self.with_manual(
                    &key,
                    result.unwrap_or_else(|_| models::choices(&self.home, &group.config)),
                );
                routes.rebuild();
                picker.show_group(view);
                if !query.is_empty()
                    && let Some(selected) = selected
                    && let Some(n) = picker.offered(&query).iter().position(|s| **s == selected)
                {
                    picker.index = n;
                    picker.update(view);
                }
            }
            return;
        }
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

struct Group {
    config: Config,
    name: String,
    models: Vec<String>,
    loading: bool,
    failed: bool,
}

#[derive(Default)]
pub(super) struct Routes {
    groups: Vec<Group>,
    tab: usize,
    search: Vec<String>,
    targets: HashMap<String, (usize, usize)>,
}

impl Routes {
    fn rebuild(&mut self) {
        self.search.clear();
        self.targets.clear();
        for (index, group) in self.groups.iter().enumerate() {
            for (pos, model) in group.models.iter().enumerate() {
                let row = format!("{model} · {} [{}]", group.name, index + 1);
                if !self.targets.contains_key(&row) {
                    self.targets.insert(row.clone(), (index, pos));
                    self.search.push(row);
                }
            }
        }
    }
}

impl Picker {
    pub(super) fn standard_price(&self, row: &str) -> Option<&Value> {
        let model = self
            .routes
            .as_ref()
            .and_then(|routes| {
                let &(group, index) = routes.targets.get(row)?;
                Some(routes.groups[group].models[index].as_str())
            })
            .unwrap_or(row);
        self.prices.as_ref()?.standard(model)
    }

    pub(super) fn qualified_model(&self, row: &str) -> bool {
        self.routes
            .as_ref()
            .is_some_and(|r| r.targets.contains_key(row))
    }

    pub(super) fn model_rows(&self, query: &str) -> &[String] {
        match &self.routes {
            Some(routes) if !query.is_empty() => &routes.search,
            _ => &self.choices,
        }
    }

    pub(super) fn change_tab(&mut self, backwards: bool, view: &mut View) {
        let Some(routes) = &mut self.routes else {
            return;
        };
        let n = routes.groups.len();
        routes.tab = (routes.tab + if backwards { n - 1 } else { 1 }) % n;
        view.input.take();
        self.index = 0;
        self.show_group(view);
    }

    fn show_group(&mut self, view: &mut View) {
        let routes = self.routes.as_ref().unwrap();
        let group = &routes.groups[routes.tab];
        self.model_source = Some(group.name.clone());
        self.current = (routes.tab == 0).then(|| group.config.model.clone());
        self.loading = group.loading.then(|| connections::identity(&group.config));
        self.load_failed = group.failed;
        ModelCache::replace_choices(self, group.models.clone(), view);
    }

    pub(super) fn route_target(
        &self,
        selected: Option<&str>,
        query: &str,
    ) -> Result<Option<(Config, String)>> {
        let Some(routes) = &self.routes else {
            return Ok(None);
        };
        let (tab, model) = if let Some(row) = selected.filter(|_| !query.is_empty()) {
            let &(tab, pos) = routes
                .targets
                .get(row)
                .ok_or_else(|| anyhow::anyhow!("Model list changed"))?;
            (tab, routes.groups[tab].models[pos].as_str())
        } else {
            (routes.tab, selected.unwrap_or(query.trim()))
        };
        if model.is_empty() {
            return Ok(None);
        }
        Ok(Some((routes.groups[tab].config.clone(), model.to_owned())))
    }
}

pub(super) fn check_route(home: &std::path::Path, store: &Store, target: &Config) -> Result<()> {
    let id = target
        .connection_id
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Missing connection"))?;
    let fresh = connections::pick(home, id, target.trusted)?;
    anyhow::ensure!(
        connections::identity(&fresh) == connections::identity(target),
        "Connection changed. Reopen /model."
    );
    anyhow::ensure!(
        store.has_api_credentials(target)?,
        "Sign in to this connection before choosing its models."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use frabhand::{
        config, provider,
        session::{Session, write_json},
    };
    use serde_json::json;

    #[test]
    fn picker_prices_are_cached_display_only_and_preserve_zero_and_unknown_rates() {
        use super::super::{Language, tests::model_agent};
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let path = home.join("models.json");
        let agent = model_agent(home, "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let rate = json!({"input": 0.0000025,"cached_input":0,"output":0.00001});
        write_json(&path, &json!({"models":{"custom":{"pricing":rate}}})).unwrap();
        let mut picker = Picker::new(
            PickerKind::Model,
            vec!["custom".into(), "unlisted".into()],
            &mut view,
        );
        picker.prices = Some(frabhand::usage::ReportPrices::load(home));
        std::fs::remove_file(path).unwrap();
        assert!(picker.offered("$2.5").is_empty());
        assert_eq!(picker.offered("custom"), ["custom"]);
        let rows = picker.offered("");
        let en = picker.panel(&rows, "", Language::English);
        let wide = en.rows(110, 15, 0, Language::English).join("\n");
        assert!(wide.contains("in $2.5  read $0  write —  out $10"));
        assert!(wide.lines().any(|line| line.trim() == "unlisted"));
        assert!(wide.contains("Standard USD / 1M tokens") && wide.contains("custom · in $2.5"));
        let ko = picker.panel(&rows, "", Language::Korean);
        let narrow = ko.rows(38, 17, 0, Language::Korean).join("\n");
        assert!(
            narrow.contains("입력 $2.5")
                && narrow.contains("쓰기 —")
                && narrow.contains("출력 $10")
        );
        assert!(
            !ko.rows(38, 17, 1, Language::Korean)
                .join("\n")
                .contains("$2.5")
        );
    }

    #[tokio::test]
    async fn model_groups_disambiguate_names_and_switch_only_the_open_session() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let pricing = json!({"input":0.000002,"output":0.000003});
        write_json(
            &home.join("models.json"),
            &json!({"models":{"common":{"pricing":pricing}}}),
        )
        .unwrap();
        let mut doc = json!({"active_connection":"a","model":"common","auth":"none",
            "api_base":"http://127.0.0.1:1/v1","connections":{
            "a":{"name":"Alpha","models":["common"],"config":{
                "model":"common","api_base":"http://127.0.0.1:1/v1","auth":"none"}},
            "b":{"name":"Beta","models":["common","second"],"config":{
                "provider":"openai-chat","model":"second","api_base":"http://127.0.0.1:2/v1","auth":"none"}},
            "c":{"name":"Not signed in","models":["blocked"],"config":{
                "api_key_env":"UNSET_CUSTOM_NAME","auth":"api_key"}}}});
        write_json(&home.join("config.json"), &doc).unwrap();
        let before = std::fs::read(home.join("config.json")).unwrap();
        let mut cfg =
            Config::new(config::settings(home).unwrap(), Default::default(), true).unwrap();
        cfg.max_turns = Some(8);
        cfg.runtime.max_cost_usd = Some(2.);
        let mut session = Session::create(home, home.into(), cfg.clone()).unwrap();
        session.items = vec![
            provider::user_body(cfg.provider, "previous message", &[]),
            json!({"type":"reasoning","encrypted_content":"discard"}),
        ];
        session.save().unwrap();
        let http = reqwest::Client::new();
        let agent = Agent {
            session,
            store: Store::new(home, http.clone()),
            http,
        };
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        let mut picker = cache.picker(&cfg, &mut view);
        assert_eq!(picker.choices, ["common"]);
        assert!(picker.offered("blocked").is_empty());
        assert_eq!(picker.offered("common").len(), 2);
        picker.change_tab(false, &mut view);
        assert_eq!(picker.choices, ["common", "second"]);
        picker.change_tab(true, &mut view);
        let row = picker.offered("beta common")[0];
        assert_eq!(picker.standard_price(row), Some(&pricing));
        let (target, model) = picker
            .route_target(Some(row), "beta common")
            .unwrap()
            .unwrap();
        assert_eq!(model, "common");
        assert_eq!(target.connection_id.as_deref(), Some("b"));
        let mut current = Some(agent);
        super::super::select_route(
            &mut current,
            &mut None,
            target.clone(),
            &model,
            &mut view,
            &mut cache,
            &mut Default::default(),
        )
        .unwrap();
        let agent = current.unwrap();
        let session = agent.session;
        assert_eq!(session.config.api_base, "http://127.0.0.1:2/v1");
        assert_eq!(session.config.max_turns, Some(8));
        assert_eq!(session.config.runtime.max_cost_usd, Some(2.));
        assert!(session.config.trusted);
        assert_eq!(session.items.len(), 1);
        assert!(session.items[0].to_string().contains("previous message"));
        assert_eq!(std::fs::read(home.join("config.json")).unwrap(), before);
        doc["connections"]["b"]["config"]["api_base"] = json!("http://127.0.0.1:3/v1");
        write_json(&home.join("config.json"), &doc).unwrap();
        assert!(check_route(home, &agent.store, &target).is_err());
    }
}
