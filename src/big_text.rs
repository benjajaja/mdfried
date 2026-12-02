use std::{fmt::Write as _, num::NonZeroU16};

use crossterm::{Command as _, style::SetForegroundColor};
use ratatui::{
    buffer::CellDiffOption, layout::Rect, prelude::IntoCrossterm as _, style::Color,
    widgets::Widget,
};
use unicode_width::UnicodeWidthChar as _;

/// Yields slices of chars where each chunk has unicode width <= max_width.
/// Wide characters (width > 1) are always in their own chunk due to Kitty limitations (or perhaps
/// this is problem with the implementation - in any case this solves it).
fn unicode_chunks(chars: &[char], max_width: u8) -> impl Iterator<Item = (&[char], u8)> {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start >= chars.len() {
            return None;
        }
        let mut end = start;
        let mut width = 0;
        while end < chars.len() {
            let char_width = chars[end].width().unwrap_or(1) as u8;
            if char_width > 1 {
                if width > 0 {
                    break; // end current chunk, wide char starts next chunk
                }
                // wide char alone
                width = char_width;
                end += 1;
                break;
            }
            if width + char_width > max_width {
                break;
            }
            width += char_width;
            end += 1;
        }
        let chunk = &chars[start..end];
        start = end;
        Some((chunk, width))
    })
}

pub struct BigText<'a> {
    text: &'a str,
    tier: u8,
    color: Option<Color>,
}

impl<'a> BigText<'a> {
    pub fn new(text: &'a str, tier: u8, color: Option<Color>) -> Self {
        BigText { text, tier, color }
    }

    /// When wrapping with text-wrap, the final line width must be known in advance before
    /// rendering.
    pub fn size_ratio(tier: u8) -> (u8, u8) {
        match tier {
            1 => (7, 7),
            2 => (5, 6),
            3 => (3, 4),
            4 => (2, 3),
            5 => (3, 5),
            _ => (1, 3),
        }
    }

    /// Returns the sequence, and the width in cells of the (2 rows high) multicell it produces.
    fn text_sizing_sequence(&self) -> (String, u16) {
        let (n, d) = BigText::size_ratio(self.tier);

        let mut symbol = String::new();

        if let Some(color) = self.color {
            SetForegroundColor(color.into_crossterm())
                .write_ansi(&mut symbol)
                .expect("write to string");
        }

        let mut cells_width: u16 = 0;
        let chars: Vec<char> = self.text.chars().collect();
        for (chunk, chunk_width) in unicode_chunks(&chars, d) {
            // w=n for full chunks (width == d), round up for partial chunks to avoid clipping
            let w = if chunk_width == d {
                n
            } else {
                (chunk_width * n).div_ceil(d)
            };

            // Each chunk is a multicell of (s * w) x s cells, with s = 2.
            cells_width = cells_width.saturating_add(2 * w as u16);
            write!(symbol, "\x1b]66;s=2:n={n}:d={d}:w={w};").expect("write to string");
            symbol.extend(chunk);
            write!(symbol, "\x1b\\").expect("write to string");
        }

        if self.color.is_some() {
            // Reset color
            write!(symbol, "\x1b[0m").expect("write to string");
        }

        (symbol, cells_width)
    }
}

impl Widget for BigText<'_> {
    fn render(self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        let (symbol, cells_width) = self.text_sizing_sequence();
        let Some(cells_width) = NonZeroU16::new(cells_width.min(area.width)) else {
            return;
        };

        // The sequence is written in the first cell, and draws a multicell covering the first
        // `cells_width` cells of each row. ratatui must not write to those cells, or they would
        // erase the multicell. ForcedWidth tells ratatui how many cells the sequence really
        // occupies (rather than the width of the escape sequence's characters), so the cursor
        // position is tracked correctly. All other cells in the area are left as regular blanks,
        // so ratatui's diff clears whatever was there before.
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                let Some(cell) = buf.cell_mut((x, y)) else {
                    continue;
                };
                if x == area.left() && y == area.top() {
                    cell.set_symbol(&symbol);
                    cell.set_diff_option(CellDiffOption::ForcedWidth(cells_width));
                } else if x < area.left() + cells_width.get() {
                    cell.set_diff_option(CellDiffOption::Skip);
                }
            }
        }
    }
}
