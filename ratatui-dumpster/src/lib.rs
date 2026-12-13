//! Dump a [`ratatui::buffer::Buffer`] as plain, append-only ANSI lines.
//!
//! Unlike ratatui's backends, nothing here positions the cursor absolutely, queries the
//! terminal, or needs raw mode, so the output works in scrollback and when redirected.

use std::io;

use ratatui::{
    buffer::{Buffer, CellDiffOption, CellWidth as _},
    crossterm::{
        cursor::MoveToColumn,
        queue,
        style::{
            Attribute, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
        },
    },
    prelude::IntoCrossterm as _,
    style::{Color as RColor, Modifier},
};

/// Write the first `rows` rows of `buf` to `out` as styled ANSI lines, one `\n` per row.
///
/// See [`write_buffer_row`] for how cells are written.
pub fn write_buffer_rows(buf: &Buffer, rows: u16, out: &mut impl io::Write) -> io::Result<()> {
    for y in 0..rows.min(buf.area().height) {
        write_buffer_row(buf, y, out)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

/// Write row `y` of `buf` to `out` as a styled ANSI line, without the line break.
///
/// Where the cursor ends up after a `Skip` or multi-column cell is not trusted, so the next cell
/// is positioned with a column move. The cursor is assumed to still be on the same row.
///
/// Cells are written like the ratatui backend would write them when diffing: a `Skip` cell is not
/// written at all (it is covered by an escape sequence in an earlier cell, such as a big header
/// or an image), and a cell wider than one column (`ForcedWidth`, e.g. an OSC 8 link, or a wide
/// character) covers the following columns.
pub fn write_buffer_row(buf: &Buffer, y: u16, out: &mut impl io::Write) -> io::Result<()> {
    let area = *buf.area();
    let mut prev_fg = RColor::Reset;
    let mut prev_bg = RColor::Reset;
    let mut prev_mod = Modifier::empty();
    // After skipping cells, the cursor is wherever the escape sequence left it, so the next
    // written cell must be positioned explicitly (see below).
    let mut skipped = false;
    let mut x = 0;
    while x < area.width {
        let cell = &buf[(x, y)];
        if matches!(cell.diff_option, CellDiffOption::Skip) {
            skipped = true;
            x += 1;
            continue;
        }
        if skipped {
            queue!(out, MoveToColumn(x))?;
            skipped = false;
        }
        if cell.modifier != prev_mod {
            // Only emit the attributes that changed; colors are unaffected.
            ModifierDiff {
                from: prev_mod,
                to: cell.modifier,
            }
            .queue(&mut *out)?;
            prev_mod = cell.modifier;
        }
        if cell.fg != prev_fg {
            queue!(out, SetForegroundColor(cell.fg.into_crossterm()))?;
            prev_fg = cell.fg;
        }
        if cell.bg != prev_bg {
            queue!(out, SetBackgroundColor(cell.bg.into_crossterm()))?;
            prev_bg = cell.bg;
        }
        queue!(out, Print(cell.symbol()))?;
        let width = cell.cell_width().max(1);
        // Like the ratatui backend, don't trust where the cursor ends up after a cell that
        // is not exactly one column wide, because it may contain an escape sequence.
        skipped |= width != 1;
        x += width;
    }
    queue!(out, ResetColor)?;
    Ok(())
}

/// The attribute changes needed to go from one [`Modifier`] set to another.
///
/// Same logic as the (private) one in ratatui's crossterm backend.
struct ModifierDiff {
    from: Modifier,
    to: Modifier,
}

impl ModifierDiff {
    fn queue<W: io::Write>(self, mut w: W) -> io::Result<()> {
        let removed = self.from - self.to;
        if removed.contains(Modifier::REVERSED) {
            queue!(w, SetAttribute(Attribute::NoReverse))?;
        }
        // Bold and Dim are both reset by the Normal intensity attribute, so whichever should
        // remain must be applied again afterwards.
        let reset_intensity = removed.intersects(Modifier::BOLD | Modifier::DIM);
        if reset_intensity {
            queue!(w, SetAttribute(Attribute::NormalIntensity))?;
            if self.to.contains(Modifier::DIM) {
                queue!(w, SetAttribute(Attribute::Dim))?;
            }
            if self.to.contains(Modifier::BOLD) {
                queue!(w, SetAttribute(Attribute::Bold))?;
            }
        }
        if removed.contains(Modifier::ITALIC) {
            queue!(w, SetAttribute(Attribute::NoItalic))?;
        }
        if removed.contains(Modifier::UNDERLINED) {
            queue!(w, SetAttribute(Attribute::NoUnderline))?;
        }
        if removed.contains(Modifier::CROSSED_OUT) {
            queue!(w, SetAttribute(Attribute::NotCrossedOut))?;
        }
        if removed.contains(Modifier::HIDDEN) {
            queue!(w, SetAttribute(Attribute::NoHidden))?;
        }
        if removed.intersects(Modifier::SLOW_BLINK | Modifier::RAPID_BLINK) {
            queue!(w, SetAttribute(Attribute::NoBlink))?;
        }

        let added = self.to - self.from;
        if added.contains(Modifier::REVERSED) {
            queue!(w, SetAttribute(Attribute::Reverse))?;
        }
        if added.contains(Modifier::BOLD) && !reset_intensity {
            queue!(w, SetAttribute(Attribute::Bold))?;
        }
        if added.contains(Modifier::ITALIC) {
            queue!(w, SetAttribute(Attribute::Italic))?;
        }
        if added.contains(Modifier::UNDERLINED) {
            queue!(w, SetAttribute(Attribute::Underlined))?;
        }
        if added.contains(Modifier::DIM) && !reset_intensity {
            queue!(w, SetAttribute(Attribute::Dim))?;
        }
        if added.contains(Modifier::CROSSED_OUT) {
            queue!(w, SetAttribute(Attribute::CrossedOut))?;
        }
        if added.contains(Modifier::HIDDEN) {
            queue!(w, SetAttribute(Attribute::Hidden))?;
        }
        if added.contains(Modifier::SLOW_BLINK) {
            queue!(w, SetAttribute(Attribute::SlowBlink))?;
        }
        if added.contains(Modifier::RAPID_BLINK) {
            queue!(w, SetAttribute(Attribute::RapidBlink))?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use std::num::NonZeroU16;

    use ratatui::{
        buffer::{Buffer, CellDiffOption},
        layout::Rect,
        style::{Color, Modifier, Style},
    };

    use super::write_buffer_rows;

    fn rows(buf: &Buffer, rows: u16) -> String {
        let mut out = Vec::new();
        write_buffer_rows(buf, rows, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn plain_cells() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
        buf.set_string(0, 0, "abcd", ratatui::style::Style::new());
        assert_eq!(rows(&buf, 1), "abcd\x1b[0m\n");
    }

    /// The covered cells of a multi-column cell, such as an OSC 8 link, are not written again.
    #[test]
    fn forced_width_cell_covers_following_cells() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        buf.set_string(0, 0, "Xeleaseyz", ratatui::style::Style::new());
        buf[(1, 0)].set_symbol("e");
        buf[(0, 0)]
            .set_symbol("<link>")
            .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::new(7).unwrap()));
        assert_eq!(rows(&buf, 1), "<link>\x1b[8Gy\x1b[0m\n");
    }

    /// Skipped cells (covered by an escape sequence in an earlier cell, such as a big header) are
    /// not written, and a later cell is positioned explicitly.
    #[test]
    fn skipped_cells_are_not_written() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 6, 2));
        buf[(0, 0)].set_symbol("<big>");
        for y in 0..2 {
            for x in 0..6 {
                if (x, y) != (0, 0) {
                    buf[(x, y)]
                        .set_symbol("#")
                        .set_diff_option(CellDiffOption::Skip);
                }
            }
        }
        buf[(5, 0)]
            .set_symbol("z")
            .set_diff_option(CellDiffOption::None);
        assert_eq!(rows(&buf, 2), "<big>\x1b[6Gz\x1b[0m\n\x1b[0m\n");
    }

    /// A wide character occupies two columns, so the following column is not written.
    #[test]
    fn wide_char_covers_following_cell() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
        buf.set_string(0, 0, "コa", ratatui::style::Style::new());
        assert_eq!(rows(&buf, 1), "コ\x1b[3Ga \x1b[0m\n");
    }

    /// Only the changed attribute is emitted, and colors are not touched.
    #[test]
    fn modifier_changes_are_diffed() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 3, 1));
        let red = Style::new().fg(Color::Red);
        buf.set_string(0, 0, "a", red.add_modifier(Modifier::BOLD));
        buf.set_string(
            1,
            0,
            "b",
            red.add_modifier(Modifier::BOLD | Modifier::ITALIC),
        );
        buf.set_string(2, 0, "c", red.add_modifier(Modifier::ITALIC));
        // bold on; italic added; bold removed (intensity reset, italic stays, no re-bold).
        assert_eq!(
            rows(&buf, 1),
            "\x1b[1m\x1b[38;5;1ma\x1b[3mb\x1b[22mc\x1b[0m\n"
        );
    }

    /// Removing bold while dim stays must re-apply dim after the intensity reset.
    #[test]
    fn intensity_reset_reapplies_remaining() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));
        buf.set_string(
            0,
            0,
            "a",
            Style::new().add_modifier(Modifier::BOLD | Modifier::DIM),
        );
        buf.set_string(1, 0, "b", Style::new().add_modifier(Modifier::DIM));
        assert_eq!(rows(&buf, 1), "\x1b[1m\x1b[2ma\x1b[22m\x1b[2mb\x1b[0m\n");
    }
}
