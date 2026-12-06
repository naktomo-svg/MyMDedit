#![no_main]
use libfuzzer_sys::fuzz_target;
use mymdedit_fuzz::{reference_find_all, reference_is_match_at, search};

// Find/replace over any text and query: the matches are exactly those an independent
// scan finds (none missed, none extra, word boundaries kept); the Replace button's check
// agrees with it for any selection, not just at the matches; next/previous pick the
// right one from any position; and replace_all's single edit produces the text a
// match-by-match replacement would, while a match list find_all could not have made is
// refused rather than sliced.
fuzz_target!(|data: &[u8]| {
    let Some((head, rest)) = data.split_first_chunk::<6>() else { return };
    let Ok(s) = std::str::from_utf8(rest) else { return };
    let mut parts = s.splitn(3, '\u{1}');
    let (Some(text), Some(query)) = (parts.next(), parts.next()) else { return };
    let replacement: Vec<u16> = parts.next().unwrap_or("").encode_utf16().collect();
    let text: Vec<u16> = text.encode_utf16().collect();
    let query: Vec<u16> = query.encode_utf16().collect();
    let n = text.len();
    // Any position, and any selection: one that splits a surrogate pair, or runs past the
    // end of the text, included. Two bytes each, so a long text is selected anywhere, not
    // only in its first 256 units.
    let at = |i: usize| usize::from(u16::from_le_bytes([head[i], head[i + 1]]));
    let from = at(0) % (n + 1);
    let sel_start = at(2) % (n + 1);
    let sel_len = at(4) % (n + 2);
    for (case, word) in [(false, false), (true, false), (false, true), (true, true)] {
        let m = search::find_all(&text, &query, case, word);
        assert_eq!(m, reference_find_all(&text, &query, case, word), "case {case}, word {word}");
        for &i in &m {
            assert!(search::is_match_at(&text, i, query.len(), &query, case, word));
        }
        assert_eq!(
            search::is_match_at(&text, sel_start, sel_len, &query, case, word),
            reference_is_match_at(&text, sel_start, sel_len, &query, case, word),
            "selection {sel_start}+{sel_len}, case {case}, word {word}"
        );
        assert_eq!(search::next(&m, from), m.iter().copied().find(|&i| i >= from).or(m.first().copied()));
        assert_eq!(search::previous(&m, from), m.iter().rev().copied().find(|&i| i < from).or(m.last().copied()));
        check_replace_all(&text, &m, query.len(), &replacement);
        assert!(m.is_empty() || search::replace_all(&text, &m, query.len(), &replacement).is_some());
    }
    // Any other match list (stale, out of order, overlapping, past the end, for another
    // query length): never a panic, accepted only when find_all could have made it, and
    // then replaced like any list. A header value at the very top of its range stands for
    // one at the top of `usize`, where an unchecked `m + query_len` overflows.
    let huge = |i: usize, small: usize| match at(i) {
        raw @ 0xFFF0.. => usize::MAX - (raw - 0xFFF0),
        _ => small,
    };
    let list = [huge(2, sel_start), huge(0, from)];
    let wild_len = huge(4, sel_len);
    for (matches, query_len) in [(&list[..], wild_len), (&list[..1], wild_len), (&list[..], query.len())] {
        check_replace_all(&text, matches, query_len, &replacement);
    }
});

/// `replace_all`'s answer for `matches`: `None` exactly when they are not a list
/// `find_all` could return, and otherwise one edit giving the text a match-by-match
/// replacement gives.
fn check_replace_all(text: &[u16], matches: &[usize], query_len: usize, replacement: &[u16]) {
    let got = search::replace_all(text, matches, query_len, replacement);
    assert_eq!(got.is_some(), replace_all_accepts(text.len(), matches, query_len), "{matches:?} x {query_len}");
    let Some((start, end, new)) = got else { return };
    assert!(start <= end && end <= text.len());
    let mut expected = Vec::new();
    let mut cursor = 0;
    for &i in matches {
        expected.extend_from_slice(&text[cursor..i]);
        expected.extend_from_slice(replacement);
        cursor = i + query_len;
    }
    expected.extend_from_slice(&text[cursor..]);
    assert_eq!([&text[..start], &new[..], &text[end..]].concat(), expected, "{matches:?} x {query_len}");
}

/// Whether `matches` of `query_len` units could be a list `find_all` returned for a text
/// of `n` units: non-empty, ascending without overlap, inside the text.
fn replace_all_accepts(n: usize, matches: &[usize], query_len: usize) -> bool {
    let mut cursor = 0;
    query_len > 0
        && !matches.is_empty()
        && matches.iter().all(|&m| {
            let end = m.checked_add(query_len);
            let ok = m >= cursor && end.is_some_and(|end| end <= n);
            cursor = end.unwrap_or(usize::MAX);
            ok
        })
}
