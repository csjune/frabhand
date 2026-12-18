//! Commands that may run while the model owns the session lock.
use super::*;

pub(super) struct BusyCommands<'a> {
    pub home: &'a Path,
    pub cwd: &'a Path,
    pub store: &'a frabhand::auth::Store,
    pub cache: &'a mut ModelCache,
    pub picker: &'a mut Option<Picker>,
}

impl Active {
    pub(super) fn command(&mut self, line: &str, view: &mut View, env: BusyCommands<'_>) -> bool {
        let BusyCommands {
            home,
            cwd,
            store,
            cache,
            picker,
        } = env;
        let (name, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let arg = arg.trim();
        if matches!(name, "/help" | "/skills" | "/usage" | "/status") {
            let _ = history_append(&command_history(home, cwd), line);
            view.history_at = 0;
            view.input.take();
            view.gap(false);
            view.styled(&format!(" › {name}"), Tone::Plain);
            match name {
                "/help" => help(view),
                "/skills" => {
                    for skill in commands::skills(home, cwd, self.config.trusted) {
                        view.add(&format!("{}  {}", skill.name, skill.description));
                    }
                }
                _ => match std::fs::read(self.dir.join("session.json"))
                    .map_err(anyhow::Error::from)
                    .and_then(|data| {
                        let info = serde_json::from_slice(&data)?;
                        crate::interactive::report(
                            name,
                            home,
                            &self.dir,
                            &info,
                            &self.config,
                            store,
                            view.footer.context_usage(),
                        )
                    }) {
                    Ok(summary) => view.styled(
                        &summary,
                        Tone::Report {
                            labels: name == "/status",
                        },
                    ),
                    Err(error) => view.add(&error.to_string()),
                },
            }
            return true;
        }
        if name == "/fast" {
            view.input.take();
            view.history_at = 0;
            let ui = view.language;
            match crate::interactive::fast_command(home, self.next_config(), arg) {
                Ok((change, message)) => {
                    if let Some(cfg) = change {
                        self.pending = Some(cfg);
                    }
                    let hint = format!("{}: {}", ui.label("Next turn"), ui.label(message));
                    view.styled(&hint, Tone::Info);
                }
                Err(error) => view.add(ui.label(&error.to_string())),
            }
            return true;
        }
        if name == "/effort" {
            view.input.take();
            view.history_at = 0;
            if arg.is_empty() {
                let cfg = self.next_config();
                let levels = models::efforts(home, cfg).join(" · ");
                view.styled(
                    &format!(
                        "Effort: {} · {levels}",
                        crate::interactive::effort_label(home, cfg, "default")
                    ),
                    Tone::Info,
                );
            } else {
                self.choose(home, None, Some(arg), view);
            }
            return true;
        }
        if slash_name(line) == Some("model") {
            let model = line["/model".len()..].trim();
            let _ = history_append(&command_history(home, cwd), line);
            view.history_at = 0;
            view.input.take();
            if model.is_empty() {
                *picker = Some(cache.picker(self.next_config(), view));
            } else {
                self.choose_model(home, model, view);
            }
            return true;
        }
        false
    }
}
