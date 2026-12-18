//! Watch only the local executable. Never consult PATH, an update service or an installer.
use super::View;
use anyhow::{Context, Result, ensure};
use frabhand::{
    config::SteeringSetting,
    session::{self, Session},
};
use semver::Version;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime},
};
use tokio::{task::JoinHandle, time::timeout};

const QUIET: Duration = Duration::from_secs(3);
const INTERVAL: Duration = Duration::from_secs(2);
const HANDOFF: &str = "--tui-handoff";
#[cfg(windows)]
const HANDOFF_FILE: &str = "--tui-handoff-file";

impl View {
    pub(super) fn reload_ready(&self) -> bool {
        self.turn.is_none()
            && self.steering.is_empty()
            && self.input.chars.is_empty()
            && self.input.image_count() == 0
            && self.history_draft.chars.is_empty()
            && self.cleared_draft.is_none()
            && self.sending.is_none()
            && !self.answering()
            && self.question_hint().is_none()
            && self.submitted_answer().is_none()
            && self.modal.is_none()
            && self.confirmation.is_none()
            && self.find.is_none()
            && self.shortcuts.is_none()
            && !self.vim_normal
            && !self.pane.tracking()
            && self.scroll == 0
            && !self.staging()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Stamp {
    modified: SystemTime,
    bytes: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    owner: u32,
}

impl Stamp {
    fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() || meta.len() == 0 {
            return None;
        }
        #[cfg(unix)]
        if meta.mode() & 0o111 == 0 || meta.mode() & 0o002 != 0 {
            return None;
        }
        Some(Self {
            modified: meta.modified().ok()?,
            bytes: meta.len(),
            #[cfg(unix)]
            inode: meta.ino(),
            #[cfg(unix)]
            owner: meta.uid(),
        })
    }
}

fn dev_revision(version: &Version) -> Option<(&str, u64)> {
    let (hash, seconds) = version.build.as_str().split_once('.')?;
    if version.pre.as_str() != "dev"
        || !(7..=64).contains(&hash.len())
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some((hash, seconds.parse().ok()?))
}

fn newer(current: &Version, candidate: &Version) -> bool {
    // SemVer ignores build metadata. File timestamps detect replacements but cannot order revisions.
    match candidate.cmp_precedence(current) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => matches!(
            (dev_revision(current), dev_revision(candidate)),
            (Some((old, before)), Some((new, after))) if old != new && after > before
        ),
    }
}

// A previous CLI without the handoff protocol cannot safely resume the same terminal. Look for
// the literal argument we pass below before running a version probe. This is not a signature check.
fn has_marker(path: &Path, marker: &[u8]) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0; 4];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    #[cfg(target_os = "macos")]
    if !matches!(
        u32::from_le_bytes(header),
        0xfeedfacf | 0xbebafeca | 0xbfbafeca
    ) {
        return false;
    }
    #[cfg(windows)]
    if &header[..2] != b"MZ" {
        return false;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if &header != b"\x7fELF" {
        return false;
    }
    let mut buf = vec![0; 64 * 1024];
    let mut keep = 0;
    while let Ok(read) = file.read(&mut buf[keep..]) {
        if read == 0 {
            break;
        }
        let end = keep + read;
        if memchr::memmem::find(&buf[..end], marker).is_some() {
            return true;
        }
        keep = end.min(marker.len().saturating_sub(1));
        buf.copy_within(end - keep..end, 0);
    }
    false
}

fn has_handoff(path: &Path) -> bool {
    has_marker(path, HANDOFF.as_bytes())
}

#[cfg(windows)]
pub(crate) fn supports_handoff_file(path: &Path) -> bool {
    has_marker(path, HANDOFF_FILE.as_bytes())
}

async fn probe(path: PathBuf, expected: Stamp) -> Option<Version> {
    // Give in-place installers time to finish; a newer stamp will trigger a separate check.
    tokio::time::sleep(Duration::from_millis(500)).await;
    if Stamp::read(&path) != Some(expected) {
        return None;
    }
    let file = path.clone();
    if !tokio::task::spawn_blocking(move || has_handoff(&file))
        .await
        .ok()?
        || Stamp::read(&path) != Some(expected)
    {
        return None;
    }
    let mut cmd = tokio::process::Command::new(&path);
    cmd.arg("--version")
        .current_dir(path.parent()?)
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", root);
    }
    // Don't let a broken replacement block the UI or capture unbounded output.
    let mut child = cmd.stdout(Stdio::piped()).spawn().ok()?;
    let mut bytes = Vec::new();
    let status = timeout(Duration::from_secs(3), async {
        use tokio::io::AsyncReadExt;
        let stdout = child.stdout.take()?;
        stdout.take(256).read_to_end(&mut bytes).await.ok()?;
        child.wait().await.ok()
    })
    .await
    .ok()??;
    if !status.success() || bytes.len() == 256 {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    Version::parse(text.strip_prefix("frabhand ")?).ok()
}

pub(super) struct Watcher {
    path: PathBuf,
    original: Stamp,
    seen: Stamp,
    next: Instant,
    pending: Option<JoinHandle<Option<Version>>>,
}

impl Watcher {
    pub fn new(home: &Path) -> Option<Self> {
        if super::settings(home)["auto_reload"] == false {
            return None;
        }
        let path = frabhand::platform::canonicalize(&std::env::current_exe().ok()?).ok()?;
        let original = Stamp::read(&path)?;
        Some(Self {
            path,
            original,
            seen: original,
            next: Instant::now() + QUIET,
            pending: None,
        })
    }

    pub fn busy(&mut self) {
        self.next = Instant::now() + QUIET;
    }

    // Called only after draining terminal input. The probe runs off the UI thread and a second idle
    // check is mandatory before handoff, even if the user typed while the probe was running.
    pub fn poll(&mut self, session: &Session, launch_dir: &Path) -> Option<Result<Command>> {
        let now = Instant::now();
        if now < self.next {
            return None;
        }
        self.next = now + INTERVAL;
        let stamp = Stamp::read(&self.path)?;
        #[cfg(unix)]
        if stamp.owner != self.original.owner {
            return None;
        }
        if stamp != self.seen {
            if let Some(job) = self.pending.take() {
                job.abort();
            }
            self.seen = stamp;
            if stamp != self.original {
                self.pending = Some(tokio::spawn(probe(self.path.clone(), stamp)));
            }
            return None;
        }
        if !self.pending.as_ref()?.is_finished() {
            return None;
        }
        let candidate = futures_util::FutureExt::now_or_never(self.pending.take()?)?.ok()??;
        let current = Version::parse(env!("FRABHAND_BUILD_VERSION")).ok()?;
        if !newer(&current, &candidate) {
            return None;
        }
        let result = command(&self.path, session, launch_dir);
        (Stamp::read(&self.path) == Some(stamp)).then_some(result)
    }
}

fn command(exe: &Path, session: &Session, launch_dir: &Path) -> Result<Command> {
    let info = &session.info;
    let saved = session::read_config(session.home(), info)?;
    let selected = session::find(session.home(), &info.cwd, Some(&info.id))?;
    ensure!(
        selected.id == info.id && !selected.unfinished && info.cwd.is_dir(),
        "session unavailable"
    );
    ensure!(
        session.dir.join("transcript.json").is_file() && session.dir.join("prompt.md").is_file(),
        "session files unavailable"
    );
    let mut cmd = Command::new(exe);
    cmd.current_dir(if launch_dir.is_dir() {
        launch_dir
    } else {
        &info.cwd
    });
    cmd.arg("--tui")
        .arg("--resume")
        .arg(&info.id)
        .arg(HANDOFF)
        .arg(session.is_new_terminal().to_string());
    // Startup overrides on a resumed session can be in memory only. Don't replay initial arguments,
    // images, connection switches or --fork, and don't persist temporary overrides as defaults.
    let cfg = &session.config;
    if cfg.model != saved.model {
        cmd.arg(format!("--model={}", cfg.model));
    }
    if cfg.reasoning_effort != saved.reasoning_effort {
        cmd.arg("--effort")
            .arg(cfg.reasoning_effort.as_deref().context("missing effort")?);
    }
    if !cfg.stream && saved.stream {
        cmd.arg("--no-stream");
    }
    if !cfg.auto_resume_usage_limit && saved.auto_resume_usage_limit {
        cmd.arg("--no-auto-resume");
    }
    if matches!(cfg.mid_turn_steering, SteeringSetting::Set(true)) {
        cmd.arg("--steer");
    }
    if cfg.chatgpt_fast == Some(true) && saved.chatgpt_fast != Some(true) {
        cmd.arg("--fast");
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests;
