//! Cross-platform OS helpers for canonical paths, file lock contention, executable discovery,
//! editor command parsing, and child process-tree cleanup.

use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};
use tokio::process::{Child, Command};

/// Canonicalize a path and strip Windows `\\?\` verbatim prefixes when safe so paths match
/// external tools (such as `git rev-parse --show-toplevel`) and display cleanly.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let resolved = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        Ok(strip_verbatim(resolved))
    }
    #[cfg(not(windows))]
    {
        Ok(resolved)
    }
}

/// Remove a Windows `\\?\` verbatim prefix when the simplified path is a safe normal path.
pub fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        simplify_windows_verbatim(path)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

#[cfg(any(windows, test))]
fn is_reserved_windows_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[cfg(any(windows, test))]
fn simplify_windows_verbatim(path: PathBuf) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path;
    };
    let Some(rest) = raw.strip_prefix(r"\\?\") else {
        return path;
    };
    let simplified = if let Some(unc) = rest.strip_prefix(r"UNC\") {
        format!(r"\\{unc}")
    } else if rest.len() >= 3
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.as_bytes()[1] == b':'
        && rest.as_bytes()[2] == b'\\'
    {
        rest.to_owned()
    } else {
        return path;
    };
    // Keep verbatim prefix for MAX_PATH+ paths or legacy DOS-ambiguous names.
    if simplified.encode_utf16().count() >= 259 {
        return path;
    }
    let body = if let Some(after_unc) = simplified.strip_prefix(r"\\") {
        after_unc
    } else {
        &simplified[3..]
    };
    if body.split('\\').filter(|c| !c.is_empty()).any(|part| {
        part == "." || part == ".." || part.ends_with([' ', '.']) || is_reserved_windows_name(part)
    }) {
        return path;
    }
    PathBuf::from(simplified)
}

/// True for Windows network UNC paths (`\\server\share`, `\\?\UNC\...`) and device paths (`\\.\...`),
/// while permitting local verbatim drive paths (`\\?\C:\...`).
pub fn is_remote_windows_path(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('/', "\\");
    if let Some(rest) = normalized.strip_prefix(r"\\?\") {
        !(rest.len() >= 3
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
            && rest.as_bytes()[2] == b'\\')
    } else {
        normalized.starts_with(r"\\")
    }
}

/// Compare two paths treating Windows `\\?\` verbatim prefixes as equivalent to their normal form
/// so sessions and config saved before verbatim stripping continue to match.
pub fn paths_match(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a == b || strip_verbatim(a.to_owned()) == strip_verbatim(b.to_owned())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

pub fn home_dir() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(|key| env::var_os(key).filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// Expand a leading `~`, `~/...`, or (on Windows) `~\...` against `HOME`/`USERPROFILE`.
pub fn expand_tilde(raw: &str) -> Option<PathBuf> {
    let rest = if raw == "~" {
        ""
    } else if let Some(rest) = raw.strip_prefix("~/") {
        rest
    } else if cfg!(windows) {
        raw.strip_prefix(r"~\")?
    } else {
        return None;
    };
    let home = home_dir()?;
    Some(if rest.is_empty() {
        home
    } else {
        home.join(rest)
    })
}

/// `fs2` returns `ERROR_LOCK_VIOLATION` (os error 33) on Windows, which is not `ErrorKind::WouldBlock`.
pub fn is_lock_contended(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::WouldBlock
        || err.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

/// Resolve bare executable names via `PATHEXT` on Windows so `.cmd`/`.bat` shims (e.g. `npx`, `code`)
/// can be launched through `Command::new`.
pub fn resolve_executable(program: &str) -> OsString {
    #[cfg(windows)]
    {
        resolve_windows_executable(program)
    }
    #[cfg(not(windows))]
    {
        OsString::from(program)
    }
}

#[cfg(any(windows, test))]
fn windows_pathext(value: Option<&std::ffi::OsStr>) -> Vec<String> {
    let raw = value
        .and_then(|v| v.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(".COM;.EXE;.BAT;.CMD");
    raw.split(';')
        .map(str::trim)
        .filter(|ext| ext.starts_with('.') && ext.len() > 1)
        .map(str::to_owned)
        .collect()
}

#[cfg(any(windows, test))]
fn matching_file_with_ext(base: &Path, program: &str, exts: &[String]) -> Option<PathBuf> {
    for ext in exts {
        for suffix in [ext.to_ascii_lowercase(), ext.clone()] {
            let full = base.join(format!("{program}{suffix}"));
            if full.is_file() {
                return Some(canonicalize(&full).unwrap_or(full));
            }
        }
    }
    None
}

#[cfg(any(windows, test))]
fn resolve_windows_executable_in(
    program: &str,
    path_env: Option<&std::ffi::OsStr>,
    pathext_env: Option<&std::ffi::OsStr>,
) -> OsString {
    let candidate = Path::new(program);
    if candidate.is_file() {
        return OsString::from(program);
    }
    let has_ext = candidate.extension().is_some();
    let exts = windows_pathext(pathext_env);
    if program.contains(['\\', '/', ':']) {
        if !has_ext {
            for ext in &exts {
                for suffix in [ext.to_ascii_lowercase(), ext.clone()] {
                    let with_ext = PathBuf::from(format!("{program}{suffix}"));
                    if with_ext.is_file() {
                        return canonicalize(&with_ext).unwrap_or(with_ext).into_os_string();
                    }
                }
            }
        }
        return OsString::from(program);
    }
    if let Some(paths) = path_env {
        for dir in env::split_paths(paths) {
            if has_ext {
                let full = dir.join(program);
                if full.is_file() {
                    return canonicalize(&full).unwrap_or(full).into_os_string();
                }
            } else {
                if let Some(found) = matching_file_with_ext(&dir, program, &exts) {
                    return found.into_os_string();
                }
                let exact = dir.join(program);
                if exact.is_file() {
                    return canonicalize(&exact).unwrap_or(exact).into_os_string();
                }
            }
        }
    }
    OsString::from(program)
}

#[cfg(windows)]
fn resolve_windows_executable(program: &str) -> OsString {
    resolve_windows_executable_in(
        program,
        env::var_os("PATH").as_deref(),
        env::var_os("PATHEXT").as_deref(),
    )
}

pub fn default_editor() -> &'static str {
    if cfg!(windows) { "notepad" } else { "vi" }
}

/// Split an `EDITOR`/`VISUAL` command line without letting POSIX `shlex` strip Windows backslashes.
pub fn parse_editor_command(spec: &str) -> Option<(OsString, Vec<String>)> {
    #[cfg(windows)]
    {
        let (program, args) = split_windows_command(spec)?;
        Some((resolve_executable(&program), args))
    }
    #[cfg(not(windows))]
    {
        let parts = shlex::split(spec)?;
        let (program, args) = parts.split_first()?;
        Some((OsString::from(program), args.to_vec()))
    }
}

#[cfg(any(windows, test))]
fn split_windows_command(spec: &str) -> Option<(String, Vec<String>)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    if Path::new(trimmed).is_file() {
        return Some((trimmed.to_owned(), Vec::new()));
    }
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = trimmed.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some('"') => {
                if ch == '\\' {
                    let mut slashes = 1usize;
                    while chars.peek() == Some(&'\\') {
                        chars.next();
                        slashes += 1;
                    }
                    if chars.peek() == Some(&'"') {
                        for _ in 0..slashes / 2 {
                            current.push('\\');
                        }
                        if slashes % 2 == 1 {
                            chars.next();
                            current.push('"');
                        }
                    } else {
                        for _ in 0..slashes {
                            current.push('\\');
                        }
                    }
                } else if ch == '"' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch.is_whitespace() {
                    if in_token {
                        parts.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else if ch == '"' || (ch == '\'' && !in_token) {
                    quote = Some(ch);
                    in_token = true;
                } else {
                    current.push(ch);
                    in_token = true;
                }
            }
            Some(_) => unreachable!(),
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_token {
        parts.push(current);
    }
    let mut iter = parts.into_iter();
    let program = iter.next()?;
    Some((program, iter.collect()))
}

/// Keeps a child process and its descendants together so timeouts and cancellations terminate the
/// whole tree, while allowing `disarm()` to let detached background jobs outlive a clean exit.
pub struct ProcessTree {
    #[cfg(unix)]
    pgid: Option<u32>,
    #[cfg(windows)]
    job: Option<windows_job::Job>,
}

impl ProcessTree {
    pub fn configure(cmd: &mut Command) {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.as_std_mut().process_group(0);
        }
        #[cfg(not(unix))]
        let _ = cmd;
    }

    pub fn attach(child: &Child) -> Self {
        #[cfg(unix)]
        {
            Self { pgid: child.id() }
        }
        #[cfg(windows)]
        {
            Self {
                job: child.raw_handle().and_then(windows_job::Job::attach),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = child;
            Self {}
        }
    }

    /// Release ownership without terminating descendants (used after clean child exit).
    pub fn disarm(mut self) {
        #[cfg(unix)]
        {
            self.pgid = None;
        }
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            job.release();
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pgid.take() {
            // SAFETY: negative PID addresses the child's own process group created by configure().
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            job.terminate();
        }
    }
}

#[cfg(windows)]
mod windows_job {
    use std::ffi::c_void;

    type Handle = *mut c_void;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInfo {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInfo {
        basic: BasicLimitInfo,
        io_info: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attrs: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            class: u32,
            info: *const c_void,
            length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    pub(super) struct Job(Handle);

    // SAFETY: Win32 job handles are process-wide kernel handles with no thread affinity.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub(super) fn attach(process: Handle) -> Option<Self> {
            // SAFETY: null pointers request an unnamed job with default security descriptor.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let job = Self(handle);
            let _ = job.set_limit_flags(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
            // SAFETY: job and process are live Win32 handles.
            let assigned = unsafe { AssignProcessToJobObject(job.0, process) };
            if assigned == 0 {
                return None;
            }
            Some(job)
        }

        fn set_limit_flags(&self, flags: u32) -> bool {
            let mut info = ExtendedLimitInfo::default();
            info.basic.limit_flags = flags;
            // SAFETY: info matches Win32 JOBOBJECT_EXTENDED_LIMIT_INFORMATION layout and size.
            unsafe {
                SetInformationJobObject(
                    self.0,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&raw const info).cast(),
                    std::mem::size_of::<ExtendedLimitInfo>() as u32,
                ) != 0
            }
        }

        pub(super) fn release(self) {
            // Clear kill-on-close so detached background jobs can survive a clean exit.
            let _ = self.set_limit_flags(0);
            // SAFETY: closing our owned job handle after clearing kill-on-close.
            unsafe {
                CloseHandle(self.0);
            }
            std::mem::forget(self);
        }

        pub(super) fn terminate(self) {
            // SAFETY: terminates all processes assigned to our owned job handle, then closes it.
            unsafe {
                TerminateJobObject(self.0, 1);
                CloseHandle(self.0);
            }
            std::mem::forget(self);
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: fallback cleanup if Job is dropped directly during failed attach().
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_verbatim_simplification_preserves_long_and_reserved_paths() {
        assert_eq!(
            simplify_windows_verbatim(PathBuf::from(r"\\?\C:\Users\demo\repo")),
            PathBuf::from(r"C:\Users\demo\repo")
        );
        assert_eq!(
            simplify_windows_verbatim(PathBuf::from(r"\\?\UNC\server\share\dir")),
            PathBuf::from(r"\\server\share\dir")
        );
        let long = PathBuf::from(format!(r"\\?\C:\{}", "a".repeat(260)));
        assert_eq!(simplify_windows_verbatim(long.clone()), long);
        let reserved = PathBuf::from(r"\\?\C:\dir\CON.txt");
        assert_eq!(simplify_windows_verbatim(reserved.clone()), reserved);
        let trailing_dot = PathBuf::from(r"\\?\C:\dir\name.");
        assert_eq!(
            simplify_windows_verbatim(trailing_dot.clone()),
            trailing_dot
        );
    }

    #[test]
    fn remote_windows_path_allows_local_verbatim_drives_only() {
        assert!(!is_remote_windows_path(Path::new(r"C:\Users\demo\a.png")));
        assert!(!is_remote_windows_path(Path::new(
            r"\\?\C:\Users\demo\a.png"
        )));
        assert!(is_remote_windows_path(Path::new(r"\\server\share\a.png")));
        assert!(is_remote_windows_path(Path::new("//server/share/a.png")));
        assert!(is_remote_windows_path(Path::new(
            r"\\?\UNC\server\share\a.png"
        )));
        assert!(is_remote_windows_path(Path::new(r"\\.\pipe\demo")));
    }

    #[test]
    fn windows_editor_command_keeps_backslashes_and_quotes() {
        assert_eq!(
            split_windows_command(r#""C:\Program Files\VS Code\bin\code.cmd" --wait -n"#),
            Some((
                r"C:\Program Files\VS Code\bin\code.cmd".into(),
                vec!["--wait".into(), "-n".into()],
            ))
        );
        assert_eq!(
            split_windows_command(r"C:\Windows\notepad.exe"),
            Some((r"C:\Windows\notepad.exe".into(), vec![]))
        );
        assert_eq!(
            split_windows_command(r"'C:\My Tools\edit.exe' --flag"),
            Some((r"C:\My Tools\edit.exe".into(), vec!["--flag".into()]))
        );
        assert_eq!(split_windows_command(r#""unterminated"#), None);
    }

    #[test]
    fn windows_pathext_resolves_cmd_shims() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize(dir.path()).unwrap();
        let shim = root.join("demo.cmd");
        fs::write(&shim, "@echo off\r\n").unwrap();
        let path_env = env::join_paths([&root]).unwrap();
        assert_eq!(
            resolve_windows_executable_in("demo", Some(&path_env), None),
            shim.as_os_str()
        );
        assert_eq!(
            resolve_windows_executable_in("missing_tool", Some(&path_env), None),
            OsString::from("missing_tool")
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn process_tree_terminates_descendants_on_drop() {
        let mut cmd = Command::new(crate::shell::pwsh().await.unwrap());
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let tree = ProcessTree::attach(&child);
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        drop(tree);
        let status = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(!status.success());
    }
}
