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

    // Kitty image deletions, written by the render thread to the terminal right before a frame.
    let (delete_tx, delete_rx) = mpsc::channel::<String>();

    let render_thread =
        thread::Builder::new()
            .name("render".into())
            .spawn(move || -> Result<(), Error> {
                render(terminal, buf_in_rx, buf_out_tx, delete_rx)
            })?;

    let mut dropped = false;
    loop {
        let (had_events, _, had_reload) = model.process_events()?;
        send_deletes(&mut model, &delete_tx);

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

    // Images that are visible are left alone on exit, so they stay in the scrollback.
    model.delete_hidden_images();
    send_deletes(&mut model, &delete_tx);
    drop(delete_tx);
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
    deletes: Receiver<String>,
) -> Result<(), Error> {
    while let Ok((mut buf, cursor_position)) = buf_in.recv() {
        write_deletes(&mut terminal, &deletes)?;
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
    write_deletes(&mut terminal, &deletes)?;
    // Cursor might be in weird places, prompt or whatever should always show at the bottom now.
    Ok(terminal.set_cursor_position((0, terminal.size()?.height - 1))?)
}

/// Hand the model's pending Kitty image deletions over to the render thread.
fn send_deletes(model: &mut Model, delete_tx: &mpsc::Sender<String>) {
    for seq in model.take_pending_deletes() {
        if delete_tx.send(seq).is_err() {
            log::warn!("render thread gone, cannot delete Kitty images");
            break;
        }
    }
}

/// Write the queued Kitty image deletions to the terminal, between two `draw` calls.
fn write_deletes(terminal: &mut DefaultTerminal, deletes: &Receiver<String>) -> Result<(), Error> {
    let mut wrote = false;
    while let Ok(seq) = deletes.try_recv() {
        terminal.backend_mut().write_all(seq.as_bytes())?;
        wrote = true;
    }
    if wrote {
        terminal.backend_mut().flush()?;
    }
    Ok(())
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

    use super::{rows_covered_below, write_page};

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
}
