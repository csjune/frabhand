//! Map matches back to the original UTF-8 byte ranges, even for lowercase expansions and soft wraps.
use super::Tone;
use std::ops::Range;

#[derive(Default)]
pub(super) struct Find {
    pub marks: Vec<(usize, Range<usize>, usize)>,
    pub total: usize,
    pub selected: usize,
}

impl Find {
    pub fn new(log: &[(String, Tone)], query: &str, index: usize) -> Self {
        let mut hits = Self::default();
        if query.is_empty() {
            return hits;
        }
        let query = query.to_lowercase();
        let mut text = String::new();
        let mut positions = Vec::new();
        for (row, (line, tone)) in log.iter().enumerate() {
            let prefix = tone.prefix_len(line);
            for (at, ch) in line[prefix..].char_indices() {
                let start = prefix + at;
                for lower in ch.to_lowercase() {
                    text.push(lower);
                    positions.extend(std::iter::repeat_n(
                        (row, start, start + ch.len_utf8()),
                        lower.len_utf8(),
                    ));
                }
            }
            if matches!(log.get(row + 1), Some((_, Tone::Wrapped { .. }))) {
                continue;
            }
            for (at, _) in text.match_indices(&query) {
                for &(r, start, end) in &positions[at..at + query.len()] {
                    if let Some((last, range, n)) = hits.marks.last_mut()
                        && *last == r
                        && *n == hits.total
                    {
                        range.end = end;
                    } else {
                        hits.marks.push((r, start..end, hits.total));
                    }
                }
                hits.total += 1;
            }
            positions.clear();
            text.clear();
        }
        if hits.total > 0 {
            hits.selected = hits.total - 1 - index % hits.total;
        }
        hits
    }
}

#[test]
fn search_finds_every_occurrence_including_across_soft_wraps() {
    let log = super::gutter("가AB가ab\n가\nab", &Tone::User, 6, 40);
    let hits = Find::new(&log, "가ab", 0);
    assert_eq!((hits.total, hits.selected), (2, 1));
    assert_eq!(Find::new(&log, "가ab", 1).selected, 0);
    let mut text = String::new();
    for (r, range, _) in hits.marks {
        text.push_str(&log[r].0[range]);
    }
    assert_eq!(text, "가AB가ab");
    assert_eq!(
        Find::new(&[("İx".into(), Tone::Plain)], "x", 0).marks[0].1,
        2..3
    );
}
