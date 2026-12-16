use std::io;

use ratatui::{
    Terminal, TerminalOptions,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    prelude::*,
    style::Color,
    widgets::{Block, Borders, Padding, Paragraph},
};

use crate::error::Error;

#[derive(Clone, Copy, PartialEq)]
pub enum ConfigResolution {
    Fix,
    Ignore,
    Abort,
}

#[expect(clippy::too_many_lines)]
/// Show `error` and ask what to do about it. With `fix_label`, there is a button that fixes the
/// configuration file, otherwise the only options are to ignore or abort. The first letter of each
/// button is its shortcut key.
pub fn interactive_resolve_config(
    error: &Error,
    fix_label: Option<&str>,
) -> Result<ConfigResolution, Error> {
    let options: Vec<(ConfigResolution, &str)> = fix_label
        .map(|label| (ConfigResolution::Fix, label))
        .into_iter()
        .chain([
            (ConfigResolution::Ignore, "Ignore"),
            (ConfigResolution::Abort, "Abort"),
        ])
        .collect();
    println!("{error}");
    crossterm::terminal::enable_raw_mode()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: ratatui::Viewport::Inline(7),
        },
    )?;
    terminal.clear()?;

    let mut focus = 0;
    loop {
        terminal.draw(|f| {
            let area = f.area();

            let block = Block::default()
                .title("Could not use configuration file")
                .borders(Borders::ALL)
                .border_style(Color::Yellow)
                .padding(Padding::proportional(1));

            let inner_area = block.inner(area);

            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Fill(1),
                    Constraint::Length(1),
                    Constraint::Fill(1),
                ])
                .split(inner_area);

            f.render_widget(block, area);

            f.render_widget(Paragraph::new("What would you like to do?"), chunks[0]);

            let button_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints(
                    std::iter::once(Constraint::Fill(1)).chain(
                        options
                            .iter()
                            .map(|(_, text)| Constraint::Length(text.len() as u16 + 4)),
                    ),
                )
                .split(chunks[2]);

            for (i, &(_, button_text)) in options.iter().enumerate() {
                let style = if i == focus {
                    Style::default()
                        .bg(ratatui::style::Color::Blue)
                        .fg(ratatui::style::Color::Black)
                } else {
                    Style::default().fg(ratatui::style::Color::Blue)
                };
                let mut chars = button_text.chars();
                let first = chars.next().map(|c| c.to_string()).unwrap_or_default();
                let rest = chars.as_str();
                f.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::from(first).fg(Color::Yellow),
                        Span::from(rest),
                    ]))
                    .alignment(Alignment::Center)
                    .style(style),
                    button_chunks[i + 1],
                );
            }

            f.render_widget(
                Paragraph::new(Line::from(" Esc: abort, Enter: confirm ").dark_gray()),
                Rect::new(1, f.area().y + f.area().height - 1, inner_area.width, 1),
            );
        })?;

        if event::poll(std::time::Duration::from_millis(100))? {
            if let Event::Key(KeyEvent {
                code, modifiers, ..
            }) = event::read()?
            {
                match code {
                    KeyCode::Enter => {
                        terminal.clear()?;
                        ratatui::restore();
                        return Ok(options[focus].0);
                    }
                    KeyCode::Char(c) if !modifiers.contains(KeyModifiers::CONTROL) => {
                        if let Some(i) = options.iter().position(|(_, text)| {
                            text.chars().next().map(|f| f.to_ascii_lowercase()) == Some(c)
                        }) {
                            focus = i;
                        } else if c == 'q' {
                            terminal.clear()?;
                            ratatui::restore();
                            return Err(Error::UserAbort("q"));
                        }
                    }
                    KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                        focus = (focus + 1) % options.len();
                    }
                    KeyCode::Left | KeyCode::Char('h') => {
                        focus = (focus + options.len() - 1) % options.len();
                    }
                    KeyCode::Esc => {
                        // Exit on Escape
                        terminal.clear()?;
                        ratatui::restore();
                        return Err(Error::UserAbort("esc"));
                    }
                    KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                        // Exit on Ctrl-C too
                        terminal.clear()?;
                        ratatui::restore();
                        return Err(Error::UserAbort("ctrl-c"));
                    }
                    _ => {}
                }
            }
        }
    }
}
