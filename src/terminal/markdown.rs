//! Keep style spans separate from text so selection, reflow, clipboard and search never
//! see escape codes. Parse at reply time, not once per frame.
use super::{Tone, clean, layout::cells, wrap_text};
use pulldown_cmark::{Alignment, Event, LinkType, Options, Parser, Tag, TagEnd};
use std::{borrow::Cow, ops::Range};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Ink {
    #[default]
    Text,
    Marker,
    Code,
    Key,
    Keycap,
    String,
    Number,
    Rule,
    Comment,
    Added,
    Removed,
    Error,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub underline: bool,
    pub ink: Ink,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Span {
    pub range: Range<usize>,
    pub style: Style,
}

// A cell can move and split across rows on resize. Clip styles to the source fragment
// before translating its byte offsets, never to the padding or a literal border glyph.
fn copy_spans(source: &[Span], range: Range<usize>, dest: usize, bold: bool, out: &mut Vec<Span>) {
    let start = source.partition_point(|s| s.range.end <= range.start);
    let mut pos = range.start;
    let header = Style {
        bold: true,
        ..Style::default()
    };
    let at = |i| dest + (i - range.start);
    for span in source[start..]
        .iter()
        .take_while(|s| s.range.start < range.end)
    {
        if bold && pos < span.range.start {
            out.push(Span {
                range: at(pos)..at(span.range.start),
                style: header,
            });
        }
        pos = span.range.end.min(range.end);
        out.push(Span {
            range: at(span.range.start.max(range.start))..at(pos),
            style: Style {
                bold: bold || span.style.bold,
                ..span.style
            },
        });
    }
    if bold && pos < range.end {
        out.push(Span {
            range: at(pos)..at(range.end),
            style: header,
        });
    }
}

// Mark only parser-generated prefixes. Literal bullets and quote glyphs in pasted code
// must not change the wrap width or inject a synthetic prefix into search and copy.
fn marker(out: &mut String, spans: &mut Vec<Span>, prefix: &str) {
    if prefix.is_empty() {
        return;
    }
    let start = out.len();
    out.push_str(prefix);
    spans.push(Span {
        range: start..out.len(),
        style: Style {
            ink: Ink::Marker,
            italic: prefix.contains('▌'),
            ..Style::default()
        },
    });
}

// Rich reserves four columns per quote level even though only two contain a visible marker.
fn quote_padding(leader: &str) -> usize {
    leader.matches('▌').count() * 2
}

struct List {
    next: Option<u64>,
    width: usize,
    base: usize,
}

// Code must reach the asynchronous syntax worker without any quote markers. Insert them
// when translating offsets for the current viewport, just like table padding and borders.
enum Block {
    Table(Table),
    Code {
        range: Range<usize>,
        prefix: String,
    },
    Images {
        range: Range<usize>,
        placeholders: Vec<Range<usize>>,
    },
}

// Keep cell offsets in the searchable, unpadded reply so resizing needs no Markdown reparse.
struct Table {
    range: Range<usize>,
    align: Vec<Alignment>,
    cells: Vec<Range<usize>>,
    prefix: String,
}

impl Table {
    fn column_widths(&self, text: &str, columns: usize) -> Option<(Vec<usize>, bool, bool)> {
        let count = self.align.len();
        let room = columns.saturating_sub(cells(&self.prefix) + quote_padding(&self.prefix));
        let mut widths = vec![1; count];
        for (i, range) in self.cells.iter().enumerate() {
            let widest = text[range.clone()]
                .split('\n')
                .map(cells)
                .max()
                .unwrap_or(0);
            widths[i % count] = widths[i % count].max(widest);
        }
        // Reserve enough space for a wide glyph before giving up the grid.
        let glyph = super::layout::min_columns(&text[self.range.clone()]);
        let minimum: usize = widths.iter().map(|w| (*w).min(glyph)).sum();
        let boxed = room > minimum + 3 * count;
        let room = room.saturating_sub(if boxed { 4 } else { 0 });
        let padded = room >= minimum + 3 * (count - 1);
        let gap = if padded { 3 } else { 1 };
        let mut space = room.saturating_sub(gap * (count - 1));
        if space < minimum {
            return None;
        }
        // Short columns keep their natural width; long columns share the remaining space.
        let mut order: Vec<_> = (0..count).collect();
        order.sort_unstable_by_key(|&i| widths[i]);
        for (n, i) in order.into_iter().enumerate() {
            widths[i] = widths[i].min(space / (count - n));
            space -= widths[i];
        }
        Some((widths, padded, boxed))
    }

    fn render(
        &self,
        text: &str,
        source: &[Span],
        columns: usize,
        out: &mut String,
        spans: &mut Vec<Span>,
    ) {
        let Some((widths, padded, boxed)) = self.column_widths(text, columns) else {
            // Even a compact grid would lose wide characters. Let the transcript wrap the text.
            copy_spans(source, self.range.clone(), out.len(), false, spans);
            out.push_str(&text[self.range.clone()]);
            return;
        };
        let divider = |out: &mut String, spans: &mut Vec<Span>| {
            let start = out.len();
            out.push('│');
            spans.push(Span {
                range: start..out.len(),
                style: Style {
                    ink: Ink::Rule,
                    ..Style::default()
                },
            });
        };
        let border = |out: &mut String, spans: &mut Vec<Span>, l: &str, m: &str, r: &str| {
            marker(out, spans, &self.prefix);
            let start = out.len();
            out.push_str(l);
            let rule: Vec<_> = widths
                .iter()
                .map(|w| "─".repeat(*w + if boxed { 2 } else { 0 }))
                .collect();
            out.push_str(&rule.join(m));
            out.push_str(r);
            spans.push(Span {
                range: start..out.len(),
                style: Style {
                    ink: Ink::Rule,
                    ..Style::default()
                },
            });
            out.push('\n');
        };
        if boxed {
            border(out, spans, "┌", "┬", "┐");
        }
        for (r, row) in self.cells.chunks(widths.len()).enumerate() {
            if boxed && r > 0 {
                border(out, spans, "├", "┼", "┤");
            }
            let lines: Vec<_> = row
                .iter()
                .zip(&widths)
                .map(|(range, &w)| {
                    let mut start = range.start;
                    let mut fragments = Vec::new();
                    for line in text[range.clone()].split('\n') {
                        for (i, piece) in wrap_text(line, w, true).into_iter().enumerate() {
                            // A word separator at the right edge is padding, not an indent.
                            let skip = usize::from(
                                i > 0 && piece.starts_with(' ') && !text[..start].ends_with(' '),
                            );
                            fragments.push(start + skip..start + piece.len());
                            start += piece.len();
                        }
                        start += 1;
                    }
                    fragments
                })
                .collect();
            let height = lines.iter().map(Vec::len).max().unwrap_or(1);
            for y in 0..height {
                marker(out, spans, &self.prefix);
                for (i, parts) in lines.iter().enumerate() {
                    // Rich aligns a short heading to the bottom of a multiline header.
                    let row = if boxed && r == 0 {
                        y.checked_sub(height - parts.len())
                    } else {
                        Some(y)
                    };
                    let part = row.and_then(|line| parts.get(line));
                    if i > 0 || boxed {
                        divider(out, spans);
                        if !boxed && i + 1 == lines.len() && part.is_none_or(Range::is_empty) {
                            continue;
                        }
                        if padded {
                            out.push(' ');
                        }
                    }
                    let range = part.cloned().unwrap_or_default();
                    let part = &text[range.clone()];
                    let pad = widths[i] - cells(part);
                    let left = match if r == 0 && boxed {
                        Alignment::Center
                    } else {
                        self.align[i]
                    } {
                        Alignment::Right => pad,
                        Alignment::Center => pad / 2,
                        _ => 0,
                    };
                    out.extend(std::iter::repeat_n(' ', left));
                    copy_spans(source, range, out.len(), r == 0, spans);
                    out.push_str(part);
                    if boxed || i + 1 < lines.len() {
                        out.extend(std::iter::repeat_n(' ', pad - left + usize::from(padded)));
                    }
                }
                if boxed {
                    divider(out, spans);
                }
                out.push('\n');
            }
            if !boxed && r == 0 {
                border(out, spans, "", if padded { "─┼─" } else { "┼" }, "");
            }
        }
        if boxed {
            border(out, spans, "└", "┴", "┘");
        }
    }
}

struct Layout {
    width: usize,
    first: Option<&'static str>,
    limit: usize,
    rows: Vec<(String, Tone)>,
}

pub struct Markdown {
    layouts: std::cell::RefCell<Vec<Layout>>,
    text: String,
    blocks: Vec<Block>,
    spans: Vec<Span>,
    pending: super::syntax::Pending,
}

impl Markdown {
    pub fn refresh(&mut self) -> bool {
        let changed = self.pending.apply(&mut self.spans);
        if changed {
            self.layouts.get_mut().clear();
        }
        changed
    }
    #[cfg(test)]
    pub fn wait(&mut self) {
        self.layouts.get_mut().clear();
        self.pending.wait(&mut self.spans)
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    #[cfg(test)]
    pub fn plain(&self) -> &str {
        self.text.trim_matches('\n')
    }

    #[cfg(test)]
    pub fn render(&self, columns: usize) -> String {
        self.formatted(columns).0.trim_matches('\n').to_owned()
    }

    fn formatted(&self, columns: usize) -> (Cow<'_, str>, Cow<'_, [Span]>) {
        if self.blocks.is_empty() {
            return (Cow::Borrowed(&self.text), Cow::Borrowed(&self.spans));
        }
        let mut out = String::new();
        let mut spans = Vec::new();
        let copy = |range: Range<usize>, out: &mut String, spans: &mut Vec<Span>| {
            copy_spans(&self.spans, range.clone(), out.len(), false, spans);
            out.push_str(&self.text[range]);
        };
        let mut pos = 0;
        for block in &self.blocks {
            let range = match block {
                Block::Table(t) => &t.range,
                Block::Code { range, .. } | Block::Images { range, .. } => range,
            };
            copy(pos..range.start, &mut out, &mut spans);
            match block {
                Block::Table(t) => t.render(&self.text, &self.spans, columns, &mut out, &mut spans),
                Block::Images { placeholders, .. } => {
                    // Rich emits image placeholders before the enclosing paragraph. Reflow
                    // the combined line so a wide prefix cannot clip the last word or URL.
                    for image in placeholders {
                        out.push_str(&self.text[image.clone()]);
                        out.push(' ');
                    }
                    let mut at = range.start;
                    for image in placeholders {
                        copy(at..image.start, &mut out, &mut spans);
                        at = image.end;
                    }
                    copy(at..range.end, &mut out, &mut spans);
                }
                Block::Code { prefix, .. } => {
                    let mut at = range.start;
                    for line in self.text[range.clone()].split_inclusive('\n') {
                        marker(&mut out, &mut spans, prefix);
                        copy(at..at + line.len(), &mut out, &mut spans);
                        at += line.len();
                    }
                }
            }
            pos = range.end;
        }
        copy(pos..self.text.len(), &mut out, &mut spans);
        (Cow::Owned(out), Cow::Owned(spans))
    }

    #[cfg(test)]
    pub(super) fn rows(&self, width: usize, limit: usize) -> Vec<(String, Tone)> {
        self.block_rows(width, limit, Some(super::REPLY_START))
    }
    pub(super) fn block_rows(
        &self,
        width: usize,
        limit: usize,
        first: Option<&'static str>,
    ) -> Vec<(String, Tone)> {
        // Retain just two viewport tails for resizing. Never cache a full search or selection.
        if limit > 128 || width > 512 || (self.text.len() < 1024 && self.blocks.is_empty()) {
            return self.layout(width, limit, first);
        }
        let mut layouts = self.layouts.borrow_mut();
        if let Some(i) = layouts
            .iter()
            .position(|l| l.width == width && l.first == first)
        {
            let cached = &layouts[i];
            if cached.limit >= limit || cached.rows.len() < cached.limit {
                return cached.rows[cached.rows.len().saturating_sub(limit)..].to_vec();
            }
            layouts.remove(i);
        }
        let rows = self.layout(width, limit, first);
        if layouts.len() == 2 {
            layouts.remove(0);
        }
        layouts.push(Layout {
            width,
            first,
            limit,
            rows: rows.clone(),
        });
        rows
    }

    fn layout(
        &self,
        width: usize,
        limit: usize,
        first: Option<&'static str>,
    ) -> Vec<(String, Tone)> {
        let room = width.saturating_sub(4).max(1);
        let (text, spans) = self.formatted(room);
        // Remove the final block separator, not an empty block on either side of it.
        let content = text
            .strip_suffix("\n\n")
            .unwrap_or_else(|| text.trim_end_matches('\n'));
        // Only wrap logical lines that can reach the viewport. Scroll, search and copy
        // request the full set, with identical byte offsets and continuation markers.
        let mut rows = Vec::new();
        let mut line_end = content.len();
        for line in content.rsplit('\n') {
            if rows.len() == limit {
                break;
            }
            let line_start = line_end - line.len();
            let mut end = line_end;
            line_end = line_start.saturating_sub(1);
            let next = spans.partition_point(|s| s.range.end <= line_start);
            let prefix = spans
                .get(next)
                .filter(|s| s.range.start == line_start && s.style.ink == Ink::Marker)
                .map(|s| &text[s.range.clone()]);
            if prefix == Some("\n") {
                rows.push((String::new(), Tone::Plain));
                continue;
            }
            let minimum = super::layout::min_columns(line);
            let leader = prefix.filter(|p| cells(p) + minimum <= room).unwrap_or("");
            let hanging = leader.replace(|c| c != '▌' && c != ' ', " ");
            let body = &line[leader.len()..];
            let available = (room - cells(leader))
                .saturating_sub(quote_padding(leader))
                .max(minimum)
                .min(room);
            for (i, part) in wrap_text(body, available, true)
                .into_iter()
                .enumerate()
                .rev()
            {
                if rows.len() == limit {
                    break;
                }
                let pos = end - part.len();
                let prefix = if let Some(lead) = first
                    && line_start == 0
                    && i == 0
                {
                    lead
                } else if part.is_empty() && leader.is_empty() {
                    " │"
                } else {
                    " │  "
                };
                let space = i > 0
                    && part.starts_with(' ')
                    && text.as_bytes().get(pos.wrapping_sub(1)) != Some(&b' ');
                let part = if space { &part[1..] } else { &part };
                let mut row_spans = Vec::new();
                let mut row = String::from(prefix);
                marker(
                    &mut row,
                    &mut row_spans,
                    if i == 0 { leader } else { &hanging },
                );
                // A word separator exactly at the right edge shares the last indent cell.
                // Keep it once in the logical line, not as an extra space on the screen.
                let start = row.len() - usize::from(space);
                if let Some(leader) = row_spans.last_mut() {
                    leader.range.end = start;
                }
                copy_spans(&spans, pos..end, start, false, &mut row_spans);
                row.push_str(part);
                rows.push((
                    row,
                    if i == 0 {
                        Tone::Reply(row_spans)
                    } else {
                        Tone::Wrapped {
                            inner: Box::new(Tone::Reply(row_spans)),
                            body: Some(start),
                        }
                    },
                ));
                end = pos;
            }
        }
        rows.reverse();
        rows
    }
}

pub fn markdown(source: &str) -> Markdown {
    cached(source, &mut super::syntax::Cache::default(), 0)
}

// Only ordered lists need lookahead: the last item's number sets the marker
// width for every sibling. Count nested lists independently, in document order.
fn ordered_widths(source: &str, options: Options) -> impl Iterator<Item = usize> + use<> {
    let mut lists = Vec::new();
    let mut last = Vec::new();
    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(Tag::List(n)) => lists.push(n.map(|first| {
                last.push(first);
                last.len() - 1
            })),
            Event::Start(Tag::Item) => {
                if let Some(Some(i)) = lists.last() {
                    last[*i] += 1;
                }
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
            }
            _ => (),
        }
    }
    last.into_iter()
        .map(|n| n.saturating_sub(1).to_string().len())
}

// FreeHand prints a blank, unthreaded line when an entire Markdown fragment is invisible.
// Mark the newline itself so table reflow relocates it without inserting a placeholder in copies.
fn empty_block(out: &mut String, spans: &mut Vec<Span>) {
    marker(out, spans, "\n");
    out.push('\n');
}

fn starts_fragment(source: &str, start: usize) -> bool {
    let before = source[..start].trim_end_matches(' ');
    before.is_empty() || before.ends_with("\n\n")
}

// Rich strips the outside of a fragment, not indentation or blank lines within a fence.
// Trim before the highlighter receives its byte offsets.
fn trim_fence(text: &mut String, start: usize, standalone: bool) {
    text.truncate(start + text[start..].trim_end().len());
    if standalone {
        let prefix = text[start..]
            .split_inclusive('\n')
            .take_while(|line| line.trim().is_empty());
        let leading = prefix.map(str::len).sum::<usize>();
        text.drain(start..start + leading);
    }
}

fn visible(text: &str) -> String {
    // Normalize after parsing: an NBSP in the source is not Markdown indentation.
    let text = clean(text);
    if text.contains('\u{a0}') {
        text.replace('\u{a0}', " ")
    } else {
        text
    }
}

pub(super) fn cached(source: &str, cache: &mut super::syntax::Cache, offset: usize) -> Markdown {
    let source = clean(source);
    let mut out = String::new();
    let mut lists = Vec::new();
    let mut widths = None;
    let mut code = None;
    let mut pending = super::syntax::Pending::default();
    let mut style = Style::default();
    let mut previous = Vec::new();
    let mut link = None;
    let mut spans = Vec::new();
    let gap = |out: &mut String| {
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
    };
    let mut quote = 0usize;
    let mut blocks = Vec::new();
    let mut indent = String::new();
    let mut images = Vec::new();
    let mut paragraph = None;
    let mut placeholders = Vec::new();
    let mut table = None;
    let mut cell_start = 0;
    let newline = |s: &mut String| {
        if !s.ends_with('\n') && !s.is_empty() {
            s.push('\n');
        }
    };
    // Keep [x], [X] and [ ] as authored, including the case of the check mark.
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let mut keycaps = 0usize;
    for (ev, range) in Parser::new_ext(&source, options).into_offset_iter() {
        if matches!(
            ev,
            Event::End(TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::TableCell)
        ) {
            keycaps = 0;
        }
        if matches!(
            ev,
            Event::Start(
                Tag::Strong
                    | Tag::Emphasis
                    | Tag::Strikethrough
                    | Tag::Link { .. }
                    | Tag::Heading { .. }
                    | Tag::BlockQuote(_)
            )
        ) {
            previous.push(style);
        }
        if !indent.is_empty()
            && table.is_none()
            && code.is_none()
            && (out.is_empty() || out.ends_with('\n'))
            && matches!(
                ev,
                Event::Code(_) | Event::Text(_) | Event::Start(Tag::Image { .. })
            )
        {
            marker(&mut out, &mut spans, &indent);
        }
        match ev {
            Event::Start(Tag::Heading { level, .. }) => {
                newline(&mut out);
                style.bold = true;
                style.underline = level == pulldown_cmark::HeadingLevel::H1;
                style.italic |= style.underline;
            }
            Event::End(TagEnd::Heading(_)) => {
                newline(&mut out);
                if quote == 0 {
                    gap(&mut out);
                }
                style = previous.pop().unwrap();
            }
            Event::Start(Tag::Strong) if link.is_none() => style.bold = true,
            Event::Start(Tag::Emphasis) => style.italic = true,
            Event::Start(Tag::Strikethrough) => style.strike = true,
            Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough) => {
                style = previous.pop().unwrap();
            }
            Event::Start(Tag::Paragraph) if indent.is_empty() => paragraph = Some(out.len()),
            Event::Start(Tag::Image { dest_url, .. }) => {
                images.push((out.len(), dest_url));
                out.push_str("🌆 ");
            }
            Event::End(TagEnd::Image) => {
                if let Some((start, url)) = images.pop() {
                    if out.len() == start + "🌆 ".len() {
                        // Never fetch a resource or print its embedded data or signed query.
                        if url
                            .get(..5)
                            .is_some_and(|s| s.eq_ignore_ascii_case("data:"))
                        {
                            out.push_str("[embedded image]");
                        } else {
                            let path = url.split(['?', '#']).next().unwrap_or("");
                            let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                            out.push_str(&clean(name));
                        }
                    }
                    if paragraph.is_some() && images.is_empty() {
                        placeholders.push(start..out.len());
                    }
                }
            }
            Event::Start(Tag::Link {
                dest_url,
                link_type,
                ..
            }) => {
                style.underline = true;
                style.ink = Ink::Key;
                link = Some((dest_url, link_type));
            }
            Event::End(TagEnd::Link) => {
                style = previous.pop().unwrap();
                if let Some((url, kind)) = link.take().filter(|(url, _)| !url.is_empty()) {
                    out.push_str(" (");
                    let start = out.len();
                    if kind == LinkType::Email {
                        out.push_str("mailto:");
                    }
                    out.push_str(&clean(&url).replace(' ', "%20"));
                    spans.push(Span {
                        range: start..out.len(),
                        style: Style {
                            ink: Ink::Comment,
                            ..style
                        },
                    });
                    out.push(')');
                }
            }
            Event::Start(Tag::List(n)) => {
                newline(&mut out);
                let width = if n.is_some() {
                    let widths = widths.get_or_insert_with(|| ordered_widths(&source, options));
                    widths.next().unwrap() + 2
                } else {
                    2
                };
                lists.push(List {
                    next: n,
                    width,
                    base: indent.len(),
                });
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                newline(&mut out);
                if indent.is_empty() && quote == 0 {
                    gap(&mut out);
                }
            }
            Event::Start(Tag::Item) => {
                newline(&mut out);
                let list = lists.last_mut().unwrap();
                let mut lead = indent.clone();
                if let Some(n) = list.next.as_mut() {
                    lead.push_str(&format!("{:<width$}", format!("{n}."), width = list.width));
                    *n += 1;
                } else {
                    lead.push_str("- ");
                }
                marker(&mut out, &mut spans, &lead);
                indent.extend(std::iter::repeat_n(' ', list.width));
            }
            Event::End(TagEnd::Item) => {
                newline(&mut out);
                indent.truncate(lists.last().unwrap().base);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                newline(&mut out);
                if !lists.is_empty() && starts_fragment(&source, range.start) {
                    gap(&mut out);
                }
                code = Some((out.len(), kind, offset + range.start));
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((start, kind, fence)) = code.take() {
                    if quote == 0 && lists.is_empty() {
                        let standalone = starts_fragment(&source, fence - offset);
                        trim_fence(&mut out, start, standalone);
                        if standalone && out.len() == start {
                            empty_block(&mut out, &mut spans);
                            continue;
                        }
                    }
                    let info = match kind {
                        pulldown_cmark::CodeBlockKind::Fenced(lang) => lang,
                        _ => "".into(),
                    };
                    // A named syntax uses plain text as its base. This also matches Rich's
                    // fallback for an unknown language or a highlight that misses its budget.
                    let ink = if let Some(rx) = cache.submit(fence, &info, &out[start..]) {
                        pending.push(start, rx);
                        style.ink
                    } else {
                        Ink::Code
                    };
                    if start < out.len() {
                        if !indent.is_empty() {
                            blocks.push(Block::Code {
                                range: start..out.len(),
                                prefix: indent.clone(),
                            });
                        }
                        spans.push(Span {
                            range: start..out.len(),
                            style: Style { ink, ..style },
                        });
                    }
                }
                newline(&mut out);
                if quote == 0 {
                    gap(&mut out);
                }
            }
            Event::Start(Tag::BlockQuote(_)) => {
                newline(&mut out);
                quote += 1;
                indent.push_str("▌ ");
                style.ink = Ink::Comment;
                style.italic = true;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                newline(&mut out);
                quote -= 1;
                indent.truncate(indent.len() - "▌ ".len());
                style = previous.pop().unwrap();
                if quote == 0 && lists.is_empty() {
                    gap(&mut out);
                }
            }
            Event::Start(Tag::Table(align)) => {
                newline(&mut out);
                table = Some(Table {
                    range: out.len()..out.len(),
                    align,
                    cells: Vec::new(),
                    prefix: indent.clone(),
                });
            }
            Event::Start(Tag::TableRow | Tag::TableHead) => marker(&mut out, &mut spans, &indent),
            Event::Start(Tag::TableCell) => {
                if let Some(t) = &table
                    && t.cells.len() % t.align.len() != 0
                {
                    out.push_str(" │ ");
                }
                cell_start = out.len();
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(t) = &mut table {
                    t.cells.push(cell_start..out.len());
                }
            }
            Event::End(TagEnd::TableRow | TagEnd::TableHead) => out.push('\n'),
            Event::End(TagEnd::Table) => {
                if let Some(mut t) = table.take() {
                    t.range.end = out.len();
                    blocks.push(Block::Table(t));
                    if quote == 0 {
                        gap(&mut out);
                    }
                }
            }
            Event::End(TagEnd::Paragraph) => {
                if let Some(start) = paragraph.take()
                    && !placeholders.is_empty()
                {
                    let range = start..out.len();
                    if placeholders.as_slice() != std::slice::from_ref(&range) {
                        blocks.push(Block::Images {
                            range,
                            placeholders: std::mem::take(&mut placeholders),
                        });
                    } else {
                        placeholders.clear();
                    }
                }
                newline(&mut out);
                if quote == 0 {
                    // A loose item contains separate paragraphs; Rich renders them as blocks.
                    if let Some(list) = lists.last() {
                        indent.truncate(list.base);
                    }
                    gap(&mut out);
                }
            }
            Event::InlineHtml(s) if s.as_ref() == "<kbd>" => keycaps += 1,
            Event::InlineHtml(s) if s.as_ref() == "</kbd>" => keycaps = keycaps.saturating_sub(1),
            Event::InlineHtml(s)
                if table.is_some()
                    && ["<br>", "<br/>", "<br />"]
                        .iter()
                        .any(|tag| s.eq_ignore_ascii_case(tag)) =>
            {
                out.push('\n')
            }
            Event::Code(s) => {
                let start = out.len();
                out.push_str(&visible(&s));
                spans.push(Span {
                    range: start..out.len(),
                    style: Style {
                        ink: Ink::Code,
                        ..style
                    },
                });
            }
            // A raw HTML block may contain many Event::Html lines, including comment bodies.
            Event::Start(Tag::HtmlBlock)
                if indent.is_empty() && starts_fragment(&source, range.start) =>
            {
                empty_block(&mut out, &mut spans);
            }
            Event::Text(s) => {
                // Character references can decode to controls after cleaning the source.
                let start = out.len();
                out.push_str(&visible(&s));
                if code.is_none() && start != out.len() {
                    let mut style = style;
                    if keycaps > 0 {
                        style.bold = true;
                        style.ink = Ink::Keycap;
                    }
                    if style != Style::default() {
                        spans.push(Span {
                            range: start..out.len(),
                            style,
                        });
                    }
                }
            }
            Event::SoftBreak => out.push(' '),
            Event::HardBreak => newline(&mut out),
            Event::Rule => {
                newline(&mut out);
                marker(&mut out, &mut spans, &indent);
                spans.push(Span {
                    range: out.len()..out.len() + 3,
                    style: Style {
                        ink: Ink::Rule,
                        ..style
                    },
                });
                out.push_str("---\n\n");
            }
            _ => (),
        }
    }
    Markdown {
        layouts: Default::default(),
        text: out,
        pending,
        blocks,
        spans,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn viewport_cache_survives_resize_and_shorter_tail_while_full_copy_stays_exact() {
        let source = "**한글** hello world ".repeat(200);
        let md = markdown(&source);
        for (width, limit, first) in [
            (80, 32, true),
            (80, 23, true),
            (48, 30, false),
            (120, 10, true),
            (48, 9, false),
            (80, 100, true),
            (80, usize::MAX, true),
        ] {
            let first = first.then_some(super::super::REPLY_START);
            let actual = md.block_rows(width, limit, first);
            let expected = md.layout(width, limit, first);
            assert_eq!(actual.len(), expected.len());
            for ((a, _), (b, _)) in actual.iter().zip(&expected) {
                assert_eq!(a, b);
            }
            assert!(md.layouts.borrow().len() <= 2);
        }
    }

    #[test]
    fn word_after_exact_fit_keeps_all_cells_and_closing_punctuation() {
        let rows = markdown("Name code first end.").rows(8, 20);
        let pieces: Vec<_> = rows.iter().map(|(s, _)| s.trim_end()).collect();
        assert_eq!(
            pieces,
            [" ╭─ Name", " │  code", " │  firs", " │  t", " │  end."]
        );
        assert_eq!(
            wrap_text("wrap correctly in a terminal.", 28, true),
            ["wrap correctly in a ", "terminal."]
        );
    }

    #[test]
    fn reflow_places_headers_at_the_bottom_and_drops_wrap_separators() {
        let table = markdown("| Name code | B |\n|---|---|\n| abcd ef | 1 |");
        assert_eq!(
            table.render(12),
            concat!(
                "┌──────┬───┐\n│ Name │   │\n│ code │ B │\n├──────┼───┤\n",
                "│ abcd │ 1 │\n│ ef   │   │\n└──────┴───┘"
            )
        );
    }

    #[test]
    fn inline_image_prefixes_reflow_with_their_paragraph_and_preserve_link_offsets() {
        let reply = markdown(
            "[guide](path) ![map](./one.png) then ![](https://example.org/two.png?q=1) **end**",
        );
        let (text, spans) = reply.formatted(80);
        assert_eq!(text.trim_end(), "🌆 map 🌆 two.png guide (path)  then  end");
        assert_eq!(&text[spans[0].range.clone()], "guide");
        assert!(spans[0].style.underline);
        assert_eq!(&text[spans[1].range.clone()], "path");
        assert_eq!(&text[spans[2].range.clone()], "end");
        assert!(spans[2].style.bold);
        for width in 12..=60 {
            let rows = reply.rows(width, usize::MAX);
            assert!(rows.iter().all(|(line, _)| cells(line) <= width));
            let joined: String = rows.iter().map(|(s, t)| &s[t.body_range(s)]).collect();
            assert_eq!(joined, text.trim_end());
        }
    }

    #[test]
    fn wrapped_table_cells_keep_styles_on_text_not_borders() {
        let md = markdown("| **A** | B |\n|---|---|\n| **한글입니다** | `x│y`<br>*끝* |");
        for width in 10..40 {
            let (text, spans) = md.formatted(width);
            let mut bold = String::new();
            let mut code = String::new();
            let mut italic = String::new();
            let mut end = 0;
            for span in spans.iter() {
                assert!(end <= span.range.start);
                let piece = &text[span.range.clone()];
                if span.style.bold {
                    bold.push_str(piece);
                }
                if span.style.ink == Ink::Code {
                    code.push_str(piece);
                }
                if span.style.italic {
                    italic.push_str(piece);
                }
                end = span.range.end;
            }
            assert_eq!(bold, "AB한글입니다");
            assert_eq!(code, "x│y");
            assert_eq!(italic, "끝");
        }
    }

    #[test]
    fn links_expose_destinations_without_injecting_terminal_controls() {
        let reply = markdown("> [**guide**](https://example.org/&#27;[2J) after\n\nnormal");
        assert!(reply.plain().starts_with("▌ guide (https://example.org/"));
        assert!(!reply.plain().contains('\x1b'));
        let last = reply.spans.last().unwrap();
        assert!(last.style.italic && !last.style.underline && !last.style.bold);
        assert_eq!(&reply.text[last.range.clone()], " after");
        assert!(reply.plain().ends_with("\n\nnormal"));
    }

    #[test]
    fn task_text_keycaps_and_non_breaking_spaces_match_rich() {
        let source = "- [x] first\n- [ ] second\n  - [X] nested";
        assert_eq!(markdown(source).plain(), source);
        let reply =
            markdown("<kbd>Ctrl</kbd> + <kbd>한글</kbd> &nbsp; `a\u{a0}b`\n\n<kbd>test\n\nout");
        assert_eq!(reply.plain(), "Ctrl + 한글   a b\n\ntest\n\nout");
        let keycaps: Vec<_> = reply
            .spans
            .iter()
            .filter(|s| s.style.ink == Ink::Keycap && s.style.bold)
            .map(|s| &reply.text[s.range.clone()])
            .collect();
        assert_eq!(keycaps, ["Ctrl", "한글", "test"]);
        assert_eq!(markdown("`<kbd>`</kbd>").plain(), "<kbd>");
    }

    #[test]
    fn empty_blocks_do_not_draw_gutters_or_leak_html_comment_lines() {
        let rows = |s: &str| {
            markdown(s)
                .rows(60, 50)
                .into_iter()
                .map(|(s, _)| s)
                .collect::<Vec<_>>()
        };
        for block in [
            "<!-- first\nhidden text\n-->",
            "<div>hidden</div>",
            "```py\n\n  \n```",
            "```\n```",
        ] {
            assert_eq!(rows(block), [""]);
            assert_eq!(
                rows(&format!("start\n\n{block}\n\nend")),
                [" ╭─ start", " │", "", " │", " │  end"]
            );
        }
        assert_eq!(rows("before <!-- note --> after"), [" ╭─ before  after"]);
        assert_eq!(rows("```html\n<!-- note -->\n```"), [" ╭─ <!-- note -->"]);
        assert_eq!(
            rows("start\n\n```text\n\n    block\n\n    next\n\n```\n\nend"),
            [
                " ╭─ start",
                " │",
                " │      block",
                " │",
                " │      next",
                " │",
                " │  end"
            ]
        );
    }

    #[test]
    fn ordered_list_width_is_local_to_each_list() {
        let md = markdown("9. one\n   1. nested\n10. two\n\nend\n\n1. last");
        assert_eq!(
            md.plain(),
            "9.  one\n    1. nested\n10. two\n\nend\n\n1. last"
        );
    }

    #[test]
    fn container_prefixes_survive_quotes_tables_fences_and_narrow_viewports() {
        let source = concat!(
            "> ## Hello\n>\n> - one\n> - two\n>   - sub\n> - end\n>\n",
            "> ```rust\n> let answer = 42;\n> echo()\n> ```\n>\n",
            "> | A | B |\n> |---|---|\n> | x | y |\n\n",
            "- first\n  > quoted text\n- last\n\nnormal",
        );
        let mut reply = markdown(source);
        reply.wait();
        let text = reply.render(80);
        assert!(
            text.starts_with("▌ Hello\n▌ - one\n▌ - two\n▌   - sub\n▌ - end\n"),
            "{text}"
        );
        assert!(text.contains("▌ let answer = 42;\n▌ echo()\n▌ ┌"));
        assert!(text.ends_with("- first\n  ▌ quoted text\n- last\n\nnormal"));
        for width in 8..=80 {
            let rows = reply.rows(width, usize::MAX);
            let mut digits = String::new();
            for (line, tone) in rows {
                assert!(cells(&line) <= width, "{width}: {line}");
                let Tone::Reply(spans) = tone.base() else {
                    unreachable!()
                };
                let mut end = 0;
                for span in spans {
                    assert!(span.range.start >= end, "{width}: {line}");
                    let part = &line[span.range.clone()];
                    if span.style.ink == Ink::Number {
                        digits.push_str(part);
                    }
                    end = span.range.end;
                }
            }
            assert_eq!(digits, "42");
        }
    }

    #[test]
    fn image_fallback_link_targets_and_html_stay_plain_and_local() {
        assert_eq!(markdown("![](logo.png)").plain(), "🌆 logo.png");
        assert_eq!(
            markdown("a ![**diagram**](file:///no-file) b").plain(),
            "a 🌆 diagram b"
        );
        assert_eq!(
            markdown("![](data:image/png;base64,AAAA)").plain(),
            "🌆 [embedded image]"
        );
        assert_eq!(markdown("![](a&#27;[2J.png)").plain(), "🌆 a.png");
        assert_eq!(
            markdown("<a@example.org> [local](<a b>)").plain(),
            "a@example.org (mailto:a@example.org) local (a%20b)"
        );
        assert_eq!(
            markdown("press <kbd>Ctrl</kbd> `<br>`").plain(),
            "press Ctrl <br>"
        );
        assert_eq!(markdown("```html\n<b>test</b>\n```").plain(), "<b>test</b>");
        let link = markdown("[**guide**](./guide)");
        assert!(link.spans[0].style.underline && !link.spans[0].style.bold);
        let mut unknown = markdown("```unknown-lang\nunformatted\n```");
        unknown.wait();
        assert_eq!(unknown.spans[0].style.ink, Ink::Text);
        let rule = markdown("a\n\n---\n\nb");
        assert_eq!(rule.spans[0].style.ink, Ink::Rule);
    }

    #[test]
    fn short_viewports_keep_the_same_wrapping_and_style_offsets_as_full_history() {
        let reply = markdown(&"**한글입니다** `inline` word word word\n\n".repeat(200));
        let rows = |limit| {
            reply
                .rows(17, limit)
                .into_iter()
                .map(|(line, tone)| {
                    let Tone::Reply(spans) = tone.base() else {
                        unreachable!()
                    };
                    let pieces = spans
                        .iter()
                        .map(|s| line[s.range.clone()].to_owned())
                        .collect::<Vec<_>>();
                    (line, pieces)
                })
                .collect::<Vec<_>>()
        };
        let all = rows(usize::MAX);
        for count in 0..15 {
            assert_eq!(rows(count), all[all.len() - count..]);
        }
    }

    #[test]
    fn comments_and_operators_follow_the_fence_language() {
        let text = "```rust\n#[test]\n/* fn\n한글 */ let s = \"//\";\n```\n\n```py\nx = 42 // 2 # ok\n```\n";
        let mut reply = markdown(text);
        reply.wait();
        let pieces = |ink| {
            reply
                .spans
                .iter()
                .filter(|s| s.style.ink == ink)
                .map(|s| &reply.text[s.range.clone()])
                .collect::<Vec<_>>()
        };
        assert_eq!(pieces(Ink::Comment), ["/* fn", "한글 */", "# ok"]);
        assert_eq!(pieces(Ink::Key), ["let"]);
        assert_eq!(pieces(Ink::Number), ["42", "2"]);
        let mut reply = markdown("```diff\n+한글\n-old\n```");
        reply.wait();
        assert!(reply.spans[0].style.ink == Ink::Added && reply.spans[1].style.ink == Ink::Removed);
    }
    #[test]
    fn styles_follow_hangul_across_wrapping_and_reflowed_tables() {
        let content = concat!(
            "## 확인\n\n| A | B |\n|---|---|\n| C | D |\n\n",
            "**테스트 중입니다** `샘플`\n\n```rust\nlet n = 42;\n```"
        );
        let mut reply = markdown(content);
        reply.wait();
        for width in 8..=84 {
            let (mut bold, mut code, mut number) = (String::new(), String::new(), String::new());
            for (line, tone) in reply.rows(width, 80) {
                assert!(cells(&line) <= width);
                let Tone::Reply(spans) = tone.base() else {
                    unreachable!()
                };
                for span in spans {
                    let piece = &line[span.range.clone()];
                    if span.style.bold {
                        bold.push_str(piece);
                    }
                    if span.style.ink == Ink::Code {
                        code.push_str(piece);
                    }
                    if span.style.ink == Ink::Number {
                        number.push_str(piece);
                    }
                }
            }
            assert!(bold.starts_with("확인") && bold.ends_with("테스트 중입니다"));
            assert_eq!(code, "샘플");
            assert_eq!(number, "42");
        }
    }
}
