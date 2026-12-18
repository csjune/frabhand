//! The Cargo profile selects optimization, not whether a binary is a published version.
use std::{env, path::Path, process::Command};

fn revision() -> Option<String> {
    // Don't inherit an enclosing repository's revision when building an unpacked source archive.
    if !Path::new(".git").exists() {
        return None;
    }
    let output = Command::new("git")
        .args([
            "rev-parse",
            "--git-path",
            "HEAD",
            "--git-path",
            "refs/heads",
            "--git-path",
            "packed-refs",
            "--short=7",
            "HEAD",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let mut lines = text.lines();
    let hash = lines.next_back()?;
    if !(7..=64).contains(&hash.len()) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    // HEAD changes on checkout; the branch ref changes on commit/amend, including in linked worktrees.
    for path in lines.filter(|p| Path::new(p).exists()) {
        println!("cargo:rerun-if-changed={path}");
    }
    // Read the committer time of this exact revision. An amend may retain the original author time.
    let commit = Command::new("git")
        .args([
            "show",
            "-s",
            "--format=%ct",
            "--no-show-signature",
            hash,
            "--",
        ])
        .output()
        .ok()?;
    if !commit.status.success() {
        return None;
    }
    let timestamp = std::str::from_utf8(&commit.stdout)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(format!("{hash}.{timestamp}"))
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=FRABHAND_RELEASE_VERSION");
    let base = env!("CARGO_PKG_VERSION");
    let version = if let Some(requested) = env::var_os("FRABHAND_RELEASE_VERSION") {
        assert_eq!(requested, base, "release version must match Cargo.toml");
        base.to_owned()
    } else if let Some(metadata) = revision() {
        format!("{base}-dev+{metadata}")
    } else {
        format!("{base}-dev")
    };
    println!("cargo:rustc-env=FRABHAND_BUILD_VERSION={version}");
}
