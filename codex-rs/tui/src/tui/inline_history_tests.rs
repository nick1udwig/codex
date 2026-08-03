use pretty_assertions::assert_eq;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::text::Line;
use std::io::Write;

use super::*;
use crate::custom_terminal::Terminal;
use crate::terminal_hyperlinks::plain_hyperlink_lines;
use crate::test_backend::VT100Backend;

#[test]
fn clearing_incremental_work_preserves_atomic_replacement() {
    let mut history = InlineHistory::default();
    history.queue_replacement(
        plain_hyperlink_lines(vec![Line::from("canonical")]),
        HistoryLineWrapPolicy::PreWrap,
        InlineHistoryClearMode::PreserveScrollback,
    );
    history.push(
        plain_hyperlink_lines(vec![Line::from("stale incremental")]),
        HistoryLineWrapPolicy::PreWrap,
    );

    history.clear_incremental();

    assert!(history.incremental.is_empty());
    assert!(history.replacement.is_some());
}

#[test]
fn scrollable_replacement_keeps_every_loaded_history_line() -> std::io::Result<()> {
    let width = 32;
    let height = 8;
    let backend = VT100Backend::new(width, height);
    let mut terminal =
        Terminal::with_options_and_cursor_position(backend, Position { x: 0, y: 5 })?;
    terminal.set_viewport_area(Rect::new(
        /*x*/ 0, /*y*/ 5, /*width*/ width, /*height*/ 3,
    ));
    let expected = plain_hyperlink_lines(
        (0..24)
            .map(|index| Line::from(format!("loaded preview line {index}")))
            .collect(),
    );
    let mut history = InlineHistory::default();
    history.queue_replacement(
        expected.clone(),
        HistoryLineWrapPolicy::PreWrap,
        InlineHistoryClearMode::PreserveScrollback,
    );

    let replacement = history
        .prepare_replacement(&mut terminal, /*is_alt_screen_active*/ false)?
        .expect("queued replacement");

    assert_eq!(replacement.history.lines, expected);
    InlineHistory::flush_replacement(&mut terminal, replacement, /*is_zellij*/ false)?;
    Ok(())
}

#[test]
fn scrollback_preserving_replacement_does_not_clear_visible_content() -> std::io::Result<()> {
    let width = 32;
    let height = 8;
    let backend = VT100Backend::new(width, height);
    let mut terminal =
        Terminal::with_options_and_cursor_position(backend, Position { x: 0, y: 5 })?;
    write!(
        terminal.backend_mut(),
        "\x1b[1;1Hshell output\x1b[4;1Hpreview history\x1b[6;1Hcomposer"
    )?;
    terminal.set_viewport_area(Rect::new(
        /*x*/ 0, /*y*/ 5, /*width*/ width, /*height*/ 3,
    ));
    let mut history = InlineHistory::default();
    history.push(
        plain_hyperlink_lines(vec![Line::from("stale incremental")]),
        HistoryLineWrapPolicy::PreWrap,
    );
    history.queue_replacement(
        plain_hyperlink_lines(vec![Line::from("canonical history")]),
        HistoryLineWrapPolicy::PreWrap,
        InlineHistoryClearMode::PreserveScrollback,
    );

    let replacement = history
        .prepare_replacement(&mut terminal, /*is_alt_screen_active*/ false)?
        .expect("queued replacement");
    InlineHistory::flush_replacement(&mut terminal, replacement, /*is_zellij*/ false)?;

    let screen = terminal.backend().vt100().screen().contents();
    assert!(screen.contains("preview history"), "{screen}");
    assert!(!screen.contains("stale incremental"), "{screen}");
    assert_eq!(screen.matches("canonical history").count(), 1, "{screen}");
    Ok(())
}

#[test]
fn scrollback_clear_replacement_keeps_the_viewport_bottom_aligned() -> std::io::Result<()> {
    let width = 32;
    let height = 8;
    let backend = VT100Backend::new(width, height);
    let mut terminal =
        Terminal::with_options_and_cursor_position(backend, Position { x: 0, y: 5 })?;
    write!(
        terminal.backend_mut(),
        "\x1b[1;1Hshell output\x1b[4;1Hpreview history\x1b[6;1Hcomposer"
    )?;
    let viewport = Rect::new(
        /*x*/ 0, /*y*/ 5, /*width*/ width, /*height*/ 3,
    );
    terminal.set_viewport_area(viewport);

    let mut history = InlineHistory::default();
    history.queue_replacement(
        plain_hyperlink_lines(vec![Line::from("canonical history")]),
        HistoryLineWrapPolicy::PreWrap,
        InlineHistoryClearMode::ClearScrollback,
    );

    let replacement = history
        .prepare_replacement(&mut terminal, /*is_alt_screen_active*/ false)?
        .expect("queued replacement");

    assert_eq!(terminal.viewport_area, viewport);
    InlineHistory::flush_replacement(&mut terminal, replacement, /*is_zellij*/ false)?;
    let screen = terminal.backend().vt100().screen().contents();
    assert!(!screen.contains("shell output"), "{screen}");
    assert!(!screen.contains("preview history"), "{screen}");
    assert_eq!(screen.matches("canonical history").count(), 1, "{screen}");
    Ok(())
}
