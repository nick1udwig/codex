//! Buffering policy for transcript replays that should not paint cell by cell.

use super::App;
use crate::history_cell::HistoryCell;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::tui;
use crate::tui::InlineHistoryReplacementExtent;
use color_eyre::eyre::Result;
use std::collections::VecDeque;

#[derive(Debug)]
pub(super) enum HistoryReplayBuffer {
    RetainAppendedLines {
        retained_lines: VecDeque<HyperlinkLine>,
    },
    AppendFromTranscriptTail,
    ReplaceVisibleTranscriptFromTranscriptTail,
}

impl Default for HistoryReplayBuffer {
    fn default() -> Self {
        Self::RetainAppendedLines {
            retained_lines: VecDeque::new(),
        }
    }
}

impl App {
    pub(super) fn begin_initial_history_replay_buffer(&mut self) {
        if self.overlay.is_none() {
            self.initial_history_replay_buffer = Some(HistoryReplayBuffer::default());
        }
    }

    pub(super) fn begin_startup_history_replay_buffer(&mut self) {
        if self.overlay.is_none() {
            self.initial_history_replay_buffer =
                Some(HistoryReplayBuffer::ReplaceVisibleTranscriptFromTranscriptTail);
        }
    }

    pub(super) fn begin_thread_switch_history_replay_buffer(&mut self) {
        if self.resize_reflow_max_rows().is_some() && self.overlay.is_none() {
            self.initial_history_replay_buffer =
                Some(HistoryReplayBuffer::AppendFromTranscriptTail);
        }
    }

    pub(super) fn finish_initial_history_replay_buffer(&mut self, tui: &mut tui::Tui) {
        let Some(buffer) = self.initial_history_replay_buffer.take() else {
            return;
        };

        match buffer {
            HistoryReplayBuffer::ReplaceVisibleTranscriptFromTranscriptTail => {
                // Keep `transcript_cells` as source until pre-render samples the terminal's current
                // width. Queuing rendered rows here would make a resize before the draw stale.
                self.pending_inline_history_replacement = true;
                tui.frame_requester().schedule_frame();
            }
            HistoryReplayBuffer::AppendFromTranscriptTail => {
                self.schedule_immediate_resize_reflow(tui);
            }
            HistoryReplayBuffer::RetainAppendedLines { retained_lines } => {
                if self.overlay.is_some() {
                    self.schedule_immediate_resize_reflow(tui);
                } else if !retained_lines.is_empty() {
                    tui.insert_history_hyperlink_lines_with_wrap_policy(
                        retained_lines.into_iter().collect(),
                        self.history_line_wrap_policy(),
                    );
                }
            }
        }
    }

    pub(super) fn insert_history_cell_lines_with_initial_replay_buffer(
        &mut self,
        tui: &mut tui::Tui,
        cell: &dyn HistoryCell,
        width: u16,
    ) {
        if self
            .initial_history_replay_buffer
            .as_ref()
            .is_some_and(|buffer| {
                matches!(
                    buffer,
                    HistoryReplayBuffer::AppendFromTranscriptTail
                        | HistoryReplayBuffer::ReplaceVisibleTranscriptFromTranscriptTail
                )
            })
        {
            return;
        }

        let display = self.display_lines_for_history_insert(cell, width);
        if display.is_empty() {
            return;
        }

        let max_rows = self.resize_reflow_max_rows();
        if let Some(buffer @ HistoryReplayBuffer::RetainAppendedLines { .. }) =
            &mut self.initial_history_replay_buffer
        {
            if let Some(max_rows) = max_rows {
                Self::buffer_initial_history_replay_display_lines(buffer, display, max_rows);
            } else if self.overlay.is_some() {
                self.deferred_history_lines.extend(display);
            } else {
                tui.insert_history_hyperlink_lines_with_wrap_policy(
                    display,
                    self.history_line_wrap_policy(),
                );
            }
        }
    }

    pub(super) fn buffer_initial_history_replay_display_lines(
        buffer: &mut HistoryReplayBuffer,
        display: Vec<HyperlinkLine>,
        max_rows: usize,
    ) {
        let HistoryReplayBuffer::RetainAppendedLines { retained_lines } = buffer else {
            return;
        };
        retained_lines.extend(display);
        while retained_lines.len() > max_rows {
            retained_lines.pop_front();
        }
    }

    pub(super) fn queue_pending_inline_history_replacement(
        &mut self,
        tui: &mut tui::Tui,
    ) -> Result<bool> {
        if !self.pending_inline_history_replacement || self.overlay.is_some() {
            return Ok(false);
        }

        let terminal_width = tui.terminal.size()?.width;
        let width = self.chat_widget.history_wrap_width(terminal_width);
        let lines = self.render_transcript_lines_for_reflow(width).lines;
        self.pending_inline_history_replacement = false;
        self.transcript_reflow.clear_pending_reflow();
        self.transcript_reflow.clear_stream_flags();
        tui.queue_inline_history_replacement(
            lines,
            self.history_line_wrap_policy(),
            InlineHistoryReplacementExtent::FullTranscript,
        );
        Ok(true)
    }
}
