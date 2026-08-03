use super::*;
use crate::app::test_support::make_test_app;
use crate::history_cell;
use crate::history_cell::HistoryCell;
use crate::history_cell::PlainHistoryCell;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

#[test]
fn desktop_thread_opened_history_snapshot() {
    let cell = history_cell::new_info_event(
        DESKTOP_THREAD_OPENED_MESSAGE.to_string(),
        /*hint*/ None,
    );

    insta::assert_snapshot!("desktop_thread_opened_history", render_cell(&cell));
}

#[test]
fn desktop_thread_open_error_history_snapshot() {
    let cell = history_cell::new_error_event(desktop_thread_open_error_message("launch failed"));

    insta::assert_snapshot!("desktop_thread_open_error_history", render_cell(&cell));
}

#[tokio::test]
async fn transcript_overlay_stays_live_during_pending_replacement() -> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.overlay = Some(Overlay::new_transcript(
        Vec::new(),
        crate::keymap::RuntimeKeymap::defaults().pager,
    ));
    app.pending_inline_history_replacement = Some(tui::InlineHistoryClearMode::PreserveScrollback);

    app.insert_history_cell(
        &mut tui,
        Box::new(PlainHistoryCell::new(vec![
            "arrived while replacement was pending".into(),
        ])),
    );

    let Some(Overlay::Transcript(overlay)) = &mut app.overlay else {
        panic!("expected transcript overlay")
    };
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 64, /*height*/ 8,
    );
    let mut buffer = Buffer::empty(area);
    overlay.render(area, &mut buffer);
    let rendered = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");

    insta::assert_snapshot!(
        "transcript_overlay_stays_live_during_pending_replacement",
        rendered
    );
    Ok(())
}

fn render_cell(cell: &impl HistoryCell) -> String {
    let lines = cell.display_lines(/*width*/ 80);
    lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}
