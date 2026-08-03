//! Atomic writes to the terminal-owned inline transcript.

use std::collections::VecDeque;
use std::io;
use std::io::Write;

use ratatui::backend::Backend;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_segmentation::UnicodeSegmentation;

use crate::custom_terminal::Terminal;
use crate::insert_history::HistoryLineWrapPolicy;
use crate::insert_history::InsertHistoryMode;
use crate::insert_history::history_lines_physical_row_count;
use crate::insert_history::wrap_history_line;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::width::display_width;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InlineHistoryReplacementExtent {
    VisibleViewport,
    FullTranscript,
}

struct PendingHistoryLines {
    lines: Vec<HyperlinkLine>,
    wrap_policy: HistoryLineWrapPolicy,
}

pub(super) struct PreparedReplacement {
    history: PendingHistoryLines,
    extent: InlineHistoryReplacementExtent,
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
        extent: InlineHistoryReplacementExtent,
    ) {
        self.incremental.clear();
        self.replacement = Some(PreparedReplacement {
            history: PendingHistoryLines { lines, wrap_policy },
            extent,
        });
    }

    /// Begin the synchronized swap by clearing only the rows owned by Codex.
    pub(super) fn prepare_replacement<B>(
        &mut self,
        terminal: &mut Terminal<B>,
    ) -> io::Result<Option<PreparedReplacement>>
    where
        B: Backend<Error = io::Error> + Write,
    {
        if self.replacement.is_none() {
            return Ok(None);
        }
        terminal.clear_visible_history_and_viewport()?;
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
        let PreparedReplacement {
            mut history,
            extent,
        } = replacement;
        if extent == InlineHistoryReplacementExtent::VisibleViewport {
            let max_rows = usize::from(
                terminal
                    .size()?
                    .height
                    .saturating_sub(terminal.viewport_area.height),
            );
            retain_visible_tail(
                &mut history.lines,
                history.wrap_policy,
                max_rows,
                usize::from(terminal.viewport_area.width.max(1)),
            );
        }
        flush_batch(terminal, &history, is_zellij)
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

fn retain_visible_tail(
    lines: &mut Vec<HyperlinkLine>,
    wrap_policy: HistoryLineWrapPolicy,
    max_rows: usize,
    wrap_width: usize,
) {
    let mut remaining_rows = max_rows;
    let mut retained = VecDeque::new();

    for line in lines.iter().rev() {
        let wrapped = wrap_history_line(line, wrap_policy, wrap_width);
        let rows = history_lines_physical_row_count(&wrapped, wrap_width);
        if rows <= remaining_rows {
            retained.push_front(line.clone());
            remaining_rows -= rows;
        } else {
            for fragment in wrapped.into_iter().rev() {
                let fragment_rows =
                    history_lines_physical_row_count(std::slice::from_ref(&fragment), wrap_width);
                if fragment_rows <= remaining_rows {
                    retained.push_front(fragment);
                    remaining_rows -= fragment_rows;
                } else if remaining_rows > 0 {
                    retained.push_front(hyperlink_line_tail(
                        &fragment,
                        remaining_rows.saturating_mul(wrap_width),
                    ));
                    remaining_rows = 0;
                }
                if remaining_rows == 0 {
                    break;
                }
            }
        }
        if remaining_rows == 0 {
            break;
        }
    }

    *lines = retained.into();
}

fn hyperlink_line_tail(source: &HyperlinkLine, max_columns: usize) -> HyperlinkLine {
    let width = source.width();
    if width <= max_columns {
        return source.clone();
    }

    let min_skipped = width - max_columns;
    let mut skipped = 0usize;
    let mut spans = Vec::new();
    for span in &source.line.spans {
        let content = span.content.as_ref();
        let mut retained_at = content.len();
        for (index, grapheme) in content.grapheme_indices(/*is_extended*/ true) {
            if skipped >= min_skipped {
                retained_at = index;
                break;
            }
            skipped += display_width(grapheme);
        }
        if retained_at < content.len() {
            spans.push(Span::styled(content[retained_at..].to_string(), span.style));
        }
    }

    let hyperlinks = source
        .hyperlinks
        .iter()
        .filter_map(|link| {
            let start = link.columns.start.max(skipped);
            let end = link.columns.end.min(width);
            (start < end).then(|| {
                let mut link = link.clone();
                link.columns = start - skipped..end - skipped;
                link
            })
        })
        .collect();
    HyperlinkLine {
        line: Line {
            style: source.line.style,
            alignment: source.line.alignment,
            spans,
        },
        hyperlinks,
    }
}
