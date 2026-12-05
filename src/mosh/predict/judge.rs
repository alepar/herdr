//! Judging: settles a pane's checkpoints against the server frame an ack covers, and decides
//! which settled predictions prove the pane echoes (revealing a hidden epoch).
//!
//! Owns: the ack-covered match, the reveal-credit rule. Does not own: edit transitions
//! (`model.rs`) or field geometry (`field.rs`).

use std::collections::HashMap;

use super::field::{cell_at, cell_data, effective_cursor};
use super::model::{Checkpoint, EditBuffer, EpochTracker, PredictedOp};
use crate::protocol::{CellData, PaneSurfaceFrame, PaneSurfacePane};

/// What password prompts that echo at all echo instead of the typed character.
const MASK_GLYPHS: [&str; 4] = ["*", "•", "●", "·"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// No ack covers a checkpoint at this surface yet.
    Pending,
    /// Covered checkpoints held and were retired: `surface` shows every event through
    /// `through` applied.
    /// `echoed`: one of them was typed text the frame shows literally (the proof that
    /// reveals a hidden epoch).
    Confirmed { through: u64, echoed: bool },
    /// A covered checkpoint did not hold: every prediction for the pane is wrong.
    Wrong,
    /// A buffer stopped at a box's wrap edge does not hold: the keys typed after it wrapped
    /// the box and moved the predicted text. The prediction is dropped, not withdrawn.
    Reflowed,
}

/// Whether typing `grapheme` at (`col`, `row`) of `surface` can prove echo once it holds: it
/// must change the cell, and a mask character proves nothing. Only typed text is ever asked:
/// Backspace and arrows never earn credit.
pub(super) fn can_earn_credit(surface: &PaneSurfaceFrame, col: u16, row: u16, grapheme: &str) -> bool {
    let unchanged = cell_at(surface, col, row).is_none_or(|cell| cell == grapheme);
    !unchanged && !MASK_GLYPHS.contains(&grapheme)
}

/// Whether `surface`, which no ack covers yet, shows the application moving on its own: the
/// cursor vanished or left the field's rows (a dialog, async output). The caller clears at once
/// instead of waiting an RTT for the ack. Only for a buffer still following every key (not
/// stopped).
///
/// Disagreement within the row is left to the ack: a frame no ack covers may show the cursor
/// ahead of cells that have not caught up yet (seen under render backpressure), so it proves
/// nothing.
pub(super) fn out_of_band(buffer: &EditBuffer, surface: &PaneSurfaceFrame, pane: &PaneSurfacePane) -> bool {
    if buffer.cursor().is_none() || surface.surface_revision <= buffer.base_revision {
        return false;
    }
    // Frames on the way may still show the box before a predicted wrap grew it.
    let top = buffer.base_field.top.min(buffer.field.top);
    let bottom = buffer.base_field.bottom.max(buffer.field.bottom);
    effective_cursor(surface, pane).is_none_or(|cursor| !(top..=bottom).contains(&cursor.y))
}

/// `at` as the terminal shows it: a cursor that reached the right edge parks on the last
/// column.
fn clamp(buffer: &EditBuffer, (x, y): (u16, u16)) -> (u16, u16) {
    let rect = buffer.field.rect;
    let last_column = rect.x.saturating_add(rect.width.saturating_sub(1));
    (x.min(last_column), y)
}

/// Judges the checkpoints `ack` covers once `surface` reaches its revision. The server may
/// render several fast keys in one revision, so the frame shows some prefix `..=m` of the
/// checkpoints with `m` at or past the last covered one: the largest `m` whose cursor and cells
/// `surface` shows is retired (rebasing the rest onto `surface`), or the smallest where
/// several fit. `Wrong` when none matches; the caller clears the buffer.
///
/// A settled epoch is revealed only when the frame proves literal echo: some settled typed
/// character changed its cell, still shows there, and the cursor moved off `origin` (where the
/// epoch began) to sit right behind the settled run. A no-echo prompt fails the cursor test, a
/// masking one the glyph test, and "a" + Backspace rendered together the still-shows test.
pub(super) fn judge(
    buffer: &mut Option<EditBuffer>,
    epochs: &mut EpochTracker,
    ack: Option<(u64, u64)>,
    origin: Option<(u16, u16)>,
    surface: &PaneSurfaceFrame,
    pane: &PaneSurfacePane,
) -> Verdict {
    let Some((ack_seq, ack_revision)) = ack else {
        return Verdict::Pending;
    };
    let Some(current) = buffer.as_ref() else {
        return Verdict::Pending;
    };
    if surface.surface_revision < ack_revision {
        return Verdict::Pending;
    }
    let covered = current
        .checkpoints
        .iter()
        .take_while(|checkpoint| checkpoint.seq <= ack_seq)
        .count();
    if covered == 0 {
        return Verdict::Pending;
    }
    let cursor = effective_cursor(surface, pane).map(|cursor| cursor.at());
    let all = current.checkpoints.len();
    // A stopped buffer had a key after its last checkpoint that the model did not follow
    // (Enter, a word jump): a frame showing every checkpoint may show that key too, so the
    // cursor proves nothing there and only the cells are judged.
    let unfollowed = current.cursor().is_none();
    // Cells alone prove nothing about keys the ack does not cover (an arrow changes no cell).
    let shown = |count: usize| {
        (count == all && unfollowed && covered == all)
            || cursor == Some(clamp(current, current.checkpoints[count - 1].cursor_after))
    };
    // Nor does any frame prove an op that changed nothing: it settles only once acked.
    let provable = |count: usize| count == covered || !current.checkpoints[count - 1].noop;
    let fits = |count: &usize| {
        provable(*count) && shown(*count) && holds(current.checkpoints.range(..*count), surface)
    };
    // Where more than one prefix fits (the cursor came back to a cell it was on: Left,
    // Left, Right), the frame does not say which it shows: only the shortest is proven.
    let Some(settled) = (covered..=all).find(fits) else {
        if current.at_edge {
            *buffer = None;
            return Verdict::Reflowed;
        }
        return Verdict::Wrong;
    };
    let origin = origin.unwrap_or(current.base_cursor);
    let moved = cursor.is_some_and(|at| at != clamp(current, origin));
    let mut from = current.base_cursor;
    let mut echoed = false;
    for checkpoint in current.checkpoints.range(..settled) {
        let literal = moved && earns_credit(checkpoint, surface);
        echoed |= literal;
        if literal || (moved && crossed_text(checkpoint, from, surface)) {
            epochs.reveal(checkpoint.epoch);
        }
        from = checkpoint.cursor_after;
    }
    // The server applies an event whole: a frame showing part of one (a coincidental match
    // mid-text) proves only the events before it.
    let last = current.checkpoints[settled - 1].seq;
    let through = match current.checkpoints.get(settled) {
        Some(next) if next.seq == last => last - 1,
        _ => last,
    };
    *buffer = buffer.take().and_then(|done| done.settle(settled, surface));
    Verdict::Confirmed { through, echoed }
}

/// A cursor key that did move the cursor, over text a frame shows and that reads as text: a
/// field that shows what is typed. A field that echoes nothing has nothing to move over, and
/// one that masks shows a run of one glyph: neither counts. (The settled frame showed the
/// cursor exactly where the last settled key left it; that is what settled it.)
fn crossed_text(checkpoint: &Checkpoint, from: (u16, u16), surface: &PaneSurfaceFrame) -> bool {
    let to = checkpoint.cursor_after;
    // (Nor a key whose effect was learned in this pane: what it was seen to do in a field
    // that echoes says nothing about this one.)
    let learned = matches!(checkpoint.op, PredictedOp::Word { .. } | PredictedOp::Clear | PredictedOp::Cut(_));
    let edit = matches!(checkpoint.op, PredictedOp::Insert(_) | PredictedOp::Backspace | PredictedOp::Newline);
    if checkpoint.noop || from.1 != to.1 || edit || learned {
        return false;
    }
    let crossed = (from.0.min(to.0)..from.0.max(to.0))
        .filter_map(|x| cell_data(surface, x, to.1))
        .any(|cell| !cell.symbol.trim().is_empty() && !MASK_GLYPHS.contains(&cell.symbol.as_str()) && !concealed(cell));
    // More than one kind of character on the line: not a mask of any glyph.
    let mut kinds = (checkpoint.field_after.row_left(to.1)..checkpoint.field_after.wrap_right)
        .filter_map(|x| cell_at(surface, x, to.1))
        .filter(|symbol| !symbol.trim().is_empty());
    let first = kinds.next();
    crossed && first.is_some_and(|first| kinds.any(|other| other != first))
}

/// Whether a cell's text is in the frame but not for the eye: the hidden attribute, or (as
/// the server resolves SGR 8) a foreground set to the cell's own background. An echo like
/// that proves the application echoes, and showing what was typed would undo its hiding.
/// With both colours default the two cases cannot be told apart, and that one passes.
fn concealed(cell: &CellData) -> bool {
    cell.modifier & ratatui::style::Modifier::HIDDEN.bits() != 0 || (cell.fg == cell.bg && cell.fg != 0)
}

/// Whether `surface` shows every cell `checkpoints` wrote, the latest write to a cell winning.
fn holds<'a>(
    checkpoints: impl Iterator<Item = &'a Checkpoint>,
    surface: &PaneSurfaceFrame,
) -> bool {
    let mut expected: HashMap<(u16, u16), &str> = HashMap::new();
    for checkpoint in checkpoints {
        for cell in &checkpoint.expected {
            expected.insert((cell.x, cell.y), cell.symbol.as_str());
        }
    }
    expected
        .into_iter()
        .filter(|(_, symbol)| !symbol.is_empty())
        .all(|((x, y), symbol)| cell_at(surface, x, y) == Some(symbol))
}

/// A settled typed character proves echo only if it was able to (it changed its cell and is
/// not a mask glyph) and `surface` still shows it where it was typed. Settling without credit
/// still retires the checkpoint; it just does not reveal its epoch.
fn earns_credit(checkpoint: &Checkpoint, surface: &PaneSurfaceFrame) -> bool {
    let PredictedOp::Insert(grapheme) = &checkpoint.op else {
        return false;
    };
    checkpoint.can_earn_credit
        && checkpoint.credit_cell.is_some_and(|(x, y)| {
            cell_data(surface, x, y).is_some_and(|cell| cell.symbol == *grapheme && !concealed(cell))
        })
}

