//! Lays text out in cells beside each other. Text that is too wide wraps in its cell, so that
//! nothing which tells it apart from other text is lost.

use std::iter;
use std::ops::Range;

use crate::cli::fit::{Break, ELLIPSIS, char_columns, wrapped};
use crate::cli::style::{Ink, Theme};

/// Columns that a wrapped text's later rows are indented by.
pub const HANG: usize = 2;
/// Columns between cells.
pub const GAP: usize = 2;

/// A character to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyph {
    /// What a terminal shows, which is never a control character.
    pub character: char,
    /// Its look.
    pub ink: Ink,
}

/// How well a row can end between a character and the next.
pub type Breaks = fn(Glyph, Option<&Glyph>) -> Break;

/// Prefers to end rows at spaces, then at symbols, and never does inside a match.
pub fn prose(glyph: Glyph, next: Option<&Glyph>) -> Break {
    let in_match = matches!(glyph.ink, Ink::Match(_));
    let character = glyph.character;
    let follows = |matches: fn(char) -> bool| next.is_some_and(|next| matches(next.character));
    match next {
        Some(next) if in_match && next.ink == glyph.ink => {
            by_word(glyph, Some(next)).min(Break::Match)
        }
        // Quotes open what follows, backslashes escape it, and dates, times, and versions are one.
        _ if matches!(character, '"' | '\'') && follows(char::is_alphanumeric) => Break::Inside,
        _ if character == '\\' => Break::Inside,
        _ if matches!(character, '.' | '-' | ':') && follows(|next| next.is_ascii_digit()) => {
            Break::Inside
        }
        _ if character.is_alphanumeric() && follows(|next| next == '\\') => Break::Symbol,
        _ if character == ' ' => Break::Space,
        _ if follows(|next| matches!(next, ':' | ',' | ';')) => Break::Inside,
        _ if !character.is_alphanumeric() && character != '_' => Break::Symbol,
        // Scripts of wide characters have no spaces between words.
        _ if in_match || char_columns(character) > 1 => Break::Symbol,
        _ => Break::Inside,
    }
}

/// Like [`prose`], also inside matches, for the patterns themselves.
pub fn by_word(glyph: Glyph, next: Option<&Glyph>) -> Break {
    let ink = Ink::Plain;
    prose(Glyph { ink, ..glyph }, next)
}

/// Prefers to end rows after the directories of a file's path.
pub fn file_path(glyph: Glyph, next: Option<&Glyph>) -> Break {
    if glyph.character == '/' {
        Break::Part
    } else {
        by_word(glyph, next)
    }
}

/// Prefers to end rows before a key or index of a jq path.
pub fn jq_path(_glyph: Glyph, next: Option<&Glyph>) -> Break {
    if next.is_some_and(|next| matches!(next.character, '.' | '[')) {
        Break::Part
    } else {
        Break::Inside
    }
}

/// The symbol that stands for a character that would act on the terminal or on the order of
/// the text around it, or that is there but doesn't show.
pub fn picture(character: char) -> Option<char> {
    match u32::from(character) {
        code @ 0..0x20 => char::from_u32(0x2400 + code),
        0x7f => Some('\u{2421}'),
        0x200b | 0x200e | 0x200f | 0x2060 | 0xfeff | 0x202a..=0x202e | 0x2066..=0x2069 => {
            Some('\u{fffd}')
        }
        _ if character.is_control() => Some('\u{fffd}'),
        _ => None,
    }
}

/// The glyphs of texts that follow each other.
pub fn glyphs(parts: &[(Ink, &str)]) -> Vec<Glyph> {
    let glyphs = parts.iter().flat_map(|&(ink, text)| {
        text.chars().map(move |character| Glyph {
            character: picture(character).unwrap_or(character),
            ink,
        })
    });
    glyphs.collect()
}

/// Columns that `glyphs` take.
pub fn columns_of(glyphs: &[Glyph]) -> usize {
    glyphs
        .iter()
        .map(|glyph| char_columns(glyph.character))
        .sum()
}

/// `glyphs`, or their start and end around an ellipsis if they take more than `most` columns.
pub fn clipped(mut glyphs: Vec<Glyph>, most: usize) -> Vec<Glyph> {
    if columns_of(&glyphs) <= most {
        return glyphs;
    }
    let within = |glyphs: &mut dyn Iterator<Item = &Glyph>, room: usize| {
        let mut used = 0;
        let fitting = glyphs.take_while(|glyph| {
            used += char_columns(glyph.character);
            used <= room
        });
        fitting.count()
    };
    let end = within(&mut glyphs.iter().rev(), most / 3);
    let start = within(&mut glyphs.iter(), most - most / 3 - 1);
    let ellipsis = ELLIPSIS.chars().map(|character| Glyph {
        character,
        ink: Ink::Quiet,
    });
    glyphs.splice(start..glyphs.len() - end, ellipsis);
    glyphs
}

/// The rows of `glyphs` in `first` columns, then `rest`.
pub fn rows(glyphs: &[Glyph], first: usize, rest: usize, breaks: Breaks) -> Vec<Range<usize>> {
    let nexts = glyphs.iter().skip(1).map(Some).chain([None]);
    // A row that ends in the indentation would be empty.
    let mut is_indent = true;
    let widths: Vec<_> = (glyphs.iter().zip(nexts))
        .map(|(glyph, next)| {
            is_indent &= glyph.character == ' ';
            let ends = if is_indent {
                Break::Inside
            } else {
                breaks(*glyph, next)
            };
            (char_columns(glyph.character), ends)
        })
        .collect();
    wrapped(&widths, first, rest)
}

/// Writes `glyphs`, with one escape for each run in the same ink.
pub fn draw(out: &mut Vec<u8>, theme: &Theme, glyphs: &[Glyph]) {
    for run in glyphs.chunk_by(|one, other| one.ink == other.ink) {
        let text: String = run.iter().map(|glyph| glyph.character).collect();
        theme.paint(out, run[0].ink, &text);
    }
}

/// A text in a column of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    glyphs: Vec<Glyph>,
    rows: Vec<Range<usize>>,
    width: usize,
    at_end: bool,
}

impl Cell {
    /// Wraps `glyphs` in `width` columns.
    pub fn new(glyphs: Vec<Glyph>, width: usize, breaks: Breaks) -> Self {
        let rest = width.saturating_sub(HANG).max(1);
        Self {
            rows: rows(&glyphs, width, rest, breaks),
            glyphs,
            width,
            at_end: false,
        }
    }

    /// A `text` in one ink, at the end of its column if `at_end`, as for figures.
    pub fn figure(ink: Ink, text: &str, width: usize, at_end: bool) -> Self {
        let cell = Self::new(glyphs(&[(ink, text)]), width, prose);
        Self { at_end, ..cell }
    }

    /// The same cell with its text at the end of its column if `at_end`.
    pub fn aligned(self, at_end: bool) -> Self {
        Self { at_end, ..self }
    }

    /// How many rows it takes.
    pub fn height(&self) -> usize {
        self.rows.len()
    }

    /// The glyphs of a row, without the spaces that end it.
    fn row(&self, index: usize) -> &[Glyph] {
        let row = self.rows.get(index).cloned().unwrap_or(0..0);
        let row = &self.glyphs[row];
        let end = row.iter().rposition(|glyph| glyph.character != ' ');
        &row[..end.map_or(0, |end| end + 1)]
    }
}

/// Writes `cells` beside each other and ends the line. Their first row starts where the output
/// is, and the others after `lead`. No line ends in spaces.
pub fn beside(out: &mut Vec<u8>, theme: &Theme, lead: &[u8], cells: &[Cell]) {
    let height = cells.iter().map(Cell::height).max().unwrap_or(1);
    for index in 0..height {
        if index > 0 {
            out.extend_from_slice(lead);
        }
        let mut spaces = 0;
        for cell in cells {
            let row = cell.row(index);
            let hang = if index > 0 { HANG } else { 0 };
            let left = cell.width.saturating_sub(columns_of(row));
            if row.is_empty() {
                spaces += cell.width + GAP;
                continue;
            }
            let lead = if cell.at_end { left } else { hang.min(left) };
            out.extend(iter::repeat_n(b' ', spaces + lead));
            draw(out, theme, row);
            spaces = left - lead + GAP;
        }
        out.push(b'\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(text: &str, width: usize, breaks: Breaks) -> Cell {
        Cell::new(glyphs(&[(Ink::Plain, text)]), width, breaks)
    }

    fn shown(cells: &[Cell]) -> String {
        let mut out = Vec::new();
        beside(&mut out, &Theme::default(), b" ", cells);
        String::from_utf8(out).expect("output is UTF-8")
    }

    #[test]
    fn cells_wrap_beside_each_other() {
        let cells = [
            cell("logs/production/api.log", 12, file_path),
            Cell::figure(Ink::Plain, "7", 3, true),
            cell("$.items[0].name", 9, jq_path),
        ];

        assert_eq!(
            shown(&cells),
            "logs/           7  $.items\n   production         [0]\n   /api.log           .name\n"
        );
    }

    #[test]
    fn clipped_text_keeps_both_ends() {
        let text = |text| glyphs(&[(Ink::Plain, text)]);
        let clip = |glyphs| -> String {
            let clipped = clipped(glyphs, 9);
            clipped.iter().map(|glyph| glyph.character).collect()
        };

        assert_eq!(clip(text("0123456789abcdef")), "01234\u{2026}def");
        assert_eq!(clip(text("012345678")), "012345678");
    }

    #[test]
    fn characters_that_reorder_text_show_as_symbols() {
        assert_eq!(picture('\u{202e}'), Some('\u{fffd}'));
        assert_eq!(picture('\u{1b}'), Some('\u{241b}'));
        assert_eq!(picture('a'), None);
    }
}
