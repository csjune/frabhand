use super::{Command, Prepared, Purpose};
use std::env;

pub(super) fn available() -> bool {
    env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|p| p.join("bash").is_file()))
}

pub(super) fn prepare(text: &str, purpose: Purpose) -> Prepared {
    let (program, flag) = match purpose {
        Purpose::Hook => ("sh", "-c"),
        Purpose::Interactive => (if available() { "bash" } else { "sh" }, "-lc"),
    };
    let mut command = Command::new(program);
    command.args([flag, text]);
    Prepared {
        command,
        source: None,
    }
}
