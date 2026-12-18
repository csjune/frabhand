//! Profiles select a complete home before any settings or credentials are read.
use anyhow::{Context, Result, ensure};
use frabhand::session;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub fn profile(base: &Path, name: Option<&str>) -> Result<PathBuf> {
    let Some(name) = name else {
        return Ok(base.into());
    };
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "profile must contain 1–64 ASCII letters, numbers, hyphens or underscores"
    );
    let profiles = base.join("profiles");
    let dir = profiles.join(name);
    ensure!(
        !profiles.is_symlink() && !dir.is_symlink(),
        "profile directories cannot be symbolic links"
    );
    Ok(dir)
}

pub fn list(base: &Path, active: &Path) -> Result<()> {
    println!("Home: {}", active.display());
    let root = base.join("profiles");
    if root.try_exists()? && !root.is_symlink() {
        let mut names = vec![];
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type()?.is_dir() && profile(base, Some(&name)).is_ok() {
                names.push(name);
            }
        }
        names.sort();
        for name in names {
            println!("{name}");
        }
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    let kind = fs::symlink_metadata(from)?.file_type();
    if kind.is_dir() {
        session::private_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else {
        ensure!(
            kind.is_file(),
            "refusing a link or special file in {}",
            from.display()
        );
        let mut target = session::private_file(to, true)?;
        io::copy(&mut fs::File::open(from)?, &mut target)?;
        target.sync_all()?;
    }
    Ok(())
}

// The legacy runtime expanded the transcript path at session creation. A copied session must not
// send the editor back to the old home. Trashed sessions use the same path after restoration.
fn relocate_sessions(copies: &Path, original: &Path, home: &Path) -> Result<()> {
    for entry in fs::read_dir(copies)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry.file_name();
        let before = original
            .join("rust-sessions")
            .join(&id)
            .join("transcript.json");
        let after = home.join("sessions").join(&id).join("transcript.json");
        let old = before.to_string_lossy();
        let new = after.to_string_lossy();
        let path = entry.path().join("prompt.md");
        if path.is_file() {
            let stored = fs::read_to_string(&path)?;
            if stored.contains(old.as_ref()) {
                session::write_atomic(&path, stored.replace(old.as_ref(), &new).as_bytes())?;
            }
        }
        // An interrupted provider change can restore the same binding on first open.
        let journal = entry.path().join("connection-change.json");
        if journal.is_file() {
            let mut change: serde_json::Value = serde_json::from_slice(&fs::read(&journal)?)?;
            if let Some(prompt) = change["prompt"]
                .as_str()
                .filter(|s| s.contains(old.as_ref()))
            {
                change["prompt"] = prompt.replace(old.as_ref(), &new).into();
                session::write_json(&journal, &change)?;
            }
        }
    }
    Ok(())
}

pub fn migrate(source: &Path, home: &Path, settings: bool, auth: bool) -> Result<()> {
    let original = std::path::absolute(source)?;
    let source = frabhand::platform::canonicalize(source).context("legacy directory not found")?;
    ensure!(source.is_dir(), "expected a legacy Freehand directory");
    ensure!(
        !home.try_exists()? && !home.is_symlink(),
        "destination already exists; use a new --profile"
    );
    let parent = home.parent().context("missing parent directory")?;
    session::private_dir(parent)?;
    ensure!(
        !frabhand::platform::canonicalize(parent)?.starts_with(&source),
        "destination cannot be inside the old home"
    );
    // Publish the complete tree at once. Skip transient sockets, daemon endpoints and login caches.
    let staging = tempfile::Builder::new()
        .prefix(".migrate-")
        .tempdir_in(parent)?;
    let target = staging.path().join("data");
    session::private_dir(&target)?;
    let mut count = 0;
    for name in [
        "sessions",
        "trash",
        "snapshots",
        "history",
        "trace",
        "drafts",
    ] {
        let from = source.join(format!("rust-{name}"));
        if from.try_exists()? {
            ensure!(from.is_dir(), "expected directory: {}", from.display());
            copy_tree(&from, &target.join(name))?;
            if matches!(name, "sessions" | "trash") {
                relocate_sessions(&target.join(name), &original, home)?;
                if original != source {
                    relocate_sessions(&target.join(name), &source, home)?;
                }
            }
            count += 1;
        }
    }
    for (requested, file) in [(settings, "config.json"), (auth, "auth.json")] {
        if requested {
            let from = source.join(file);
            ensure!(from.is_file(), "missing requested file: {file}");
            copy_tree(&from, &target.join(file))?;
            count += 1;
        }
    }
    ensure!(count > 0, "no legacy Rust data to import");
    fs::rename(target, home)?;
    println!(
        "Copied {count} entries to {}. The source was not modified.",
        home.display()
    );
    Ok(())
}
