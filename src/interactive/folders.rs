//! Personal @ completion roots are not instruction roots and never grant project trust.
use anyhow::{Context, Result, ensure};
use frabhand::config;
use serde_json::{Map, Value, json};
use std::{
    env,
    path::{Path, PathBuf},
};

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
    let Ok(project) = cwd.canonicalize() else {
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
    let project = cwd.canonicalize()?;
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
    let path = if let Ok(rest) = Path::new(raw).strip_prefix("~") {
        PathBuf::from(
            env::var_os("HOME")
                .or_else(|| env::var_os("USERPROFILE"))
                .context("No home folder")?,
        )
        .join(rest)
    } else {
        project.join(raw)
    };
    let target = path
        .canonicalize()
        .or_else(|e| if remove { Ok(path.clone()) } else { Err(e) })?;
    if !remove {
        ensure!(target.is_dir(), "Not a folder");
        ensure!(target != project, "That is already the project folder.");
        ensure!(
            !target.starts_with(home.canonicalize()?),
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
