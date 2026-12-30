use std::{
    io::{self, Write as _},
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    thread,
    time::{Duration, Instant},
};

use ratatui::{
    DefaultTerminal,
    buffer::{Buffer, CellDiffOption},
    layout::{Position, Rect},
};

use crate::{
    error::Error,
    keybindings::{self, PollResult},
    model::Model,
    view::view,
};

/// In dump mode, give up waiting for pending images and headers when no more of the document has
/// settled for this long.
const DUMP_STALL_LIMIT: Duration = Duration::from_secs(5);

/// Elm / TEA / The Elm Architecture -like runtime loop.
///
/// 1. `model.process_events()`: The TEA "update".
/// 2. `keybindings::poll()`: Part 2 of TEA "update", mostly user input and some terminal events.
/// 3. `view(&model, &mut buf)`: ELM "view", just writes to a buffer.
/// 4. `terminal.draw()`: ELM runtime renderer.
///
/// Since mdfried makes heavy usage of images, `terminal.draw()` might be slower than usual, so we
/// offload it onto another thread. If the previous frame has not completed rendering and the
/// buffer has not been returned, the frame is dropped and events and inputs are processed again.
///
/// This means, for example, if the user holds down the "scroll down" key, the model's scroll
/// position continuously gets updated regardless of `terminal.draw()` slowness, and the scroll
/// movement speed is consistent, and there is also no other "input buildup".
pub fn run_loop(mut terminal: DefaultTerminal, mut model: Model) -> Result<(), Error> {
    // Quick, say hi!
    terminal.draw(|frame| {
        let cursor_position = view(&model, frame.buffer_mut());
        if let Some(cursor_position) = cursor_position {
            frame.set_cursor_position(cursor_position);
        }
    })?;

    // Send the buffer back and forth to avoid allocating every frame, also serves as "dropped"
    // signal, when not returned already.
    let (buf_in_tx, buf_in_rx) = mpsc::sync_channel::<(Buffer, Option<Position>)>(1);
    let (buf_out_tx, buf_out_rx) = mpsc::sync_channel::<Buffer>(1);
    buf_out_tx
        .send(Buffer::empty(model.screen_size.into()))
        .expect("unreachable: channel has capacity 1");

    let render_thread = thread::Builder::new()
        .name("render".into())
        .spawn(move || -> Result<(), Error> { render(terminal, buf_in_rx, buf_out_tx) })?;

    let mut dropped = false;
    loop {
        let (had_events, _, had_reload) = model.process_events()?;

        let (had_input, skip_render) = match keybindings::poll(had_events, &mut model)? {
            PollResult::Quit => break,
            PollResult::None => (false, false),
            PollResult::HadInput => (true, false),
            PollResult::SkipRender => (true, true),
        };

        let should_render = dropped || ((had_events || had_input) && !skip_render && !had_reload);

        if should_render {
            let mut buf = match buf_out_rx.try_recv() {
                Err(err) => match err {
                    TryRecvError::Disconnected => {
                        log::warn!("no buffer: disconnected");
                        break;
                    }
                    TryRecvError::Empty => {
                        log::warn!("dropping frame");
                        dropped = true;
                        continue;
                    }
                },
                Ok(mut buf) => {
                    buf.resize(model.screen_size.into());
                    buf
                }
            };

            let cursor_position = view(&model, &mut buf);
            if let Err(err) = buf_in_tx.try_send((buf, cursor_position)) {
                match err {
                    TrySendError::Full(_) => {
                        // How did we get here?
                        log::warn!("frame dropped!");
                        dropped = true;
                    }
                    TrySendError::Disconnected(_) => {
                        log::error!("render buffer channel disconnected");
                        break;
                    }
                }
            } else {
                dropped = false;
            }
        }
    }

    drop(buf_in_tx); // Must drop before joining the threads!
    render_thread
        .join()
        .map_err(|err| Error::Thread(format!("{err:?}")))??;

    Ok(())
}

fn render(
    mut terminal: DefaultTerminal,
    buf_in: Receiver<(Buffer, Option<Position>)>,
    buf_out: SyncSender<Buffer>,
) -> Result<(), Error> {
    while let Ok((mut buf, cursor_position)) = buf_in.recv() {
        let mut hide_cursor = false;
        terminal.draw(|frame| {
            // `draw` has already autoresized to the real terminal size, which may be newer than
            // the model's `screen_size` the buffer was made for. A mismatch would panic when
            // diffing. The pending `Event::Resize` will trigger a correct redraw.
            buf.resize(frame.area());
            std::mem::swap(frame.buffer_mut(), &mut buf);
            // frame.set_cursor_position(cursor_position);
            if let Some(cursor_position) = cursor_position {
                frame.set_cursor_position(cursor_position);
            } else {
                hide_cursor = true;
            }
        })?;
        if hide_cursor {
            terminal.hide_cursor()?;
        }

        // Guaranteed to be empty since we hold the buffer.
        buf_out
            .send(buf)
            .map_err(|err| Error::Thread(format!("could not return buffer: {err}")))?;
    }
    // Cursor might be in weird places, prompt or whatever should always show at the bottom now.
    Ok(terminal.set_cursor_position((0, terminal.size()?.height - 1))?)
}

/// Render the full document to the main screen (no alternate screen, no interaction) and return.
///
/// Output is progressive: lines are written as soon as everything before them has settled, so a
/// slow image only holds back the lines after it. Gives up on pending content after
/// `DUMP_STALL_LIMIT` without progress.
///
/// Writes buffer rows sequentially to stdout — no cursor-position queries, no raw mode required.
/// Works with both TTY and redirected stdout.
pub fn dump(mut model: Model) -> Result<(), Error> {
    let mut out = io::BufWriter::new(io::stdout());
    let mut emitted = 0_u16;
    let mut parsed = false;
    let mut deadline = Instant::now() + DUMP_STALL_LIMIT;
    loop {
        let (_, had_done, _) = model.process_events()?;
        parsed |= had_done;
        let done = parsed && !model.has_pending_content();

        // Output is append-only, so only write lines that can no longer change, which is
        // everything before the first section the worker is still working on.
        let target = if done {
            model.total_lines()
        } else {
            model.settled_lines()
        };
        if target > emitted {
            dump_lines(&mut model, &mut out, emitted, target)?;
            emitted = target;
            deadline = Instant::now() + DUMP_STALL_LIMIT;
        }

        if done {
            break;
        }
        if Instant::now() > deadline {
            log::warn!("dump stalled for {DUMP_STALL_LIMIT:?}, giving up on pending content");
            // Write the rest as it is, including unloaded placeholders.
            let total = model.total_lines();
            if total > emitted {
                dump_lines(&mut model, &mut out, emitted, total)?;
                emitted = total;
            }
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    if emitted > 0 {
        use ratatui::crossterm::{queue, style::ResetColor};
        queue!(out, ResetColor)?;
        // Big headers disable autowrap (DECAWM) while they are written; don't leave the user's
        // shell like that. Harmless if it was already enabled.
        out.write_all(b"\x1b[?7h")?;
    }
    out.flush()?;
    Ok(())
}

/// Write document lines `from..to` (as a window of the document, by scroll offset) to `out`, one
/// screenful at a time, and flush.
fn dump_lines(
    model: &mut Model,
    out: &mut impl io::Write,
    from: u16,
    to: u16,
) -> Result<(), Error> {
    let width = model.screen_size.width;
    // Full buffer height lets view() place the status bar at the last row, which we skip.
    let full_height = model.screen_size.height.max(2);
    let content_height = model.inner_height().max(1);

    let mut scroll = from;
    while scroll < to {
        // Pages must not cut big headers in two, or they are not drawn at all.
        let page_end = model.page_end(scroll, content_height).min(to);
        let page_lines = page_end - scroll;
        let mut buf = Buffer::empty(Rect::new(0, 0, width, full_height));
        model.scroll = scroll;
        view(model, &mut buf);
        write_page(&buf, page_lines, out)?;
        scroll += page_lines;
    }
    out.flush()?;
    Ok(())
}

/// Write the first `page_lines` rows of `buf`, returning how many rows were consumed, which is
/// always `page_lines`: an image's rows are written by its anchor row.
fn write_page(buf: &Buffer, page_lines: u16, out: &mut impl io::Write) -> Result<u16, Error> {
    let mut y = 0;
    while y < page_lines {
        // An image reaching past the page end is cut off: the next page starts after this one, so
        // rows must not be consumed that this page does not own.
        let covered = rows_covered_below(buf, y).min(page_lines - y - 1);
        // A one column sixel is put back at its first row by ratatui-image, unlike wider images
        // which leave the cursor in the last row. Where the terminal leaves the cursor is
        // unknown, and a saved cursor row is wrong if the image scrolls the screen. So scroll
        // first, to make room, and the image no longer needs to.
        let narrow = one_column_sixel_rows_below(buf, y).min(page_lines - y - 1);
        if narrow > 0 {
            // One more row than the image has: some terminals (tmux) leave the cursor on the row
            // below the image, which scrolls if the image ends at the bottom of the screen.
            let reserve = narrow + 1;
            out.write_all("\n".repeat(usize::from(reserve)).as_bytes())?;
            write!(out, "\x1b[{reserve}A")?;
        }
        ratatui_dumpster::write_buffer_row(buf, y, out)?;
        if covered > 0 && !is_text_sizing(buf, y) {
            // The image moved the cursor to its own last row (scrolling if needed), so its
            // remaining rows have already been "printed". Only the line break is left.
            out.write_all(b"\r\n")?;
            y += covered + 1;
        } else {
            out.write_all(b"\n")?;
            y += 1;
        }
    }
    Ok(y)
}

/// How many rows below row `y` are covered by a sixel image that is one column wide and anchored
/// at row `y`. Such an image has no skipped cell to its right, so [`rows_covered_below`] does not
/// see it, and it needs no line break handling after it, since the cursor is put back at its
/// first row.
fn one_column_sixel_rows_below(buf: &Buffer, y: u16) -> u16 {
    let area = *buf.area();
    if y >= area.height {
        return 0;
    }
    let skipped = |x: u16, y: u16| matches!(buf[(x, y)].diff_option, CellDiffOption::Skip);
    (0..area.width)
        .filter(|&x| {
            !skipped(x, y)
                && buf[(x, y)].symbol().contains("\x1bP")
                && (x + 1 >= area.width || !skipped(x + 1, y))
        })
        .map(|x| {
            (y + 1..area.height)
                .take_while(|&below| skipped(x, below))
                .count() as u16
        })
        .max()
        .unwrap_or(0)
}

/// Whether row `y` starts a big header drawn with the text sizing protocol, as opposed to an image.
/// It spans two rows like an image, but does not move the cursor.
fn is_text_sizing(buf: &Buffer, y: u16) -> bool {
    (0..buf.area().width).any(|x| buf[(x, y)].symbol().contains("\x1b]66;"))
}

/// How many rows below row `y` are covered by an image or big header that is anchored on row `y`.
///
/// ratatui-image writes the image sequence into the first cell of the image's area, and marks all
/// other cells of the area `Skip`. So an anchor is a written cell with a skipped cell both to its
/// right and below it. Only a skipped cell below is not enough: that is also true for every text
/// cell right above an image.
fn rows_covered_below(buf: &Buffer, y: u16) -> u16 {
    let area = *buf.area();
    if y >= area.height {
        return 0;
    }
    let skipped = |x: u16, y: u16| matches!(buf[(x, y)].diff_option, CellDiffOption::Skip);
    (0..area.width.saturating_sub(1))
        .filter(|&x| !skipped(x, y) && skipped(x + 1, y))
        .map(|x| {
            (y + 1..area.height)
                .take_while(|&below| skipped(x, below))
                .count() as u16
        })
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use ratatui::{
        buffer::{Buffer, CellDiffOption},
        layout::Rect,
    };

    use super::{one_column_sixel_rows_below, rows_covered_below, write_page};

    /// An image area of `w` x `h` cells at (`x`, `y`): written first cell, all others skipped.
    fn image(buf: &mut Buffer, x: u16, y: u16, w: u16, h: u16) {
        for yy in y..y + h {
            for xx in x..x + w {
                if (xx, yy) != (x, y) {
                    buf[(xx, yy)].set_diff_option(CellDiffOption::Skip);
                }
            }
        }
    }

    #[test]
    fn anchor_row_covers_the_rows_below() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 6));
        image(&mut buf, 2, 1, 4, 3);
        assert_eq!(rows_covered_below(&buf, 1), 2);
    }

    /// The text right above an image is not an anchor, even though cells below it are skipped.
    #[test]
    fn row_above_an_image_is_not_an_anchor() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 6));
        image(&mut buf, 2, 1, 4, 3);
        assert_eq!(rows_covered_below(&buf, 0), 0);
        assert_eq!(rows_covered_below(&buf, 2), 0);
        assert_eq!(rows_covered_below(&buf, 4), 0);
    }

    /// A one row image (a slice of a sliced image) covers nothing below.
    #[test]
    fn one_row_image_covers_nothing() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 4));
        image(&mut buf, 0, 1, 5, 1);
        assert_eq!(rows_covered_below(&buf, 1), 0);
        assert_eq!(rows_covered_below(&buf, 0), 0);
    }

    /// A page consumes exactly its own rows, even if an image reaches past its end, or the
    /// following page would repeat or lose lines.
    #[test]
    fn image_past_page_end_consumes_page_lines() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 6));
        image(&mut buf, 2, 1, 4, 4); // rows 1..5
        for page_lines in 1..=6 {
            let consumed = write_page(&buf, page_lines, &mut Vec::new()).unwrap();
            assert_eq!(consumed, page_lines);
        }
    }

    /// An image that fits in the page: its rows after the anchor are not written again.
    #[test]
    fn image_inside_page_is_one_write() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 6));
        image(&mut buf, 2, 1, 4, 3); // rows 1..4
        let mut out = Vec::new();
        assert_eq!(write_page(&buf, 5, &mut out).unwrap(), 5);
        let breaks = out.iter().filter(|&&b| b == b'\n').count();
        assert_eq!(breaks, 3); // row 0, the image (rows 1..4), row 4
    }

    /// A one column sixel is not an anchor for `rows_covered_below`, but makes room first.
    #[test]
    fn one_column_sixel_reserves_its_rows() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 6));
        image(&mut buf, 3, 1, 1, 3);
        buf[(3, 1)].set_symbol("\x1b7\x1bPq#0\x1b\\\x1b8\x1b[C");
        assert_eq!(rows_covered_below(&buf, 1), 0);
        assert_eq!(one_column_sixel_rows_below(&buf, 1), 2);
        assert_eq!(one_column_sixel_rows_below(&buf, 0), 0);
        let mut out = Vec::new();
        write_page(&buf, 5, &mut out).unwrap();
        let out = String::from_utf8_lossy(&out);
        assert!(out.contains("\n\n\n\x1b[3A"));
        assert_eq!(out.matches('\n').count(), 5 + 3);
    }
}
