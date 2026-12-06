//! The Markdown toolbar and list auto-continuation, as pure functions over the editor's
//! UTF-16 text.
//!
//! Every operation is expressed as a single [`Edit`] (one replaced range plus the
//! selection to leave afterwards), so each toolbar click is exactly one undo step.
//! Positions are UTF-16 code units, which is what the editor's selection uses, and the
//! line breaks written are lone `\r`, which is what the editor stores.

use crate::line_endings::{is_break, skip_break};

#[derive(Debug, PartialEq, Eq)]
pub struct Edit {
    /// Range of the current text to replace.
    pub start: usize,
    pub end: usize,
    pub text: Vec<u16>,
    /// Selection to set once the replacement is in place.
    pub sel_start: usize,
    pub sel_len: usize,
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn concat(parts: &[&[u16]]) -> Vec<u16> {
    parts.concat()
}

pub fn find_line_start(text: &[u16], index: usize) -> usize {
    if index == 0 {
        return 0;
    }
    text[..index].iter().rposition(|&c| is_break(c)).map_or(0, |i| i + 1)
}

pub fn find_line_end(text: &[u16], from: usize) -> usize {
    text[from..].iter().position(|&c| is_break(c)).map_or(text.len(), |i| from + i)
}

/// Zero-based number of the line `index` is on, counted the way the footer counts lines
/// ([`crate::line_endings::count_lines`]).
pub fn line_index_at(text: &[u16], index: usize) -> usize {
    crate::line_endings::count_lines(&text[..find_line_start(text, index)]) - 1
}

/// Where zero-based line `n` starts, or the last line's start when there are fewer lines.
pub fn line_start_of(text: &[u16], n: usize) -> usize {
    let mut start = 0;
    for _ in 0..n {
        let end = find_line_end(text, start);
        if end >= text.len() {
            break;
        }
        start = skip_break(text, end);
    }
    start
}

/// Bold / italic / strikethrough / inline code: wrap the selection (keeping the original
/// text selected), or insert a placeholder and select it so typing replaces it.
pub fn wrap_selection(text: &[u16], start: usize, len: usize, prefix: &str, suffix: &str, placeholder: &str) -> Edit {
    let (prefix, suffix) = (w(prefix), w(suffix));
    let inner = if len > 0 { text[start..start + len].to_vec() } else { w(placeholder) };
    Edit {
        start,
        end: start + len,
        text: concat(&[&prefix, &inner, &suffix]),
        sel_start: start + prefix.len(),
        sel_len: inner.len(),
    }
}

/// The longest run of backticks in `units`.
fn longest_backtick_run(units: &[u16]) -> usize {
    units.split(|&c| c != b'`' as u16).map(<[u16]>::len).max().unwrap_or(0)
}

/// Inline code: like [`wrap_selection`], but with as many backticks as it takes for the
/// selection's own backticks not to close the span early (one more than its longest
/// run), and a space inside each end when the selection starts or ends with a backtick
/// — CommonMark strips one such space from each end, so the code reads unchanged.
pub fn inline_code(text: &[u16], start: usize, len: usize) -> Edit {
    let inner = if len > 0 { text[start..start + len].to_vec() } else { w("コード") };
    let ticks = "`".repeat(longest_backtick_run(&inner) + 1);
    let pad = if inner.first() == Some(&(b'`' as u16)) || inner.last() == Some(&(b'`' as u16)) { " " } else { "" };
    let (prefix, suffix) = (w(&format!("{ticks}{pad}")), w(&format!("{pad}{ticks}")));
    Edit {
        start,
        end: start + len,
        text: concat(&[&prefix, &inner, &suffix]),
        sel_start: start + prefix.len(),
        sel_len: inner.len(),
    }
}

/// Link / image: `[text](url)` with the `url` part selected afterwards, so a URL already
/// on the clipboard can be pasted straight over it. `\`, `[` and `]` in the selection
/// are escaped, or a `]` in it would end the label early and leave no link at all.
pub fn insert_link(
    text: &[u16],
    start: usize,
    len: usize,
    opening: &str,
    text_placeholder: &str,
    url_placeholder: &str,
) -> Edit {
    let (opening, close_label, close_url) = (w(opening), w("]("), w(")"));
    let label = if len > 0 {
        text[start..start + len]
            .iter()
            .flat_map(|&c| {
                let escape = [b'\\' as u16, b'[' as u16, b']' as u16].contains(&c);
                escape.then_some(b'\\' as u16).into_iter().chain([c])
            })
            .collect()
    } else {
        w(text_placeholder)
    };
    let url = w(url_placeholder);
    Edit {
        start,
        end: start + len,
        sel_start: start + opening.len() + label.len() + close_label.len(),
        sel_len: url.len(),
        text: concat(&[&opening, &label, &close_label, &url, &close_url]),
    }
}

/// Heading / bulleted list / numbered list / quote: prefix the start of each line the
/// selection touches (only the caret's line when `single_line_only`).
pub fn prefix_lines(
    text: &[u16],
    start: usize,
    len: usize,
    single_line_only: bool,
    prefix_for: impl Fn(usize) -> String,
) -> Edit {
    let (block_start, block_end) = line_block(text, start, len, single_line_only);

    let mut prefixed = Vec::new();
    for (line_index, (i, line_end)) in lines_in(text, block_start, block_end).enumerate() {
        if line_index > 0 {
            prefixed.push(b'\r' as u16);
        }
        prefixed.extend(w(&prefix_for(line_index)));
        prefixed.extend_from_slice(&text[i..line_end]);
    }

    let caret = if len == 0 { start + w(&prefix_for(0)).len() } else { block_start + prefixed.len() };
    Edit { start: block_start, end: block_end, text: prefixed, sel_start: caret, sel_len: 0 }
}

/// The whole lines the selection touches, as (start of the first, end of the last —
/// before its line break). Only the caret's line when `single_line_only` or `len == 0`.
fn line_block(text: &[u16], start: usize, len: usize, single_line_only: bool) -> (usize, usize) {
    let selection_end = start + len;
    let mut block_start = find_line_start(text, start);

    // A selection whose first character is the break ending this line doesn't touch
    // this line at all — begin at the next one.
    if len > 0 {
        let first_line_end = find_line_end(text, block_start);
        if first_line_end <= start {
            block_start = skip_break(text, first_line_end);
        }
    }

    let block_end = if single_line_only || len == 0 {
        find_line_end(text, block_start)
    } else {
        let mut end = block_start;
        loop {
            let line_end = find_line_end(text, end);
            end = line_end;
            if line_end >= text.len() {
                break;
            }
            let next = skip_break(text, line_end);
            if next >= selection_end {
                break;
            }
            end = next;
        }
        end
    };
    (block_start, block_end)
}

/// (start, end) of each line in a block from [`line_block`]; ends exclude the break.
fn lines_in(text: &[u16], block_start: usize, block_end: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut next = Some(block_start);
    std::iter::from_fn(move || {
        let i = next?;
        let line_end = find_line_end(text, i).min(block_end);
        next = (line_end < block_end).then(|| skip_break(text, line_end));
        Some((i, line_end))
    })
}

/// Spaces one Tab adds to a list item. Four nests under both `- ` and `N. ` (whose
/// content starts at column 2 and 3) without reaching code-block indentation.
const INDENT: usize = 4;

/// Tab / Shift+Tab on list items: indents every line the selection touches by
/// [`INDENT`] spaces, or removes up to that many. Blank lines inside a multi-line
/// selection are left alone, as [`toggle_task`] leaves them. `None` when any other line is
/// not a list item, or no line is, so the key keeps its ordinary meaning there. A caret
/// moves with its text; a selection becomes the whole lines afterwards.
pub fn indent_lines(text: &[u16], start: usize, len: usize, outdent: bool) -> Option<Edit> {
    let (block_start, block_end) = line_block(text, start, len, false);
    let mut out = Vec::new();
    let mut caret = start;
    let mut any_item = false;
    for (line_index, (i, line_end)) in lines_in(text, block_start, block_end).enumerate() {
        if line_index > 0 {
            out.push(b'\r' as u16);
        }
        let line = &text[i..line_end];
        if len > 0 && is_blank(line) {
            out.extend_from_slice(line);
            continue;
        }
        let marker = list_marker(line)?;
        any_item = true;
        let new_line_start = block_start + out.len();
        if outdent {
            let removed = marker.indent.min(INDENT);
            out.extend_from_slice(&text[i + removed..line_end]);
            if len == 0 {
                caret = new_line_start + (start - i).saturating_sub(removed);
            }
        } else {
            out.extend(w(&" ".repeat(INDENT)));
            out.extend_from_slice(&text[i..line_end]);
            if len == 0 {
                caret = start + INDENT;
            }
        }
    }
    if !any_item {
        return None;
    }
    let (sel_start, sel_len) = if len == 0 { (caret, 0) } else { (block_start, out.len()) };
    Some(Edit { start: block_start, end: block_end, text: out, sel_start, sel_len })
}

/// Puts a heading marker of `level` on the caret's line. A marker the outline reads as a
/// heading ([`atx_heading_level`], after up to three spaces) is replaced together with the
/// space or tab after it, keeping the indentation, rather than stacked under the new one.
pub fn set_heading(text: &[u16], start: usize, level: usize) -> Edit {
    let line_start = find_line_start(text, start);
    let line_end = find_line_end(text, line_start);
    let line = &text[line_start..line_end];

    let existing = block_indent(line).and_then(|indent| Some((indent, atx_heading_level(&line[indent..])?)));
    let (from, existing_len) = match existing {
        // The separator, when the line goes on past the #s.
        Some((indent, hashes)) => (line_start + indent, hashes + usize::from(line.len() > indent + hashes)),
        None => (line_start, 0),
    };
    let marker = w(&format!("{} ", "#".repeat(level)));
    let caret = from + marker.len();
    Edit { start: from, end: from + existing_len, text: marker, sel_start: caret, sel_len: 0 }
}

/// The spaces in front of `line`'s first character when there are at most three; `None`
/// at four or more, where CommonMark reads the line as indented code.
fn block_indent(line: &[u16]) -> Option<usize> {
    let spaces = line.iter().take(4).take_while(|&&c| c == b' ' as u16).count();
    (spaces < 4).then_some(spaces)
}

/// The level of the ATX heading `rest` (a line from its first non-space) starts: 1 to 6
/// `#`s, then a space, a tab or the end of the line. The one place a heading marker is
/// read: the heading buttons and the outline both go through it.
fn atx_heading_level(rest: &[u16]) -> Option<usize> {
    let level = rest.iter().take(7).take_while(|&&c| c == b'#' as u16).count();
    ((1..=6).contains(&level) && rest.get(level).is_none_or(|&c| is_space_or_tab(c))).then_some(level)
}

/// Whether `line` is blank as CommonMark reads it: nothing but spaces and tabs. A blank
/// line does not end a list, so the list commands leave it alone inside a selection.
fn is_blank(line: &[u16]) -> bool {
    line.iter().all(|&c| is_space_or_tab(c))
}

/// The line breaks to put before/after an inserted block so it stands on its own line
/// (and, with `blank_line`, has an empty line on each side — Markdown needs that for a
/// table or rule to render as one).
fn boundary(text: &[u16], index: usize, before: bool, blank_line: bool) -> Vec<u16> {
    if (before && index == 0) || (!before && index == text.len()) {
        return Vec::new();
    }
    let adjacent_is_break = if before { is_break(text[index - 1]) } else { is_break(text[index]) };
    let s = match (blank_line, adjacent_is_break) {
        (false, true) => "",
        (false, false) => "\r",
        (true, true) => "\r",
        (true, false) => "\r\r",
    };
    w(s)
}

/// Horizontal rule / table: insert `block` as its own paragraph, replacing any selection,
/// and select it.
pub fn insert_block(text: &[u16], start: usize, len: usize, block: &str, blank_line: bool) -> Edit {
    let end = start + len;
    let leading = boundary(text, start, true, blank_line);
    let trailing = boundary(text, end, false, blank_line);
    let block = w(block);
    Edit {
        start,
        end,
        sel_start: start + leading.len(),
        sel_len: block.len(),
        text: concat(&[&leading, &block, &trailing]),
    }
}

/// Fenced code block around the selection (or a placeholder), with the inside selected.
/// The fence is longer than any backtick run inside (three at least), so a fence in the
/// selection cannot close the block early.
pub fn code_block(text: &[u16], start: usize, len: usize) -> Edit {
    let end = start + len;
    let inner = if len > 0 { text[start..end].to_vec() } else { w("コード") };
    let leading = boundary(text, start, true, false);
    let trailing = boundary(text, end, false, false);
    let fence = "`".repeat((longest_backtick_run(&inner) + 1).max(3));
    let (open, close) = (w(&format!("{fence}\r")), w(&format!("\r{fence}")));
    Edit {
        start,
        end,
        sel_start: start + leading.len() + open.len(),
        sel_len: inner.len(),
        text: concat(&[&leading, &open, &inner, &close, &trailing]),
    }
}

/// The largest number an ordered list item can have: CommonMark allows 1 to 9 digits.
const MAX_LIST_NUMBER: u32 = 999_999_999;

/// What a list item starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MarkerKind {
    /// `-`, `+` or `*`.
    Bullet(u16),
    /// 1 to 9 digits, then `delimiter` (`.` or `)`).
    Ordered { number: u32, delimiter: u16 },
}

/// The start of a list item, as CommonMark reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ListItemStart {
    kind: MarkerKind,
    /// The marker's own length (`-` is 1, `10)` is 3).
    marker_len: usize,
    /// How far from the marker's start the item's content begins. Past the end of the
    /// line when the line ends right after the marker.
    content: usize,
}

/// If `rest` (a line from its first non-space) starts a list item: the marker (`-`, `+`,
/// `*`, or 1-9 digits and `.` or `)`), then 1 to 4 spaces before the content; just one
/// when there are 5 or more (the content is indented code) or the line ends after the
/// marker. The one place a list marker is read: Enter, Tab, the task toggle and the
/// outline all go through it, so they agree on what a list item is.
fn parse_list_item(rest: &[u16]) -> Option<ListItemStart> {
    let (kind, marker_len) = match rest.first().and_then(|&c| char::from_u32(c.into())) {
        Some('-' | '+' | '*') => (MarkerKind::Bullet(rest[0]), 1),
        Some('0'..='9') => {
            let digits = rest.iter().take(10).take_while(|&&c| (b'0' as u16..=b'9' as u16).contains(&c)).count();
            let delimiter = *rest.get(digits).filter(|&&c| c == b'.' as u16 || c == b')' as u16)?;
            if digits > 9 {
                return None;
            }
            // At most 9 ASCII digits: always fits.
            let number = rest[..digits].iter().fold(0u32, |n, &c| n * 10 + u32::from(c - b'0' as u16));
            (MarkerKind::Ordered { number, delimiter }, digits + 1)
        }
        _ => return None,
    };
    let spaces = rest[marker_len..].iter().take(5).take_while(|&&c| c == b' ' as u16).count();
    let content = match rest.get(marker_len) {
        None => marker_len + 1,
        Some(&c) if c == b' ' as u16 => {
            marker_len + if spaces > 4 || marker_len + spaces == rest.len() { 1 } else { spaces }
        }
        Some(_) => return None,
    };
    Some(ListItemStart { kind, marker_len, content })
}

/// A list item's prefix as the editing commands see it: indentation, a marker
/// ([`parse_list_item`]) followed by a space, and a task box (`[ ]`, `[x]`, `[X]`, then
/// a space or the end of the line) if there is one.
struct ListMarker {
    /// Leading spaces.
    indent: usize,
    item: ListItemStart,
    /// `Some(checked)` for a task item.
    task: Option<bool>,
    /// Indentation, marker and task box, up to where the item's text begins.
    len: usize,
}

impl ListMarker {
    /// The marker the next item of the same list gets (without the indentation): the
    /// same bullet, or the next number, and an unchecked box for a task. `None` when the
    /// next number would have too many digits to be a list item.
    fn next(&self) -> Option<String> {
        let mut next = match self.item.kind {
            MarkerKind::Bullet(c) => format!("{} ", char::from_u32(c.into())?),
            MarkerKind::Ordered { number, delimiter } => {
                if number >= MAX_LIST_NUMBER {
                    return None;
                }
                format!("{}{} ", number + 1, char::from_u32(delimiter.into())?)
            }
        };
        if self.task.is_some() {
            next.push_str("[ ] ");
        }
        Some(next)
    }
}

/// The list item `line` starts, at any indentation; `None` for a line that is not one,
/// including a marker with no space after it (`-` alone, `*a`) and a thematic break
/// (`- - -`, `* * *`).
fn list_marker(line: &[u16]) -> Option<ListMarker> {
    let indent = line.iter().take_while(|&&c| c == b' ' as u16).count();
    let rest = &line[indent..];
    let item = parse_list_item(rest)?;
    if rest.get(item.marker_len) != Some(&(b' ' as u16))
        || thematic_break_starts(line).is_some_and(|t| t.contains(&indent))
    {
        return None;
    }
    // A space follows the marker, so the content starts within the line.
    let content = &rest[item.content..];
    let task = task_box(content);
    let len = indent + item.content + task.map_or(0, |(_, len)| len);
    Some(ListMarker { indent, item, task: task.map(|(checked, _)| checked), len })
}

/// Length of `[ ] `.
const TASK_BOX_LEN: usize = 4;

/// `Some((checked, box length))` when `content` (a list item's text) starts with a task
/// box (`[ ] `, `[x] `, `[X] `), or is one without its trailing space (`[ ]` ending the
/// line — otherwise toggling would stack a second box on it).
fn task_box(content: &[u16]) -> Option<(bool, usize)> {
    if content.len() < TASK_BOX_LEN - 1 || content[0] != b'[' as u16 || content[2] != b']' as u16 {
        return None;
    }
    let len = match content.get(3) {
        None => TASK_BOX_LEN - 1,
        Some(&c) if c == b' ' as u16 => TASK_BOX_LEN,
        Some(_) => return None,
    };
    match char::from_u32(content[1].into()) {
        Some(' ') => Some((false, len)),
        Some('x' | 'X') => Some((true, len)),
        _ => None,
    }
}

/// Task list: flips `[ ]` ↔ `[x]` on every line the selection touches, keeping the list
/// marker; a bulleted item gets `[ ] ` after its bullet (another bullet character would
/// start a new list), a numbered item becomes `- [ ] `, and a plain line gets `- [ ] `
/// after its indentation. Blank lines inside a multi-line selection are left alone. A
/// caret moves with its text; a selection becomes the whole lines afterwards.
pub fn toggle_task(text: &[u16], start: usize, len: usize) -> Edit {
    let (block_start, block_end) = line_block(text, start, len, false);
    let mut out = Vec::new();
    let mut caret = start;
    for (line_index, (i, line_end)) in lines_in(text, block_start, block_end).enumerate() {
        if line_index > 0 {
            out.push(b'\r' as u16);
        }
        let line = &text[i..line_end];
        let indent = line.iter().take_while(|&&c| c == b' ' as u16).count();
        let rest = &line[indent..];
        if len > 0 && is_blank(line) {
            out.extend_from_slice(line);
            continue;
        }
        // The old marker's length past the indentation, and what replaces it.
        let (old_marker, new_marker) = match list_marker(line) {
            Some(m) => {
                let bullet = &rest[..m.item.content];
                let new = match (m.task, m.item.kind) {
                    (Some(checked), _) => concat(&[bullet, &w(if checked { "[ ] " } else { "[x] " })]),
                    (None, MarkerKind::Bullet(_)) => concat(&[bullet, &w("[ ] ")]),
                    (None, MarkerKind::Ordered { .. }) => w("- [ ] "),
                };
                (m.len - indent, new)
            }
            None => (0, w("- [ ] ")),
        };
        out.extend_from_slice(&line[..indent]);
        out.extend_from_slice(&new_marker);
        out.extend_from_slice(&rest[old_marker..]);
        if len == 0 {
            let content = indent + old_marker;
            let offset = start - i;
            let new_len = new_marker.len();
            caret = i + if offset < content { indent + new_len } else { offset - old_marker + new_len };
        }
    }
    let (sel_start, sel_len) = if len == 0 { (caret, 0) } else { (block_start, out.len()) };
    Edit { start: block_start, end: block_end, text: out, sel_start, sel_len }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Heading {
    pub level: usize,
    /// Where the heading's line starts, for moving the caret there.
    pub line_start: usize,
    pub title: String,
}

/// The block that hides `#` lines from the outline while it is open.
#[derive(Clone, Copy)]
enum OpenBlock {
    /// A fenced code block: the fence's character and length; it closes on a run at
    /// least as long.
    Fence(u16, usize),
    /// An HTML block of CommonMark's type 1 (`<pre>`, `<script>`, `<style>`,
    /// `<textarea>`), which runs to the first line holding any of their end tags.
    Html,
}

/// HTML block type 1's tag names. Its other types are not tracked (see `headings`).
const HTML_RAW_TAGS: [&[u8]; 4] = [b"pre", b"script", b"style", b"textarea"];

fn is_space_or_tab(c: u16) -> bool {
    c == b' ' as u16 || c == b'\t' as u16
}

/// Whether `text` starts with the ASCII `prefix`, ignoring ASCII case.
fn starts_with_ascii_ci(text: &[u16], prefix: &[u8]) -> bool {
    text.len() >= prefix.len()
        && text.iter().zip(prefix).all(|(&c, p)| u8::try_from(c).is_ok_and(|c| c.eq_ignore_ascii_case(p)))
}

/// Whether `rest` (a line from its first non-space) starts an HTML block of type 1:
/// `<` and one of the tag names, then a space, a tab, `>` or the end of the line.
fn starts_raw_html(rest: &[u16]) -> bool {
    rest.first() == Some(&(b'<' as u16))
        && HTML_RAW_TAGS.iter().any(|tag| {
            let name = &rest[1..];
            starts_with_ascii_ci(name, tag)
                && name.get(tag.len()).is_none_or(|&c| is_space_or_tab(c) || c == b'>' as u16)
        })
}

/// Whether `line` holds an end tag of HTML block type 1 (`</pre>` and the like). One pass
/// over the line and no allocation: it runs on every line of an open block.
fn ends_raw_html(line: &[u16]) -> bool {
    (0..line.len()).any(|p| {
        line[p] == b'<' as u16
            && line.get(p + 1) == Some(&(b'/' as u16))
            && HTML_RAW_TAGS.iter().any(|tag| {
                let name = &line[p + 2..];
                starts_with_ascii_ci(name, tag) && name.get(tag.len()) == Some(&(b'>' as u16))
            })
    })
}

/// The offsets in `line` from which the rest of the line is a thematic break (`- - -`,
/// `***`, `___`): those are not list items even though they can start with `- `. Found
/// once per line, from its end, so asking at each of the line's list markers stays O(1)
/// (`- - - … - a` is one line with as many markers as it likes).
fn thematic_break_starts(line: &[u16]) -> Option<std::ops::RangeInclusive<usize>> {
    let end = line.len() - line.iter().rev().take_while(|&&c| is_space_or_tab(c)).count();
    let c = *line[..end].last().filter(|&&c| b"-*_".iter().any(|&b| u16::from(b) == c))?;
    // Walking back: where the run of `c`s and blanks begins, and where the third `c` from
    // the end is (a break needs three).
    let (mut start, mut count, mut third) = (end, 0, None);
    while start > 0 && (line[start - 1] == c || is_space_or_tab(line[start - 1])) {
        start -= 1;
        if line[start] == c {
            count += 1;
            if count == 3 {
                third = Some(start);
            }
        }
    }
    Some(start..=third?)
}

/// The ATX headings (`#`..`######`) in `text`, in order, leaving out lines inside fenced
/// code blocks (``` or ~~~) and HTML blocks of type 1 (`<pre>` .. `</pre>` and the like),
/// where a `#` is code or raw HTML rather than a heading.
///
/// List items are followed far enough for a fence or a heading inside one to be read the
/// way the preview (CommonMark) reads it: a line indented at least to an item's content
/// column continues the item and is read from that column, and any other non-blank line
/// ends the item, and with it a fence or HTML block opened inside it. This is not the full
/// CommonMark algorithm, and the outline can disagree with the preview on: block quotes
/// (`> # a` is not listed), tabs in indentation or after a list marker, a lazy
/// continuation line followed by more of the item, list items that cannot interrupt a
/// paragraph, and HTML blocks other than type 1 (`<!-- # a -->` across lines, `<div>`).
pub fn headings(text: &[u16]) -> Vec<Heading> {
    let mut out = Vec::new();
    // The content columns of the list items the current line is inside, outermost first.
    let mut items: Vec<usize> = Vec::new();
    // The open block, and how many list items it is inside: it ends with the innermost.
    let mut open: Option<(OpenBlock, usize)> = None;
    let mut i = 0;
    while i <= text.len() {
        let line_end = find_line_end(text, i);
        let line = &text[i..line_end];
        let spaces = line.iter().take_while(|&&c| c == b' ' as u16).count();
        if is_blank(line) {
            // A blank line neither ends a list item nor closes a fence or a type-1 block.
        } else {
            while items.last().is_some_and(|&col| col > spaces) {
                items.pop();
            }
            if open.is_some_and(|(_, depth)| depth > items.len()) {
                open = None;
            }
            scan_line(line, i, &mut items, &mut open, &mut out);
        }
        if line_end >= text.len() {
            break;
        }
        i = skip_break(text, line_end);
    }
    out
}

/// `headings`' work on one non-blank `line` (starting at `line_start`), once the list
/// items it does not continue are gone from `items`.
fn scan_line(
    line: &[u16],
    line_start: usize,
    items: &mut Vec<usize>,
    open: &mut Option<(OpenBlock, usize)>,
    out: &mut Vec<Heading>,
) {
    if let Some((OpenBlock::Html, _)) = *open {
        if ends_raw_html(line) {
            *open = None;
        }
        return;
    }
    // From the innermost item's content column, past any list markers that start items
    // on this line (`- - # a`); `None` when what is left is indented code.
    let mut col = items.last().copied().unwrap_or(0);
    let thematic = thematic_break_starts(line);
    let rest = loop {
        let from = line.get(col..).unwrap_or(&[]);
        let Some(indent) = block_indent(from) else { break &[][..] };
        let rest = &from[indent..];
        if open.is_none()
            && !thematic.as_ref().is_some_and(|t| t.contains(&(col + indent)))
            && let Some(item) = parse_list_item(rest)
        {
            col += indent + item.content;
            items.push(col);
            continue;
        }
        break rest;
    };
    let run = |c: u16| rest.iter().take_while(|&&x| x == c).count();

    // CommonMark: a closing fence is the run and nothing but spaces after it (```js
    // inside a ``` block is code), and a backtick fence's info string has no backtick
    // (```a``` is inline code, not a fence) — so the outline matches the preview.
    let only_spaces_after = |n: usize| rest[n..].iter().all(|&x| is_space_or_tab(x));
    if let Some((OpenBlock::Fence(c, n), _)) = *open {
        if run(c) >= n && only_spaces_after(run(c)) {
            *open = None;
        }
    } else if let Some(c) = [b'`' as u16, b'~' as u16]
        .into_iter()
        .find(|&c| run(c) >= 3 && (c == b'~' as u16 || !rest[run(c)..].contains(&c)))
    {
        *open = Some((OpenBlock::Fence(c, run(c)), items.len()));
    } else if starts_raw_html(rest) {
        // The end tag can be on the opening line itself (`<pre>x</pre>`).
        if !ends_raw_html(rest) {
            *open = Some((OpenBlock::Html, items.len()));
        }
    } else if let Some(level) = atx_heading_level(rest) {
        let title = String::from_utf16_lossy(&rest[level..]);
        let title = title.trim();
        // A closing run of #s is decoration, but only after a space: `# C#` is "C#".
        let stripped = title.trim_end_matches('#');
        let title = if stripped.is_empty() || stripped.ends_with([' ', '\t']) { stripped.trim_end() } else { title };
        out.push(Heading { level, line_start, title: title.to_string() });
    }
}

/// The most headings the 見出しへ移動 menu lists. A popup menu stops accepting items
/// somewhere past a thousand (1168 measured on build 26300), and the ones after that
/// would silently be missing; past this cap the menu says how many it left out instead.
pub const OUTLINE_MENU_MAX: usize = 1000;

/// One line of the 見出しへ移動 menu: the heading it moves to (an index into
/// `headings`), or `None` for a line that cannot be chosen.
#[derive(Debug, PartialEq, Eq)]
pub struct OutlineEntry {
    pub heading: Option<usize>,
    pub label: String,
}

/// The 見出しへ移動 menu's lines for `headings`, at most `max` of them headings. The
/// labels are plain text, not yet menu text (that is `win::menu_text`, applied once by
/// the menu).
pub fn outline_entries(headings: &[Heading], max: usize) -> Vec<OutlineEntry> {
    if headings.is_empty() {
        return vec![OutlineEntry { heading: None, label: "見出しがありません".to_string() }];
    }
    let mut out: Vec<OutlineEntry> = headings
        .iter()
        .take(max)
        .enumerate()
        .map(|(i, h)| {
            // As written: `&` and tabs are made menu text where the menu is built
            // (`win::menu_text`), so they are escaped exactly once.
            let title = if h.title.is_empty() { "(空の見出し)" } else { &h.title };
            OutlineEntry { heading: Some(i), label: format!("{}{title}", "\u{3000}".repeat(h.level - 1)) }
        })
        .collect();
    if headings.len() > max {
        let rest = headings.len() - max;
        out.push(OutlineEntry {
            heading: None, label: format!("…ほか {rest} 件(行へ移動を使ってください)")
        });
    }
    out
}

/// Enter at the end of a list line (`- `, `+ `, `* `, `N. `, `N) `, with or without a
/// task box, at any indentation) continues the list at the same indentation with the
/// same bullet or delimiter (numbers count up, tasks start unchecked); Enter on a line
/// holding only the marker leaves the list. `None` means "not a list situation — let
/// Enter do its normal thing", which includes an item numbered 999999999, as the next
/// number would be too long to be a list item.
pub fn on_enter(text: &[u16], caret: usize, sel_len: usize) -> Option<Edit> {
    if sel_len > 0 {
        return None;
    }
    let line_start = find_line_start(text, caret);
    let line_end = find_line_end(text, line_start);
    let marker = list_marker(&text[line_start..line_end])?;

    // Caret inside the indentation or the marker: an ordinary Enter.
    if caret < line_start + marker.len {
        return None;
    }

    if line_start + marker.len == line_end {
        // Leave the list: the marker-only line becomes an empty line.
        return Some(Edit { start: line_start, end: line_end, text: w("\r"), sel_start: line_start + 1, sel_len: 0 });
    }

    let insert = concat(&[&w("\r"), &w(&" ".repeat(marker.indent)), &w(&marker.next()?)]);
    let caret_after = caret + insert.len();
    Some(Edit { start: caret, end: caret, text: insert, sel_start: caret_after, sel_len: 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(text: &str, e: &Edit) -> (String, String) {
        let t = w(text);
        let out = concat(&[&t[..e.start], &e.text, &t[e.end..]]);
        let sel = String::from_utf16_lossy(&out[e.sel_start..e.sel_start + e.sel_len]);
        (String::from_utf16_lossy(&out), sel)
    }

    #[test]
    fn wraps_selection_or_inserts_placeholder() {
        let e = wrap_selection(&w("abc"), 1, 1, "**", "**", "太字");
        assert_eq!(apply("abc", &e), ("a**b**c".into(), "b".into()));
        let e = wrap_selection(&w("abc"), 3, 0, "**", "**", "太字");
        assert_eq!(apply("abc", &e), ("abc**太字**".into(), "太字".into()));
    }

    #[test]
    fn link_selects_url() {
        let e = insert_link(&w("x"), 0, 1, "[", "リンクテキスト", "url");
        assert_eq!(apply("x", &e), ("[x](url)".into(), "url".into()));
    }

    #[test]
    fn image_link_selects_url() {
        let e = insert_link(&w("x"), 0, 1, "![", "代替テキスト", "url");
        assert_eq!(apply("x", &e), ("![x](url)".into(), "url".into()));
    }

    #[test]
    fn numbered_list_over_selection() {
        let t = "a\rb\rc";
        let e = prefix_lines(&w(t), 0, 3, false, |i| format!("{}. ", i + 1));
        assert_eq!(apply(t, &e).0, "1. a\r2. b\rc");
        assert_eq!(e.sel_start, 9);
    }

    #[test]
    fn bullet_on_caret_line() {
        let t = "a\rbc";
        let e = prefix_lines(&w(t), 3, 0, false, |_| "- ".into());
        assert_eq!(apply(t, &e).0, "a\r- bc");
        assert_eq!(e.sel_start, 5);
    }

    #[test]
    fn heading_replaces_existing_marker() {
        let t = "x\r## 見出し";
        let e = set_heading(&w(t), 4, 1);
        assert_eq!(apply(t, &e).0, "x\r# 見出し");
        let e = set_heading(&w("abc"), 1, 3);
        assert_eq!(apply("abc", &e).0, "### abc");
    }

    #[test]
    fn heading_replaces_every_marker_the_outline_reads() {
        // (line, caret, level, after): the marker the outline reads as a heading is
        // replaced, never stacked under the new one, and the indentation stays.
        for (t, caret, level, after, caret_after) in [
            ("#\tTitle", 0, 2, "## Title", 3),
            ("   # a", 5, 2, "   ## a", 6),
            ("##", 2, 1, "# ", 2),
            ("x\r###", 3, 2, "x\r## ", 5),
            ("## \tb", 0, 3, "### \tb", 4),
        ] {
            let e = set_heading(&w(t), caret, level);
            assert_eq!(apply(t, &e).0, after, "{t:?} to H{level}");
            assert_eq!(e.sel_start, caret_after, "caret after {t:?}");
            // The outline reads one heading of the new level on that line.
            let out = apply(t, &e).0;
            let found: Vec<_> = headings(&w(&out)).into_iter().map(|h| h.level).collect();
            assert_eq!(found, [level], "{out:?}");
        }
        // What the outline does not read as a heading gets the marker in front, and so
        // does a heading inside a list item (the buttons do not look into list items).
        for (t, after) in [
            ("#nospace", "# #nospace"),
            ("####### 7", "# ####### 7"),
            ("    # code", "#     # code"),
            ("- ## a", "# - ## a"),
        ] {
            assert_eq!(apply(t, &set_heading(&w(t), 0, 1)).0, after);
        }
    }

    #[test]
    fn block_gets_blank_lines() {
        let e = insert_block(&w("ab"), 1, 0, "---", true);
        assert_eq!(apply("ab", &e), ("a\r\r---\r\rb".into(), "---".into()));
        let e = insert_block(&w(""), 0, 0, "---", true);
        assert_eq!(apply("", &e).0, "---");
    }

    #[test]
    fn code_block_wraps_selection() {
        let e = code_block(&w("xy"), 1, 1);
        assert_eq!(apply("xy", &e), ("x\r```\ry\r```".into(), "y".into()));
    }

    #[test]
    fn enter_continues_and_exits_lists() {
        let e = on_enter(&w("- a"), 3, 0).unwrap();
        assert_eq!(apply("- a", &e).0, "- a\r- ");
        assert_eq!(e.sel_start, 6);
        let e = on_enter(&w("9. a"), 4, 0).unwrap();
        assert_eq!(apply("9. a", &e).0, "9. a\r10. ");
        let e = on_enter(&w("x\r- "), 4, 0).unwrap();
        assert_eq!(apply("x\r- ", &e).0, "x\r\r");
        assert_eq!(on_enter(&w("- a"), 1, 0), None);
        assert_eq!(on_enter(&w("abc"), 3, 0), None);
        assert_eq!(on_enter(&w("- a"), 3, 1), None);
    }

    #[test]
    fn enter_keeps_indentation() {
        let t = "    - a";
        let e = on_enter(&w(t), 7, 0).unwrap();
        assert_eq!(apply(t, &e).0, "    - a\r    - ");
        assert_eq!(e.sel_start, 14);
        let t = "    2. a";
        let e = on_enter(&w(t), 8, 0).unwrap();
        assert_eq!(apply(t, &e).0, "    2. a\r    3. ");
        // Caret inside the indentation or the marker: an ordinary Enter.
        assert_eq!(on_enter(&w("    - a"), 5, 0), None);
        let t = "    - ";
        let e = on_enter(&w(t), 6, 0).unwrap();
        assert_eq!(apply(t, &e).0, "\r");
    }

    #[test]
    fn tab_indents_list_line_and_moves_caret() {
        let t = "x\r- a";
        let e = indent_lines(&w(t), 5, 0, false).unwrap();
        assert_eq!(apply(t, &e).0, "x\r    - a");
        assert_eq!((e.sel_start, e.sel_len), (9, 0));
    }

    #[test]
    fn tab_ignores_non_list_lines() {
        assert_eq!(indent_lines(&w("abc"), 1, 0, false), None);
        // Every touched line must be a list item.
        assert_eq!(indent_lines(&w("- a\rb"), 0, 5, false), None);
    }

    #[test]
    fn tab_indents_every_selected_line_and_selects_them() {
        let t = "- a\r1. b\r- [ ] c\rz";
        let e = indent_lines(&w(t), 1, 12, false).unwrap();
        assert_eq!(apply(t, &e), ("    - a\r    1. b\r    - [ ] c\rz".into(), "    - a\r    1. b\r    - [ ] c".into()));
    }

    #[test]
    fn shift_tab_removes_up_to_four_spaces() {
        let t = "      - a";
        let e = indent_lines(&w(t), 9, 0, true).unwrap();
        assert_eq!(apply(t, &e).0, "  - a");
        assert_eq!(e.sel_start, 5);
        let t = "  - a\r- b";
        let e = indent_lines(&w(t), 0, 9, true).unwrap();
        assert_eq!(apply(t, &e).0, "- a\r- b");
    }

    #[test]
    fn shift_tab_on_unindented_list_line_changes_nothing() {
        let t = "- a";
        let e = indent_lines(&w(t), 2, 0, true).unwrap();
        assert_eq!(apply(t, &e).0, "- a");
        assert_eq!(e.sel_start, 2);
    }

    #[test]
    fn shift_tab_caret_inside_removed_indent_goes_to_line_start() {
        let t = "x\r    - a";
        let e = indent_lines(&w(t), 4, 0, true).unwrap();
        assert_eq!(apply(t, &e).0, "x\r- a");
        assert_eq!(e.sel_start, 2);
    }

    #[test]
    fn task_toggle_checks_and_unchecks() {
        let t = "- [ ] a";
        let e = toggle_task(&w(t), 7, 0);
        assert_eq!(apply(t, &e).0, "- [x] a");
        assert_eq!(e.sel_start, 7);
        let t = "  - [X] a";
        assert_eq!(apply(t, &toggle_task(&w(t), 0, 0)).0, "  - [ ] a");
    }

    #[test]
    fn task_toggle_turns_other_lines_into_tasks() {
        let t = "- a";
        let e = toggle_task(&w(t), 3, 0);
        assert_eq!(apply(t, &e).0, "- [ ] a");
        assert_eq!(e.sel_start, 7);
        let t = "  3. a";
        assert_eq!(apply(t, &toggle_task(&w(t), 6, 0)).0, "  - [ ] a");
        let t = "abc";
        let e = toggle_task(&w(t), 1, 0);
        assert_eq!(apply(t, &e).0, "- [ ] abc");
        assert_eq!(e.sel_start, 7);
        assert_eq!(apply("", &toggle_task(&w(""), 0, 0)).0, "- [ ] ");
    }

    #[test]
    fn tab_over_selection_skips_blank_lines() {
        // A blank line does not end a list, so it does not stop Tab either: it is left
        // alone, like the task toggle leaves it.
        let t = "- a\r\r- b";
        let e = indent_lines(&w(t), 0, 7, false).expect("blank line between items");
        assert_eq!(apply(t, &e), ("    - a\r\r    - b".into(), "    - a\r\r    - b".into()));
        let t = "    - a\r  \r\t\r    - b";
        let e = indent_lines(&w(t), 0, t.encode_utf16().count(), true).expect("blank lines between items");
        assert_eq!(apply(t, &e).0, "- a\r  \r\t\r- b");
        // Still every other line has to be a list item, and at least one line must be.
        assert_eq!(indent_lines(&w("- a\r\rb"), 0, 6, false), None);
        assert_eq!(indent_lines(&w("x\r\r\ry"), 2, 1, false), None);
        assert_eq!(indent_lines(&w("- a\r\r- b"), 4, 0, false), None, "a caret on a blank line");
    }

    #[test]
    fn task_toggle_over_selection_skips_blank_lines() {
        // A line of only tabs is blank too (CommonMark), the same as for Tab.
        let t = "- a\r\t\r- b";
        let e = toggle_task(&w(t), 0, t.encode_utf16().count());
        assert_eq!(apply(t, &e).0, "- [ ] a\r\t\r- [ ] b");
        let t = "- [ ] a\r\r- [x] b\rc";
        let e = toggle_task(&w(t), 0, t.encode_utf16().count());
        assert_eq!(apply(t, &e), ("- [x] a\r\r- [ ] b\r- [ ] c".into(), "- [x] a\r\r- [ ] b\r- [ ] c".into()));
    }

    fn heading_list(t: &str) -> Vec<(usize, usize, String)> {
        headings(&w(t)).into_iter().map(|h| (h.level, h.line_start, h.title)).collect()
    }

    #[test]
    fn headings_lists_atx_headings_with_positions() {
        let t = "# 一\rtext\r  ### 三 ##\r####### seven\r#nospace\r##";
        assert_eq!(heading_list(t), vec![(1, 0, "一".into()), (3, 9, "三".into()), (2, 43, "".into())]);
    }

    #[test]
    fn heading_keeps_hash_that_is_part_of_the_title() {
        assert_eq!(heading_list("# C#\r## #"), vec![(1, 0, "C#".into()), (2, 5, "".into())]);
    }

    #[test]
    fn headings_skips_fenced_code() {
        let t = "```\r# not\r```\r~~~~\r# not\r~~~\r# not\r~~~~\r# yes";
        assert_eq!(heading_list(t), vec![(1, 40, "yes".into())]);
    }

    #[test]
    fn headings_close_fences_the_way_commonmark_does() {
        // ```js does not close a ``` block (a closing fence has no info string)...
        let t = "```\r```js\r# not\r```  \r# yes";
        assert_eq!(heading_list(t), vec![(1, 22, "yes".into())]);
        // ...and ```a``` with a backtick after the run opens no fence at all.
        assert_eq!(heading_list("```a```\r# yes"), vec![(1, 8, "yes".into())]);
        assert_eq!(heading_list("~~~a~\r# not"), vec![]);
    }

    /// The headings the preview renders for `t` (level and text), read out of its HTML.
    fn preview_headings(t: &str) -> Vec<(usize, String)> {
        let html = crate::render::to_html_document(t, &crate::settings::AppSettings::default(), 0).html;
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(p) = html[at..].find("<h") {
            let tag = at + p;
            at = tag + 2;
            let b = html.as_bytes();
            let Some(level) = b.get(tag + 2).filter(|c| (b'1'..=b'6').contains(c)).map(|c| usize::from(c - b'0'))
            else {
                continue;
            };
            if !matches!(b.get(tag + 3), Some(b'>' | b' ')) {
                continue;
            }
            let open_end = tag + html[tag..].find('>').unwrap() + 1;
            let close = open_end + html[open_end..].find(&format!("</h{level}>")).unwrap();
            // The text without the anchor and any other tag.
            let mut title = String::new();
            let mut in_tag = false;
            for c in html[open_end..close].chars() {
                match c {
                    '<' => in_tag = true,
                    '>' => in_tag = false,
                    c if !in_tag => title.push(c),
                    _ => {}
                }
            }
            out.push((level, title.replace("&amp;", "&")));
            at = close;
        }
        out
    }

    /// Checks that the outline lists the headings the preview shows, and returns them.
    fn outline_as_preview(t: &str) -> Vec<String> {
        let outline: Vec<_> = headings(&w(t)).into_iter().map(|h| (h.level, h.title)).collect();
        assert_eq!(outline, preview_headings(t), "outline and preview disagree on {t:?}");
        outline.into_iter().map(|(_, title)| title).collect()
    }

    #[test]
    fn headings_follow_fences_inside_list_items() {
        // The closing ``` used to open a fence and hide every heading after it.
        assert_eq!(outline_as_preview("- ```\r  # not\r  ```\r# yes"), ["yes"]);
        // An item ends at a line indented less than its content, and so does its fence.
        assert_eq!(outline_as_preview("- ```\r  # not\r# yes"), ["yes"]);
        assert_eq!(outline_as_preview("1. ```\r   # not\r   ```\r\r   # in item\r# yes"), ["in item", "yes"]);
        // Nested items, and a blank line inside the fence.
        assert_eq!(outline_as_preview("- a\r  - ~~~\r\r    # not\r    ~~~\r  # in a\r# yes"), ["in a", "yes"]);
        // A heading inside an item is one in the preview too.
        assert_eq!(outline_as_preview("- # a\r* ## b\r10) ### c"), ["a", "b", "c"]);
        // Not list items: a thematic break, a marker without a space, too many digits.
        assert_eq!(outline_as_preview("- - -\r  # yes"), ["yes"]);
        assert_eq!(outline_as_preview("-# a\r1234567890. # b\r# yes"), ["yes"]);
        // Five spaces after the marker make the content indented code.
        assert_eq!(outline_as_preview("-     # not\r# yes"), ["yes"]);
        // A thematic break after a marker is the item's content, not another item.
        assert_eq!(outline_as_preview("* - - -\r      # not\r  # in item\r# yes"), ["in item", "yes"]);
    }

    #[test]
    fn a_line_of_many_list_markers_takes_linear_time() {
        // Each marker used to rescan the rest of the line for a thematic break: 100000 of
        // them took 6 s in a release build, on the UI thread. Linear, the whole text takes
        // about 60 ms in a debug build; the bound leaves a slow machine 50 times that and
        // is still half of what the quadratic version needed optimized.
        let n = 100_000;
        let t = ["- ".repeat(n) + "# a", "- ".repeat(n) + "* * *", "<pre>".to_string(), "</pre> ".repeat(n)].join("\r");
        let t = w(&t);
        let started = std::time::Instant::now();
        let found = headings(&t);
        let elapsed = started.elapsed();
        assert_eq!(found.into_iter().map(|h| h.title).collect::<Vec<_>>(), ["a"]);
        assert!(elapsed < std::time::Duration::from_secs(3), "{n} markers took {elapsed:?}");
    }

    #[test]
    fn headings_skip_raw_html_blocks() {
        assert_eq!(outline_as_preview("<pre>\r# not\r</pre>\r\r# yes"), ["yes"]);
        // A fence inside the block is HTML text too, and does not hide what follows.
        assert_eq!(outline_as_preview("<PRE class=x>\r```\r</pre>\r# yes"), ["yes"]);
        // Any of the four end tags ends it, on the opening line as well.
        assert_eq!(outline_as_preview("<script>\r# not\r</style>\r# yes"), ["yes"]);
        assert_eq!(outline_as_preview("<textarea>x</textarea>\r# yes"), ["yes"]);
        assert_eq!(outline_as_preview("<style\r# not\r</STYLE>\r# yes"), ["yes"]);
        // <prex> is not type 1; a type-1 block inside a list item ends with the item.
        assert_eq!(outline_as_preview("<prex>\r\r# yes"), ["yes"]);
        assert_eq!(outline_as_preview("- <pre>\r  # not\r# yes"), ["yes"]);
    }

    #[test]
    fn existing_heading_tests_match_the_preview() {
        for t in [
            "# 一\rtext\r  ### 三 ##\r####### seven\r#nospace\r##",
            "# C#\r## #",
            "```\r# not\r```\r~~~~\r# not\r~~~\r# not\r~~~~\r# yes",
            "```\r```js\r# not\r```  \r# yes",
            "```a```\r# yes",
            "~~~a~\r# not",
            "#\tTitle\r##\tA\t##",
        ] {
            outline_as_preview(t);
        }
    }

    #[test]
    fn headings_can_disagree_with_the_preview_where_documented() {
        // Not followed, as `headings` says: block quotes, and an item continued after a
        // lazy line. The outline leaves these out where the preview shows a heading.
        assert_eq!(heading_list("> # quoted"), vec![]);
        assert_eq!(preview_headings("> # quoted"), [(1, "quoted".to_string())]);
        assert_eq!(heading_list("1. a\rb\r    # c"), vec![]);
        assert_eq!(preview_headings("1. a\rb\r    # c"), [(1, "c".to_string())]);
    }

    #[test]
    fn delimiters_inside_the_selection_do_not_break_the_markup() {
        // A fence in the selection would close a ``` block early.
        let t = "a\r```\rb\r```";
        let e = code_block(&w(t), 2, 9);
        assert_eq!(apply(t, &e), ("a\r````\r```\rb\r```\r````".into(), "```\rb\r```".into()));
        // Backticks in inline code: one more than the longest run, padded at a backtick end.
        let e = inline_code(&w("a`b"), 0, 3);
        assert_eq!(apply("a`b", &e), ("``a`b``".into(), "a`b".into()));
        let e = inline_code(&w("`x`"), 0, 3);
        assert_eq!(apply("`x`", &e), ("`` `x` ``".into(), "`x`".into()));
        assert_eq!(apply("", &inline_code(&w(""), 0, 0)), ("`コード`".into(), "コード".into()));
        // A ] in a link label would end the label; escaped, the link stays a link.
        let e = insert_link(&w("a]b"), 0, 3, "[", "リンクテキスト", "url");
        assert_eq!(apply("a]b", &e), ("[a\\]b](url)".into(), "url".into()));
        let e = insert_link(&w("C:\\x[1]"), 0, 7, "![", "代替テキスト", "url");
        assert_eq!(apply("C:\\x[1]", &e).0, "![C:\\\\x\\[1\\]](url)");
    }

    #[test]
    fn heading_marker_may_be_followed_by_a_tab() {
        assert_eq!(heading_list("#\tTitle\r##\tA\t##"), vec![(1, 0, "Title".into()), (2, 8, "A".into())]);
    }

    #[test]
    fn task_marker_ending_the_line_is_a_task() {
        assert_eq!(apply("- [ ]", &toggle_task(&w("- [ ]"), 5, 0)).0, "- [x] ");
        assert_eq!(apply("  - [x]", &toggle_task(&w("  - [x]"), 3, 0)).0, "  - [ ] ");
        // Enter on it leaves the list, like any marker-only line.
        assert_eq!(apply("- [ ]", &on_enter(&w("- [ ]"), 5, 0).unwrap()).0, "\r");
        // Something right after the bracket is not a task marker.
        assert_eq!(apply("- [ ]x", &toggle_task(&w("- [ ]x"), 0, 0)).0, "- [ ] [ ]x");
    }

    #[test]
    fn line_index_and_line_start_agree() {
        let t = w("ab\rc\r\rd");
        assert_eq!([0, 2, 3, 4, 5, 6, 7].map(|p| line_index_at(&t, p)), [0, 0, 1, 1, 2, 3, 3]);
        assert_eq!([0, 1, 2, 3].map(|n| line_start_of(&t, n)), [0, 3, 5, 6]);
        // Past the last line: the last line's start.
        assert_eq!(line_start_of(&t, 9), 6);
        assert_eq!(line_start_of(&w(""), 0), 0);
    }

    #[test]
    fn enter_continues_task_list_unchecked() {
        let t = "- [x] a";
        let e = on_enter(&w(t), 7, 0).unwrap();
        assert_eq!(apply(t, &e).0, "- [x] a\r- [ ] ");
        assert_eq!(e.sel_start, 14);
        let t = "  - [ ] a";
        let e = on_enter(&w(t), 9, 0).unwrap();
        assert_eq!(apply(t, &e).0, "  - [ ] a\r  - [ ] ");
        let t = "- [ ] ";
        let e = on_enter(&w(t), 6, 0).unwrap();
        assert_eq!(apply(t, &e).0, "\r");
    }

    #[test]
    fn enter_continues_every_list_marker_the_preview_reads() {
        for (t, after) in [
            ("* a", "* a\r* "),
            ("+ a", "+ a\r+ "),
            ("1) a", "1) a\r2) "),
            ("  * [x] a", "  * [x] a\r  * [ ] "),
            ("3. [ ] a", "3. [ ] a\r4. [ ] "),
        ] {
            let len = t.encode_utf16().count();
            let e = on_enter(&w(t), len, 0).unwrap_or_else(|| panic!("{t:?} did not continue"));
            assert_eq!(apply(t, &e).0, after);
            assert_eq!(e.sel_start, after.encode_utf16().count());
        }
        // Marker-only lines leave the list.
        assert_eq!(apply("x\r* ", &on_enter(&w("x\r* "), 4, 0).unwrap()).0, "x\r\r");
        assert_eq!(apply("1) ", &on_enter(&w("1) "), 3, 0).unwrap()).0, "\r");
    }

    #[test]
    fn enter_leaves_alone_what_the_preview_does_not_read_as_a_list_item() {
        // Ten digits are not a list item; nor would the item after 999999999 be one.
        assert_eq!(on_enter(&w("1234567890. a"), 13, 0), None);
        assert_eq!(on_enter(&w("999999999. a"), 12, 0), None);
        let e = on_enter(&w("999999998. a"), 12, 0).unwrap();
        assert_eq!(apply("999999998. a", &e).0, "999999998. a\r999999999. ");
        // Thematic breaks.
        assert_eq!(on_enter(&w("- - -"), 5, 0), None);
        assert_eq!(on_enter(&w("* * *"), 5, 0), None);
        // A marker without a space after it.
        assert_eq!(on_enter(&w("*a"), 2, 0), None);
    }

    #[test]
    fn tab_indents_every_list_marker_the_preview_reads() {
        for t in ["+ a", "* a", "1) a", "+ [ ] a"] {
            let e = indent_lines(&w(t), 1, 0, false).unwrap_or_else(|| panic!("{t:?} was not indented"));
            assert_eq!(apply(t, &e).0, format!("    {t}"));
            assert_eq!(e.sel_start, 5);
            let indented = format!("    {t}");
            let e = indent_lines(&w(&indented), 5, 0, true).unwrap();
            assert_eq!(apply(&indented, &e).0, t);
        }
        assert_eq!(indent_lines(&w("1234567890. a"), 0, 0, false), None);
        assert_eq!(indent_lines(&w("* * *"), 0, 0, false), None);
    }

    #[test]
    fn task_toggle_keeps_the_bullet_and_reads_every_marker() {
        // A bullet keeps its character (another one would start a new list).
        let t = "* a";
        let e = toggle_task(&w(t), 3, 0);
        assert_eq!(apply(t, &e).0, "* [ ] a");
        assert_eq!(e.sel_start, 7);
        assert_eq!(apply("  + a", &toggle_task(&w("  + a"), 0, 0)).0, "  + [ ] a");
        // Tasks under any marker flip in place.
        assert_eq!(apply("* [ ] a", &toggle_task(&w("* [ ] a"), 7, 0)).0, "* [x] a");
        assert_eq!(apply("+ [X] a", &toggle_task(&w("+ [X] a"), 7, 0)).0, "+ [ ] a");
        let t = "12) [x] a";
        let e = toggle_task(&w(t), 9, 0);
        assert_eq!(apply(t, &e).0, "12) [ ] a");
        assert_eq!(e.sel_start, 9);
        // A numbered item becomes a bulleted task, as `N. ` always has.
        assert_eq!(apply("1) a", &toggle_task(&w("1) a"), 4, 0)).0, "- [ ] a");
        // Not list items: a plain line gets the marker in front.
        assert_eq!(apply("* * *", &toggle_task(&w("* * *"), 0, 0)).0, "- [ ] * * *");
        assert_eq!(apply("1234567890. a", &toggle_task(&w("1234567890. a"), 0, 0)).0, "- [ ] 1234567890. a");
    }

    #[test]
    fn outline_entries_label_and_cap_the_menu() {
        let h = |level, title: &str| Heading { level, line_start: 0, title: title.to_string() };
        let none = outline_entries(&[], OUTLINE_MENU_MAX);
        assert_eq!(none, vec![OutlineEntry { heading: None, label: "見出しがありません".to_string() }]);

        let e = outline_entries(&[h(1, "A&B"), h(3, ""), h(2, "x\ty")], OUTLINE_MENU_MAX);
        let labels: Vec<_> = e.iter().map(|e| (e.heading, e.label.as_str())).collect();
        // The titles as written: making them menu text (`&`, tabs) is the menu's job
        // (`win::menu_text`), done once there.
        assert_eq!(labels, [(Some(0), "A&B"), (Some(1), "\u{3000}\u{3000}(空の見出し)"), (Some(2), "\u{3000}x\ty")]);

        // Past the cap: the first `max` headings, then a line saying how many are left out.
        let many: Vec<_> = (0..5).map(|i| h(1, &i.to_string())).collect();
        let e = outline_entries(&many, 3);
        assert_eq!(e.iter().map(|e| e.heading).collect::<Vec<_>>(), [Some(0), Some(1), Some(2), None]);
        assert_eq!(e[3].label, "…ほか 2 件(行へ移動を使ってください)");
        assert_eq!(outline_entries(&many, 5).len(), 5, "exactly at the cap: nothing left out");
    }
}
