//! Windows permits renaming a running executable but may delay deletion until it exits.
//! Only retire backups after a confirmed installation. A pending file may be the only good copy.
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

pub(super) fn sweep_old_exes(dir: &Path) {
    if !dir.join("frabhand.exe").is_file() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_prefix("frabhand-retired-"))
            .and_then(|s| s.strip_suffix(".exe.old"))
            && id.len() == 32
            && id.bytes().all(|b| b.is_ascii_hexdigit())
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub(super) fn run(dir: &Path, install: impl FnOnce() -> Result<bool>) -> Result<bool> {
    let exe = dir.join("frabhand.exe");
    if !exe.is_file() {
        return install();
    }
    sweep_old_exes(dir);
    let id = uuid::Uuid::new_v4().simple();
    let backup = dir.join(format!("frabhand-pending-{id}.exe.old"));
    fs::rename(&exe, &backup).context("stage current executable for update")?;
    // Don't propagate a spawn error before restoring the previous installation.
    let result = install();
    if matches!(result, Ok(true)) && exe.is_file() {
        let retired = dir.join(format!("frabhand-retired-{id}.exe.old"));
        if fs::rename(&backup, &retired).is_ok() {
            let _ = fs::remove_file(retired);
        }
    } else {
        ensure!(
            !exe.try_exists()?,
            "installation incomplete; previous binary kept at {}",
            backup.display()
        );
        fs::rename(&backup, &exe)
            .with_context(|| format!("restore {} from {}", exe.display(), backup.display()))?;
        ensure!(
            !matches!(result, Ok(true)),
            "cargo did not install {}",
            exe.display()
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_after_spawn_exit_and_missing_output_and_retires_only_after_success() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let exe = dir.join("frabhand.exe");
        fs::write(&exe, b"old").unwrap();
        for attempt in [Err(anyhow::anyhow!("spawn")), Ok(false), Ok(true)] {
            let result = run(dir, || {
                assert!(!exe.exists());
                sweep_old_exes(dir);
                attempt
            });
            assert!(!matches!(result, Ok(true)));
            assert_eq!(fs::read(&exe).unwrap(), b"old");
            assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        }
        assert!(
            run(dir, || {
                fs::write(&exe, b"new")?;
                Ok(true)
            })
            .unwrap()
        );
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }

    #[test]
    fn only_sweeps_retired_files_with_generated_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let keep = [
            "frabhand.exe",
            "frabhand.exe.old",
            "frabhand-1234.exe.old",
            "frabhand-custom.exe.old",
            "한글테스트.exe",
            "frabhand-retired-short.exe.old",
            "frabhand-pending-12345678123456781234567812345678.exe.old",
        ];
        for name in keep {
            fs::write(dir.join(name), b"keep").unwrap();
        }
        let retired = dir.join("frabhand-retired-12345678123456781234567812345678.exe.old");
        fs::write(&retired, b"old").unwrap();
        sweep_old_exes(dir);
        assert!(!retired.exists());
        for name in keep {
            assert!(dir.join(name).exists());
        }
    }
}
