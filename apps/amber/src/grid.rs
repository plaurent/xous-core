//! Lay out REPL text on a character grid.
//!
//! An array language's output only reads right when its columns line up:
//! vectors, matrices, tables, plots. The device fonts get in the way of that
//! in two ways, and this module works around both:
//!
//! * Even in the Monospace style a space is a pixel narrower than every other glyph (the typesetter doesn't
//!   kern spaces), so a line drawn as one string drifts left a pixel per space. Instead each run of non-space
//!   characters (a *token*) is drawn separately at its exact grid position. The Large sizes are proportional
//!   fonts; their tokens are put on a grid of cells as wide as a digit, and pushed right if a wide word would
//!   overlap.
//!
//! What the user types, and the app's own messages, don't need columns: they
//! flow as ordinary text (see [`wrap_px`]), one string a line.
//!
//! * The fonts have no box-drawing (U+2500..) or braille (U+2800..) glyphs, which Amber's plots are made of.
//!   Those are drawn as graphics instead: line strokes from the cell's centre, and dots.

use blitstr2::GlyphStyle;

/// The transcript's three font sizes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Size {
    /// Monospace, 15 px glyphs on an 8 px pitch: ~41 columns
    Normal,
    /// the Large style (Small, doubled): ~29 columns
    Large,
    /// the Extra-large style (Regular, doubled): ~25 columns
    ExtraLarge,
}

impl Size {
    pub const ALL: [Size; 3] = [Size::Normal, Size::Large, Size::ExtraLarge];

    pub fn style(self) -> GlyphStyle {
        match self {
            Size::Normal => GlyphStyle::Monospace,
            Size::Large => GlyphStyle::Large,
            Size::ExtraLarge => GlyphStyle::ExtraLarge,
        }
    }

    /// Width of a grid cell. Monospace: its exact advance (7 px + 1 kerning).
    /// The doubled styles: a digit's advance (5*2+1 and 6*2+1; the Extra-large
    /// 4 is 2 px wider, which the space after a number absorbs).
    pub fn cell_w(self) -> isize {
        match self {
            Size::Normal => 8,
            Size::Large => 11,
            Size::ExtraLarge => 13,
        }
    }

    /// Height of a row (glyphs are 15, 24 and 30 px tall).
    pub fn row_h(self) -> isize {
        match self {
            Size::Normal => 16,
            Size::Large => 26,
            Size::ExtraLarge => 32,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Size::Normal => "Normal",
            Size::Large => "Large",
            Size::ExtraLarge => "Extra large",
        }
    }
}

/// Horizontal advance of `ch` in pixels, as the typesetter lays it out.
pub fn advance(ch: char, size: Size) -> isize {
    let g = match size {
        Size::Normal => blitstr2::mono_glyph(ch),
        Size::Large => blitstr2::large_glyph(ch),
        Size::ExtraLarge => blitstr2::extra_large_glyph(ch),
    };
    match g {
        // the typesetter doesn't kern spaces
        Ok(g) if ch == ' ' => g.wide as isize,
        Ok(g) => (g.wide + g.kern) as isize,
        // outside the Latin fonts (CJK, emoji): the typesetter falls back to a wide glyph
        Err(_) => 2 * size.cell_w(),
    }
}

/// Hard-wrap `text` to lines of at most `cols` characters, as a terminal
/// would: every character kept, spaces included, wrapped wherever the line is
/// full. Tabs expand to the next multiple of 8; other control characters
/// (and ANSI escape sequences, should any slip through) are dropped.
pub fn wrap(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(1);
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        let mut n = 0;
        let mut chars = para.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\u{1b}' {
                // CSI ... final byte
                if chars.peek() == Some(&'[') {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                continue;
            }
            let (ch, reps) = match ch {
                '\t' => (' ', 8 - n % 8),
                c if c.is_control() => continue,
                c => (c, 1),
            };
            for _ in 0..reps {
                if n == cols {
                    out.push(std::mem::take(&mut line));
                    n = 0;
                }
                line.push(ch);
                n += 1;
            }
        }
        out.push(line);
    }
    out
}

/// Hard-wrap `text` for flowing text: as [`wrap`], but each line as long as
/// fits in `width` pixels at `size` rather than a number of columns.
pub fn wrap_px(text: &str, width: isize, size: Size) -> Vec<String> {
    let mut out = Vec::new();
    for line in wrap(text, usize::MAX) {
        let mut cur = String::new();
        let mut px = 0;
        for ch in line.chars() {
            let a = advance(ch, size);
            if px + a > width && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                px = 0;
            }
            cur.push(ch);
            px += a;
        }
        out.push(cur);
    }
    out
}

/// One thing to draw for a line, positioned in pixels from the line's left edge.
#[derive(Debug, PartialEq)]
pub enum Piece {
    /// a run of ordinary characters
    Text { x: isize, text: String },
    /// a braille cell (U+2800 + `dots`) in column `col`
    Braille { col: usize, dots: u8 },
    /// a box-drawing cell in column `col`: strokes from its centre to the
    /// edges named in `arms` (see [`LEFT`] ...), `heavy` ones 2 px wide
    Box { col: usize, arms: u8, heavy: bool },
}

pub const LEFT: u8 = 1;
pub const RIGHT: u8 = 2;
pub const UP: u8 = 4;
pub const DOWN: u8 = 8;

/// The strokes of the box-drawing characters Amber prints (its plots, and its
/// tables if `GRID` is set back to a box style), light and heavy.
pub fn box_arms(ch: char) -> Option<(u8, bool)> {
    let (a, h) = match ch {
        '─' => (LEFT | RIGHT, false),
        '━' => (LEFT | RIGHT, true),
        '│' => (UP | DOWN, false),
        '┃' => (UP | DOWN, true),
        '┌' | '╭' => (RIGHT | DOWN, false),
        '┏' => (RIGHT | DOWN, true),
        '┐' | '╮' => (LEFT | DOWN, false),
        '┓' => (LEFT | DOWN, true),
        '└' | '╰' => (RIGHT | UP, false),
        '┗' => (RIGHT | UP, true),
        '┘' | '╯' => (LEFT | UP, false),
        '┛' => (LEFT | UP, true),
        '├' => (UP | DOWN | RIGHT, false),
        '┣' => (UP | DOWN | RIGHT, true),
        '┤' => (UP | DOWN | LEFT, false),
        '┫' => (UP | DOWN | LEFT, true),
        '┬' => (LEFT | RIGHT | DOWN, false),
        '┳' => (LEFT | RIGHT | DOWN, true),
        '┴' => (LEFT | RIGHT | UP, false),
        '┻' => (LEFT | RIGHT | UP, true),
        '┼' => (LEFT | RIGHT | UP | DOWN, false),
        '╋' => (LEFT | RIGHT | UP | DOWN, true),
        _ => return None,
    };
    Some((a, h))
}

/// Split a wrapped line into what to draw: tokens at their grid columns (or
/// later, if the token before them ran long), braille and box cells as
/// graphics. Spaces aren't drawn at all.
pub fn layout(line: &str, size: Size) -> Vec<Piece> {
    let cell = size.cell_w();
    let mut out = Vec::new();
    // the token being gathered: its column, text and pixel width
    let mut tok: Option<(usize, String, isize)> = None;
    // where the last token drawn ended, so a long one can't be overdrawn
    let mut end = 0isize;
    let flush = |tok: &mut Option<(usize, String, isize)>, out: &mut Vec<Piece>, end: &mut isize| {
        if let Some((col, text, w)) = tok.take() {
            let x = (col as isize * cell).max(*end);
            *end = x + w;
            out.push(Piece::Text { x, text });
        }
    };
    for (col, ch) in line.chars().enumerate() {
        if ch == ' ' || ch == '\u{a0}' {
            flush(&mut tok, &mut out, &mut end);
            // a token that ran into this space's cell (a wide word in a
            // proportional size): keep a gap before whatever comes next
            if end > col as isize * cell {
                end += cell / 2;
            }
        } else if ('\u{2800}'..='\u{28ff}').contains(&ch) {
            flush(&mut tok, &mut out, &mut end);
            if ch != '\u{2800}' {
                out.push(Piece::Braille { col, dots: (ch as u32 - 0x2800) as u8 });
            }
        } else if let Some((arms, heavy)) = box_arms(ch) {
            flush(&mut tok, &mut out, &mut end);
            out.push(Piece::Box { col, arms, heavy });
        } else {
            let w = advance(ch, size);
            match &mut tok {
                Some((_, text, tw)) => {
                    text.push(ch);
                    *tw += w;
                }
                None => tok = Some((col, ch.to_string(), w)),
            }
        }
    }
    flush(&mut tok, &mut out, &mut end);
    out
}

/// Where braille dot `bit` (0..8, Unicode's numbering 1..8 less one) sits in
/// its cell, as (column 0/1, row 0..3).
pub fn braille_dot(bit: u8) -> (isize, isize) {
    match bit {
        0 => (0, 0),
        1 => (0, 1),
        2 => (0, 2),
        3 => (1, 0),
        4 => (1, 1),
        5 => (1, 2),
        6 => (0, 3),
        _ => (1, 3),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_hard_and_keeps_spaces() {
        assert_eq!(wrap("ab  cd", 3), vec!["ab ", " cd"]);
        assert_eq!(wrap("a\n\nb", 5), vec!["a", "", "b"]);
        assert_eq!(wrap("a\tb", 20), vec!["a       b"]);
        assert_eq!(wrap("\u{1b}[1;38;2;1;2;3mx\u{1b}[0m", 5), vec!["x"]);
    }

    #[test]
    fn flowing_text_wraps_by_width() {
        let lines = wrap_px(&"w".repeat(30), 100, Size::Normal);
        assert!(lines.iter().all(|l| l.chars().count() * 8 <= 100), "{:?}", lines);
        assert_eq!(lines.concat(), "w".repeat(30));
    }

    #[test]
    fn mono_tokens_land_on_the_grid() {
        let p = layout("sym|  px", Size::Normal);
        assert_eq!(
            p,
            vec![Piece::Text { x: 0, text: "sym|".into() }, Piece::Text { x: 48, text: "px".into() }]
        );
    }

    #[test]
    fn numbers_fit_their_cells() {
        // a number token then sits exactly on the grid in every size, so the
        // columns of a vector or matrix line up (a wide letter, like the w of
        // the infinity 0w, pushes what follows it right instead)
        for size in Size::ALL {
            for ch in "0123456789.-:eENn".chars() {
                // (the Extra-large 4 is 2 px over: the space after a number takes it)
                let slack = if size == Size::ExtraLarge && ch == '4' { 2 } else { 0 };
                assert!(
                    advance(ch, size) <= size.cell_w() + slack,
                    "{:?} {:?} {}",
                    size,
                    ch,
                    advance(ch, size)
                );
            }
        }
    }

    #[test]
    fn plot_cells_become_graphics() {
        let p = layout(" 1.0 ┤⠁ ", Size::Normal);
        assert_eq!(p[1], Piece::Box { col: 5, arms: UP | DOWN | LEFT, heavy: false });
        assert_eq!(p[2], Piece::Braille { col: 6, dots: 1 });
    }
}
