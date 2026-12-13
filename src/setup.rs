pub mod configpicker;
mod fontpicker;
pub mod notification;

use cosmic_text::{Color, FontSystem, SwashCache};
use image::Rgba;
use ratatui::crossterm::{
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui_image::{
    FontSize,
    picker::{Capability, ClearArea, Picker, ProtocolType, cap_parser::QueryStdioOptions},
};

use crate::{
    config::{self, UserConfig},
    error::Error,
};
use fontpicker::interactive_font_picker;
use what_terminal_font::detect_terminal_font;

pub struct FontRenderer {
    pub font_size: FontSize, // Terminal font-size, not rendered font-size.
    pub font_name: String,
    pub font_system: FontSystem,
    pub font_color: Color,
    pub swash_cache: SwashCache,
    pub background_color: Option<Rgba<u8>>,
}

impl FontRenderer {
    pub fn new(
        font_system: FontSystem,
        swash_cache: SwashCache,
        font_name: String,
        font_size: FontSize,
        font_color: Option<Color>,
        background_color: Option<Rgba<u8>>,
    ) -> Self {
        FontRenderer {
            font_size,
            font_name,
            font_system,
            font_color: font_color.unwrap_or_else(|| Color::rgba(255, 255, 255, 255)),
            swash_cache,
            background_color,
        }
    }
}

/// Text Sizing Protocol detection query: CPR, a width-2 space, CPR, a scale-2 space, CPR.
/// https://sw.kovidgoyal.net/kitty/text-sizing-protocol/#detecting-if-the-terminal-supports-this-protocol
const TEXT_SIZING_QUERY: &str = "\x1b[6n\x1b]66;w=2; \x07\x1b[6n\x1b]66;s=2; \x07\x1b[6n";

/// Parse a raw cursor position report, `ESC [ row ; column R`, into `(column, row)`.
fn parse_cpr(raw: &[u8]) -> Option<(u16, u16)> {
    let body = raw.strip_prefix(b"\x1b[")?.strip_suffix(b"R")?;
    let body = std::str::from_utf8(body).ok()?;
    let (row, column) = body.split_once(';')?;
    Some((column.parse().ok()?, row.parse().ok()?))
}

/// The terminal supports the Text Sizing Protocol if the cursor advanced exactly two columns on
/// both the width and the scale queries. Anything but exactly three reports (e.g. inside tmux,
/// where queries are repeated) is not trusted.
fn detect_text_sizing(capabilities: &[Capability]) -> bool {
    let cprs: Vec<(u16, u16)> = capabilities
        .iter()
        .filter_map(|cap| match cap {
            Capability::Unhandled(raw) => parse_cpr(raw),
            _ => None,
        })
        .collect();
    matches!(cprs[..], [(x1, _), (x2, _), (x3, _)] if x2 == x1 + 2 && x3 == x2 + 2)
}

pub enum SetupResult {
    Aborted,
    TextSizing(Picker, Vec<Capability>),
    AsciiArt(Picker, Vec<Capability>),
    Complete(Picker, Box<FontRenderer>, Vec<Capability>),
}

static JETBRAINS_MONO: &[u8] = include_bytes!("fonts/JetBrainsMonoNerdFont-Regular.ttf");
static CASCADIA_CODE: &[u8] = include_bytes!("fonts/CascadiaCode-Regular.otf");

#[cfg(not(windows))]
fn open_tty_for_cursor_restore() -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .ok()
}

#[cfg(windows)]
fn open_tty_for_cursor_restore() -> Option<std::fs::File> {
    None
}

pub fn setup_graphics(
    config: &mut UserConfig,
    force_font_setup: bool,
    no_cap_checks: bool,
    blacklist_protocols: Vec<ProtocolType>,
    dump: bool,
) -> Result<SetupResult, Error> {
    let (mut picker, background_color, capabilities) = if no_cap_checks {
        (Picker::halfblocks(), None, Vec::new())
    } else {
        // The text sizing probe prints visible (double-height) characters, which can move the
        // cursor and scroll the screen. Run it on the alternate screen, so the main screen is left
        // untouched.
        let mut tty = open_tty_for_cursor_restore();
        if let Some(tty) = tty.as_mut() {
            let _ = execute!(tty, EnterAlternateScreen);
        }
        let picker = Picker::from_query_stdio_with_options(QueryStdioOptions {
            timeout_ms: config
                .stdio_query_timeout_ms
                .unwrap_or_else(|| QueryStdioOptions::default().timeout_ms),
            extra_queries: if config.ignore_text_sizing_protocol.unwrap_or(false) {
                Vec::new()
            } else {
                vec![TEXT_SIZING_QUERY.to_owned()]
            },
            terminal_background_color_osc: true,
            blacklist_protocols,
            #[cfg(not(windows))]
            kitty_shared_memory_object: QueryStdioOptions::probe_kitty_smo(),
            #[cfg(not(windows))]
            stdio: Some(QueryStdioOptions::stdio_dev_tty()?),
            ..Default::default()
        });
        if let Some(tty) = tty.as_mut() {
            // Leave the alternate screen, restoring the main screen and cursor as they were.
            let _ = execute!(tty, LeaveAlternateScreen);
        }
        let (picker, capabilities) = picker?;
        let mut bg = None;
        if picker.protocol_type() == ProtocolType::Sixel {
            for cap in &capabilities {
                if let Capability::Background(r, g, b) = cap {
                    bg = Some(Rgba::from([*r, *g, *b, 255]));
                }
            }
        }
        (picker, bg, capabilities)
    };

    // Sixel only has binary transparency, so its images are composited onto the terminal's
    // background (known only for sixel, see above). iTerm2 and kitty draw alpha themselves.
    picker.set_background_color(background_color.map(|c| (c.0[0], c.0[1], c.0[2])));
    if dump {
        // Dump output is append-only, so the area behind an image is always clear. Erasing it would
        // only add cursor movement (`ECH`, `CUD`, `CUU`), which does not scroll.
        picker.set_clear_area(ClearArea::Never);
    }

    // tmux does not draw the Text Sizing Protocol correctly even if the outer terminal supports it
    // (its screen state gets out of sync), so don't use it there. Headers render as images instead.
    let has_text_size_protocol = !picker.tmux_detected() && detect_text_sizing(&capabilities);
    if has_text_size_protocol {
        return Ok(SetupResult::TextSizing(picker, capabilities));
    }

    if picker.protocol_type() == ProtocolType::Halfblocks {
        return Ok(SetupResult::AsciiArt(picker, capabilities));
    }

    let mut font_system = FontSystem::new_with_fonts([
        cosmic_text::fontdb::Source::Binary(std::sync::Arc::new(JETBRAINS_MONO)),
        cosmic_text::fontdb::Source::Binary(std::sync::Arc::new(CASCADIA_CODE)),
    ]);
    let db = font_system.db_mut();
    db.load_system_fonts();

    let all_font_families: Vec<String> = db
        .faces()
        .map(|faceinfo| faceinfo.families[0].0.clone())
        .collect();

    let config_font_family = if force_font_setup {
        println!("Forced font setup");
        None
    } else {
        config.font_family.as_ref().and_then(|font_family| {
            // Ensure this font exists
            if all_font_families.contains(font_family) {
                return Some(font_family);
            }
            println!("Configured font not found: {font_family}");
            None
        })
    };

    let font_name = match config_font_family {
        Some(font_family) => font_family.clone(),
        None => {
            let terminal_font = detect_terminal_font();

            if !force_font_setup
                && let Ok(terminal_font) = &terminal_font
                && all_font_families.contains(terminal_font)
            {
                config::store_font_family(config, terminal_font.clone())?;
                notification::interactive_notification("Font has been written to config file.")?;
                terminal_font.to_owned()
            } else {
                match interactive_font_picker(db, &mut picker, terminal_font.ok()) {
                    Ok(Some(setup_font_family)) => {
                        config::store_font_family(config, setup_font_family.clone())?;
                        notification::interactive_notification(
                            "Font has been written to config file.",
                        )?;
                        setup_font_family
                    }
                    Ok(None) => return Ok(SetupResult::Aborted),
                    Err(err) => return Err(err),
                }
            }
        }
    };

    let font_size = picker.font_size();

    Ok(SetupResult::Complete(
        picker,
        Box::new(FontRenderer::new(
            font_system,
            SwashCache::new(),
            font_name,
            font_size,
            config.theme.as_ref().and_then(|theme| {
                theme.header_color.map(|ratatui_color| match ratatui_color {
                    ratatui::style::Color::Rgb(r, g, b) => Color::rgba(r, g, b, 255),
                    _ => Color::rgba(255, 255, 255, 255),
                })
            }),
            background_color,
        )),
        capabilities,
    ))
}

#[cfg(test)]
mod text_sizing_tests {
    use super::*;

    fn cpr(row: u16, col: u16) -> Capability {
        Capability::Unhandled(format!("\x1b[{row};{col}R").into_bytes())
    }

    #[test]
    fn detects_kitty() {
        assert!(detect_text_sizing(&[cpr(1, 1), cpr(1, 3), cpr(1, 5)]));
    }

    #[test]
    fn rejects_foot() {
        assert!(!detect_text_sizing(&[cpr(22, 1), cpr(22, 3), cpr(22, 4)]));
    }

    #[test]
    fn rejects_missing_or_extra() {
        assert!(!detect_text_sizing(&[]));
        assert!(!detect_text_sizing(&[
            cpr(1, 1),
            cpr(1, 3),
            cpr(1, 5),
            cpr(1, 7)
        ]));
    }
}
