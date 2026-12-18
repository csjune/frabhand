//! Own one system sleep inhibitor per terminal, not per overlapping task.
use anyhow::{Context, Result};
use frabhand::config;
use std::path::Path;

pub const MODES: [&str; 3] = ["off", "working", "always"];

pub struct PreventSleep {
    mode: &'static str,
    guard: Option<platform::Guard>,
    failed: bool,
}

impl PreventSleep {
    pub fn load(home: &Path) -> Self {
        let mode = config::document(home).ok().and_then(|prefs| {
            let value = prefs.get("prevent_sleep")?.as_str()?;
            MODES.into_iter().find(|&mode| mode == value)
        });
        Self {
            mode: mode.unwrap_or("off"),
            guard: None,
            failed: false,
        }
    }

    pub fn mode(&self) -> &'static str {
        self.mode
    }

    pub fn command(&mut self, home: &Path, arg: &str) -> Result<String> {
        if matches!(arg, "" | "status") {
            let status = if self.failed {
                "unavailable"
            } else if self.guard.is_some() {
                "active"
            } else {
                "inactive"
            };
            return Ok(format!("Prevent sleep: {} · {status}", self.mode));
        }
        let mode = MODES
            .into_iter()
            .find(|&mode| mode == arg)
            .context("Use /prevent-sleep off|working|always|status")?;
        config::edit_document(home, |prefs| {
            prefs.insert("prevent_sleep".into(), arg.into());
            Ok(())
        })?;
        self.mode = mode;
        self.failed = false;
        Ok(format!("Prevent sleep: {arg}"))
    }

    pub fn update(&mut self, working: bool) -> Result<()> {
        if !self.requested(working) {
            self.failed = false;
            // Line mode can spend the whole task awaiting a response without polling the helper.
            if let Some(mut guard) = self.guard.take() {
                guard.check()?;
            }
            return Ok(());
        }
        // Report a failure once, not every frame. Retry on the next job or explicit selection.
        if self.failed {
            return Ok(());
        }
        let result = match &mut self.guard {
            Some(guard) => guard.check(),
            None => platform::Guard::acquire().map(|guard| self.guard = Some(guard)),
        };
        if result.is_err() {
            self.guard = None;
            self.failed = true;
        }
        result
    }

    fn requested(&self, working: bool) -> bool {
        self.mode == "always" || self.mode == "working" && working
    }

    pub fn update_cli(&mut self, working: bool) {
        if let Err(error) = self.update(working) {
            eprintln!("Cannot prevent sleep: {error:#}");
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform {
    use anyhow::{Context, Result, bail};
    use std::process::Stdio;
    use tokio::process::{Child, Command};

    pub struct Guard(Child);

    impl Guard {
        pub fn acquire() -> Result<Self> {
            // On Linux, closing the pipe (even on a crash) ends cat and releases the lock.
            #[cfg(target_os = "linux")]
            let mut command = {
                let mut cmd = Command::new("/usr/bin/systemd-inhibit");
                cmd.args([
                    "--who=frabhand",
                    "--why=Prevent sleep",
                    "--what=sleep",
                    "--mode=block",
                    "/usr/bin/cat",
                ]);
                cmd
            };
            #[cfg(target_os = "macos")]
            let mut command = {
                let mut cmd = Command::new("/usr/bin/caffeinate");
                cmd.args(["-i", "-w", &std::process::id().to_string()])
                    .kill_on_drop(true);
                cmd
            };
            let child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("start system sleep inhibitor")?;
            Ok(Self(child))
        }

        pub fn check(&mut self) -> Result<()> {
            if let Some(status) = self.0.try_wait()? {
                bail!(
                    "system sleep inhibitor exited ({status}); check system support and permissions"
                );
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
mod platform {
    use anyhow::{Result, ensure};
    use std::{marker::PhantomData, rc::Rc};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
    }

    const CONTINUOUS: u32 = 0x80000000;
    const SYSTEM_REQUIRED: u32 = 1;

    // Execution state belongs to the calling thread. Keep the guard on the main thread.
    pub struct Guard(PhantomData<Rc<()>>);

    impl Guard {
        pub fn acquire() -> Result<Self> {
            // SAFETY: only documented flag values are passed; no pointers cross the ABI.
            let previous = unsafe { SetThreadExecutionState(CONTINUOUS | SYSTEM_REQUIRED) };
            ensure!(previous != 0, "SetThreadExecutionState failed");
            Ok(Self(PhantomData))
        }

        pub fn check(&mut self) -> Result<()> {
            Ok(())
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: release the request on the same thread that made it.
            unsafe {
                SetThreadExecutionState(CONTINUOUS);
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    pub struct Guard;
    impl Guard {
        pub fn acquire() -> anyhow::Result<Self> {
            anyhow::bail!("unsupported platform")
        }
        pub fn check(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_are_persistent_and_invalid_input_does_not_change_them() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(home.join("config.json"), r#"{"mouse":false}"#).unwrap();
        let mut sleep = PreventSleep::load(home);
        assert!(!sleep.requested(true));
        for (mode, idle, busy) in [
            ("always", true, true),
            ("working", false, true),
            ("off", false, false),
        ] {
            sleep.command(home, mode).unwrap();
            assert!(sleep.command(home, "invalid").is_err());
            assert_eq!(sleep.mode(), mode);
            sleep = PreventSleep::load(home);
            assert_eq!(sleep.requested(false), idle);
            assert_eq!(sleep.requested(true), busy);
            assert!(sleep.command(home, "status").unwrap().contains(mode));
            assert_eq!(config::document(home).unwrap()["mouse"], false);
        }
    }
}
