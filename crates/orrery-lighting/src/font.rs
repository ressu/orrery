//! Compact `3×5` bitmap font for static 2D matrix text rendering.

use crate::config::{Color, TextAlign};

/// Width of each glyph in pixels.
pub const GLYPH_WIDTH: u16 = 3;
/// Height of each glyph in pixels.
pub const GLYPH_HEIGHT: u16 = 5;
/// Horizontal gap between adjacent glyphs in pixels.
pub const GLYPH_SPACING: u16 = 1;

/// Returns the total pixel width required to render `text` in the `3×5` font.
pub fn text_pixel_width(text: &str) -> u16 {
    let count = text.chars().count();
    if count == 0 {
        return 0;
    }
    let cols = count * usize::from(GLYPH_WIDTH) + (count - 1) * usize::from(GLYPH_SPACING);
    u16::try_from(cols).unwrap_or(u16::MAX)
}

/// Rasterizes `text` into a `width × height` row-major pixel buffer using the `3×5` font.
pub fn rasterize_text(
    width: u16,
    height: u16,
    text: &str,
    color: Color,
    background: Color,
    align: TextAlign,
) -> Vec<Color> {
    let w = usize::from(width);
    let h = usize::from(height);
    let mut out = vec![background; w * h];
    if w == 0 || h == 0 || text.is_empty() {
        return out;
    }

    let text_w = usize::from(text_pixel_width(text));
    let x_start: isize = match align {
        TextAlign::Left => 0,
        TextAlign::Center => (w as isize - text_w as isize) / 2,
        TextAlign::Right => w as isize - text_w as isize,
    };
    let y_start: isize = (h as isize - GLYPH_HEIGHT as isize) / 2;

    let mut cursor_x = x_start;
    for ch in text.chars() {
        let rows = glyph_3x5(ch);
        for (dy, &bits) in rows.iter().enumerate() {
            let py = y_start + dy as isize;
            if py < 0 || py >= h as isize {
                continue;
            }
            for dx in 0..usize::from(GLYPH_WIDTH) {
                let px = cursor_x + dx as isize;
                if px < 0 || px >= w as isize {
                    continue;
                }
                if (bits >> (2 - dx)) & 1 == 1 {
                    out[py as usize * w + px as usize] = color;
                }
            }
        }
        cursor_x += (GLYPH_WIDTH + GLYPH_SPACING) as isize;
    }
    out
}

/// Returns a 5-row `3×5` glyph bitmap (bits `2..=0` = left..right pixel).
pub fn glyph_3x5(ch: char) -> [u8; 5] {
    match ch.to_ascii_uppercase() {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b001, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        'A' => [0b010, 0b101, 0b111, 0b101, 0b101],
        'B' => [0b110, 0b101, 0b110, 0b101, 0b110],
        'C' => [0b111, 0b100, 0b100, 0b100, 0b111],
        'D' => [0b110, 0b101, 0b101, 0b101, 0b110],
        'E' => [0b111, 0b100, 0b110, 0b100, 0b111],
        'F' => [0b111, 0b100, 0b110, 0b100, 0b100],
        'G' => [0b111, 0b100, 0b101, 0b101, 0b111],
        'H' => [0b101, 0b101, 0b111, 0b101, 0b101],
        'I' => [0b111, 0b010, 0b010, 0b010, 0b111],
        'J' => [0b001, 0b001, 0b001, 0b101, 0b111],
        'K' => [0b101, 0b101, 0b110, 0b101, 0b101],
        'L' => [0b100, 0b100, 0b100, 0b100, 0b111],
        'M' => [0b101, 0b111, 0b111, 0b101, 0b101],
        'N' => [0b101, 0b111, 0b111, 0b111, 0b101],
        'O' => [0b111, 0b101, 0b101, 0b101, 0b111],
        'P' => [0b111, 0b101, 0b111, 0b100, 0b100],
        'Q' => [0b111, 0b101, 0b101, 0b111, 0b001],
        'R' => [0b111, 0b101, 0b110, 0b101, 0b101],
        'S' => [0b111, 0b100, 0b111, 0b001, 0b111],
        'T' => [0b111, 0b010, 0b010, 0b010, 0b010],
        'U' => [0b101, 0b101, 0b101, 0b101, 0b111],
        'V' => [0b101, 0b101, 0b101, 0b101, 0b010],
        'W' => [0b101, 0b101, 0b111, 0b111, 0b101],
        'X' => [0b101, 0b101, 0b010, 0b101, 0b101],
        'Y' => [0b101, 0b101, 0b010, 0b010, 0b010],
        'Z' => [0b111, 0b001, 0b010, 0b100, 0b111],
        '%' => [0b101, 0b001, 0b010, 0b100, 0b101],
        '/' => [0b001, 0b001, 0b010, 0b100, 0b100],
        ':' => [0b000, 0b010, 0b000, 0b010, 0b000],
        '.' => [0b000, 0b000, 0b000, 0b000, 0b010],
        '-' => [0b000, 0b000, 0b111, 0b000, 0b000],
        '+' => [0b000, 0b010, 0b111, 0b010, 0b000],
        '_' => [0b000, 0b000, 0b000, 0b000, 0b111],
        '!' => [0b010, 0b010, 0b010, 0b000, 0b010],
        '?' => [0b111, 0b001, 0b010, 0b000, 0b010],
        '°' => [0b110, 0b110, 0b000, 0b000, 0b000],
        _ => [0b000, 0b000, 0b000, 0b000, 0b000],
    }
}
