//! A normal repaint only needs the bottom of a saved command's output. Avoid keeping a second
//! copy of multi-megabyte logs in memory when the user searches or scrolls through history.
use super::{Language, Tone, clean, wrap};
use std::{
    cell::RefCell,
    fs::{File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    time::SystemTime,
};

const MAX_BYTES: usize = 8_100_000;
const CHUNK: usize = 64 * 1024;
const CACHE_ROWS: usize = 256;
type Row = (String, Tone);

#[derive(PartialEq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Stamp {
    fn new(meta: Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

struct Cache {
    stamp: Stamp,
    width: usize,
    korean: bool,
    complete: bool,
    rows: Vec<Row>,
}

pub(super) struct Saved {
    path: PathBuf,
    cache: RefCell<Option<Cache>>,
}

impl Saved {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            cache: RefCell::default(),
        }
    }

    // Rows are in reverse order to match the bottom-up scrollback renderer.
    pub fn rows(&self, width: usize, limit: usize, indent: &str, ui: Language) -> Option<Vec<Row>> {
        let stamp = Stamp::new(self.path.symlink_metadata().ok()?)?;
        let korean = matches!(ui, Language::Korean);
        if let Some(cache) = self.cache.borrow().as_ref()
            && cache.stamp == stamp
            && cache.width == width
            && cache.korean == korean
            && (cache.complete || cache.rows.len() >= limit)
        {
            return Some(cache.rows.iter().take(limit).cloned().collect());
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let mut file = options.open(&self.path).ok()?;
        if Stamp::new(file.metadata().ok()?)? != stamp {
            return None;
        }
        let body = read_body(&mut file, stamp.len, limit, korean).ok()?;
        let mut rows = Vec::new();
        'lines: for line in body.lines().rev() {
            for (i, part) in wrap(line, width).into_iter().enumerate().rev() {
                rows.push((format!("{indent}{part}"), Tone::ToolOutput.wrapped(i > 0)));
                if rows.len() == limit {
                    break 'lines;
                }
            }
        }
        let cached = rows.len().min(CACHE_ROWS);
        *self.cache.borrow_mut() = Some(Cache {
            stamp,
            width,
            korean,
            complete: cached == rows.len() && rows.len() < limit,
            rows: rows[..cached].to_vec(),
        });
        Some(rows)
    }
}

fn read_body(file: &mut File, len: u64, limit: usize, korean: bool) -> io::Result<String> {
    let oversized = len > MAX_BYTES as u64;
    let tail_limit = if oversized {
        MAX_BYTES / 2
    } else {
        len as usize
    };
    let mut tail = Vec::new();
    let mut lines = 0;
    while tail.len() < tail_limit {
        let count = (tail_limit - tail.len()).min(CHUNK.max(tail.len()));
        let old = tail.len();
        tail.resize(old + count, 0);
        tail.copy_within(..old, count);
        file.seek(SeekFrom::Start(len - tail.len() as u64))?;
        file.read_exact(&mut tail[..count])?;
        lines += tail[..count].iter().filter(|&&b| b == b'\n').count();
        // Discard the partial first line, so a wrapped row never starts in the middle of a glyph.
        if lines > limit && (tail.len() as u64) < len {
            let start = tail.iter().position(|&b| b == b'\n').unwrap() + 1;
            let text = clean(&String::from_utf8_lossy(&tail[start..]));
            if text.lines().take(limit).count() == limit {
                return Ok(text);
            }
        }
    }
    if !oversized {
        return Ok(clean(&String::from_utf8_lossy(&tail)));
    }
    let mut head = vec![0; MAX_BYTES / 2];
    file.rewind()?;
    file.read_exact(&mut head)?;
    if let Some(chunk) = head.utf8_chunks().last() {
        let trim = chunk.invalid().len();
        head.truncate(head.len() - trim);
    }
    let skip = tail
        .iter()
        .take(3)
        .take_while(|&&b| b & 0xc0 == 0x80)
        .count();
    let omitted = len - (head.len() + tail.len() - skip) as u64;
    let marker = if korean {
        format!("… [{omitted}바이트 생략] …")
    } else {
        format!("… [{omitted} bytes omitted] …")
    };
    let first = clean(&String::from_utf8_lossy(&head));
    let last = clean(&String::from_utf8_lossy(&tail[skip..]));
    Ok(format!("{first}\n{marker}\n{last}"))
}
