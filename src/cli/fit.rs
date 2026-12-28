//! Fits text to columns of a terminal without losing what tells it apart.

use std::iter;
use std::ops::Range;

use unicode_width::UnicodeWidthChar;

use crate::cli::layout::picture;

/// Stands for text that is left out.
pub const ELLIPSIS: &str = "\u{2026}";
/// Columns a tab takes.
pub const TAB_WIDTH: usize = 4;
/// Most columns of a cut line's start that are always shown, enough for a timestamp and level.
const HEAD: usize = 72;
/// Fewest columns shown on both sides of a match in a line that is cut.
const AROUND: usize = 12;
/// Matches of one line that are considered for showing.
const MOST_EXCERPTS: usize = 32;

/// Display columns of `text` as rendered: tabs expanded, control characters as one symbol.
pub fn columns(text: &str) -> usize {
    text.chars().map(char_columns).sum()
}

/// Display columns of `character` as rendered.
pub fn char_columns(character: char) -> usize {
    match character {
        '\t' => TAB_WIDTH,
        _ if picture(character).is_some() => 1,
        _ => character.width().unwrap_or(0),
    }
}

/// Splits a jq path before its last key or index: `.key`, `["key"]`, or `[index]`.
pub fn split_leaf(path: &str) -> (&str, &str) {
    let mut leaf = 0;
    let (mut quoted, mut escaped) = (false, false);
    for (at, byte) in path.bytes().enumerate() {
        if quoted {
            quoted = escaped || byte != b'"';
            escaped = !escaped && byte == b'\\';
        } else if matches!(byte, b'.' | b'[') {
            leaf = at;
        } else {
            quoted = byte == b'"';
        }
    }
    path.split_at(leaf)
}

/// What is shown of a line that is too long.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpts {
    /// Ranges of characters, in order.
    pub shown: Vec<Range<usize>>,
    /// Matches with no part in them.
    pub hidden: usize,
}

/// Chooses what to show of a line that is too long: its start, which tells when and what,
/// then a match of each pattern and what follows it, the line's end, then other matches, and
/// what room is left closes gaps.
///
/// # Arguments
///
/// * `offsets` - The column where each character starts, then where the line ends
/// * `starts_word` - Whether a word or the line's end starts at this character
/// * `matches` - The matches as ranges of characters and their patterns, in order
/// * `room` - The columns there are, for an ellipsis per piece left out as well
pub fn excerpts(
    offsets: &[usize],
    starts_word: impl Fn(usize) -> bool,
    matches: &[(Range<usize>, usize)],
    room: usize,
) -> Excerpts {
    let end = offsets.len() - 1;
    let at_column = |column: usize| offsets.partition_point(|&offset| offset < column).min(end);
    let gap_columns = |from: usize, to: usize| offsets[to] - offsets[from];
    let cost = |shown: &[Range<usize>]| -> usize {
        let text: usize = shown
            .iter()
            .map(|range| gap_columns(range.start, range.end))
            .sum();
        let nexts = shown.iter().skip(1).map(|range| range.start).chain([end]);
        let gaps = shown
            .iter()
            .zip(nexts)
            .filter(|(range, next)| range.end < *next);
        text + gaps.count()
    };
    // Adds a range, joining the ones it meets.
    let with = |shown: &[Range<usize>], range: Range<usize>| {
        let mut joined: Vec<Range<usize>> = Vec::with_capacity(shown.len() + 1);
        let at = shown.partition_point(|other| other.start <= range.start);
        let ranges = shown[..at]
            .iter()
            .cloned()
            .chain([range])
            .chain(shown[at..].iter().cloned());
        for range in ranges {
            match joined.last_mut().filter(|last| range.start <= last.end) {
                Some(last) => last.end = last.end.max(range.end),
                None => joined.push(range),
            }
        }
        joined
    };

    let head = at_column(HEAD.min(room / 3));
    let head = (1..=head).rev().find(|&at| starts_word(at)).unwrap_or(head);
    let mut shown: Vec<Range<usize>> = iter::once(0..head).collect();
    let is_first = |index: usize| {
        let pattern = matches[index].1;
        matches[..index].iter().all(|other| other.1 != pattern)
    };
    let considered = 0..matches.len().min(MOST_EXCERPTS);
    let (firsts, others): (Vec<usize>, Vec<usize>) = considered.partition(|&index| is_first(index));
    // A match with `before` and `after` columns of what is around it, in whole words.
    let around = |span: &Range<usize>, before: usize, after: usize| {
        let start = at_column(offsets[span.start].saturating_sub(before));
        let start = (start..span.start).find(|&at| starts_word(at));
        let until = at_column(offsets[span.end] + after).max(span.end);
        let until = (span.end..=until).rev().find(|&at| starts_word(at));
        start.unwrap_or(span.start)..until.unwrap_or(span.end)
    };
    let add = |shown: &mut Vec<Range<usize>>, range: Range<usize>| {
        let more = with(shown, range);
        let fits = cost(&more) <= room;
        if fits {
            *shown = more;
        }
        fits
    };
    for &index in &firsts {
        let span = &matches[index].0;
        let fits = add(&mut shown, around(span, AROUND, AROUND)) || add(&mut shown, span.clone());
        if !fits && index == 0 {
            // Even one match is too long, so its start is shown.
            let left = room.saturating_sub(cost(&shown) + 2);
            let until = at_column(offsets[span.start] + left).clamp(span.start, span.end);
            shown = with(&shown, span.start..until);
        }
    }
    // What is around a match often explains it, above all what follows, so it has first claim
    // on the room that is left.
    let left = room.saturating_sub(cost(&shown));
    let share = 2 * left / (3 * firsts.len().max(1));
    let (before, after) = (AROUND + share / 4, AROUND + share - share / 4);
    for &index in &firsts {
        add(&mut shown, around(&matches[index].0, before, after));
    }
    // Lines often end with what came of it all, which is worth more than repeated matches.
    let tail = at_column(offsets[end].saturating_sub(room / 6));
    let tail = (tail..end).find(|&at| starts_word(at)).unwrap_or(tail);
    add(&mut shown, tail..end);
    for index in others {
        add(&mut shown, around(&matches[index].0, AROUND, AROUND));
    }
    // Room that is left closes the narrowest gaps, then narrows the first one from its start.
    loop {
        let left = room.saturating_sub(cost(&shown));
        let nexts = shown.iter().skip(1).map(|range| range.start).chain([end]);
        let gaps: Vec<(usize, usize)> = (shown.iter().zip(nexts))
            .map(|(range, next)| (range.end, next))
            .filter(|(from, to)| from < to)
            .collect();
        let narrowest = gaps.iter().min_by_key(|&&(from, to)| gap_columns(from, to));
        let Some(&(from, to)) = narrowest else {
            break;
        };
        if gap_columns(from, to) <= left + 1 {
            shown = with(&shown, from..to);
            continue;
        }
        let (from, _) = gaps[0];
        let until = offsets.partition_point(|&offset| offset <= offsets[from] + left) - 1;
        let near = from + (until - from) / 2;
        let word = (near..=until).rev().find(|&at| starts_word(at));
        shown = with(&shown, from..word.unwrap_or(until));
        break;
    }
    let hidden = (matches.iter())
        .filter(|(span, _)| {
            let next = shown.partition_point(|range| range.end <= span.start);
            shown.get(next).is_none_or(|range| range.start >= span.end)
        })
        .count();
    Excerpts { shown, hidden }
}

/// How well a row can end after a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Break {
    /// Inside a word.
    Inside,
    /// At a symbol inside a match, which is only for matches longer than a row.
    Match,
    /// At a symbol or the end of a match.
    Symbol,
    /// At a space.
    Space,
    /// Between parts of a path, which is worth a short row.
    Part,
}

/// Breaks characters of the given `widths` into rows, each at the last of the best places in
/// its last quarter, or else half, but between parts of a path wherever there are any, and
/// before that if it keeps a word whole.
///
/// # Arguments
///
/// * `widths` - Columns of each character, and how well a row can end after it
/// * `first` - Columns of the first row
/// * `rest` - Columns of each row after it
///
/// # Returns
///
/// The range of characters on each row.
pub fn wrapped(widths: &[(usize, Break)], first: usize, rest: usize) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let (mut start, mut used, mut limit) = (0, 0, first);
    let mut at = 0;
    while at < widths.len() {
        let (width, _) = widths[at];
        if used + width > limit && at > start {
            let parts = [(1, Break::Part), (4, Break::Symbol), (2, Break::Symbol)];
            let best = parts.into_iter().find_map(|(part, least)| {
                // The last of equals is the greatest.
                let best = (at - (at - start) / part..at).max_by_key(|&at| widths[at].1);
                best.filter(|&best| widths[best].1 >= least)
            });
            // A short row is better than a broken word, if the word fits the next one.
            let best = best.or_else(|| {
                let last = (start..at).rev().find(|&at| widths[at].1 > Break::Match)?;
                let mut word = 0;
                let ends = widths[last + 1..].iter().find(|&&(width, ends)| {
                    word += width;
                    word > rest || ends > Break::Match
                });
                (ends.is_none() || word <= rest).then_some(last)
            });
            let best = best.or_else(|| {
                let half = at - (at - start) / 2..at;
                half.rev().find(|&at| widths[at].1 == Break::Match)
            });
            let end = best.map_or(at, |best| best + 1);
            rows.push(start..end);
            (start, at, used, limit) = (end, end, 0, rest);
            continue;
        }
        used += width;
        at += 1;
    }
    rows.push(start..widths.len());
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What [`excerpts`] shows of `text`, whose matches of `needles` are marked.
    fn excerpt(text: &str, needles: &[&str], room: usize) -> (String, usize) {
        let mut matches: Vec<_> = (needles.iter().enumerate())
            .flat_map(|(pattern, needle)| {
                let found = text.match_indices(needle);
                found.map(move |(start, found)| (start..start + found.len(), pattern))
            })
            .collect();
        matches.sort_by_key(|(span, _)| span.start);
        let offsets: Vec<usize> = (0..=text.len()).collect();
        let Excerpts { shown, hidden } = excerpts(
            &offsets,
            |at| !text[..at].ends_with(|last: char| last.is_alphanumeric()),
            &matches,
            room,
        );
        let mut cut = String::new();
        let mut last = 0;
        for range in shown {
            if range.start > last {
                cut.push_str(ELLIPSIS);
            }
            last = range.end;
            cut.push_str(&text[range]);
        }
        if last < text.len() {
            cut.push_str(ELLIPSIS);
        }
        (cut, hidden)
    }

    #[test]
    fn cut_lines_keep_their_start_and_each_pattern_once() {
        let filler = "-".repeat(60);
        let text = format!(
            "2026-12-27T09:00:15Z WARN job=1041 {filler} retry {filler} retry {filler} timeout {filler}"
        );

        let (cut, hidden) = excerpt(&text, &["retry", "timeout"], 100);

        assert!(cut.starts_with("2026-12-27T09:00:15Z WARN"), "{cut}");
        assert!(cut.contains("retry") && cut.contains("timeout"), "{cut}");
        assert_eq!(hidden, 1, "{cut}");
        assert!(columns(&cut) <= 100, "{cut}");
    }

    #[test]
    fn what_follows_a_match_is_shown_before_what_is_around_it() {
        let ids = "span=8f3a ".repeat(12);
        let text = format!("09:00 ERROR {ids}refused by db-7: it is in recovery mode {ids}");

        let (cut, _) = excerpt(&text, &["refused"], 120);

        assert!(cut.starts_with("09:00 ERROR"), "{cut}");
        assert!(
            cut.contains("refused by db-7: it is in recovery mode"),
            "{cut}"
        );
    }

    #[test]
    fn excerpts_never_exceed_their_room() {
        let text = format!("start {} hit {} hit end", "a".repeat(50), "b".repeat(50));
        for needles in [
            &["hit"][..],
            &["start", "hit", "end"],
            &["a", "b"],
            &[&text],
            &[],
        ] {
            for room in 12..text.len() {
                let (cut, _) = excerpt(&text, needles, room);
                assert!(columns(&cut) <= room, "{room} {needles:?}: {cut}");
            }
        }
    }

    #[test]
    fn leaves_are_the_last_key_or_index() {
        assert_eq!(split_leaf(r#"$.a["x.y[0]"]"#), ("$.a", r#"["x.y[0]"]"#));
        assert_eq!(split_leaf("$.a[3]"), ("$.a", "[3]"));
        assert_eq!(split_leaf("$"), ("", "$"));
    }

    #[test]
    fn rows_break_at_spaces_or_symbols_near_their_end() {
        let text = "one two three four.fivesixseven";
        let widths: Vec<_> = text
            .chars()
            .map(|character| {
                let ends = match character {
                    ' ' => Break::Space,
                    '.' => Break::Symbol,
                    _ => Break::Inside,
                };
                (1, ends)
            })
            .collect();
        let rows: Vec<&str> = (wrapped(&widths, 10, 8).into_iter())
            .map(|row| &text[row])
            .collect();

        assert_eq!(rows, ["one two ", "three ", "four.", "fivesixs", "even"]);
    }
}
