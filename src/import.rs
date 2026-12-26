//! Shared import UX for the explicit CLI and the interactive resume picker.
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use frabhand::{
    config::{self, Config, Settings},
    freehand,
    session::{self, Session},
};
use serde_json::json;
use std::path::{Path, PathBuf};

pub const PREFIX: &str = "freehand:";

#[derive(Subcommand)]
pub enum Source {
    /// Import Microsoft FreeHand Python sessions. Does not sign in or contact a model.
    Freehand(Options),
}

#[derive(Args)]
pub struct Options {
    /// FreeHand ID or unique prefix. Without a selection, only list sessions.
    #[arg(value_name="SESSION_ID",conflicts_with_all=["all","project","list"])]
    id: Option<String>,
    /// Show metadata without reading conversations or writing to either home.
    #[arg(long, conflicts_with_all=["all","dry_run"])]
    list: bool,
    /// Select every project, skipping running or already imported sessions.
    #[arg(long, conflicts_with = "project")]
    all: bool,
    /// Select sessions with this working directory or project root.
    #[arg(long, value_name = "DIR")]
    project: Option<PathBuf>,
    /// Validate the selection without writing it.
    #[arg(long)]
    dry_run: bool,
    /// Source home containing sessions/ (defaults to FREEHAND_HOME or ~/.freehand).
    #[arg(long, value_name = "FREEHAND_HOME")]
    from: Option<PathBuf>,
}

pub fn run(home: &Path, Source::Freehand(opts): Source, overrides: Settings) -> Result<()> {
    let base = match opts.from {
        Some(path) => path,
        None => freehand::source_home()?,
    };
    ensure!(
        base.join("sessions").is_dir(),
        "no sessions/ in the selected FreeHand home"
    );
    let mut rows = freehand::catalog(&base)?;
    let single = opts.id.is_some();
    if let Some(id) = opts.id {
        rows = vec![freehand::select(rows, &id)?];
    }
    let listing = opts.list || (!opts.all && !single && opts.project.is_none());
    ensure!(
        !listing || !opts.dry_run,
        "use --dry-run with an ID, --project DIR or --all"
    );
    if let Some(dir) = opts.project {
        let project =
            frabhand::platform::canonicalize(&dir).context("invalid project directory")?;
        rows.retain(|row| row.in_project(&project));
    }
    let cfg = if listing {
        None
    } else {
        Some(Config::new(config::settings(home)?, overrides, false)?.interactive(true))
    };
    for row in rows {
        let mut result = json!({});
        if row.exists(home) {
            result["status"] = json!("already_imported");
        } else if let Some(cfg) = &cfg {
            match row.import(home, cfg.clone(), opts.dry_run) {
                Ok(report) => {
                    result = serde_json::to_value(report)?;
                    result["status"] = json!(if opts.dry_run {
                        "would_import"
                    } else {
                        "imported"
                    });
                }
                Err(e) if single => return Err(e),
                Err(e) => {
                    result["status"] = json!("skipped");
                    result["reason"] = json!(e.to_string());
                }
            }
        } else {
            result["status"] = json!("source");
        }
        result["id"] = json!(row.destination());
        result["source"] = json!(row.id());
        result["cwd"] = json!(row.cwd);
        result["updated"] = json!(row.updated);
        if listing {
            result["title"] = json!(row.title);
        }
        println!("{result}");
    }
    Ok(())
}

/// Include only unimported entries. The action prefix cannot collide with a native numeric ID.
pub fn choices(home: &Path, cwd: Option<&Path>) -> Vec<String> {
    let Ok(rows) = freehand::source_home().and_then(|p| freehand::catalog(&p)) else {
        return Vec::new();
    };
    rows.into_iter()
        .filter(|row| cwd.is_none_or(|dir| row.in_project(dir)) && !row.exists(home))
        .map(|row| {
            format!(
                "{PREFIX}{}  [FreeHand] {}",
                row.id(),
                row.title.as_deref().unwrap_or("(untitled)")
            )
        })
        .collect()
}

pub fn open(home: &Path, prefix: &str, cfg: Config) -> Result<(Session, String)> {
    let row = freehand::select(freehand::catalog(&freehand::source_home()?)?, prefix)?;
    let report = row.import(home, cfg, false)?;
    let selected = session::find(home, &row.cwd, Some(&report.id))?;
    let session = Session::open(home, selected)?;
    let mut notice = format!(
        "Imported {} · {} · {}",
        report.id, report.model, report.origin
    );
    if report.incomplete_history {
        notice.push_str(" · some compacted history unavailable");
    }
    if report.converted {
        notice.push_str(" · converted provider format");
    }
    if report.snapshots_excluded {
        notice.push_str(" · file snapshots excluded");
    }
    Ok((session, notice))
}
