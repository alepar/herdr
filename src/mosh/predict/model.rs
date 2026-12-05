//! Edit model: a per-pane virtual copy of the edited region, one checkpoint per predicted
//! step, and epoch visibility. Pure; `judge.rs` settles checkpoints against server frames.
//!
//! Owns: `EditBuffer` (predicted cells, cursor, soft wrap), `Checkpoint`, `EpochTracker`,
//! `WithdrawalBreaker`.
//! Does not own: field geometry (`field.rs`) or judging (`judge.rs`).

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthStr;

use super::field::{
    after_cursor, cell_data, is_blank, style_before, After, CursorSource, EdgeEffect, FillCursor,
    GrowthDir, InputField, Look,
    WrapMode, MAX_BOX_ROWS,
};
use crate::protocol::PaneSurfaceFrame;

/// In-flight checkpoints per pane; past this, prediction stops until older ones settle.
pub(super) const MAX_CHECKPOINTS: usize = 64;
/// Blank cells that end the edited text of an unframed row: what lies beyond (a right
/// prompt) is not shifted by mid-line edits.
const UNFRAMED_GAP: u16 = 4;

/// Prediction epochs: a run of keys whose echo we trust together. Every epoch after the first
/// starts hidden (painted nothing) until one of its predictions earns credit.
#[derive(Debug, Default)]
pub(super) struct EpochTracker {
    epoch: u64,
    hidden: HashSet<u64>,
}

impl EpochTracker {
    pub fn current(&self) -> u64 {
        self.epoch
    }

    /// Starts a new epoch, hidden until one prediction in it earns credit. The key that ends
    /// an epoch (Enter) often starts a no-echo prompt; a visible epoch would paint the secret
    /// typed there until its ack judged it wrong.
    pub fn break_epoch(&mut self) {
        self.epoch += 1;
        self.hidden.insert(self.epoch);
    }

    /// Forgets every older epoch (none has predictions left) and starts a hidden one.
    pub fn reset(&mut self) {
        self.hidden.clear();
        self.break_epoch();
    }

    pub fn is_hidden(&self, epoch: u64) -> bool {
        self.hidden.contains(&epoch)
    }

    pub fn reveal(&mut self, epoch: u64) {
        self.hidden.remove(&epoch);
    }
}

/// Visible withdrawals within `BREAKER_WINDOW` that pause a pane's prediction.
const BREAKER_TRIPS: usize = 4;
const BREAKER_WINDOW: Duration = Duration::from_secs(10);
const BREAKER_COOLDOWN: Duration = Duration::from_secs(15);

/// Pauses prediction on a pane whose visible predictions keep being withdrawn: an application
/// the model does not fit. Hidden-epoch probes (password prompts) never count.
#[derive(Debug, Default)]
pub(super) struct WithdrawalBreaker {
    recent: VecDeque<Instant>,
    suppressed_until: Option<Instant>,
}

impl WithdrawalBreaker {
    /// Records a visible wrong prediction withdrawn at `now`.
    pub fn record(&mut self, now: Instant) {
        self.recent
            .retain(|at| now.saturating_duration_since(*at) < BREAKER_WINDOW);
        self.recent.push_back(now);
        if self.recent.len() >= BREAKER_TRIPS {
            self.recent.clear();
            self.suppressed_until = Some(now + BREAKER_COOLDOWN);
        }
    }

    pub fn suppressed(&self, now: Instant) -> bool {
        self.suppressed_until.is_some_and(|until| now < until)
    }

    /// The pane changed shape: what misfit before may fit now.
    pub fn reset(&mut self) {
        *self = WithdrawalBreaker::default();
    }
}

/// What a cutting key removes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cut {
    /// The character under the cursor.
    Char,
    /// From the cursor to the end of the text.
    ToEnd,
    /// From the start of the text to the cursor.
    ToStart,
    /// The word before the cursor, as every way of telling words in `classes` has it.
    Word { classes: u8 },
}

/// How many rules a word jump may follow: four ways to tell words apart (runs of letters
/// and digits; of those and `_`; of anything but blanks; or runs of letters, digits and `_`
/// and runs of other marks, each a word), and forward either to the end of the word or to
/// the start of the next one.
pub(super) const fn word_rules(forward: bool) -> u8 {
    if forward {
        8
    } else {
        4
    }
}

/// Where a word jump from cell `at` of `row` (a row's text, one symbol per cell) lands under
/// rule `rule`: backward, at the start of the word before; forward, per the rule.
pub(super) fn word_target(row: &[&str], at: usize, forward: bool, rule: u8) -> usize {
    let class = if forward { rule / 2 } else { rule };
    // 0 between words; otherwise which kind of word the cell belongs to. (The second cell
    // of a wide grapheme is empty: part of its word.)
    let kind = |i: usize| -> u8 {
        let Some(c) = row[i].chars().next() else {
            return 1;
        };
        let letter = c.is_alphanumeric();
        match class {
            0 => u8::from(letter),
            1 => u8::from(letter || c == '_'),
            2 => u8::from(!c.is_whitespace()),
            _ if c.is_whitespace() => 0,
            _ if letter || c == '_' => 1,
            _ => 2,
        }
    };
    let mut i = at.min(row.len());
    if !forward {
        while i > 0 && kind(i - 1) == 0 {
            i -= 1;
        }
        let word = if i > 0 { kind(i - 1) } else { 0 };
        while i > 0 && kind(i - 1) == word {
            i -= 1;
        }
    } else if rule.is_multiple_of(2) {
        while i < row.len() && kind(i) == 0 {
            i += 1;
        }
        let word = if i < row.len() { kind(i) } else { 0 };
        while i < row.len() && kind(i) == word {
            i += 1;
        }
    } else {
        let word = if i < row.len() { kind(i) } else { 0 };
        while word != 0 && i < row.len() && kind(i) == word {
            i += 1;
        }
        while i < row.len() && kind(i) == 0 {
            i += 1;
        }
    }
    i
}

/// The rules (bits) under which a word jump from `from` lands on `to`.
pub(super) fn word_rules_landing(row: &[&str], from: usize, to: usize, forward: bool) -> u8 {
    (0..word_rules(forward))
        .filter(|rule| word_target(row, from, forward, *rule) == to)
        .fold(0, |fit, rule| fit | 1 << rule)
}

/// One modeled edit, replayable onto a fresh buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PredictedOp {
    /// One grapheme typed at the cursor: overwrites at the end of the text, shifts the rest of
    /// the row right mid-line, wraps to a new row in a framed box.
    Insert(String),
    /// Deletes the grapheme left of the cursor, shifting the rest of the row left; right after
    /// typing at the end of the text, undoes that key exactly.
    Backspace,
    /// Moves the cursor one grapheme left.
    Left,
    /// Moves the cursor one grapheme right, within the text.
    Right,
    /// Moves the cursor a word left or right within its row (Alt-B/F, Alt- or Ctrl-arrows),
    /// to where every rule in `rules` (bits, see `word_target`) agrees it lands.
    /// `guess`: where the rules differ, take the first one's word for it (the buffer is
    /// then `guessed`, and stays unpainted until a frame agrees).
    Word { forward: bool, rules: u8, guess: bool },
    /// Removes text around the cursor on a one-row line, the rest closing up (Delete,
    /// Ctrl-K, Ctrl-U, Ctrl-W or Alt-Backspace, where seen to do that).
    Cut(Cut),
    /// Empties a one-row box that holds text (Ctrl-C, Esc twice, where seen to do that).
    Clear,
    /// Moves the cursor to the start of a line's text: Home, or (`true`) Ctrl-A.
    Home(bool),
    /// Moves the cursor to the end of a line's text: End, or (`true`) Ctrl-E.
    End(bool),
    /// A line break typed at the end of a box's text (Ctrl-J, Shift-Enter): the box grows a
    /// row and the cursor starts it.
    Newline,
    /// Moves the cursor to the row above, within a box's text.
    Up,
    /// Moves the cursor to the row below, within a box's text.
    Down,
}

/// The last key a frame shows applied, as far as wrapping cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LastKey {
    Letter,
    Blank,
}

impl LastKey {
    /// Of an event's ops: its last one, when it typed text.
    pub fn of(ops: &[PredictedOp]) -> Option<LastKey> {
        match ops.last()? {
            PredictedOp::Insert(grapheme) if is_blank(grapheme) => Some(LastKey::Blank),
            PredictedOp::Insert(_) => Some(LastKey::Letter),
            _ => None,
        }
    }
}

/// Why an op was not modeled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// The op cannot be placed (no room, unknown width): stop predicting, keep the epoch.
    Stop,
    /// The op leaves what the model can follow (the edge of the modeled text, a reflow, a
    /// suggestion): stop predicting and break the epoch.
    Break,
    /// The op takes the cursor out of the text altogether (history, another field): stop
    /// predicting and break the epoch, in a box too.
    Leave,
}

/// A cell an op wrote, as the server's frame must show it once the op is applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExpectedCell {
    pub x: u16,
    pub y: u16,
    pub symbol: String,
}

#[derive(Debug)]
pub(super) struct Checkpoint {
    pub seq: u64,
    pub epoch: u64,
    pub created_at: Instant,
    pub op: PredictedOp,
    pub cursor_after: (u16, u16),
    /// The field after this op (a wrap grows it).
    pub field_after: InputField,
    /// Cells this op wrote. A wide grapheme's continuation and a cosmetic cell are `""`: not
    /// checked.
    pub expected: Vec<ExpectedCell>,
    /// The printable cell whose echo can reveal the epoch.
    pub credit_cell: Option<(u16, u16)>,
    /// Decided when the key was typed, against the surface it was typed on.
    pub can_earn_credit: bool,
    /// The op changed nothing (Backspace or Left at the start of the text): a frame cannot
    /// show it applied.
    pub noop: bool,
    /// Where the text ended after this op, when known, and how far the cursor had been.
    pub end_after: Option<(u16, u16)>,
    pub reach_after: (u16, u16),
    /// The column a run of Up and Down keeps, as of this op.
    pub goal_after: Option<u16>,
}

/// A cell's colors and modifiers, as the wire packs them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Style {
    pub fg: u32,
    pub bg: u32,
    pub modifier: u16,
}

#[derive(Clone, Debug)]
struct VCell {
    symbol: String,
    style: Style,
    /// Written by an op since the buffer's base frame: painted.
    touched: bool,
    /// Holds typed text (underlined on slow links).
    typed: bool,
    /// Blanked by a predicted Backspace: underlined like typed text, until confirmed.
    erased: bool,
}

/// What one end-of-text key changed, so Backspace can restore it exactly.
#[derive(Debug)]
struct Undo {
    cursor: (u16, u16),
    field: InputField,
    pending_word: bool,
    cells: Vec<(usize, VCell)>,
}

/// What applying one op wrote.
struct Applied {
    credit_cell: Option<(u16, u16)>,
    /// An end-of-text insert: Backspace right after it undoes it.
    undoable: bool,
}

/// One applied op, as its checkpoint records it.
struct Step {
    credit_cell: Option<(u16, u16)>,
    expected: Vec<ExpectedCell>,
    cursor_after: (u16, u16),
    noop: bool,
}

/// A predicted cell to paint, in surface coordinates. `style` is `None` where the cell keeps
/// the frame's own colors (an unframed line).
pub(super) struct BufferCell<'a> {
    pub x: u16,
    pub y: u16,
    pub symbol: &'a str,
    pub style: Option<Style>,
    /// Typed text, or the blank a Backspace left: what is underlined while unconfirmed.
    pub typed: bool,
}

/// The pane's predicted state: its base frame's cells over the field and the rows it may grow
/// into, with every in-flight op applied, and the checkpoints that produced it.
#[derive(Debug)]
pub(super) struct EditBuffer {
    pub field: InputField,
    /// The field, revision and cursor of the frame the buffer was built from.
    pub base_field: InputField,
    pub base_revision: u64,
    pub base_cursor: (u16, u16),
    pub source: CursorSource,
    x0: u16,
    y0: u16,
    width: u16,
    height: u16,
    cells: Vec<VCell>,
    /// The style typed text takes in a framed field.
    text_style: Style,
    /// Where the next key edits; `None` once prediction stopped for this buffer.
    cursor: Option<(u16, u16)>,
    /// Prediction stopped at the wrap edge of a framed box: keys typed after it may reflow
    /// what was predicted (word wrap moves the unfinished word), so a frame not showing the
    /// predicted cells is not proof of a misprediction.
    pub at_edge: bool,
    /// A word jump in it took one rule's word where the rules differ.
    pub guessed: bool,
    /// Keys whose effect was not seen in this pane yet may be tried (the buffer shows
    /// nothing that a trial would hide).
    pub trial: bool,
    /// The last key filled a row exactly and the box grew a row for the cursor: in word wrap,
    /// the next letter pulls the unfinished word down.
    pending_word: bool,
    /// The furthest right the cursor has been on its row: the text reaches at least there,
    /// though blanks typed at its end do not show.
    reach: (u16, u16),
    /// Where the text ends, once a key typed at its end has shown it (a frame alone does not:
    /// blanks at the end are invisible). Kept in step by every later edit.
    end: Option<(u16, u16)>,
    /// Built on a frame with keys still in flight, on a guess of which of them it shows:
    /// nothing of it is painted until a frame confirms one of its predictions, and if none
    /// does it is dropped without a word.
    pub provisional: bool,
    /// Provisional for good: no frame can tell how many of the keys in flight its base
    /// frame already showed, so it stays unpainted however many of its guesses hold.
    pub unproven: bool,
    /// The column a run of Up and Down keys started from.
    goal: Option<u16>,
    /// What the pane has learned about how this field draws text, as of the base frame.
    look: Look,
    /// The style of the hint or suggestion shown after the cursor on the base frame: cells
    /// in it give way to typing instead of moving along.
    ghost: Option<(u32, u16)>,
    /// The checkpoints in flight.
    pub checkpoints: VecDeque<Checkpoint>,
    /// Undo records of the run of end-of-text keys just typed, newest last.
    undo: Vec<Undo>,
    /// The cells the current op changed (index, previous content), and which are cosmetic.
    journal: Vec<(usize, VCell)>,
    journaled: Vec<bool>,
    cosmetic: Vec<usize>,
    /// Cells the current op leaves alone but whose earlier expectations it voids.
    voided: Vec<usize>,
}

impl EditBuffer {
    /// A buffer over `field` (and the rows it may grow into) of `surface`, editing at
    /// `cursor`.
    /// `last_key`: the last key the frame shows applied, when known to be typed text.
    pub fn new(
        surface: &PaneSurfaceFrame,
        field: InputField,
        cursor: (u16, u16),
        source: CursorSource,
        last_key: Option<LastKey>,
        look: &Look,
    ) -> EditBuffer {
        let room = MAX_BOX_ROWS.saturating_sub(field.bottom - field.top + 1);
        let (y0, y1) = match (field.framed(), field.growth) {
            // (Every row of a shell line that wraps: keys cross them.)
            (false, _) => field.line.map_or((field.top, field.bottom), |(start, end)| (start.1, end.1)),
            (true, GrowthDir::Up) => (
                field.chrome_top.saturating_sub(room).max(field.rect.y),
                field.chrome_bottom,
            ),
            (true, GrowthDir::Down) => (
                field.chrome_top,
                field.chrome_bottom.saturating_add(room).min(field.last_row()),
            ),
            (true, GrowthDir::Fixed) => (field.chrome_top, field.chrome_bottom),
        };
        let (x0, width, height) = (field.rect.x, field.rect.width, y1 - y0 + 1);
        let mut cells = Vec::with_capacity(usize::from(width) * usize::from(height));
        for y in y0..=y1 {
            for x in x0..x0.saturating_add(width) {
                let cell = cell_data(surface, x, y);
                cells.push(VCell {
                    symbol: cell.map_or(" ", |cell| cell.symbol.as_str()).to_owned(),
                    style: Style {
                        fg: cell.map_or(0, |cell| cell.fg),
                        bg: cell.map_or(0, |cell| cell.bg),
                        modifier: cell.map_or(0, |cell| cell.modifier),
                    },
                    touched: false,
                    typed: false,
                    erased: false,
                });
            }
        }
        let count = cells.len();
        let mut buffer = EditBuffer {
            field,
            base_field: field,
            base_revision: surface.surface_revision,
            base_cursor: cursor,
            source,
            x0,
            y0,
            width,
            height,
            cells,
            text_style: Style {
                fg: 0,
                bg: 0,
                modifier: 0,
            },
            cursor: Some(cursor),
            reach: cursor,
            end: None,
            at_edge: false,
            guessed: false,
            trial: false,
            pending_word: false,
            provisional: false,
            unproven: false,
            goal: None,
            look: look.clone(),
            ghost: None,
            checkpoints: VecDeque::new(),
            undo: Vec::new(),
            journal: Vec::new(),
            journaled: vec![false; count],
            cosmetic: Vec::new(),
            voided: Vec::new(),
        };
        // What follows the cursor on the base frame: a hint or suggestion gives way to typing.
        let from = cursor.0 + u16::from(source != CursorSource::Hardware);
        let before = style_before(surface, field.row_left(cursor.1), cursor.0, cursor.1);
        if let After::Ghost(style) = after_cursor(surface, from, field.inner_right, cursor.1, before, look) {
            buffer.ghost = Some(style);
        }
        if source != CursorSource::Hardware {
            // The software cursor moves with the prediction: its cell is redrawn plain. A
            // painted cursor hid the cell's own colour: a character under it takes that of
            // the text beside it (the hint it starts, else the text it follows).
            let beside = [cursor.0.checked_add(1), cursor.0.checked_sub(1)]
                .into_iter()
                .flatten()
                .filter(|x| *x >= field.row_left(cursor.1))
                .filter_map(|x| buffer.cell(x, cursor.1))
                .find(|cell| !cell.symbol.is_empty() && !is_blank(&cell.symbol))
                .map(|cell| (cell.style.fg, cell.style.modifier));
            if let Some(index) = buffer.index(cursor.0, cursor.1) {
                let cell = &mut buffer.cells[index];
                let (fg, bg, modifier) = source.undraw((cell.style.fg, cell.style.bg, cell.style.modifier));
                cell.style = Style { fg, bg, modifier };
                if let (CursorSource::SoftwarePainted { .. }, Some((fg, modifier))) = (source, beside) {
                    cell.style = Style { fg, bg, modifier };
                }
                cell.touched = true;
            }
        }
        buffer.text_style = buffer.typed_style(cursor);
        // Built on the empty row a row filled exactly grew for the cursor: in word wrap, the
        // next letter pulls the unfinished word above down, unless a space (which the wrap
        // consumed, invisibly) followed the fill. Only the last key applied tells.
        let (x, y) = cursor;
        let filled = field.framed()
            && field.fill == FillCursor::NextRow
            && field.wrap_mode == WrapMode::Word
            && y > field.top
            && (x, y) == (field.cont_left, field.bottom)
            && (field.cont_left..field.wrap_right).all(|x| is_blank(buffer.symbol(x, y)))
            && field.wrap_right > 0
            && !is_blank(buffer.symbol(field.wrap_right - 1, y - 1));
        if filled {
            match last_key {
                Some(LastKey::Letter) => buffer.pending_word = true,
                Some(LastKey::Blank) => {}
                None => buffer.cursor = None,
            }
        }
        buffer
    }

    /// Whether `cell` is part of the hint or suggestion the base frame showed after the
    /// cursor: untouched since, and in its style.
    fn is_ghost(&self, cell: &VCell) -> bool {
        !cell.typed && self.ghost == Some((cell.style.fg, cell.style.modifier))
    }

    /// The style of text typed at `cursor`, always copied from the field itself: that of the
    /// nearest text left of it on its row; else the one a confirmed echo was last seen in;
    /// else plain in the colour of a blank cell of the row, on the box background.
    fn typed_style(&self, (x, y): (u16, u16)) -> Style {
        // A drawn cursor hides its own cell's colour: the next blank shows the row's.
        let from = x + u16::from(self.source != CursorSource::Hardware);
        let blank_fg = (from..self.field.inner_right)
            .map_while(|column| self.cell(column, y))
            .find(|cell| is_blank(&cell.symbol) && !self.is_ghost(cell))
            .map_or(0, |cell| cell.style.fg);
        let learned = self.look.typed.unwrap_or((blank_fg, 0));
        let bg = self
            .field
            .fill_bg
            .or_else(|| self.cell(x, y).map(|cell| cell.style.bg))
            .unwrap_or(0);
        let left = self.field.row_left(y);
        (left..x)
            .rev()
            .filter_map(|x| self.cell(x, y))
            .find(|cell| !cell.symbol.is_empty() && !is_blank(&cell.symbol))
            .filter(|cell| !self.is_ghost(cell))
            .map_or(
                Style {
                    fg: learned.0,
                    bg,
                    modifier: learned.1 & !REVERSED,
                },
                |cell| Style {
                    bg,
                    modifier: cell.style.modifier & !REVERSED,
                    ..cell.style
                },
            )
    }

    pub fn cursor(&self) -> Option<(u16, u16)> {
        self.cursor
    }

    /// The column the current run of Up and Down keeps returning to, while there is one.
    pub fn goal(&self) -> Option<u16> {
        self.goal
    }

    /// Continues a run of Up and Down started before this buffer.
    pub fn keep_column(&mut self, goal: u16) {
        self.goal = Some(goal);
    }

    /// How far right the text of the cursor's row is known to reach.
    pub fn reach(&self) -> (u16, u16) {
        self.reach
    }

    /// The text of the cursor's row was seen to reach `to` before this buffer.
    pub fn extend_reach(&mut self, to: (u16, u16)) {
        if to.1 == self.reach.1 {
            self.reach.0 = self.reach.0.max(to.0);
        }
    }

    /// Whether every prediction in flight only moves the cursor.
    pub fn cursor_only(&self) -> bool {
        self.checkpoints.iter().all(|checkpoint| {
            checkpoint.noop
                || !matches!(
                    checkpoint.op,
                    PredictedOp::Insert(_)
                        | PredictedOp::Backspace
                        | PredictedOp::Newline
                        | PredictedOp::Clear
                        | PredictedOp::Cut(_)
                )
        })
    }

    /// The buffer's own version of the cell at (`x`, `y`), when no op wrote it: what a
    /// software cursor the server has since drawn there is painted over with.
    pub fn unpainted(&self, x: u16, y: u16) -> Option<BufferCell<'_>> {
        let cell = self.cell(x, y).filter(|cell| !cell.touched && !cell.symbol.is_empty())?;
        Some(BufferCell {
            x,
            y,
            symbol: &cell.symbol,
            style: Some(cell.style),
            typed: false,
        })
    }

    /// Where to show the cursor: where the next key edits or, once prediction stopped (a key
    /// the model does not follow went out), where the last predicted key left it. Falling
    /// back to the frame's cursor there would step back over keys still in flight. `None`
    /// at a box's wrap edge, where the application decides.
    pub fn shown_cursor(&self) -> Option<(u16, u16)> {
        self.cursor.or_else(|| {
            let last = self.checkpoints.back().filter(|_| !self.at_edge)?;
            Some(last.cursor_after)
        })
    }

    /// Whether Backspace or Left at (`x`, `y`) does nothing: the cursor is at the start of
    /// the text, with nothing before it to edit.
    fn at_start(&self, x: u16, y: u16) -> bool {
        self.field.hard_left && y == self.field.top && x <= self.field.left
    }

    /// Stops prediction for this buffer: in-flight checkpoints stay, no new ones are made.
    pub fn stop(&mut self) {
        self.cursor = None;
    }

    fn index(&self, x: u16, y: u16) -> Option<usize> {
        let inside = x >= self.x0
            && y >= self.y0
            && x - self.x0 < self.width
            && y - self.y0 < self.height;
        inside.then(|| usize::from(y - self.y0) * usize::from(self.width) + usize::from(x - self.x0))
    }

    fn position(&self, index: usize) -> (u16, u16) {
        let width = usize::from(self.width);
        (
            self.x0 + u16::try_from(index % width).unwrap_or(0),
            self.y0 + u16::try_from(index / width).unwrap_or(0),
        )
    }

    fn cell(&self, x: u16, y: u16) -> Option<&VCell> {
        self.index(x, y).map(|index| &self.cells[index])
    }

    /// The width of the first word on row `y`; `None` when it starts with a blank or
    /// holds nothing.
    fn first_word(&self, y: u16) -> Option<u16> {
        let left = self.field.row_left(y);
        let width = (left..self.field.wrap_right).take_while(|&x| !is_blank(self.symbol(x, y))).count();
        u16::try_from(width).ok().filter(|width| *width > 0)
    }

    fn symbol(&self, x: u16, y: u16) -> &str {
        self.cell(x, y).map_or(" ", |cell| cell.symbol.as_str())
    }

    /// Replaces cell `index`, journaling its previous content.
    fn set(&mut self, index: usize, mut cell: VCell) {
        if !self.journaled[index] {
            self.journaled[index] = true;
            self.journal.push((index, self.cells[index].clone()));
        }
        cell.touched = true;
        self.cells[index] = cell;
    }

    /// Writes typed `symbol` at (`x`, `y`).
    fn write_typed(&mut self, x: u16, y: u16, symbol: &str) {
        if let Some(index) = self.index(x, y) {
            // A plain line keeps each cell's own style, unless typing replaces a placeholder.
            let style = if self.field.framed() || self.base_field.placeholder {
                self.text_style
            } else {
                self.cells[index].style
            };
            self.set(
                index,
                VCell {
                    symbol: symbol.to_owned(),
                    style,
                    touched: true,
                    typed: true,
                    erased: false,
                },
            );
        }
    }

    /// Blanks (`x`, `y`) on the box background.
    fn blank(&mut self, x: u16, y: u16) {
        if let Some(index) = self.index(x, y) {
            let mut style = self.cells[index].style;
            if self.field.framed() {
                // In the colour typed text has, never the one of what was blanked (a hint).
                style = Style {
                    fg: self.text_style.fg,
                    bg: self.field.fill_bg.unwrap_or(style.bg),
                    modifier: 0,
                };
            }
            self.set(
                index,
                VCell {
                    symbol: " ".to_owned(),
                    style,
                    touched: true,
                    typed: false,
                    erased: false,
                },
            );
        }
    }

    /// Blanks (`x`, `y`) as Backspace does: marked unconfirmed until the server shows it.
    fn erase(&mut self, x: u16, y: u16) {
        self.blank(x, y);
        if let Some(index) = self.index(x, y) {
            // Drawn plain: the erased character's attributes (reverse video) go with it.
            self.cells[index].style.modifier = 0;
            self.cells[index].erased = true;
        }
    }

    /// Copies the cell at (`from_x`, `from_y`) to (`to_x`, `to_y`).
    fn copy(&mut self, (from_x, from_y): (u16, u16), (to_x, to_y): (u16, u16)) {
        if let (Some(source), Some(target)) = (self.index(from_x, from_y), self.index(to_x, to_y)) {
            let cell = self.cells[source].clone();
            self.set(target, cell);
        }
    }

    /// Ends the current op: its journal, and the expected cells it wrote.
    fn finish(&mut self) -> (Vec<(usize, VCell)>, Vec<ExpectedCell>) {
        let journal = std::mem::take(&mut self.journal);
        let cosmetic = std::mem::take(&mut self.cosmetic);
        let voided = std::mem::take(&mut self.voided);
        let mut expected = Vec::with_capacity(journal.len());
        for (index, _) in &journal {
            self.journaled[*index] = false;
            let (x, y) = self.position(*index);
            // A cosmetic cell is expected as "anything" (an empty symbol is never checked),
            // which also voids what an earlier op expected there.
            let symbol = if cosmetic.contains(index) {
                String::new()
            } else {
                self.cells[*index].symbol.clone()
            };
            expected.push(ExpectedCell { x, y, symbol });
        }
        for index in voided {
            let (x, y) = self.position(index);
            expected.push(ExpectedCell { x, y, symbol: String::new() });
        }
        (journal, expected)
    }

    /// Restores what `finish` journaled (an op refused halfway).
    fn rollback(&mut self) {
        for (index, cell) in std::mem::take(&mut self.journal).into_iter().rev() {
            self.journaled[index] = false;
            self.cells[index] = cell;
        }
        self.cosmetic.clear();
        self.voided.clear();
    }

    /// Placeholder or suggestion text (fish and zsh autosuggestions) shown after the cursor:
    /// the first non-blank cell at or right of `x`, within `UNFRAMED_GAP` blanks, is a ghost.
    fn suggestion_after(&self, x: u16, y: u16) -> bool {
        (x..self.field.wrap_right)
            .map_while(|column| self.cell(column, y))
            .take(usize::from(UNFRAMED_GAP))
            .find(|cell| !is_blank(&cell.symbol))
            .is_some_and(|cell| self.is_ghost(cell))
    }

    /// One past the edited text of row `y`, the cursor at `cursor_x`: the last text cell,
    /// where placeholder or suggestion text after the cursor counts as blank. On an unframed
    /// line a gap of `UNFRAMED_GAP` blanks after the cursor ends the text (a right prompt lies
    /// beyond). Never left of the row's left edge.
    fn row_end(&self, y: u16, cursor_x: u16) -> u16 {
        let left = self.field.row_left(y);
        if self.field.placeholder && y == self.field.top {
            // An empty box: whatever its hint is drawn in (a cursor on its first cell too).
            return left;
        }
        let mut end = left;
        let mut blanks = 0;
        for x in left..self.field.wrap_right {
            let Some(cell) = self.cell(x, y) else {
                break;
            };
            if cell.symbol.is_empty() {
                // The second half of a wide grapheme: counted with its first half.
                continue;
            }
            let blank = is_blank(&cell.symbol) || (x >= cursor_x && self.is_ghost(cell));
            if !blank {
                blanks = 0;
                end = x + u16::try_from(cell.symbol.width()).unwrap_or(1).max(1);
            } else if x >= cursor_x && !self.field.framed() {
                blanks += 1;
                if blanks >= UNFRAMED_GAP {
                    break;
                }
            }
        }
        end
    }

    /// One past the text of row `y` as far as it is known: `row_end`, or further where the
    /// cursor has been (over blanks typed at the end).
    fn text_end(&self, y: u16, cursor_x: u16) -> u16 {
        let reach = if self.reach.1 == y { self.reach.0 } else { 0 };
        self.row_end(y, cursor_x).max(reach.min(self.field.wrap_right))
    }

    /// Width of the grapheme left of `x` on row `y`: 2 when `x - 1` continues a wide one.
    fn width_left_of(&self, x: u16, y: u16) -> u16 {
        if x >= self.field.row_left(y) + 2 && self.symbol(x - 1, y).is_empty() {
            2
        } else {
            1
        }
    }

    /// Whether row `y` has a blank in `[from, to)`: a word boundary.
    fn blank_between(&self, y: u16, from: u16, to: u16) -> bool {
        (from..to).any(|x| is_blank(self.symbol(x, y)))
    }

    /// Applies `op` at the cursor; on refusal the buffer is unchanged.
    fn apply(&mut self, op: &PredictedOp) -> Result<Applied, Refusal> {
        let (x, y) = self.cursor.ok_or(Refusal::Stop)?;
        let applied = match op {
            PredictedOp::Insert(grapheme) => self.insert(grapheme, x, y)?,
            PredictedOp::Backspace => self.backspace(x, y)?,
            PredictedOp::Left if self.at_start(x, y) => Applied {
                credit_cell: None,
                undoable: false,
            },
            PredictedOp::Left => {
                if self.field.placeholder {
                    return Err(Refusal::Break);
                }
                if x <= self.field.row_left(y) {
                    // In a box known to hold one text, onto the end of the row above: the
                    // blank or the break between the rows is the one character stepped over.
                    if !(self.field.framed() && self.field.multiline && y > self.field.top) {
                        return Err(self.edge_refusal(y > self.field.top));
                    }
                    self.cursor = Some((self.row_end(y - 1, self.field.wrap_right), y - 1));
                } else {
                    self.cursor = Some((x - self.width_left_of(x, y), y));
                }
                Applied {
                    credit_cell: None,
                    undoable: false,
                }
            }
            PredictedOp::Right => {
                if self.field.placeholder {
                    return Err(Refusal::Break);
                }
                if x >= self.text_end(y, x) {
                    // At the end of a prompt's or a box's text Right does nothing, unless
                    // it would accept a suggestion shown there. (Blanks typed at the end in an
                    // earlier session of the line are not seen: then the cursor is corrected.)
                    // In a wrapped box the end must have been seen typed: a row's blanks
                    // there are lost at each wrap.
                    let last = y == self.field.bottom;
                    let known = (self.field.framed() || self.field.hard_left)
                        && (self.field.top == self.field.bottom || self.end == Some((x, y)));
                    if !last && self.field.framed() && self.field.multiline {
                        // And off the end of a row onto the start of the next one.
                        self.cursor = Some((self.field.row_left(y + 1), y + 1));
                    } else if !(last && known) || self.suggestion_after(x, y) {
                        return Err(self.edge_refusal(!last));
                    }
                } else {
                    let width = u16::try_from(self.symbol(x, y).width()).unwrap_or(1).max(1);
                    self.cursor = Some((x + width, y));
                }
                Applied {
                    credit_cell: None,
                    undoable: false,
                }
            }
            PredictedOp::Newline => {
                if !self.field.framed() {
                    // On a shell line this is Enter: not an edit.
                    return Err(Refusal::Break);
                }
                // Only at the end of the text, and only where a break has been seen in this
                // pane's box, or the box has a second row already: either shows where a new
                // row starts and which way the box grows.
                let at_end = y == self.field.bottom && x >= self.text_end(y, x);
                let rows_seen = self.field.top != self.field.bottom;
                let (left, growth) = match self.field.break_at {
                    Some(seen) => seen,
                    None if rows_seen => (self.field.cont_left, self.field.growth),
                    // Never seen in this pane: tried as most boxes do it (a row under the
                    // text, starting where the text does), unpainted until a frame agrees.
                    None if self.trial => {
                        self.guessed = true;
                        (self.field.cont_left, self.field.growth)
                    }
                    None => return Err(Refusal::Stop),
                };
                if !at_end || self.field.placeholder {
                    return Err(Refusal::Stop);
                }
                let wraps = std::mem::replace(&mut self.field.growth, growth);
                let grown = self.grow();
                self.field.growth = wraps;
                let (_, row) = grown?;
                self.cursor = Some((left, row));
                self.pending_word = false;
                Applied {
                    credit_cell: None,
                    undoable: true,
                }
            }
            // At the start of the text a jump back goes nowhere, as Left does.
            PredictedOp::Word { forward: false, .. } if self.at_start(x, y) => Applied {
                credit_cell: None,
                undoable: false,
            },
            PredictedOp::Word { forward, rules, guess } => {
                if self.field.placeholder {
                    return Err(Refusal::Break);
                }
                let left = self.field.row_left(y);
                let end = self.text_end(y, x).max(x);
                let row: Vec<&str> = (left..end).map(|column| self.symbol(column, y)).collect();
                let at = usize::from(x.saturating_sub(left));
                let mut targets = (0..word_rules(*forward))
                    .filter(|rule| rules & (1 << rule) != 0)
                    .map(|rule| word_target(&row, at, *forward, rule));
                // Only where the rules seen to fit so far agree; a jump that reaches the
                // row's edge may go on into the next row, and one that goes nowhere is at
                // the text's edge.
                let first = targets.next();
                let agreed = first.is_some_and(|first| targets.all(|other| other == first));
                let to = first.filter(|_| agreed || *guess);
                let to = to.and_then(|to| u16::try_from(to).ok()).map(|to| left + to);
                let crosses = |to: u16| match forward {
                    true => to >= end && y < self.field.bottom,
                    false => to <= left && y > self.field.top,
                };
                let Some(to) = to.filter(|to| *to != x && !crosses(*to)) else {
                    return Err(Refusal::Stop);
                };
                self.guessed |= !agreed;
                self.cursor = Some((to, y));
                Applied {
                    credit_cell: None,
                    undoable: false,
                }
            }
            PredictedOp::Up | PredictedOp::Down => {
                // Within the rows of a box known to hold one text. From its first row Up
                // recalls history or leaves the box, and Down from its last likewise.
                let to = if matches!(op, PredictedOp::Up) {
                    y.checked_sub(1)
                } else {
                    y.checked_add(1)
                };
                let known = self.field.framed() && self.field.multiline;
                let Some(to) = to.filter(|to| known && (self.field.top..=self.field.bottom).contains(to)) else {
                    // Off the first or last row. Where the box has been seen to answer that
                    // with the start or the end of the row's text, so it does; from there
                    // (and anywhere else) the key leaves the text.
                    let up = matches!(op, PredictedOp::Up);
                    let start = self.field.row_left(y);
                    let end = self.text_end(y, self.field.wrap_right).max(start);
                    let framed = self.field.framed() && !self.field.placeholder;
                    let edge = match up {
                        true if y == self.field.top => self.field.edges[usize::from(x <= start)],
                        false if y == self.field.bottom => self.field.edges[2 + usize::from(x >= end)],
                        _ => None,
                    };
                    let to = match edge.filter(|_| framed) {
                        Some(EdgeEffect::RowEdge) if up => start,
                        Some(EdgeEffect::RowEdge) => end,
                        // Seen to do nothing there: nothing changes, and the run of moves
                        // goes on.
                        Some(EdgeEffect::Stay) => {
                            return Ok(Applied {
                                credit_cell: None,
                                undoable: false,
                            })
                        }
                        None => return Err(Refusal::Leave),
                    };
                    self.cursor = Some((to, y));
                    self.goal = None;
                    return Ok(Applied {
                        credit_cell: None,
                        undoable: false,
                    });
                };
                // The column the run of vertical moves started from is kept, as editors do.
                let goal = self.goal.unwrap_or(x);
                let left = self.field.row_left(to);
                let end = self.text_end(to, self.field.wrap_right).max(left);
                let mut column = goal.clamp(left, end);
                if column > left && self.symbol(column, to).is_empty() {
                    column -= 1;
                }
                self.cursor = Some((column, to));
                self.goal = Some(goal);
                Applied {
                    credit_cell: None,
                    undoable: false,
                }
            }
            PredictedOp::Clear => {
                let field = self.field;
                let end = self.text_end(y, x).max(x);
                // Only a one-row box holding text: the rows of a taller one go with it,
                // and an empty box answers the key otherwise.
                let one_row = field.framed() && field.top == field.bottom && y == field.top;
                if !one_row || field.placeholder || end <= field.left {
                    return Err(Refusal::Break);
                }
                // As Backspace down to nothing: the cells are blanked, and whatever the
                // program shows in an empty box (a hint) is not judged.
                for column in field.left..end {
                    self.erase(column, y);
                    if let Some(index) = self.index(column, y) {
                        self.cosmetic.push(index);
                    }
                }
                for beyond in end..field.inner_right {
                    if let Some(index) = self.index(beyond, y) {
                        self.voided.push(index);
                    }
                }
                self.cursor = Some((field.left, y));
                Applied {
                    credit_cell: None,
                    undoable: false,
                }
            }
            PredictedOp::Cut(cut) => {
                let field = self.field;
                let end = self.row_end(y, x);
                let one_row = field.top == field.bottom && y == field.top && (field.framed() || field.hard_left);
                if !one_row || field.placeholder || self.suggestion_after(x, y) {
                    return Err(Refusal::Break);
                }
                // The cells that go; what follows them closes up.
                let (from, to) = match cut {
                    Cut::Char => (x, x + u16::try_from(self.symbol(x, y).width()).unwrap_or(1).max(1)),
                    Cut::ToEnd => (x, end),
                    Cut::ToStart => (field.left, x),
                    Cut::Word { classes } => {
                        let row: Vec<&str> = (field.left..end.max(x)).map(|column| self.symbol(column, y)).collect();
                        let at = usize::from(x.saturating_sub(field.left));
                        let mut starts =
                            (0..word_rules(false)).filter(|class| classes & (1 << class) != 0).map(|class| word_target(&row, at, false, class));
                        let first = starts.next();
                        let Some(start) = first.filter(|first| starts.all(|other| other == *first)) else {
                            return Err(Refusal::Stop);
                        };
                        (field.left + u16::try_from(start).unwrap_or(0), x)
                    }
                };
                // Nothing there to remove: what the key does then is the program's own.
                if from >= to || to > end.max(x) || from < field.left {
                    return Err(Refusal::Stop);
                }
                let removed = to - from;
                for column in to..end {
                    self.copy((column, y), (column - removed, y));
                }
                for column in end.max(to) - removed..end.max(to) {
                    self.erase(column, y);
                }
                if end.max(to) - removed <= field.left {
                    // The line empties: a hint may come back over it, as after Backspace.
                    for column in field.left..end.max(to) {
                        if let Some(index) = self.index(column, y) {
                            self.cosmetic.push(index);
                        }
                    }
                    for beyond in end.max(to)..field.inner_right {
                        if let Some(index) = self.index(beyond, y) {
                            self.voided.push(index);
                        }
                    }
                }
                self.cursor = Some((from, y));
                Applied {
                    credit_cell: None,
                    undoable: false,
                }
            }
            PredictedOp::Home(ctrl) | PredictedOp::End(ctrl) => {
                let home = matches!(op, PredictedOp::Home(_));
                // A shell line that runs over several rows: its start and its end.
                if let Some((start, end)) = self.field.line.filter(|_| !self.field.framed()) {
                    self.cursor = Some(if home { start } else { end });
                    return Ok(Applied {
                        credit_cell: None,
                        undoable: false,
                    });
                }
                // In a box of several rows a key acts on the cursor's row in some applications
                // and in others on its line (the rows that run on into one another; rows a
                // typed break made are lines of their own): as this key was seen to here.
                // Where the row is the whole line there is nothing to know.
                if self.field.top != self.field.bottom {
                    let field = self.field;
                    if field.placeholder {
                        return Err(Refusal::Stop);
                    }
                    let ends = |(first, last): (u16, u16)| match home {
                        true => (field.row_left(first), first),
                        false => (self.row_end(last, field.wrap_right), last),
                    };
                    let line = field
                        .line_rows(y, |row| self.row_end(row, field.wrap_right), |row| self.first_word(row))
                        .map(ends);
                    let row = ends((y, y));
                    let known = field.line_keys[usize::from(!home) + 2 * usize::from(*ctrl)];
                    let to = match (line, known) {
                        (Some(line), _) if line == row => row,
                        (Some(line), Some(true)) => line,
                        (_, Some(false)) => row,
                        _ => return Err(Refusal::Stop),
                    };
                    // Already there, some go on to the next line: not guessed.
                    if to == (x, y) {
                        return Err(Refusal::Stop);
                    }
                    self.cursor = Some(to);
                    return Ok(Applied {
                        credit_cell: None,
                        undoable: false,
                    });
                }
                if !self.field.hard_left {
                    return Err(Refusal::Break);
                }
                if !self.field.placeholder {
                    let end = self.end.filter(|end| end.1 == y).map_or(self.text_end(y, x), |end| end.0);
                    if !home && self.suggestion_after(end, y) {
                        // End accepts a suggestion (fish).
                        return Err(Refusal::Break);
                    }
                    let to = if home { self.field.left } else { end };
                    self.cursor = Some((to, y));
                }
                Applied {
                    credit_cell: None,
                    undoable: false,
                }
            }
        };
        Ok(applied)
    }

    /// Refusing an arrow at a row's edge: within a box's rows it only stops prediction; at
    /// the text's own edge it breaks the epoch, as anything leaving the modeled text does.
    fn edge_refusal(&self, between_rows: bool) -> Refusal {
        if self.field.framed() && between_rows {
            Refusal::Stop
        } else {
            Refusal::Break
        }
    }

    fn insert(&mut self, grapheme: &str, x: u16, y: u16) -> Result<Applied, Refusal> {
        let width = u16::try_from(grapheme.width()).unwrap_or(0);
        if width == 0 {
            return Err(Refusal::Stop);
        }
        if std::mem::take(&mut self.pending_word) {
            return self.continue_word(grapheme, width, x, y);
        }
        let field = self.field;
        let end = self.row_end(y, x);
        let fits = |to: u16| u32::from(to) + u32::from(width) <= u32::from(field.wrap_right);
        if x < end {
            // Mid-line: the rest of the row moves right; past the edge it would reflow, and a
            // space splitting a wrapped row's first word could pull it up a row.
            let splits_first_word = field.framed()
                && y > field.top
                && field.wrap_mode == WrapMode::Word
                && is_blank(grapheme)
                && !self.blank_between(y, field.cont_left, x);
            // A row above the last one of a box that wraps may end in a blank that does
            // not show (the one the wrap fell on): the row is one cell fuller than it looks.
            let unseen = u16::from(field.framed() && y < field.bottom);
            if !fits(end + unseen) || splits_first_word {
                // (On a shell line that wraps, the rows after this one move along: not
                // modeled, but still the same line.)
                return Err(if field.line.is_some() { Refusal::Stop } else { Refusal::Break });
            }
            for from in (x..end).rev() {
                self.copy((from, y), (from + width, y));
            }
            self.put(x, y, grapheme, width);
            self.cursor = Some((x + width, y));
            return Ok(Applied {
                credit_cell: Some((x, y)),
                undoable: false,
            });
        }
        // The cursor at the end of a row other than the last sits on a soft-wrap boundary,
        // where the application's choice is unknown.
        if y != field.bottom {
            return Err(Refusal::Break);
        }
        // A plain line's last column: a terminal parks the cursor there, a line editor
        // moves on to the next row at once, and on the pane's last row everything scrolls.
        // Left to the frame; typing is predicted again on the row it shows.
        if !field.framed() && u32::from(x) + u32::from(width) >= u32::from(field.wrap_right) {
            return Err(Refusal::Stop);
        }
        if fits(x) {
            if field.placeholder {
                // The first key replaces the placeholder whole: blank the rest of the row,
                // cosmetically (the judge checks only the typed cell).
                for column in x + width..field.inner_right {
                    self.blank(column, y);
                    if let Some(index) = self.index(column, y) {
                        self.cosmetic.push(index);
                    }
                }
                self.field.placeholder = false;
            }
            self.put(x, y, grapheme, width);
            self.cursor = Some((x + width, y));
            if field.framed()
                && field.wrap_exact
                && field.fill == FillCursor::NextRow
                && x + width == field.wrap_right
            {
                // The application moves the cursor to a new row at once.
                let (_, row) = self.grow()?;
                self.cursor = Some((self.field.cont_left, row));
                self.pending_word = field.wrap_mode == WrapMode::Word;
            }
            return Ok(Applied {
                credit_cell: Some((x, y)),
                undoable: true,
            });
        }
        self.wrap(grapheme, width, x, y)
    }

    /// The first key on the row a filled row grew: a letter in word wrap pulls the word that
    /// ended the row above down with it.
    fn continue_word(&mut self, grapheme: &str, width: u16, x: u16, y: u16) -> Result<Applied, Refusal> {
        let field = self.field;
        if is_blank(grapheme) {
            // Whether a space after a filled row stays on the new row is the application's
            // call.
            return Err(Refusal::Stop);
        }
        let previous = y - 1;
        let row_left = field.row_left(previous);
        let mut start = field.wrap_right;
        while start > row_left && !is_blank(self.symbol(start - 1, previous)) {
            start -= 1;
        }
        let line = field.wrap_right.saturating_sub(field.cont_left);
        let mut at = x;
        if start > row_left && field.wrap_right - start + width <= line {
            for from in start..field.wrap_right {
                self.copy((from, previous), (at, y));
                at += 1;
            }
            for column in start..field.wrap_right {
                self.blank(column, previous);
            }
        }
        self.put(at, y, grapheme, width);
        self.cursor = Some((at + width, y));
        Ok(Applied {
            credit_cell: Some((at, y)),
            undoable: true,
        })
    }

    /// Typing `grapheme` at the end of the last row did not fit: grow the box by a row and
    /// continue there, moving the unfinished word along in word wrap.
    fn wrap(&mut self, grapheme: &str, width: u16, x: u16, y: u16) -> Result<Applied, Refusal> {
        let field = self.field;
        // Where an unseen box wraps is unknown: its first wrap is observed, not predicted.
        if !field.framed()
            || !field.wrap_exact
            || field.wrap_mode == WrapMode::None
            || field.bottom - field.top + 1 >= MAX_BOX_ROWS
        {
            return Err(Refusal::Stop);
        }
        let row_left = field.row_left(y);
        let line = field.wrap_right.saturating_sub(field.cont_left);
        let word_start = match field.wrap_mode {
            // Where a space falls at the edge is the application's call.
            WrapMode::Word if is_blank(grapheme) => return Err(Refusal::Stop),
            WrapMode::Word => {
                let mut start = x;
                while start > row_left && !is_blank(self.symbol(start - 1, y)) {
                    start -= 1;
                }
                // A word longer than a line is broken where it hits the edge.
                (start > row_left && x - start + width <= line).then_some(start)
            }
            _ => None,
        };
        let (previous, row) = self.grow()?;
        let mut at = self.field.cont_left;
        if let Some(start) = word_start {
            for from in start..x {
                self.copy((from, previous), (at, row));
                at += 1;
            }
            for column in start..x {
                self.blank(column, previous);
            }
        }
        self.put(at, row, grapheme, width);
        self.cursor = Some((at + width, row));
        Ok(Applied {
            credit_cell: Some((at, row)),
            undoable: true,
        })
    }

    /// Adds a content row in the growth direction. Returns the row the last content row is on
    /// afterwards and the new row.
    fn grow(&mut self) -> Result<(u16, u16), Refusal> {
        let field = self.field;
        let region_bottom = self.y0 + self.height - 1;
        match field.growth {
            GrowthDir::Fixed => Err(Refusal::Stop),
            GrowthDir::Down => {
                if field.chrome_bottom >= region_bottom || field.chrome_bottom >= field.last_row() {
                    return Err(Refusal::Stop);
                }
                for y in (field.bottom + 1..=field.chrome_bottom).rev() {
                    self.copy_row(y, y + 1);
                }
                self.new_row(field.bottom, field.bottom + 1);
                self.field.bottom += 1;
                self.field.chrome_bottom += 1;
                // A footer under the box moves down with it, but its text may change on its
                // own (hints that vanish once typing starts): painted, never judged.
                for y in field.bottom + 3..=self.field.chrome_bottom {
                    for x in self.x0..self.x0 + self.width {
                        if let Some(index) = self.index(x, y) {
                            self.cosmetic.push(index);
                        }
                    }
                }
                Ok((field.bottom, field.bottom + 1))
            }
            GrowthDir::Up => {
                if field.chrome_top <= self.y0 {
                    return Err(Refusal::Stop);
                }
                for y in field.chrome_top..=field.bottom {
                    self.copy_row(y, y - 1);
                }
                self.new_row(field.bottom - 1, field.bottom);
                self.field.top -= 1;
                self.field.chrome_top -= 1;
                Ok((field.bottom - 1, field.bottom))
            }
        }
    }

    fn copy_row(&mut self, from: u16, to: u16) {
        for x in self.x0..self.x0 + self.width {
            self.copy((x, from), (x, to));
        }
    }

    /// Row `to` as a blank content row shaped like row `template` (its side chrome kept).
    fn new_row(&mut self, template: u16, to: u16) {
        self.copy_row(template, to);
        for x in self.field.inner_left..self.field.inner_right {
            self.blank(x, to);
        }
    }

    fn backspace(&mut self, x: u16, y: u16) -> Result<Applied, Refusal> {
        if self.at_start(x, y) {
            return Ok(Applied {
                credit_cell: None,
                undoable: false,
            });
        }
        if self.suggestion_after(x, y) {
            return Err(Refusal::Break);
        }
        if let Some(undo) = self.undo.pop() {
            // Right after typing at the end of the text: the application shows what it showed
            // before that key (an unwrapped row, a placeholder).
            for (index, mut cell) in undo.cells {
                cell.touched = true;
                // A typed character gives way to the blank that was there: marked where the
                // cursor returns to, not on rows an undone wrap gives back to the box's edge.
                let (x, y) = self.position(index);
                cell.erased = y == undo.cursor.1
                    && x >= undo.cursor.0
                    && self.cells[index].typed
                    && is_blank(&cell.symbol);
                self.set(index, cell);
            }
            self.field = undo.field;
            self.cursor = Some(undo.cursor);
            self.pending_word = undo.pending_word;
            return Ok(Applied {
                credit_cell: None,
                undoable: false,
            });
        }
        let field = self.field;
        let left = field.row_left(y);
        // Deleting anywhere but the last row pulls text up from below; on an unframed line
        // the left edge may have text beyond it that is not modeled.
        if field.placeholder || y != field.bottom {
            return Err(Refusal::Break);
        }
        // The last row of a box whose wrap is known gives its text back to the row above as
        // it shrinks, the way it took it when it grew.
        let rejoins = field.framed() && y > field.top && field.wrap_exact && field.wrap_mode == WrapMode::Word;
        // At the start of a later row of a shell line that wraps: the last character of
        // the row above goes, and the cursor sits on its cell.
        if let Some((start, _)) = field.line.filter(|(start, _)| !field.framed() && x <= left && y > start.1) {
            let to = (field.wrap_right - 1, y - 1);
            self.erase(to.0, to.1);
            let (row_left, hard) = if to.1 == start.1 { (start.0, true) } else { (field.rect.x, false) };
            self.field = InputField::unframed(field.rect, to.1, row_left, hard);
            self.field.line = field.line;
            self.cursor = Some(to);
            return Ok(Applied {
                credit_cell: None,
                undoable: false,
            });
        }
        if x <= left {
            return match rejoins && self.row_end(y, x) <= left {
                true => self.join_rows(y),
                false => Err(Refusal::Break),
            };
        }
        let end = self.row_end(y, x);
        let width = self.width_left_of(x, y);
        let deleted = x - width;
        if field.framed() && y > field.top {
            // A wrapped row that loses its first word, or empties, may rejoin the row above.
            let keeps = match field.wrap_mode {
                WrapMode::Word => self.blank_between(y, field.cont_left, deleted),
                _ => (if x >= end { deleted } else { end - width }) > left,
            };
            if !keeps {
                if !(rejoins && x >= end) {
                    return Err(Refusal::Break);
                }
                // One word on the row, its end being erased. It sits here because it did
                // not fit behind the row above (one blank, then the word); once it does, it
                // goes back. A word that would have fit all along follows a break the user
                // typed: that row keeps it.
                let above = self.row_end(y - 1, field.wrap_right);
                let (start, word) = (u32::from(above) + 1, u32::from(deleted - field.cont_left));
                let edge = u32::from(field.wrap_right);
                let wrapped = above > field.row_left(y - 1) && start + word + u32::from(width) > edge;
                if wrapped && start + word <= edge {
                    return self.rejoin(y, above + 1, deleted);
                }
            }
        }
        if x >= end {
            for column in deleted..x {
                self.erase(column, y);
                // The line empties: an application may show a placeholder there, which a
                // buffer built on a frame with text has never seen. Only the cursor is judged.
                if (deleted, y) == (field.left, field.top) {
                    if let Some(index) = self.index(column, y) {
                        self.cosmetic.push(index);
                    }
                    // And so for the cells earlier Backspaces in flight blanked: the
                    // placeholder returns over all of them at once.
                    for beyond in x..field.inner_right {
                        if let Some(index) = self.index(beyond, y) {
                            self.voided.push(index);
                        }
                    }
                }
            }
        } else {
            // Mid-line the text after the cursor moves left: the cell it vacates at its end
            // is the one marked.
            for from in x..end {
                self.copy((from, y), (from - width, y));
            }
            for column in end - width..end {
                self.erase(column, y);
            }
        }
        self.cursor = Some((deleted, y));
        Ok(Applied {
            credit_cell: None,
            undoable: false,
        })
    }

    /// Backspace took the last row's one word down to what fits behind the row above: the
    /// cells from the row's start to `kept` move to `start` on that row, and the row goes
    /// (or stays, empty, under the cursor, where the application parks it there when a row
    /// fills).
    fn rejoin(&mut self, y: u16, start: u16, kept: u16) -> Result<Applied, Refusal> {
        let field = self.field;
        let word = kept - field.cont_left;
        let to = start + word;
        let parks = to >= field.wrap_right;
        if parks && field.fill == FillCursor::Unknown {
            return Err(Refusal::Break);
        }
        for offset in 0..word {
            self.copy((field.cont_left + offset, y), (start + offset, y - 1));
        }
        for column in field.cont_left..field.wrap_right {
            self.blank(column, y);
        }
        if parks && field.fill == FillCursor::NextRow {
            self.cursor = Some((field.cont_left, y));
            self.pending_word = true;
        } else {
            let row = self.shrink()?;
            self.cursor = Some((to, row));
        }
        Ok(Applied {
            credit_cell: None,
            undoable: false,
        })
    }

    /// Backspace at the start of the box's last row, which is empty: the row goes. After a
    /// row that filled (`pending_word`: the cursor was parked here) the last character of the
    /// row above goes with it; after a break the user typed, only the break.
    fn join_rows(&mut self, y: u16) -> Result<Applied, Refusal> {
        let field = self.field;
        let above = self.row_end(y - 1, field.wrap_right);
        let parked = std::mem::take(&mut self.pending_word);
        let to = if parked && above >= field.wrap_right {
            let width = self.width_left_of(above, y - 1);
            for column in above - width..above {
                self.erase(column, y - 1);
            }
            above - width
        } else if !parked && above < field.wrap_right {
            above
        } else {
            return Err(Refusal::Break);
        };
        let row = self.shrink()?;
        self.cursor = Some((to, row));
        Ok(Applied {
            credit_cell: None,
            undoable: false,
        })
    }

    /// Removes the last content row, the reverse of `grow`, and returns the row the one
    /// above it is on afterwards. What the pane shows on the row the box gives up is not
    /// known (and not judged).
    fn shrink(&mut self) -> Result<u16, Refusal> {
        let field = self.field;
        let vacated = match field.growth {
            GrowthDir::Fixed => return Err(Refusal::Stop),
            GrowthDir::Down => {
                for y in field.bottom + 1..=field.chrome_bottom {
                    self.copy_row(y, y - 1);
                }
                self.field.bottom -= 1;
                self.field.chrome_bottom -= 1;
                // (As in `grow`: a footer under the box is painted, never judged.)
                for y in self.field.bottom + 3..=self.field.chrome_bottom {
                    self.unjudged(y);
                }
                field.chrome_bottom
            }
            GrowthDir::Up => {
                for y in (field.chrome_top..field.bottom).rev() {
                    self.copy_row(y, y + 1);
                }
                self.field.top += 1;
                self.field.chrome_top += 1;
                field.chrome_top
            }
        };
        for x in self.x0..self.x0 + self.width {
            self.blank(x, vacated);
        }
        self.unjudged(vacated);
        Ok(self.field.bottom)
    }

    fn unjudged(&mut self, y: u16) {
        for x in self.x0..self.x0 + self.width {
            if let Some(index) = self.index(x, y) {
                self.cosmetic.push(index);
            }
        }
    }

    /// Writes `grapheme` (`width` cells) at (`x`, `y`) as typed text.
    fn put(&mut self, x: u16, y: u16, grapheme: &str, width: u16) {
        self.write_typed(x, y, grapheme);
        if width == 2 {
            self.write_typed(x + 1, y, "");
        }
    }

    /// Applies `op`, returning its checkpoint parts (with the cursor after it), or the
    /// refusal (buffer unchanged).
    fn step(&mut self, op: &PredictedOp) -> Result<Step, Refusal> {
        let before = (self.cursor, self.field, self.pending_word);
        match self.apply(op) {
            Ok(applied) => {
                let (journal, expected) = self.finish();
                if applied.undoable {
                    if let (Some(cursor), field, pending_word) = before {
                        self.undo.push(Undo {
                            cursor,
                            field,
                            pending_word,
                            cells: journal,
                        });
                    }
                } else if !matches!(op, PredictedOp::Backspace) {
                    // Backspace popped its undo (or found none); anything else ends the run.
                    self.undo.clear();
                }
                if !matches!(op, PredictedOp::Insert(_) | PredictedOp::Backspace) {
                    self.pending_word = false;
                }
                let cursor_after = self.cursor.ok_or(Refusal::Stop)?;
                if !matches!(op, PredictedOp::Up | PredictedOp::Down) {
                    self.goal = None;
                }
                // How far the row is known to reach. A key that takes text away, or one after
                // which the box has other rows, leaves only the cursor to tell; so does a
                // cursor further right than it was known to reach. An edit before the end
                // moves the end along with it.
                let was = before.0.unwrap_or(cursor_after);
                let moved = i32::from(cursor_after.0) - i32::from(was.0);
                let known = self.reach;
                let cuts = matches!(op, PredictedOp::Clear | PredictedOp::Cut(_));
                let rows_moved = (before.1.top, before.1.bottom) != (self.field.top, self.field.bottom);
                let edits = matches!(op, PredictedOp::Insert(_) | PredictedOp::Backspace);
                self.reach = if cuts || rows_moved || cursor_after.1 != known.1 || cursor_after.0 > known.0 {
                    cursor_after
                } else if edits && cursor_after.1 == was.1 && was.0 <= known.0 && !applied.undoable {
                    (u16::try_from(i32::from(known.0) + moved).unwrap_or(0).max(cursor_after.0), known.1)
                } else {
                    known
                };
                self.end = match op {
                    PredictedOp::Newline => Some(cursor_after),
                    PredictedOp::Insert(_) if applied.undoable => Some(cursor_after),
                    PredictedOp::Insert(_) | PredictedOp::Backspace if cursor_after.1 == was.1 => {
                        self.end.filter(|end| end.1 == was.1).and_then(|(x, y)| {
                            Some((u16::try_from(i32::from(x) + moved).ok()?, y))
                        })
                    }
                    PredictedOp::Insert(_) | PredictedOp::Backspace => None,
                    _ => self.end,
                };
                // (A cut ahead of the cursor leaves it where it was, and is no no-op.)
                let noop = before.0 == Some(cursor_after) && !matches!(op, PredictedOp::Cut(_));
                // A framed row filled to its edge leaves the cursor where the application
                // decides: until a frame has shown which, follow no further key.
                if self.field.framed()
                    && self.field.fill == FillCursor::Unknown
                    && cursor_after.0 >= self.field.wrap_right
                {
                    self.stop();
                    self.at_edge = true;
                }
                Ok(Step {
                    credit_cell: applied.credit_cell,
                    expected,
                    cursor_after,
                    noop,
                })
            }
            Err(refusal) => {
                self.rollback();
                (self.cursor, self.field, self.pending_word) = before;
                Err(refusal)
            }
        }
    }

    /// Applies `op` as a checkpoint for `seq`. On refusal, or with too many checkpoints in
    /// flight, prediction stops for this buffer.
    pub fn push(
        &mut self,
        op: PredictedOp,
        seq: u64,
        epoch: u64,
        now: Instant,
        can_earn_credit: bool,
    ) -> Result<(), Refusal> {
        if self.checkpoints.len() >= MAX_CHECKPOINTS {
            self.stop();
            return Err(Refusal::Stop);
        }
        let at_end = self.cursor.is_some_and(|(x, y)| {
            self.field.framed() && y == self.field.bottom && x >= self.row_end(y, x)
        });
        let step = self.step(&op).inspect_err(|_| {
            self.stop();
            // (And Backspace on a box's last row: the row may go back to the one above.)
            self.at_edge |= at_end && matches!(op, PredictedOp::Insert(_) | PredictedOp::Backspace);
        })?;
        self.checkpoints.push_back(Checkpoint {
            seq,
            epoch,
            created_at: now,
            op,
            cursor_after: step.cursor_after,
            field_after: self.field,
            expected: step.expected,
            credit_cell: step.credit_cell,
            can_earn_credit,
            noop: step.noop,
            end_after: self.end,
            reach_after: self.reach,
            goal_after: self.goal,
        });
        Ok(())
    }

    /// Retires the first `count` checkpoints, which `surface` shows applied, and replays the
    /// rest onto a buffer built from `surface`. `None` when nothing remains in flight.
    pub fn settle(mut self, count: usize, surface: &PaneSurfaceFrame) -> Option<EditBuffer> {
        let stopped = self.cursor.is_none();
        let settled: Vec<Checkpoint> = self.checkpoints.drain(..count).collect();
        let last = settled.last()?;
        if self.checkpoints.is_empty() {
            return None;
        }
        let mut field = last.field_after;
        // Pending cosmetic state (the placeholder) is gone on the settled frame.
        field.placeholder = false;
        let last_key = LastKey::of(std::slice::from_ref(&last.op));
        let mut rebased =
            EditBuffer::new(surface, field, last.cursor_after, self.source, last_key, &self.look);
        // As of the last settled op: later ones are replayed, and move both along again.
        if last.reach_after.1 == rebased.reach.1 {
            rebased.reach.0 = rebased.reach.0.max(last.reach_after.0);
        }
        rebased.end = last.end_after;
        rebased.goal = last.goal_after;
        rebased.at_edge = self.at_edge;
        (rebased.provisional, rebased.unproven) = (self.unproven, self.unproven);
        for mut checkpoint in self.checkpoints.drain(..) {
            let Ok(step) = rebased.step(&checkpoint.op) else {
                rebased.stop();
                break;
            };
            checkpoint.expected = step.expected;
            checkpoint.credit_cell = step.credit_cell;
            checkpoint.cursor_after = step.cursor_after;
            checkpoint.noop = step.noop;
            checkpoint.end_after = rebased.end;
            checkpoint.reach_after = rebased.reach;
            checkpoint.goal_after = rebased.goal;
            checkpoint.field_after = rebased.field;
            rebased.checkpoints.push_back(checkpoint);
            if rebased.cursor.is_none() {
                break;
            }
        }
        if stopped {
            rebased.stop();
        }
        // (A guess among the ops still in flight is still a guess.)
        rebased.provisional |= rebased.guessed;
        (!rebased.checkpoints.is_empty()).then_some(rebased)
    }

    /// Every cell an in-flight op wrote, in row-major order (wide continuations omitted), and
    /// a software cursor on the predicted cursor cell.
    pub fn painted(&self) -> Vec<BufferCell<'_>> {
        let framed = self.field.framed()
            || self.source != CursorSource::Hardware
            || self.base_field.placeholder;
        let cursor = self
            .shown_cursor()
            .filter(|_| self.source != CursorSource::Hardware)
            .and_then(|(x, y)| self.index(x, y));
        self.cells
            .iter()
            .enumerate()
            .filter(|(index, cell)| {
                (cell.touched || Some(*index) == cursor) && !cell.symbol.is_empty()
            })
            .map(|(index, cell)| {
                let (x, y) = self.position(index);
                let mut style = cell.style;
                if Some(index) == cursor {
                    let (fg, bg, modifier) = self.source.draw((style.fg, style.bg, style.modifier));
                    style = Style { fg, bg, modifier };
                }
                BufferCell {
                    x,
                    y,
                    symbol: &cell.symbol,
                    style: (framed || cell.erased).then_some(style),
                    typed: cell.typed || cell.erased,
                }
            })
            .collect()
    }
}

const REVERSED: u16 = ratatui::style::Modifier::REVERSED.bits();
