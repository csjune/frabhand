//! Bounded workspace search for @file completion.

use std::{collections::VecDeque, path::Path};

fn allowed(name: &str) -> bool {
    !name.starts_with('.') && !matches!(name, "node_modules" | "__pycache__" | "target")
}

pub(super) fn file_matches(cwd: &Path, home: &Path, query: &str) -> Vec<String> {
    let query: String = query.to_lowercase().chars().take(120).collect();
    let cwd = frabhand::platform::strip_verbatim(cwd.to_owned());
    let extra = crate::interactive::folders::list(home, &cwd);
    let home = frabhand::platform::canonicalize(home).ok();
    let mut queue = VecDeque::from([(cwd.clone(), 0, false)]);
    for folder in extra {
        let path = std::path::PathBuf::from(folder);
        if path != cwd
            && !home.as_ref().is_some_and(|h| path.starts_with(h))
            && path.is_dir()
            && frabhand::platform::canonicalize(&path).as_ref().ok() == Some(&path)
        {
            queue.push_back((path, 0, true));
        }
    }
    let mut matches = Vec::new();
    let mut checked = 0;
    while let Some((path, depth, outside)) = queue.pop_front() {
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
                Ok(kind) if kind.is_dir() && depth < 8 => {
                    queue.push_back((path, depth + 1, outside))
                }
                Ok(kind) if kind.is_file() => {
                    let display = if outside {
                        Some(path.as_path())
                    } else {
                        path.strip_prefix(&cwd).ok()
                    };
                    if let Some(relative) = display.and_then(Path::to_str)
                        && !relative.contains(char::is_control)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn file_menu_is_shallow_first_bounded_and_never_enters_the_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let root = frabhand::platform::canonicalize(tmp.path()).unwrap();
        let home = root.join("profile");
        for name in [
            "target",
            "node_modules",
            ".hidden",
            "__pycache__",
            "profile",
        ] {
            let dir = root.join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("secret.txt"), "").unwrap();
        }
        let sub = root.join("deep");
        fs::create_dir(&sub).unwrap();
        for i in 0..35 {
            fs::write(sub.join(format!("hit-{i}")), "").unwrap();
        }
        fs::write(root.join("aaa-HIT"), "").unwrap();
        fs::write(root.join(".gitignore"), "aaa-HIT\n").unwrap();
        let names = file_matches(&root, &home, "hit");
        assert_eq!(names.len(), 12);
        assert_eq!(names[0], "aaa-HIT");
        assert!(names.is_sorted());
        assert!(file_matches(&root, &home, "secret").is_empty());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&home, root.join("alias")).unwrap();
            std::os::unix::fs::symlink(home.join("secret.txt"), root.join("secret-link")).unwrap();
            assert!(file_matches(&root, &home, "secret").is_empty());
        }
    }

    #[test]
    fn file_menu_keeps_the_depth_boundary_and_unicode_case_matching() {
        let tmp = tempfile::tempdir().unwrap();
        let mut dir = tmp.path().to_owned();
        for i in 1..=9 {
            dir.push(format!("level{i}"));
            fs::create_dir(&dir).unwrap();
            if i >= 8 {
                fs::write(dir.join(format!("한글FILE{i}.rs")), "").unwrap();
            }
        }
        let found = file_matches(tmp.path(), &tmp.path().join("profile"), "한글file");
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with("한글FILE8.rs"));
    }
}

#[test]
fn additional_roots_are_project_local_and_never_follow_a_replaced_directory() {
    use crate::interactive::folders::{change, list};
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let base = frabhand::platform::canonicalize(tmp.path()).unwrap();
    let home = base.join("home");
    let cwd = base.join("project");
    let extra = base.join("shared files");
    let other = base.join("other");
    for dir in [&home, &cwd, &extra, &other] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(extra.join("needle.txt"), b"").unwrap();
    change(&home, &cwd, "'../shared files'", false).unwrap();
    change(&home, &cwd, "../shared files", false).unwrap();
    assert_eq!(list(&home, &cwd).len(), 1);
    assert_eq!(
        file_matches(&cwd, &home, "needle"),
        [extra.join("needle.txt").to_str().unwrap()]
    );
    assert!(file_matches(&other, &home, "needle").is_empty());
    assert!(change(&home, &cwd, ".", false).is_err());
    assert!(change(&home, &cwd, "../home", false).is_err());
    change(&home, &cwd, "../other", false).unwrap();
    fs::rename(&extra, base.join("gone")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&other, &extra).unwrap();
    fs::write(other.join("needle.txt"), b"").unwrap();
    assert_eq!(file_matches(&cwd, &home, "needle").len(), 1);
    change(&home, &cwd, extra.to_str().unwrap(), true).unwrap();
    assert_eq!(list(&home, &cwd), [other.to_str().unwrap()]);
}
