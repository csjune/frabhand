use super::{Command, Prepared};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    env,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{sync::OnceCell, time::timeout};

const INSTALL: &str = "PowerShell 7 (pwsh.exe) is required on Windows. Install it with:\n\
    winget install --id Microsoft.PowerShell --source winget\nRestart your terminal after installation.";
const FLAGS: [&str; 5] = [
    "-NoLogo",
    "-NoProfile",
    "-NonInteractive",
    "-OutputFormat",
    "Text",
];

fn candidates() -> Vec<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let installed = ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(env::var_os)
        .map(|root| PathBuf::from(root).join("PowerShell/7"));
    let mut seen = Vec::new();
    let mut out = Vec::new();
    // Never ask CreateProcess to search the current project, or accept a PATHEXT shim.
    for exe in installed
        .chain(env::split_paths(&path))
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("pwsh.exe"))
        .filter(|exe| exe.is_file())
    {
        let key = exe
            .to_string_lossy()
            .replace('/', "\\")
            .to_ascii_lowercase();
        if !seen.contains(&key) {
            seen.push(key);
            out.push(exe);
        }
    }
    out
}

fn version_supported(version: &str) -> bool {
    version
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 7)
}

pub(super) async fn runtime() -> Result<&'static (PathBuf, String)> {
    static RUNTIME: OnceCell<(PathBuf, String)> = OnceCell::const_new();
    RUNTIME.get_or_try_init(probe).await
}

async fn probe_executable(path: &Path) -> Result<String> {
    let mut probe = Command::new(path);
    probe
        .args(FLAGS)
        .args([
            "-Command",
            "if ($PSVersionTable.PSEdition -eq 'Core') { $PSVersionTable.PSVersion.ToString() }",
        ])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .env_clear()
        .envs(env::vars_os().filter(|(k, _)| crate::tool::is_core_env(&k.to_string_lossy())));
    let output = timeout(Duration::from_secs(10), probe.output())
        .await
        .context("PowerShell version check timed out")?
        .context("Could not start pwsh.exe")?;
    let version = String::from_utf8(output.stdout)?;
    let version = version.trim();
    ensure!(
        output.status.success() && version_supported(version),
        "Unsupported pwsh.exe. {INSTALL}"
    );
    Ok(version.to_owned())
}

async fn probe_candidates(paths: &[PathBuf]) -> Result<(PathBuf, String)> {
    let mut last_error = None;
    for path in paths {
        match probe_executable(path).await {
            Ok(version) => return Ok((path.clone(), version)),
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(error) = last_error {
        Err(error)
    } else {
        bail!("{INSTALL}")
    }
}

async fn probe() -> Result<(PathBuf, String)> {
    probe_candidates(&candidates()).await
}

fn encode(script: &str) -> String {
    STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

// Parse user code in its own scriptblock so `using`/`param` stay valid at line 1 and a
// trailing backtick cannot swallow the trailing exit-status check.
fn wrap_loader(source_expr: &str) -> String {
    format!(
        "[Console]::OutputEncoding = [Console]::InputEncoding = $OutputEncoding = \
         [Text.UTF8Encoding]::new($false)\n\
         $global:LASTEXITCODE = 0\n\
         $__fh_code = {source_expr}\n\
         try {{ $__fh_sb = [scriptblock]::Create($__fh_code) }} \
         catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}\n\
         try {{ $__fh_sb = [scriptblock]::Create($__fh_code + \
         \"`nif (-not `$?) {{ if (`$LASTEXITCODE) {{ exit `$LASTEXITCODE }}; exit 1 }}\") }} \
         catch {{}}\n\
         Remove-Variable __fh_code\n\
         & $__fh_sb"
    )
}

pub(super) async fn prepare(text: &str) -> Result<Prepared> {
    let (path, _) = runtime().await?;
    let mut command = Command::new(path);
    command.args(FLAGS).arg("-EncodedCommand");
    // Allow for quoting, flags and the terminating NUL in CreateProcessW's 32,767 UTF-16 unit limit.
    let fits = |size: usize| path.as_os_str().len() + 128 + size <= 32_767;
    let inline = wrap_loader(&format!(
        "[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}'))",
        STANDARD.encode(text.as_bytes())
    ));
    let inline_encoded_len = inline.encode_utf16().count().saturating_mul(2).div_ceil(3) * 4;
    let source = if fits(inline_encoded_len) {
        command.arg(encode(&inline));
        None
    } else {
        // stdin belongs to hooks. Pass only the random path, never command text, to the short loader.
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(text.as_bytes())?;
        let source = file.into_temp_path();
        let name = source
            .to_str()
            .context("Invalid temporary path")?
            .replace('\'', "''");
        let loader = encode(&wrap_loader(&format!("[IO.File]::ReadAllText('{name}')")));
        ensure!(fits(loader.len()), "PowerShell temporary path is too long");
        command.arg(loader);
        Some(source)
    };
    Ok(Prepared { command, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_powershell_core_seven_and_newer() {
        for ok in ["7.0.0", "7.7.1", "7.5.0-preview.3", "8.0.0", "10.1.2"] {
            assert!(version_supported(ok), "{ok}");
        }
        for bad in ["", "5.1.19041.1", "6.2.4", "preview", ".7.0"] {
            assert!(!version_supported(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn skips_unusable_pwsh_candidate_and_uses_next_valid_one() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("pwsh.exe");
        std::fs::write(&broken, b"not a valid executable").unwrap();
        let (real_path, real_version) = runtime().await.unwrap();
        let (picked, version) = probe_candidates(&[broken, real_path.clone()])
            .await
            .unwrap();
        assert_eq!(picked, *real_path);
        assert_eq!(version, *real_version);
        assert!(probe_candidates(&[]).await.is_err());
    }
}
