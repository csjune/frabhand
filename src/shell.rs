//! Platform shell shared by model tools, user commands, hooks, status lines and diagnostics.
use anyhow::Result;
use std::path::Path;
use tokio::process::Command;

#[cfg(not(windows))]
mod bash;
#[cfg(windows)]
mod powershell;

pub const TOOL: &str = if cfg!(windows) { "powershell" } else { "bash" };

pub(crate) const PRE: &str = if cfg!(windows) {
    "pre_shell"
} else {
    "pre_bash"
};
pub(crate) const POST: &str = if cfg!(windows) {
    "post_shell"
} else {
    "post_bash"
};
pub const TIMEOUT_KEY: &str = if cfg!(windows) {
    "shell_timeout_s"
} else {
    "bash_timeout_s"
};

pub(crate) enum Purpose {
    Interactive,
    Hook,
}

pub(crate) struct Prepared {
    pub command: Command,
    // A long command must remain readable through spawn, then disappear even on cancellation.
    pub source: Option<tempfile::TempPath>,
}

pub(crate) async fn prepare(command: &str, cwd: &Path, purpose: Purpose) -> Result<Prepared> {
    #[cfg(windows)]
    let mut prepared = {
        let _ = purpose;
        powershell::prepare(command).await?
    };
    #[cfg(not(windows))]
    let mut prepared = bash::prepare(command, purpose);
    prepared.command.current_dir(cwd);
    Ok(prepared)
}

#[cfg(windows)]
pub async fn pwsh() -> Result<&'static Path> {
    powershell::runtime().await.map(|(path, _)| path.as_path())
}

pub async fn diagnostic() -> (bool, String) {
    #[cfg(windows)]
    match powershell::runtime().await {
        Ok((path, version)) => (true, format!("PowerShell {version}: {}", path.display())),
        Err(error) => (false, format!("PowerShell unavailable: {error:#}")),
    }
    #[cfg(not(windows))]
    {
        let available = bash::available();
        (available, format!("Bash available: {available}"))
    }
}
