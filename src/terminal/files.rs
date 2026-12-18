//! Bounded workspace search for @file completion.

use std::{collections::VecDeque, path::Path};

fn allowed(name: &str) -> bool {
    !name.starts_with('.') && !matches!(name, "node_modules" | "__pycache__" | "target")
}

pub(super) fn file_matches(cwd: &Path, home: &Path, query: &str) -> Vec<String> {
    let query: String = query.to_lowercase().chars().take(120).collect();
    let home = home.canonicalize().ok();
    let mut queue = VecDeque::from([(cwd.to_owned(), 0)]);
    let mut matches = Vec::new();
    let mut checked = 0;
    while let Some((path, depth)) = queue.pop_front() {
        for file in std::fs::read_dir(path).into_iter().flatten().flatten() {
            let name = file.file_name();
            if !name.to_str().is_some_and(allowed) {
                continue;
            }
            checked += 1;
            if checked > 4_000 || matches.len() >= 30 {
                break;
            }
            let path = file.path();
            if home.as_ref() == Some(&path) {
                continue;
            }
            match file.file_type() {
                Ok(kind) if kind.is_dir() && depth < 8 => queue.push_back((path, depth + 1)),
                Ok(kind) if kind.is_file() => {
                    if let Some(relative) = path.strip_prefix(cwd).ok().and_then(Path::to_str)
                        && relative.to_lowercase().contains(&query)
                    {
                        matches.push(relative.to_owned());
                    }
                }
                _ => (),
            }
        }
        if checked > 4_000 || matches.len() >= 30 {
            break;
        }
    }
    matches.sort();
    matches.truncate(12);
    matches
}
