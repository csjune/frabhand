//! Personal @ completion roots are not instruction roots and never grant project trust.
use anyhow::{Context, Result, ensure};
use frabhand::{config, platform};
use serde_json::{Map, Value, json};
use std::path::Path;

const KEY: &str = "additional_directories";

fn saved(value: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    for name in value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if Path::new(name).is_absolute()
            && !name.contains(char::is_control)
            && !paths.iter().any(|s| s == name)
        {
            paths.push(name.to_owned());
        }
    }
    paths
}

pub(crate) fn list(home: &Path, cwd: &Path) -> Vec<String> {
    let Ok(project) = platform::canonicalize(cwd) else {
        return vec![];
    };
    let Ok(doc) = config::document(home) else {
        return vec![];
    };
    doc.get(KEY)
        .map(|v| saved(&v[project.to_string_lossy().as_ref()]))
        .unwrap_or_default()
}

pub(crate) fn change(home: &Path, cwd: &Path, arg: &str, remove: bool) -> Result<String> {
    let project = platform::canonicalize(cwd)?;
    let key = project.to_str().context("Project path is not UTF-8")?;
    let mut raw = arg.trim();
    for quote in ['\'', '"'] {
        if let Some(inner) = raw.strip_prefix(quote).and_then(|s| s.strip_suffix(quote)) {
            raw = inner;
            break;
        }
    }
    ensure!(
        !raw.is_empty() && !raw.contains(char::is_control),
        "Which folder?"
    );
    let path = if raw == "~" || raw.starts_with("~/") || (cfg!(windows) && raw.starts_with(r"~\")) {
        platform::expand_tilde(raw).context("No home folder")?
    } else {
        project.join(raw)
    };
    let target = platform::canonicalize(&path)
        .or_else(|e| if remove { Ok(path.clone()) } else { Err(e) })?;
    if !remove {
        ensure!(target.is_dir(), "Not a folder");
        ensure!(target != project, "That is already the project folder.");
        ensure!(
            !target.starts_with(platform::canonicalize(home)?),
            "Cannot add the private profile"
        );
    }
    let target = target.to_str().context("Folder path is not UTF-8")?;
    ensure!(!target.contains(char::is_control), "Invalid folder name");
    let mut paths = vec![];
    config::edit_document(home, |doc| {
        let mut projects = doc
            .remove(KEY)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_else(Map::new);
        paths = projects.get(key).map(saved).unwrap_or_default();
        if remove {
            // A registered path can since have become a symlink to another registered directory.
            let exact = paths.iter().position(|s| Path::new(s) == path);
            if let Some(index) = exact.or_else(|| paths.iter().position(|s| s == target)) {
                paths.remove(index);
            }
        } else if !paths.iter().any(|s| s == target) {
            paths.push(target.into());
        }
        if paths.is_empty() {
            projects.remove(key);
        } else {
            projects.insert(key.into(), json!(paths));
        }
        doc.insert(KEY.into(), Value::Object(projects));
        Ok(())
    })?;
    Ok(if paths.is_empty() {
        "No additional folders.".into()
    } else {
        format!("Additional folders for @ completion:\n{}", paths.join("\n"))
    })
}

fn valid_alias(label: &str) -> bool {
    !label.is_empty() && label.chars().count() <= 80 && !label.contains(char::is_control)
}

pub(crate) fn alias<'a>(aliases: &'a Value, cwd: &Path) -> Option<&'a str> {
    let folder = platform::strip_verbatim(cwd.to_owned());
    aliases
        .get(folder.to_str()?)?
        .as_str()
        .map(str::trim)
        .filter(|name| valid_alias(name))
}

// Use exactly the session folder used by /resume, not the trust root or a renamed directory.
pub(crate) fn project_name(home: &Path, cwd: &Path, arg: &str) -> Result<String> {
    let folder = platform::strip_verbatim(cwd.to_owned());
    let path = folder.to_str().context("Project path is not UTF-8")?;
    if arg.is_empty() {
        let prefs = config::document(home)?;
        let label = prefs
            .get("project_aliases")
            .and_then(|aliases| alias(aliases, cwd));
        return Ok(label.map_or_else(|| path.to_owned(), |name| format!("{name} · {path}")));
    }
    ensure!(
        valid_alias(arg),
        "Use a single-line project name of at most 80 characters"
    );
    config::edit_document(home, |doc| {
        let aliases = doc
            .entry("project_aliases")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("project_aliases must be an object")?;
        if arg == "-" {
            aliases.remove(path);
            if aliases.is_empty() {
                doc.remove("project_aliases");
            }
        } else {
            aliases.insert(path.into(), json!(arg));
        }
        Ok(())
    })?;
    Ok(if arg == "-" {
        path.to_owned()
    } else {
        format!("{arg} · {path}")
    })
}
