//! Atomic writes to the terminal-owned inline transcript.

use std::io;
use std::io::Write;

use ratatui::backend::Backend;

use crate::custom_terminal::Terminal;
use crate::insert_history::HistoryLineWrapPolicy;
use crate::insert_history::InsertHistoryMode;
use crate::terminal_hyperlinks::HyperlinkLine;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InlineHistoryClearMode {
    PreserveScrollback,
    ClearScrollback,
}

struct PendingHistoryLines {
    lines: Vec<HyperlinkLine>,
    wrap_policy: HistoryLineWrapPolicy,
}

pub(super) struct PreparedReplacement {
    history: PendingHistoryLines,
    clear_mode: InlineHistoryClearMode,
}

#[derive(Default)]
pub(super) struct InlineHistory {
    incremental: Vec<PendingHistoryLines>,
    replacement: Option<PreparedReplacement>,
}

impl InlineHistory {
    pub(super) fn push(&mut self, lines: Vec<HyperlinkLine>, wrap_policy: HistoryLineWrapPolicy) {
        if let Some(last) = self.incremental.last_mut()
            && last.wrap_policy == wrap_policy
        {
            last.lines.extend(lines);
        } else {
            self.incremental
                .push(PendingHistoryLines { lines, wrap_policy });
        }
    }

    /// Discard stale incremental writes while preserving a queued atomic replacement.
    pub(super) fn clear_incremental(&mut self) {
        self.incremental.clear();
    }

    /// Discard all queued work during an explicit transcript reset.
    pub(super) fn discard_all(&mut self) {
        self.incremental.clear();
        self.replacement = None;
    }

    pub(super) fn queue_replacement(
        &mut self,
        lines: Vec<HyperlinkLine>,
        wrap_policy: HistoryLineWrapPolicy,
        clear_mode: InlineHistoryClearMode,
    ) {
        self.incremental.clear();
        self.replacement = Some(PreparedReplacement {
            history: PendingHistoryLines { lines, wrap_policy },
            clear_mode,
        });
    }

    /// Begin the synchronized swap by clearing the stale terminal-owned transcript.
    pub(super) fn prepare_replacement<B>(
        &mut self,
        terminal: &mut Terminal<B>,
        is_alt_screen_active: bool,
    ) -> io::Result<Option<PreparedReplacement>>
    where
        B: Backend<Error = io::Error> + Write,
    {
        let Some(clear_mode) = self
            .replacement
            .as_ref()
            .map(|replacement| replacement.clear_mode)
        else {
            return Ok(None);
        };
        match clear_mode {
            InlineHistoryClearMode::PreserveScrollback => {}
            InlineHistoryClearMode::ClearScrollback => {
                if is_alt_screen_active {
                    terminal.queue_clear_visible_screen()?;
                } else {
                    terminal.queue_clear_scrollback_and_visible_screen_ansi()?;
                }
            }
        }
        Ok(self.replacement.take())
    }

    pub(super) fn flush_replacement<B>(
        terminal: &mut Terminal<B>,
        replacement: PreparedReplacement,
        is_zellij: bool,
    ) -> io::Result<()>
    where
        B: Backend<Error = io::Error> + Write,
    {
        flush_batch(terminal, &replacement.history, is_zellij)
    }

    pub(super) fn flush_incremental<B>(
        &mut self,
        terminal: &mut Terminal<B>,
        is_zellij: bool,
    ) -> io::Result<()>
    where
        B: Backend<Error = io::Error> + Write,
    {
        for batch in &self.incremental {
            flush_batch(terminal, batch, is_zellij)?;
        }
        self.incremental.clear();
        Ok(())
    }
}

fn flush_batch<B>(
    terminal: &mut Terminal<B>,
    batch: &PendingHistoryLines,
    is_zellij: bool,
) -> io::Result<()>
where
    B: Backend<Error = io::Error> + Write,
{
    let mode = if is_zellij && batch.wrap_policy == HistoryLineWrapPolicy::Terminal {
        InsertHistoryMode::ZellijRaw
    } else {
        InsertHistoryMode::Standard
    };
    crate::insert_history::insert_history_hyperlink_lines_with_mode_and_wrap_policy(
        terminal,
        &batch.lines,
        mode,
        batch.wrap_policy,
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "inline_history_tests.rs"]
mod tests;
