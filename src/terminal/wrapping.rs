//! First-fit wrapping for ordinary prose. Keep grapheme and punctuation rules in the general path.
use textwrap::{core::Fragment, wrap_algorithms::wrap_first_fit};

#[derive(Debug)]
struct Piece(usize);

impl Fragment for Piece {
    fn width(&self) -> f64 {
        self.0 as f64
    }

    fn whitespace_width(&self) -> f64 {
        0.0
    }

    fn penalty_width(&self) -> f64 {
        0.0
    }
}

pub(super) fn paragraph(text: &str, columns: usize, share_separator: bool) -> Option<Vec<String>> {
    // Amortize splitting on longer lines, but bound the temporary fragment list on large tool output.
    if !(96..=8192).contains(&text.len())
        || columns < 4
        || !text.is_ascii()
        || text.starts_with(' ')
        || text.ends_with(' ')
    {
        return None;
    }
    let gutter = usize::from(share_separator);
    let mut pieces = Vec::new();
    for word in text.split(' ') {
        if word.is_empty()
            || word.len() >= columns
            || word.starts_with([')', ']', '}', ',', '.', ':', ';', '!', '?'])
            || word.ends_with(['(', '[', '{'])
        {
            return None;
        }
        // Plain rows can start with a separator. Markdown instead reserves one
        // gutter cell per row, so count the separator as part of each word.
        if !share_separator && !pieces.is_empty() {
            pieces.push(Piece(1));
        }
        pieces.push(Piece(word.len() + gutter));
    }
    if text.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    let lines = wrap_first_fit(&pieces, &[(columns + gutter) as f64]);
    let mut rows = Vec::with_capacity(lines.len());
    let (mut start, mut offset) = (0, 0);
    for line in lines {
        let width: usize = line.iter().map(|p| p.0).sum();
        // An uncharged separator belongs to the next source slice for copy and search.
        let end = (offset + width.min(columns)).min(text.len());
        rows.push(text[start..end].to_owned());
        offset += width;
        start = end;
    }
    Some(rows)
}

#[test]
fn prose_matches_grapheme_wrapping_on_both_sides_of_word_boundaries() {
    for sentence in [
        "abc def ghi jkl",
        "a brief note: words, with punctuation!",
        "alpha-beta and (gamma)",
    ] {
        let text = [sentence; 12].join(" ");
        for width in 12..=80 {
            for share in [true, false] {
                let rows = super::wrap_text(&text, width, share);
                if width > 12 {
                    assert!(paragraph(&text, width, share).is_some());
                }
                assert_eq!(rows, super::wrap_graphemes(&text, width, share));
            }
        }
    }
}
