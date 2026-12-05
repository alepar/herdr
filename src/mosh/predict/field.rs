//! Input-field geometry: where on the pane surface typed text lands, where it must stop, and
//! how it wraps. Pure inspection of a `PaneSurfaceFrame`; the only state is the per-pane
//! `WrapCalibration` its caller keeps.
//!
//! The detector is profile-free: it recognizes an agent's input box by its shape (horizontal
//! rules above and below the cursor, or a background band or card around it), never by agent.
//!
//! Owns: the effective cursor (hardware, or a verified reverse-video software cursor) and the
//! `InputField` an edit buffer edits inside. Does not own: edit state (`model.rs`) or judging
//! (`judge.rs`).

use ratatui::style::Modifier;

use super::hint::EditorHint;
use crate::protocol::{CellData, PaneSurfaceFrame, PaneSurfacePane, SurfaceRect};

/// Prompt glyphs that end a shell or agent prompt when followed by a space (or NBSP).
const PROMPT_GLYPHS: [&str; 7] = ["$", "%", "#", "❯", ">", "›", "λ"];
/// Glyphs of a horizontal rule, corners included (a four-sided box's top and bottom).
const RULE_GLYPHS: [&str; 15] = [
    "─", "━", "═", "╭", "╮", "┌", "┐", "╔", "╗", "╰", "╯", "└", "┘", "╚", "╝",
];
/// Vertical border glyphs of a four-sided box.
const SIDE_GLYPHS: [&str; 3] = ["│", "┃", "║"];
/// Half-block and edge glyphs of a card's drop shadow, which moves with the card.
const SHADOW_GLYPHS: [&str; 5] = ["▀", "▄", "▔", "╹", "━"];
/// How far above and below the cursor the detector looks for a box.
const SCAN_ROWS: u16 = 16;
/// The narrowest rule or card taken for an input box.
const MIN_BOX_WIDTH: u16 = 20;
/// The tallest box (content rows) prediction grows.
pub(super) const MAX_BOX_ROWS: u16 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FramingKind {
    /// A plain line (shell): no box, never wrapped.
    Unframed,
    /// Horizontal rules above and below (and optional side borders).
    RuleBox,
    /// A background band or card distinct from the canvas.
    BgCard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WrapMode {
    /// Not wrapped by prediction.
    None,
    /// The word that does not fit moves to the next row.
    Word,
    /// The character that does not fit starts the next row.
    Char,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GrowthDir {
    /// The box grows a row at the bottom, pushing what is below down.
    Down,
    /// The bottom stays put and the box grows upward (bottom-pinned boxes).
    Up,
    /// The box's growth is not predicted (a floating card).
    Fixed,
}

/// Where an application puts the cursor when typed text fills a row to its last column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FillCursor {
    /// Not seen yet: prediction stops at the edge until an acked frame shows it.
    Unknown,
    /// On the row's edge; the box grows only when the next key overflows.
    Edge,
    /// On a new empty row the box grows for it at once.
    NextRow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CursorSource {
    /// The terminal's visible cursor.
    Hardware,
    /// One reverse-video cell inside an input box, where the hidden hardware cursor also sits.
    SoftwareReversed,
    /// The same, drawn in a style of its own instead of the reverse-video attribute (Claude
    /// Code): the one cell of the box whose background is not the box's. `cursor` is that
    /// cell's (fg, bg, modifier), copied as found; `box_bg` the background of the others.
    SoftwarePainted { cursor: (u32, u32, u16), box_bg: u32 },
}

impl CursorSource {
    /// `style` (fg, bg, modifier) as this cursor draws its cell.
    pub fn draw(self, (fg, bg, modifier): (u32, u32, u16)) -> (u32, u32, u16) {
        match self {
            CursorSource::Hardware => (fg, bg, modifier),
            CursorSource::SoftwareReversed => (fg, bg, modifier | Modifier::REVERSED.bits()),
            // Verbatim: nothing of the cell under it (dim, bold) shows through.
            CursorSource::SoftwarePainted { cursor, .. } => cursor,
        }
    }

    /// `style` of the cursor's cell once the cursor has left it. A painted cursor hides the
    /// cell's own foreground: the caller restores that from the cells beside it.
    pub fn undraw(self, (fg, bg, modifier): (u32, u32, u16)) -> (u32, u32, u16) {
        match self {
            CursorSource::Hardware => (fg, bg, modifier),
            CursorSource::SoftwareReversed => (fg, bg, modifier & !Modifier::REVERSED.bits()),
            CursorSource::SoftwarePainted { box_bg, .. } => (fg, box_bg, 0),
        }
    }
}

/// How many styles of each kind a pane remembers.
const MAX_STYLES: usize = 4;

/// What a pane has learned about how its field draws text. It holds no colour of its own
/// making: every style here was copied from a frame, and is only ever compared for equality
/// with other cells of the same field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Look {
    /// The (fg, modifier) of the last typed character a frame confirmed.
    pub typed: Option<(u32, u16)>,
    /// Styles of text after the cursor that gave way to a typed key (a hint, a suggestion).
    pub ghost: Vec<(u32, u16)>,
    /// Styles of text after the cursor that moved along with a typed key (the line's own).
    pub solid: Vec<(u32, u16)>,
    /// The field background all of this was learned on: another one is another theme.
    pub field_bg: Option<u32>,
}

impl Look {
    pub fn learn(&mut self, style: (u32, u16), ghost: bool) {
        let (to, other) = if ghost {
            (&mut self.ghost, &mut self.solid)
        } else {
            (&mut self.solid, &mut self.ghost)
        };
        other.retain(|known| *known != style);
        if !to.contains(&style) {
            if to.len() >= MAX_STYLES {
                to.remove(0);
            }
            to.push(style);
        }
    }
}

/// What is shown after the cursor on its row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum After {
    Nothing,
    /// Text in one style that gives way to typing: a hint or a suggestion.
    Ghost((u32, u16)),
    /// The line's own text.
    Solid,
    /// Text in one style not seen typed over yet: `first` is where it starts.
    Unknown { style: (u32, u16), first: u16 },
}

/// Classifies the text of row `y` from `from` up to `right` or a gap of four blanks. Text in
/// mixed styles, in the style of the text `before` the cursor, or in a style seen to move
/// along, is the line's own. Text in one faint style (dim, italic: what an application says
/// about it, whatever the theme), or in a style seen to give way, is a ghost.
pub(super) fn after_cursor(
    surface: &PaneSurfaceFrame,
    from: u16,
    right: u16,
    y: u16,
    before: Option<(u32, u16)>,
    look: &Look,
) -> After {
    let mut found: Option<((u32, u16), u16)> = None;
    let mut blanks = 0;
    for x in from..right {
        let Some(cell) = cell_data(surface, x, y) else {
            break;
        };
        if cell.symbol.is_empty() {
            continue;
        }
        if is_blank(&cell.symbol) {
            blanks += 1;
            if blanks >= HINT_GAP {
                break;
            }
            continue;
        }
        blanks = 0;
        let style = (cell.fg, cell.modifier);
        match found {
            None => found = Some((style, x)),
            Some((seen, _)) if seen != style => return After::Solid,
            Some(_) => {}
        }
    }
    let Some((style, first)) = found else {
        return After::Nothing;
    };
    let faint = Modifier::DIM.bits() | Modifier::ITALIC.bits();
    if look.solid.contains(&style) || before == Some(style) {
        After::Solid
    } else if style.1 & faint != 0 || look.ghost.contains(&style) {
        After::Ghost(style)
    } else if look.typed == Some(style) {
        After::Solid
    } else {
        After::Unknown { style, first }
    }
}

/// The (fg, modifier) of the text nearest left of `x` on row `y`, not left of `left`.
pub(super) fn style_before(surface: &PaneSurfaceFrame, left: u16, x: u16, y: u16) -> Option<(u32, u16)> {
    (left..x)
        .rev()
        .filter_map(|x| cell_data(surface, x, y))
        .find(|cell| !cell.symbol.is_empty() && !is_blank(&cell.symbol))
        .map(|cell| (cell.fg, cell.modifier))
}

/// Blanks that end the text after a cursor: what follows is something else on the row (a
/// right prompt, a status).
const HINT_GAP: u16 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EffectiveCursor {
    pub x: u16,
    pub y: u16,
    pub source: CursorSource,
}

impl EffectiveCursor {
    pub fn at(self) -> (u16, u16) {
        (self.x, self.y)
    }
}

/// The region typed text edits in, for one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct InputField {
    /// The pane's inner rect, in surface coordinates.
    pub rect: SurfaceRect,
    pub framing: FramingKind,
    /// First and last content rows.
    pub top: u16,
    pub bottom: u16,
    /// Where text starts on the first row (after any prompt); Backspace and Left stop here.
    pub left: u16,
    /// Nothing left of `left` can be edited (a prompt ends there, or a box's text starts):
    /// Backspace and Left there do nothing. Otherwise `left` only bounds what is modeled.
    pub hard_left: bool,
    /// Where text starts on wrapped rows.
    pub cont_left: u16,
    /// One past the last column text is known to fit in.
    pub wrap_right: u16,
    /// Whether text past `wrap_right` is known to wrap (otherwise where it wraps is unknown,
    /// and prediction stops at `wrap_right`).
    pub wrap_exact: bool,
    /// The content columns of a new row: blanked when the box grows.
    pub inner_left: u16,
    pub inner_right: u16,
    pub wrap_mode: WrapMode,
    pub growth: GrowthDir,
    pub fill: FillCursor,
    /// The box's rows that move with it when it grows: its top edge (and padding) above the
    /// content, its bottom edge and footer below.
    pub chrome_top: u16,
    pub chrome_bottom: u16,
    /// The box background typed text and blanks are drawn on; `None` keeps the cell's own.
    pub fill_bg: Option<u32>,
    /// The empty box shows placeholder text, which the first key replaces whole.
    pub placeholder: bool,
    /// Where a line break typed in this box puts the cursor, and which way the box grows
    /// for it: seen once in this pane.
    pub break_at: Option<(u16, GrowthDir)>,
    /// The box has been seen to grow rows as text was typed into it: its rows are one text,
    /// not separate fields that share a frame.
    pub multiline: bool,
    /// What Up does inside the first row and at its start, and Down inside the last row and
    /// at its end, where the pane's program was seen to do it (`Profile`); `None`: the key
    /// leaves the text, as far as is known.
    pub edges: [Option<EdgeEffect>; 4],
    /// In a box of several rows, whether Home and End were seen to act on the whole text
    /// (`true`) or on the cursor's row.
    pub line_keys: [Option<bool>; 4],
    /// An unframed line that runs over several rows: where its text starts and ends.
    pub line: Option<((u16, u16), (u16, u16))>,
}

impl InputField {
    /// Where the text of the field's row `y` ends in `surface`.
    pub fn row_text_end(&self, surface: &PaneSurfaceFrame, y: u16) -> u16 {
        text_end(surface, y, self.row_left(y), self.wrap_right)
    }


    /// The whole width of `rect` on `row`: a plain shell line, which prediction never wraps.
    /// Editing stops at `left`: the end of the prompt when `hard_left`.
    pub fn unframed(rect: SurfaceRect, row: u16, left: u16, hard_left: bool) -> InputField {
        let right = rect.x.saturating_add(rect.width);
        InputField {
            rect,
            framing: FramingKind::Unframed,
            top: row,
            bottom: row,
            left: left.max(rect.x),
            hard_left,
            cont_left: left.max(rect.x),
            wrap_right: right,
            wrap_exact: false,
            inner_left: rect.x,
            inner_right: right,
            wrap_mode: WrapMode::None,
            growth: GrowthDir::Fixed,
            fill: FillCursor::Unknown,
            chrome_top: row,
            chrome_bottom: row,
            fill_bg: None,
            placeholder: false,
            break_at: None,
            multiline: false,
            edges: [None; 4],
            line_keys: [None; 4],
            line: None,
        }
    }

    pub fn framed(&self) -> bool {
        self.framing != FramingKind::Unframed
    }

    /// Where text starts on row `y`.
    /// Whether a row whose text ends at `end` runs on into the next one, whose first word
    /// is `next_word` wide (`None`: it starts with a blank, or holds nothing): a wrap, not
    /// a break that was typed. A word that would have fit behind `end` was put on its own
    /// row by a break. `None` where the wrap edge is not known well enough to tell.
    pub fn runs_on(&self, end: u16, next_word: Option<u16>) -> Option<bool> {
        let Some(word) = next_word else {
            return Some(false);
        };
        let needs = match self.wrap_mode {
            WrapMode::Word => end.saturating_add(1).saturating_add(word),
            _ => end.saturating_add(1),
        };
        if self.wrap_exact {
            return Some(needs > self.wrap_right);
        }
        // An edge never seen: no box wraps before half its width.
        let half = self.cont_left + self.wrap_right.saturating_sub(self.cont_left) / 2;
        (needs <= half).then_some(false)
    }

    /// The first and last rows of the line row `y` is part of: the rows around it that run
    /// on into one another. `None` where that cannot be told.
    pub fn line_rows(
        &self,
        y: u16,
        row_end: impl Fn(u16) -> u16,
        first_word: impl Fn(u16) -> Option<u16>,
    ) -> Option<(u16, u16)> {
        let (mut first, mut last) = (y, y);
        while first > self.top && self.runs_on(row_end(first - 1), first_word(first))? {
            first -= 1;
        }
        while last < self.bottom && self.runs_on(row_end(last), first_word(last + 1))? {
            last += 1;
        }
        Some((first, last))
    }

    /// The width of the first word on row `y` of `surface`; `None` when the row starts
    /// with a blank or holds nothing.
    pub fn first_word(&self, surface: &PaneSurfaceFrame, y: u16) -> Option<u16> {
        let left = self.row_left(y);
        let width = (left..self.wrap_right).take_while(|&x| !is_blank_at(surface, x, y)).count();
        u16::try_from(width).ok().filter(|width| *width > 0)
    }

    pub fn row_left(&self, y: u16) -> u16 {
        if y == self.top {
            self.left
        } else {
            self.cont_left
        }
    }

    /// The last row of the pane.
    pub fn last_row(&self) -> u16 {
        self.rect
            .y
            .saturating_add(self.rect.height.saturating_sub(1))
    }
}

/// How far a detected box's wrap edge may lie left of its inner edge: observed agents wrap
/// at the pane width, one or two columns short of it.
const WRAP_MARGIN: u16 = 2;

/// What a pane's box was seen to do, overriding the detector's defaults until the pane is
/// resized or its framing changes. Learned from settled frames only, so wrap #1 of a session
/// is never predicted: it is observed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WrapCalibration {
    framing: Option<FramingKind>,
    wrap_mode: Option<WrapMode>,
    cont_left: Option<u16>,
    /// The largest end of text seen on a row without wrapping.
    fits: Option<u16>,
    /// The smallest end of text known to wrap.
    overflows: Option<u16>,
    growth: Option<GrowthDir>,
    fill: Option<FillCursor>,
    /// The furthest column the cursor was seen on right behind the text of the box's last
    /// row: the row's edge, once that is known to be where text wraps.
    parked: Option<u16>,
    /// Where the cursor went and how the box grew when a line break was typed in it.
    break_at: Option<(u16, GrowthDir)>,
}

impl WrapCalibration {
    /// Learns from `surface`, the frame after a line-break key typed in the box `before`:
    /// one content row more with the cursor on it is what a break does here. (The row may
    /// already hold what was typed after the break: its text starts where the break put
    /// the cursor.)
    pub fn learn_break(&mut self, before: &InputField, surface: &PaneSurfaceFrame, pane: &PaneSurfacePane) {
        let Some(cursor) = effective_cursor(surface, pane) else {
            return;
        };
        let software = cursor.source != CursorSource::Hardware;
        let Some(after) = shape(surface, pane.inner_rect, cursor.at(), software) else {
            return;
        };
        self.adopt(after.framing);
        let rows = |top: u16, bottom: u16| bottom.saturating_sub(top) + 1;
        let start = (after.inner_left..cursor.x).find(|&x| !is_blank_at(surface, x, after.bottom));
        if after.framing != before.framing
            || rows(after.top, after.bottom) != rows(before.top, before.bottom) + 1
            || cursor.y != after.bottom
        {
            return;
        }
        let growth = if after.top < before.top {
            GrowthDir::Up
        } else {
            GrowthDir::Down
        };
        self.break_at = Some((start.unwrap_or(cursor.x), growth));
    }

    /// Learns from `surface`, a settled frame of the pane. `before` is the field a buffer was
    /// built on, when the frame settled its keys: a box one content row taller than it shows
    /// how the box wraps and grows. `space_typed`: a blank was among those keys.
    pub fn observe(
        &mut self,
        before: Option<&InputField>,
        space_typed: bool,
        surface: &PaneSurfaceFrame,
        pane: &PaneSurfacePane,
    ) {
        let Some(cursor) = effective_cursor(surface, pane) else {
            return;
        };
        let software = cursor.source != CursorSource::Hardware;
        let Some(after) = shape(surface, pane.inner_rect, cursor.at(), software) else {
            return;
        };
        self.adopt(after.framing);
        let (x, y) = cursor.at();
        let end = |row: u16| text_end(surface, row, after.inner_left, after.inner_right);
        for row in after.top..=after.bottom {
            self.fit(end(row));
        }
        let floor = after.wrap_right.saturating_sub(WRAP_MARGIN);
        let empty_bottom = end(after.bottom) == after.inner_left;
        if after.bottom > after.top && y == after.bottom && empty_bottom && end(y - 1) >= floor {
            // The cursor on an empty new row under a row filled exactly: the box grew for the
            // cursor (Codex). The row's text end is the wrap edge.
            self.fill = Some(FillCursor::NextRow);
            self.overflow(end(y - 1) + 1);
        } else if y == after.bottom && self.exact_right() == Some(end(y)) && end(y) > after.left {
            // The cursor at the end of a row filled exactly, on the row (or on its last cell,
            // a terminal's pending wrap): the box grows only on the next key.
            let at_end = x == end(y) || x + 1 == end(y);
            if at_end && self.fill.is_none() {
                self.fill = Some(FillCursor::Edge);
            }
        }
        let Some(before) = before.filter(|before| before.framed()) else {
            return;
        };
        let height = |top: u16, bottom: u16| bottom.saturating_sub(top) + 1;
        if after.framing != before.framing
            || height(after.top, after.bottom) != height(before.top, before.bottom) + 1
            || empty_bottom
        {
            return;
        }
        self.growth = Some(if after.top < before.top {
            GrowthDir::Up
        } else {
            GrowthDir::Down
        });
        let cont_left = after.cont_left.unwrap_or(after.left);
        self.cont_left = Some(cont_left);
        // A word split across the rows (the row above flush with the box edge, the new one
        // starting with text) is character wrap; a word wrap leaves its gap on the row above.
        // A word that fit the row exactly, then a typed space and the next word, looks the
        // same: with a space typed, only word wrap is learned.
        let previous = after.bottom - 1;
        let previous_end = end(previous);
        let first_word = (cont_left..after.inner_right)
            .take_while(|&x| !is_blank_at(surface, x, after.bottom))
            .count();
        let first_word = u16::try_from(first_word).unwrap_or(u16::MAX);
        if first_word == 0 {
            return;
        }
        let split = previous_end == after.wrap_right && !space_typed;
        if split && self.wrap_mode != Some(WrapMode::Word) {
            self.wrap_mode = Some(WrapMode::Char);
            self.overflow(previous_end + 1);
        } else {
            self.wrap_mode = Some(WrapMode::Word);
            // The word did not fit after the row's text and one space.
            self.overflow(previous_end.saturating_add(1).saturating_add(first_word));
        }
    }

    /// Looks at any frame (keys may be in flight) for where the application leaves the
    /// cursor when a row fills to its edge. Typing through a wrap shows it in passing, and so
    /// does erasing back through one: an empty new row under a full one, or the cursor
    /// parked behind a row's text at what turns out to be the wrap edge.
    pub fn glance(&mut self, surface: &PaneSurfaceFrame, pane: &PaneSurfacePane) {
        if self.fill.is_some() {
            return;
        }
        let Some(cursor) = effective_cursor(surface, pane) else {
            return;
        };
        let software = cursor.source != CursorSource::Hardware;
        let Some(shown) = shape(surface, pane.inner_rect, cursor.at(), software).filter(|shown| self.applies(shown.framing))
        else {
            return;
        };
        let (x, y) = cursor.at();
        let end = |row: u16| text_end(surface, row, shown.inner_left, shown.inner_right);
        let floor = shown.wrap_right.saturating_sub(WRAP_MARGIN);
        if shown.bottom > shown.top && y == shown.bottom && end(y) == shown.inner_left && end(y - 1) >= floor {
            self.fill = Some(FillCursor::NextRow);
            self.overflow(end(y - 1) + 1);
        } else if y == shown.bottom && x == end(y) && x > shown.left {
            self.parked = Some(self.parked.map_or(x, |parked| parked.max(x)));
        }
        // Parked where one cell more is known to wrap: on the edge.
        let edge = self.parked.zip(self.overflows).is_some_and(|(parked, overflows)| parked + 1 >= overflows);
        if self.fill.is_none() && edge {
            self.fill = Some(FillCursor::Edge);
        }
    }

    /// The box just grew a row while nothing but text was being typed: a wrap, seen as it
    /// happened. The word that starts the new row did not fit behind the row above, which
    /// bounds the wrap edge more closely than a later frame can (the word has grown by then).
    pub fn soft_wrap(&mut self, surface: &PaneSurfaceFrame, pane: &PaneSurfacePane) {
        let Some(cursor) = effective_cursor(surface, pane) else {
            return;
        };
        let software = cursor.source != CursorSource::Hardware;
        let Some(shown) = shape(surface, pane.inner_rect, cursor.at(), software).filter(|shown| self.applies(shown.framing))
        else {
            return;
        };
        if cursor.y != shown.bottom || shown.bottom == shown.top {
            return;
        }
        let cont_left = shown.cont_left.unwrap_or(shown.left);
        let word = (cont_left..shown.inner_right).take_while(|&x| !is_blank_at(surface, x, shown.bottom)).count();
        let above = text_end(surface, shown.bottom - 1, shown.inner_left, shown.inner_right);
        // Text that was on the row above is no longer there: the word went down whole.
        if self.wrap_mode.is_none() && word > 0 && self.fits.is_some_and(|fits| above < fits) {
            self.wrap_mode = Some(WrapMode::Word);
        }
        if self.wrap_mode != Some(WrapMode::Word) {
            return;
        }
        if let Some(word) = u16::try_from(word).ok().filter(|word| *word > 0) {
            self.overflow(above.saturating_add(1).saturating_add(word));
        }
    }

    fn fit(&mut self, end: u16) {
        self.fits = Some(self.fits.map_or(end, |fits| fits.max(end)));
    }

    fn overflow(&mut self, end: u16) {
        self.overflows = Some(self.overflows.map_or(end, |overflows| overflows.min(end)));
    }

    /// The wrap edge, once text ending there was seen to fit and one cell more to wrap.
    fn exact_right(&self) -> Option<u16> {
        match (self.fits, self.overflows) {
            (Some(fits), Some(overflows)) if fits + 1 >= overflows => Some(fits),
            _ => None,
        }
    }

    fn adopt(&mut self, framing: FramingKind) {
        if self.framing != Some(framing) {
            *self = WrapCalibration::default();
            self.framing = Some(framing);
        }
    }

    fn applies(&self, framing: FramingKind) -> bool {
        self.framing == Some(framing)
    }
}

/// What a key was seen to do at the edge of a box's text instead of leaving it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EdgeEffect {
    /// Nothing: the cursor and the text stay as they are.
    Stay,
    /// To the start of the first row's text (Up), or the end of the last row's (Down).
    RowEdge,
}

/// The box around the frame's cursor, as far as judging an edge key needs it.
#[derive(Clone, Copy, Debug)]
pub(super) struct BoxShown {
    pub framing: FramingKind,
    /// Its first and last text rows.
    pub rows: (u16, u16),
    /// Where the first row's text starts, and where the last row's ends.
    pub start: u16,
    pub end: u16,
    pub cursor: (u16, u16),
}

pub(super) fn box_shown(surface: &PaneSurfaceFrame, pane: &PaneSurfacePane) -> Option<BoxShown> {
    let cursor = effective_cursor(surface, pane)?;
    let software = cursor.source != CursorSource::Hardware;
    let shape = shape(surface, pane.inner_rect, cursor.at(), software)?;
    let from = shape.left.min(shape.cont_left.unwrap_or(shape.left));
    Some(BoxShown {
        framing: shape.framing,
        rows: (shape.top, shape.bottom),
        start: shape.left,
        end: text_end(surface, shape.bottom, from, shape.inner_right),
        cursor: cursor.at(),
    })
}

/// The input box around `cursor` on `surface`, with `calibration`'s learned wrap parameters;
/// `None` when the cursor is in no recognizable box (an unframed line).
pub(super) fn detect(
    surface: &PaneSurfaceFrame,
    pane: &PaneSurfacePane,
    cursor: EffectiveCursor,
    calibration: &WrapCalibration,
    look: &Look,
) -> Option<InputField> {
    let rect = pane.inner_rect;
    let found = shape(surface, rect, cursor.at(), cursor.source != CursorSource::Hardware)?;
    let calibrated = calibration.applies(found.framing);
    let learned = |value: Option<u16>| value.filter(|_| calibrated);
    let cont_left = found
        .cont_left
        .or(learned(calibration.cont_left))
        .filter(|left| (found.inner_left..=found.left).contains(left))
        .unwrap_or(found.left);
    // Until seen, text is predicted only up to the margin before the detected edge.
    let floor = found.wrap_right.saturating_sub(WRAP_MARGIN).max(found.left + 1);
    let wrap_right = learned(calibration.fits)
        .map_or(floor, |fits| fits.max(floor))
        .min(found.wrap_right);
    let overflows = learned(calibration.overflows).unwrap_or(found.wrap_right + 1);
    let wrap_exact = wrap_right + 1 >= overflows;
    let wrap_mode = calibration
        .wrap_mode
        .filter(|_| calibrated)
        .unwrap_or(WrapMode::Word);
    let growth = calibration
        .growth
        .filter(|_| calibrated)
        .unwrap_or(found.growth);
    let fill = calibration
        .fill
        .filter(|_| calibrated)
        .unwrap_or(FillCursor::Unknown);
    let (x, y) = cursor.at();
    let row_left = if y == found.top { found.left } else { cont_left };
    if x < row_left || x > found.wrap_right {
        return None;
    }
    let fill_bg = fill_bg(surface, cursor);
    let placeholder = found.top == found.bottom
        && (x, y) == (found.left, found.top)
        && placeholder_shown(surface, found.left, wrap_right, y, cursor, look);
    Some(InputField {
        rect,
        framing: found.framing,
        top: found.top,
        bottom: found.bottom,
        left: found.left,
        hard_left: true,
        cont_left,
        wrap_right,
        wrap_exact,
        inner_left: found.inner_left,
        inner_right: found.inner_right,
        wrap_mode,
        growth,
        fill,
        chrome_top: found.chrome_top,
        chrome_bottom: found.chrome_bottom,
        fill_bg,
        placeholder,
        break_at: calibration.break_at.filter(|_| calibrated),
        multiline: calibrated && (calibration.growth.is_some() || calibration.break_at.is_some()),
        edges: [None; 4],
        line_keys: [None; 4],
        line: None,
    })
}

/// Tier 0: `field` refined by the application's own hint. The hint states the cursor's place
/// in the content area, so the content area's corner is the cursor less that offset; it must
/// fit the detected box (the same rows, within its columns) or the hint is stale and ignored.
/// A fitting hint gives the exact wrap width: no margin, no first wrap to observe.
pub(super) fn apply_hint(
    field: InputField,
    hint: &EditorHint,
    cursor: EffectiveCursor,
) -> InputField {
    let (x, y) = cursor.at();
    let (Some(left), Some(top)) = (x.checked_sub(hint.col), y.checked_sub(hint.row)) else {
        return field;
    };
    let right = u32::from(left) + u32::from(hint.width);
    let fits = field.framed()
        && top == field.top
        && u32::from(top) + u32::from(hint.rows) == u32::from(field.bottom) + 1
        && left >= field.inner_left
        && right <= u32::from(field.inner_right);
    if !fits {
        return field;
    }
    InputField {
        left,
        cont_left: left,
        wrap_right: left + hint.width,
        wrap_exact: true,
        wrap_mode: WrapMode::Word,
        ..field
    }
}

/// A box's geometry as the frame shows it, before calibration.
struct Shape {
    framing: FramingKind,
    chrome_top: u16,
    top: u16,
    bottom: u16,
    chrome_bottom: u16,
    inner_left: u16,
    inner_right: u16,
    left: u16,
    /// Where the second content row's text starts, when the box already has one.
    cont_left: Option<u16>,
    wrap_right: u16,
    growth: GrowthDir,
}

/// The box around (`cx`, `cy`). `software`: the cell there is a drawn cursor, whose own
/// background says nothing about the box.
fn shape(surface: &PaneSurfaceFrame, rect: SurfaceRect, at: (u16, u16), software: bool) -> Option<Shape> {
    rule_box(surface, rect, at).or_else(|| bg_card(surface, rect, at, software))
}

/// Tier 1: horizontal rules above and below the cursor over the same span (claude, agy, pi,
/// hermes; a four-sided box is the same with side borders).
fn rule_box(surface: &PaneSurfaceFrame, rect: SurfaceRect, (cx, cy): (u16, u16)) -> Option<Shape> {
    let last = last_row(rect);
    let (top_rule, (span_l, span_r)) = (cy.saturating_sub(SCAN_ROWS).max(rect.y)..cy)
        .rev()
        .find_map(|y| rule_span(surface, rect, y, cx).map(|span| (y, span)))?;
    let bottom_rule = (cy + 1..=last.min(cy.saturating_add(SCAN_ROWS))).find(|&y| {
        rule_span(surface, rect, y, cx)
            .is_some_and(|(l, r)| l.abs_diff(span_l) <= 1 && r.abs_diff(span_r) <= 1)
    })?;
    let (top, bottom) = (top_rule + 1, bottom_rule - 1);
    if bottom < top || bottom - top + 1 > SCAN_ROWS {
        return None;
    }
    let walled = (top..=bottom).all(|y| {
        is_side(surface, span_l, y) && is_side(surface, span_r.saturating_sub(1), y)
    });
    let (mut inner_left, mut inner_right) = if walled {
        (span_l + 1, span_r - 1)
    } else {
        (span_l, span_r)
    };
    if walled && is_blank_at(surface, inner_left, top) && is_blank_at(surface, inner_right - 1, top) {
        inner_left += 1;
        inner_right -= 1;
    }
    let left = if prompt_at(surface, inner_left, top) {
        inner_left + 2
    } else {
        inner_left
    };
    let footer_end = footer_end(surface, rect, bottom_rule, inner_left, inner_right);
    Some(Shape {
        framing: FramingKind::RuleBox,
        chrome_top: top_rule,
        top,
        bottom,
        chrome_bottom: footer_end,
        inner_left,
        inner_right,
        left,
        cont_left: second_row_left(surface, top, bottom, inner_left, left),
        wrap_right: inner_right,
        growth: if footer_end + 1 >= last {
            GrowthDir::Up
        } else {
            GrowthDir::Down
        },
    })
}

/// Tier 2: a background band or card distinct from the canvas (codex, opencode).
fn bg_card(surface: &PaneSurfaceFrame, rect: SurfaceRect, (cx, cy): (u16, u16), software: bool) -> Option<Shape> {
    let last = last_row(rect);
    let right = rect.x.saturating_add(rect.width);
    // A software cursor's own cell is part of the card, whatever it is drawn in: the card's
    // background is that of most cells around it.
    let card_bg = if software {
        modal_bg((cx.saturating_sub(4)..=cx.saturating_add(4)).filter(|x| *x != cx && *x >= rect.x && *x < right).map(|x| (x, cy)), surface)?
    } else {
        cell_data(surface, cx, cy)?.bg
    };
    if canvas_bg(surface, rect, cy) == Some(card_bg) {
        return None;
    }
    let bg_at = |x: u16, y: u16| {
        if software && (x, y) == (cx, cy) {
            return Some(card_bg);
        }
        cell_data(surface, x, y).map(|cell| cell.bg)
    };
    let mut card_l = cx;
    while card_l > rect.x && bg_at(card_l - 1, cy) == Some(card_bg) {
        card_l -= 1;
    }
    let mut card_r = cx;
    while card_r < right && bg_at(card_r, cy) == Some(card_bg) {
        card_r += 1;
    }
    if card_r - card_l < MIN_BOX_WIDTH {
        return None;
    }
    let card_row = |y: u16| (card_l..card_r).all(|x| bg_at(x, y) == Some(card_bg));
    let blank_row = |y: u16| (card_l..card_r).all(|x| is_blank_at(surface, x, y));
    let mut card_top = cy;
    while card_top > rect.y && cy - card_top < SCAN_ROWS && card_row(card_top - 1) {
        card_top -= 1;
    }
    let mut card_bottom = cy;
    while card_bottom < last && card_bottom - cy < SCAN_ROWS && card_row(card_bottom + 1) {
        card_bottom += 1;
    }
    // The card's own padding above the input, and a blank spacer row separating the input from
    // a status bar inside the card, are chrome, not content.
    let mut top = card_top;
    while top < cy && blank_row(top) {
        top += 1;
    }
    let mut bottom = cy;
    while bottom < card_bottom && !blank_row(bottom + 1) {
        bottom += 1;
    }
    let mut chrome_bottom = card_bottom;
    if card_bottom < last
        && (card_l.saturating_sub(1)..card_r)
            .any(|x| cell_at(surface, x, card_bottom + 1).is_some_and(|s| SHADOW_GLYPHS.contains(&s)))
    {
        chrome_bottom += 1;
    }
    let (left, right_pad) = if prompt_at(surface, card_l, top) {
        (card_l + 2, 0)
    } else {
        let limit = if cy == top { cx } else { card_r };
        let pad = (card_l..limit.min(card_l + 4))
            .take_while(|&x| is_blank_at(surface, x, top))
            .count();
        let pad = u16::try_from(pad).unwrap_or(0);
        (card_l + pad, pad)
    };
    let floating = card_l > rect.x + 2 && chrome_bottom + 8 < last;
    let footer_end = footer_end(surface, rect, chrome_bottom, rect.x, right);
    Some(Shape {
        framing: FramingKind::BgCard,
        chrome_top: card_top,
        top,
        bottom,
        chrome_bottom,
        inner_left: card_l,
        inner_right: card_r,
        left,
        cont_left: second_row_left(surface, top, bottom, card_l, left),
        wrap_right: card_r - right_pad,
        growth: if floating {
            GrowthDir::Fixed
        } else if footer_end + 1 >= last {
            GrowthDir::Up
        } else {
            GrowthDir::Down
        },
    })
}

/// The maximal run of rule glyphs on row `y` through column `x`, if at least `MIN_BOX_WIDTH`.
fn rule_span(surface: &PaneSurfaceFrame, rect: SurfaceRect, y: u16, x: u16) -> Option<(u16, u16)> {
    let is_rule = |x: u16| cell_at(surface, x, y).is_some_and(|s| RULE_GLYPHS.contains(&s));
    if !is_rule(x) {
        return None;
    }
    let right = rect.x.saturating_add(rect.width);
    let mut l = x;
    while l > rect.x && is_rule(l - 1) {
        l -= 1;
    }
    let mut r = x + 1;
    while r < right && is_rule(r) {
        r += 1;
    }
    (r - l >= MIN_BOX_WIDTH).then_some((l, r))
}

/// The last row below `edge` (within 4) with text in `[left, right)`: where a box's footer
/// ends; `edge` itself without one.
fn footer_end(surface: &PaneSurfaceFrame, rect: SurfaceRect, edge: u16, left: u16, right: u16) -> u16 {
    let last = last_row(rect);
    (edge + 1..=last.min(edge.saturating_add(4)))
        .filter(|&y| (left..right).any(|x| !is_blank_at(surface, x, y)))
        .max()
        .unwrap_or(edge)
}

/// Where text starts on the box's second content row, when it has one: its first non-blank
/// column in `[inner_left, left]`, or `left`.
fn second_row_left(surface: &PaneSurfaceFrame, top: u16, bottom: u16, inner_left: u16, left: u16) -> Option<u16> {
    (bottom > top).then(|| {
        (inner_left..=left)
            .find(|&x| !is_blank_at(surface, x, top + 1))
            .unwrap_or(left)
    })
}

/// The most common background over rows away from the cursor row: the canvas.
fn canvas_bg(surface: &PaneSurfaceFrame, rect: SurfaceRect, cursor_row: u16) -> Option<u32> {
    let right = rect.x.saturating_add(rect.width);
    let mut counts: Vec<(u32, usize)> = Vec::new();
    for y in [rect.y, cursor_row.saturating_sub(4), last_row(rect)] {
        if y == cursor_row || y < rect.y {
            continue;
        }
        for x in rect.x..right {
            if let Some(cell) = cell_data(surface, x, y) {
                match counts.iter_mut().find(|(bg, _)| *bg == cell.bg) {
                    Some((_, count)) => *count += 1,
                    None => counts.push((cell.bg, 1)),
                }
            }
        }
    }
    counts.into_iter().max_by_key(|(_, count)| *count).map(|(bg, _)| bg)
}

/// The most common background among `cells`.
fn modal_bg(cells: impl Iterator<Item = (u16, u16)>, surface: &PaneSurfaceFrame) -> Option<u32> {
    let mut counts: Vec<(u32, usize)> = Vec::new();
    for (x, y) in cells {
        if let Some(cell) = cell_data(surface, x, y) {
            match counts.iter_mut().find(|(bg, _)| *bg == cell.bg) {
                Some((_, count)) => *count += 1,
                None => counts.push((cell.bg, 1)),
            }
        }
    }
    counts.into_iter().max_by_key(|(_, count)| *count).map(|(bg, _)| bg)
}

/// The box background at the cursor: the cursor cell's, or for a software cursor that of
/// the cells around it.
fn fill_bg(surface: &PaneSurfaceFrame, cursor: EffectiveCursor) -> Option<u32> {
    let (x, y) = cursor.at();
    match cursor.source {
        CursorSource::Hardware => cell_data(surface, x, y).map(|cell| cell.bg),
        CursorSource::SoftwareReversed => [x.checked_add(1), x.checked_sub(1)]
            .into_iter()
            .flatten()
            .filter_map(|x| cell_data(surface, x, y))
            .find(|cell| !reversed(cell))
            .map(|cell| cell.bg),
        CursorSource::SoftwarePainted { box_bg, .. } => Some(box_bg),
    }
}

/// What a box says under itself: the first run of text on the first row of its lower chrome
/// that is not a rule, up to a gap of three blanks (what follows such a gap is a status that
/// comes and goes). `None` when there is none.
pub(super) fn footer_text(surface: &PaneSurfaceFrame, field: &InputField) -> Option<String> {
    let rule = |symbol: &str| RULE_GLYPHS.contains(&symbol) || SIDE_GLYPHS.contains(&symbol);
    (field.bottom.saturating_add(1)..=field.chrome_bottom).find_map(|y| {
        let mut text = String::new();
        for x in field.inner_left..field.inner_right {
            let symbol = cell_at(surface, x, y)?;
            if text.is_empty() && (is_blank(symbol) || symbol.is_empty()) {
                continue;
            }
            if text.is_empty() && rule(symbol) {
                return None;
            }
            text.push_str(symbol);
            if text.ends_with("   ") {
                break;
            }
        }
        text.truncate(text.trim_end_matches(is_blank_char).len());
        (!text.is_empty()).then_some(text)
    })
}

/// The hint text of an empty line: row `y` from `left` to `right`, trailing blanks dropped,
/// when every non-blank cell there is placeholder-styled (`""` for a blank rest of the row).
/// `None` when anything else is shown there.
pub(super) fn hint_text(surface: &PaneSurfaceFrame, left: u16, right: u16, y: u16, look: &Look) -> Option<String> {
    if !matches!(after_cursor(surface, left, right, y, None, look), After::Nothing | After::Ghost(_)) {
        return None;
    }
    let mut text = String::new();
    for x in left..right {
        let Some(cell) = cell_data(surface, x, y) else {
            break;
        };
        text.push_str(&cell.symbol);
        if text.ends_with("    ") {
            break;
        }
    }
    text.truncate(text.trim_end_matches(is_blank_char).len());
    Some(text)
}

fn is_blank_char(c: char) -> bool {
    c == ' ' || c == '\u{a0}'
}

/// Whether every non-blank cell of row `y` from `left` to `right` (some must exist) is
/// placeholder-styled: an empty box's hint text.
fn placeholder_shown(
    surface: &PaneSurfaceFrame,
    left: u16,
    right: u16,
    y: u16,
    cursor: EffectiveCursor,
    look: &Look,
) -> bool {
    // A software cursor's cell shows the hint's first character in the cursor's style.
    let from = left + u16::from(cursor.source != CursorSource::Hardware && cursor.x == left);
    matches!(after_cursor(surface, from, right, y, None, look), After::Ghost(_))
}

/// The effective cursor of `pane` on `surface`: the visible hardware cursor, or a hidden one
/// sitting on the single reverse-video cell, or the single cell with a background of its own,
/// inside an input box (pi's and Claude Code's software cursors). `None` when the pane is
/// scrolled back or the cursor cannot be trusted.
pub(super) fn effective_cursor(surface: &PaneSurfaceFrame, pane: &PaneSurfacePane) -> Option<EffectiveCursor> {
    cursor_verdict(surface, pane).ok()
}

/// `effective_cursor`, or why there is none (a reason code for the trace).
pub(super) fn cursor_verdict(
    surface: &PaneSurfaceFrame,
    pane: &PaneSurfacePane,
) -> Result<EffectiveCursor, &'static str> {
    if pane.scroll.as_ref().is_some_and(|scroll| scroll.offset_from_bottom > 0) {
        return Err("scrolled_back");
    }
    let cursor = surface.frame.cursor.as_ref().ok_or("no_cursor_in_frame")?;
    let rect = pane.inner_rect;
    let inside = cursor.x >= rect.x
        && cursor.y >= rect.y
        && u32::from(cursor.x) < u32::from(rect.x) + u32::from(rect.width)
        && u32::from(cursor.y) < u32::from(rect.y) + u32::from(rect.height);
    if !inside {
        return Err("cursor_outside_pane");
    }
    let hardware = EffectiveCursor {
        x: cursor.x,
        y: cursor.y,
        source: CursorSource::Hardware,
    };
    if cursor.visible {
        return Ok(hardware);
    }
    let cell = cell_data(surface, cursor.x, cursor.y).ok_or("cursor_outside_frame")?;
    // The box first, from its rules or the cells around the cursor: the cursor cell's own
    // colours say nothing about it.
    let found = shape(surface, rect, (cursor.x, cursor.y), true).ok_or("hidden_cursor_outside_a_box")?;
    let source = if reversed(cell) {
        CursorSource::SoftwareReversed
    } else {
        let interior = (found.top..=found.bottom)
            .flat_map(|y| (found.inner_left..found.inner_right).map(move |x| (x, y)))
            .filter(|at| *at != (cursor.x, cursor.y));
        let box_bg = modal_bg(interior, surface).ok_or("hidden_cursor_outside_a_box")?;
        if cell.bg == box_bg {
            return Err("hidden_cursor_on_plain_cell");
        }
        CursorSource::SoftwarePainted {
            cursor: (cell.fg, cell.bg, cell.modifier),
            box_bg,
        }
    };
    let software = EffectiveCursor { source, ..hardware };
    let drawn = |x: u16, y: u16| match source {
        CursorSource::SoftwarePainted { .. } => {
            cell_data(surface, x, y).is_some_and(|other| other.bg == cell.bg)
        }
        _ => cell_data(surface, x, y).is_some_and(reversed),
    };
    let reversed_cells: Vec<u16> = (found.top..=found.bottom)
        .flat_map(|y| (found.inner_left..found.inner_right).map(move |x| (x, y)))
        .filter(|&(x, y)| drawn(x, y))
        .map(|(x, _)| x)
        .collect();
    // One grapheme: one cell, or a wide one's two (never a highlighted menu row).
    let single = match reversed_cells.as_slice() {
        [_] => true,
        [first, second] => {
            *second == first + 1 && cell_at(surface, *second, cursor.y) == Some("")
        }
        _ => false,
    };
    single.then_some(software).ok_or("hidden_cursor_among_marked_cells")
}

/// What the trace records about a pane no cursor was found in: the verdict, the cursor as
/// the frame has it, and the styles (never the text) of the cells around it.
pub(super) fn diagnose(surface: &PaneSurfaceFrame, pane: &PaneSurfacePane) -> serde_json::Value {
    let rect = pane.inner_rect;
    let cursor = surface.frame.cursor.as_ref();
    let cells = |y: u16, x: u16| -> Vec<serde_json::Value> {
        (x.saturating_sub(6)..=x.saturating_add(6))
            .filter(|column| *column >= rect.x && *column < rect.x.saturating_add(rect.width))
            .filter_map(|column| Some((column, cell_data(surface, column, y)?)))
            .map(|(column, cell)| {
                serde_json::json!({
                    "dx": i32::from(column) - i32::from(x),
                    "fg": format!("{:x}", cell.fg),
                    "bg": format!("{:x}", cell.bg),
                    "mod": cell.modifier,
                    "blank": is_blank(&cell.symbol) || cell.symbol.is_empty(),
                })
            })
            .collect()
    };
    let around = cursor.map(|cursor| {
        let last = last_row(rect);
        let rule = |mut rows: Box<dyn Iterator<Item = u16>>| {
            rows.any(|y| rule_span(surface, rect, y, cursor.x).is_some())
        };
        serde_json::json!({
            "x": i32::from(cursor.x) - i32::from(rect.x),
            "y": i32::from(cursor.y) - i32::from(rect.y),
            "visible": cursor.visible,
            "rule_above": rule(Box::new((cursor.y.saturating_sub(SCAN_ROWS).max(rect.y)..cursor.y).rev())),
            "rule_below": rule(Box::new(cursor.y.saturating_add(1)..=last.min(cursor.y.saturating_add(SCAN_ROWS)))),
            "row_above": cells(cursor.y.saturating_sub(1), cursor.x),
            "row": cells(cursor.y, cursor.x),
            "row_below": cells(cursor.y.saturating_add(1), cursor.x),
        })
    });
    serde_json::json!({
        "why": cursor_verdict(surface, pane).err().unwrap_or("found"),
        "pane": { "w": rect.width, "h": rect.height, "alt": pane.alternate_screen_active },
        "cursor": around,
    })
}

/// The column just after the nearest prompt delimiter (`"$ "`, `"❯ "`, `"> "`, ...) left of
/// `cursor_x` on `row`, if any, and whether it is the row's only one: with another further
/// left (`"$ ls > a"`), the nearest may be text of the line, which Backspace does erase.
pub(super) fn prompt_left(surface: &PaneSurfaceFrame, rect: SurfaceRect, row: u16, cursor_x: u16) -> Option<(u16, bool)> {
    let mut delimiters = (rect.x.saturating_add(1)..cursor_x)
        .rev()
        .filter(|&x| prompt_at(surface, x - 1, row));
    let nearest = delimiters.next()?;
    Some((nearest + 1, delimiters.next().is_none()))
}

/// Whether a prompt glyph and a space (or NBSP) start at (`x`, `y`).
fn prompt_at(surface: &PaneSurfaceFrame, x: u16, y: u16) -> bool {
    cell_at(surface, x, y).is_some_and(|glyph| PROMPT_GLYPHS.contains(&glyph))
        && x.checked_add(1)
            .is_some_and(|next| matches!(cell_at(surface, next, y), Some(" " | "\u{a0}")))
}


pub(super) fn reversed(cell: &CellData) -> bool {
    cell.modifier & Modifier::REVERSED.bits() != 0
}

pub(super) fn is_blank(symbol: &str) -> bool {
    symbol == " " || symbol == "\u{a0}"
}

/// One past the last non-blank cell of row `y` in `[left, right)`, or `left`. Placeholder
/// text counts: it fits where it is shown.
fn text_end(surface: &PaneSurfaceFrame, y: u16, left: u16, right: u16) -> u16 {
    (left..right)
        .rev()
        .find(|&x| !is_blank_at(surface, x, y))
        .map_or(left, |x| x + 1)
}

fn is_blank_at(surface: &PaneSurfaceFrame, x: u16, y: u16) -> bool {
    cell_at(surface, x, y).is_none_or(is_blank)
}

fn is_side(surface: &PaneSurfaceFrame, x: u16, y: u16) -> bool {
    cell_at(surface, x, y).is_some_and(|s| SIDE_GLYPHS.contains(&s))
}

fn last_row(rect: SurfaceRect) -> u16 {
    rect.y.saturating_add(rect.height.saturating_sub(1))
}

/// The surface cell at (`col`, `row`), if inside the frame.
pub(super) fn cell_data(surface: &PaneSurfaceFrame, col: u16, row: u16) -> Option<&CellData> {
    let width = usize::from(surface.frame.width);
    if col >= surface.frame.width {
        return None;
    }
    surface
        .frame
        .cells
        .get(usize::from(row) * width + usize::from(col))
}

/// The symbol of the surface cell at (`col`, `row`), if inside the frame.
pub(super) fn cell_at(surface: &PaneSurfaceFrame, col: u16, row: u16) -> Option<&str> {
    cell_data(surface, col, row).map(|cell| cell.symbol.as_str())
}
