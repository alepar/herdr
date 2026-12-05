//! What one pane's program has been seen to do with keys whose effect differs between
//! programs: learned from frames, held in one place, and forgotten as a unit when the pane
//! is resized or shows another kind of field.
//!
//! Three things are learned. How the box wraps and grows, and what it draws typed text and
//! hints in (`WrapCalibration`, `Look`). How it tells words apart, one rule for every
//! word-jump key and both directions. And a closed table of what a few keys do where they
//! do not simply edit the text: Up and Down at the box's edges, Ctrl-C and a doubled Esc on
//! a box that holds text.
//!
//! Every one of them comes from an `Observation`: a key sent from a known cursor, looked at
//! again in the frame that shows that key applied and nothing after it.

use std::collections::VecDeque;

use crate::protocol::{PaneSurfaceFrame, PaneSurfacePane};

use super::field::{
    self, effective_cursor, EdgeEffect, EffectiveCursor, InputField, Look, WrapCalibration,
};
use super::model::{self, Cut, PredictedOp};

/// Observations waiting for their frame. A burst of keys leaves the oldest in place.
const MAX_PENDING: usize = 8;

/// A key whose effect is learned, apart from the word jumps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Gesture {
    Up,
    Down,
    CtrlC,
    /// Two Esc presses close together (or the Alt+Esc a terminal makes of them).
    EscPair,
    Home,
    End,
    CtrlA,
    CtrlE,
    Delete,
    CtrlK,
    CtrlU,
    CtrlW,
    AltBackspace,
}

/// Where the key was pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// On the box's edge row (the first for Up, the last for Down), inside its text.
    Inside,
    /// On that row at the text's own edge: its start for Up, its end for Down.
    Edge,
    /// Anywhere in a box that holds text.
    Text,
}

/// What it was seen to do there. Closed on purpose: a key is never remembered as "moves
/// the cursor by so much".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Effect {
    Edge(EdgeEffect),
    /// The box is left empty, on one row.
    ClearBox,
    /// Text around the cursor goes and the rest closes up.
    Cut(Cut),
    /// Home or End in a box of several rows: to the end of the cursor's line (`true`: the
    /// rows that run on into one another) or of its row.
    Line(bool),
}

/// What an observation is of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Seen {
    /// Up from the first row of a box, or Down from its last.
    Edge { up: bool },
    /// A word jump: which key (`InputClass::Word`), and its direction.
    Word { key: usize, forward: bool },
    /// A key that may empty the box.
    Clear(Gesture),
    /// A key that may remove text around the cursor.
    Cut(Gesture),
    /// Home or End (`ctrl`: Ctrl-A or Ctrl-E) pressed in a box of several rows.
    Line { home: bool, ctrl: bool },
    /// A line break typed in a box.
    Break,
    /// A character typed before text in a style not seen typed over: where that text
    /// began, its style, and its first symbol.
    Probe { first: u16, style: (u32, u16), symbol: String },
}

/// A key sent to the pane whose frame will tell something.
#[derive(Clone, Debug)]
pub(super) struct Observation {
    /// The key's event.
    pub seq: u64,
    pub seen: Seen,
    /// The box the key was sent to, when it was one.
    pub field: Option<InputField>,
    /// Where the cursor was, and the span of its row that holds the line's text.
    pub at: (u16, u16),
    pub span: (u16, u16),
    /// That span's text, as the frame showed it.
    pub text: String,
    /// The key sent before this one, and whether the three fields above are known: a key
    /// sent while others were in flight learns them from the frame that shows just that
    /// earlier key.
    pub prev: u64,
    pub known: bool,
}

#[derive(Debug, Default)]
pub(super) struct Profile {
    pub wrap: WrapCalibration,
    pub look: Look,
    /// The word rules (`model::word_target`, forward numbering: a way of telling words
    /// apart, and where a jump forward lands) still consistent with every jump seen; 0 when
    /// none was seen.
    words: u8,
    /// Which word-jump keys the program was seen to take; `None`: not seen either way.
    bound: [Option<bool>; 3],
    /// The newest word jump the rules were fitted to.
    fitted: Option<u64>,
    effects: Vec<((Gesture, Place), Effect)>,
    pending: VecDeque<Observation>,
}

impl Profile {
    /// The pane resized or shows another kind of field: nothing learned applies.
    pub fn reset(&mut self) {
        *self = Profile::default();
    }

    /// The predictions in flight were dropped: where the keys still unanswered were sent
    /// from is no longer known.
    pub fn forget_pending(&mut self) {
        self.pending.clear();
    }

    pub fn effect(&self, gesture: Gesture, place: Place) -> Option<Effect> {
        self.effects.iter().find(|(key, _)| *key == (gesture, place)).map(|(_, effect)| *effect)
    }

    fn learn(&mut self, gesture: Gesture, place: Place, effect: Effect) {
        self.effects.retain(|(key, _)| *key != (gesture, place));
        self.effects.push(((gesture, place), effect));
    }

    /// The rules a word jump with `key` follows, as `PredictedOp::Word` takes them, and
    /// whether the key is only presumed to jump (another key was seen to, this one not yet
    /// either way). 0 where no word jump was seen, or the key was seen not to be one.
    pub fn word_rules(&self, key: usize, forward: bool) -> (u8, bool) {
        if self.bound[key] == Some(false) {
            return (0, false);
        }
        let back = (0..4).filter(|class| self.words >> (2 * class) & 0b11 != 0).fold(0, |rules, class| rules | 1 << class);
        (if forward { self.words } else { back }, self.bound[key].is_none())
    }

    /// `field::detect`, with what the edge keys were seen to do.
    pub fn detect(
        &self,
        surface: &PaneSurfaceFrame,
        pane: &PaneSurfacePane,
        cursor: EffectiveCursor,
    ) -> Option<InputField> {
        let mut field = field::detect(surface, pane, cursor, &self.wrap, &self.look)?;
        let edge = |gesture, place| match self.effect(gesture, place) {
            Some(Effect::Edge(edge)) => Some(edge),
            _ => None,
        };
        let line = |gesture| match self.effect(gesture, Place::Text) {
            Some(Effect::Line(whole)) => Some(whole),
            _ => None,
        };
        field.line_keys = [line(Gesture::Home), line(Gesture::End), line(Gesture::CtrlA), line(Gesture::CtrlE)];
        field.edges = [
            edge(Gesture::Up, Place::Inside),
            edge(Gesture::Up, Place::Edge),
            edge(Gesture::Down, Place::Inside),
            edge(Gesture::Down, Place::Edge),
        ];
        Some(field)
    }

    /// The cursor the frame shows and the span of its row that holds the line being edited:
    /// a box's row, or a shell line from the end of its prompt. `None` where the frame shows
    /// neither.
    pub fn line_shown(&self, surface: &PaneSurfaceFrame, pane: &PaneSurfacePane) -> Option<((u16, u16), (u16, u16))> {
        let cursor = effective_cursor(surface, pane)?;
        let at = cursor.at();
        if let Some(field) = self.detect(surface, pane, cursor) {
            return Some((at, (field.row_left(at.1), field.wrap_right)));
        }
        let rect = pane.inner_rect;
        let (left, hard) = field::prompt_left(surface, rect, at.1, at.0)?;
        (hard && cursor.source == field::CursorSource::Hardware).then_some((at, (left, rect.x.saturating_add(rect.width))))
    }

    /// A key was sent whose frame will tell something.
    pub fn watch(&mut self, observation: Observation) {
        if self.pending.len() >= MAX_PENDING {
            return;
        }
        self.pending.push_back(observation);
    }

    /// Looks at `surface` for every watched key the ack (`acked`) has reached. `shows_just`:
    /// whether the frame shows that key applied and nothing sent after it.
    pub fn observe(
        &mut self,
        acked: (u64, u64),
        surface: &PaneSurfaceFrame,
        pane: &PaneSurfacePane,
        shows_just: impl Fn(u64) -> bool,
    ) {
        // A watched key sent behind others: the frame that shows just the key before it
        // is where it was sent from.
        if self.pending.iter().any(|next| !next.known && next.prev == acked.0) && shows_just(acked.0) {
            if let Some((at, span)) = self.line_shown(surface, pane) {
                for next in self.pending.iter_mut().filter(|next| !next.known && next.prev == acked.0) {
                    (next.at, next.span, next.known) = (at, span, true);
                    next.text = span_text(surface, span, at.1);
                }
            }
        }
        while self
            .pending
            .front()
            .is_some_and(|next| acked.0 >= next.seq && surface.surface_revision >= acked.1)
        {
            let Some(observation) = self.pending.pop_front() else {
                break;
            };
            let exact = match observation.seen {
                // A break is told by the row it adds, whatever was typed after it; a
                // probe, by the frame of its own ack.
                Seen::Break => true,
                Seen::Probe { .. } => acked.0 == observation.seq,
                _ => shows_just(observation.seq),
            };
            if exact && observation.known {
                self.take(observation, surface, pane);
            }
        }
    }

    fn take(&mut self, seen: Observation, surface: &PaneSurfaceFrame, pane: &PaneSurfacePane) {
        let cursor = effective_cursor(surface, pane).map(|cursor| cursor.at());
        let text = || span_text(surface, seen.span, seen.at.1);
        match (&seen.seen, seen.field.as_ref()) {
            (Seen::Break, Some(before)) => self.wrap.learn_break(before, surface, pane),
            (Seen::Edge { up }, Some(before)) => {
                // The same box holding the same text: where the cursor is tells.
                let Some(shown) = field::box_shown(surface, pane) else {
                    return;
                };
                if shown.framing != before.framing || shown.rows != (before.top, before.bottom) || text() != seen.text {
                    return;
                }
                let (start, end, to) = (shown.start, shown.end, shown.cursor);
                let gesture = if *up { Gesture::Up } else { Gesture::Down };
                let (inside, edge) = match up {
                    true => (seen.at.0 > start, (start, before.top)),
                    false => (seen.at.0 < end, (end, before.bottom)),
                };
                let place = if inside { Place::Inside } else { Place::Edge };
                if to == seen.at {
                    self.learn(gesture, place, Effect::Edge(EdgeEffect::Stay));
                } else if inside && to == edge {
                    self.learn(gesture, place, Effect::Edge(EdgeEffect::RowEdge));
                }
            }
            (Seen::Clear(gesture), Some(_)) => {
                let emptied = effective_cursor(surface, pane)
                    .and_then(|cursor| self.detect(surface, pane, cursor))
                    .is_some_and(|field| {
                        field.framed()
                            && field.top == field.bottom
                            && (field.placeholder || field.row_text_end(surface, field.top) <= field.left)
                    });
                if emptied {
                    self.learn(*gesture, Place::Text, Effect::ClearBox);
                }
            }
            (Seen::Word { key, forward }, _) => {
                // Moved within its row, over text that did not change: the rules that land
                // there. A key that moved nothing, or changed the text, is not a word jump
                // as far as this frame tells.
                let Some(to) = cursor.filter(|to| to.1 == seen.at.1 && to.0 != seen.at.0 && text() == seen.text)
                else {
                    // A key only presumed to jump, and nothing moved: not presumed again
                    // (until it is seen to move).
                    if self.bound[*key].is_none() && cursor == Some(seen.at) {
                        self.bound[*key] = Some(false);
                    }
                    return;
                };
                let (left, right) = seen.span;
                let row: Vec<&str> =
                    (left..right.max(seen.at.0).max(to.0)).map(|x| field::cell_at(surface, x, to.1).unwrap_or(" ")).collect();
                let length = row.iter().rposition(|symbol| !symbol.trim().is_empty()).map_or(0, |last| last + 1);
                let (from, to) = (usize::from(seen.at.0.saturating_sub(left)), usize::from(to.0.saturating_sub(left)));
                let row = &row[..length.max(from).max(to)];
                // As forward rules: a jump back says nothing about where one forward lands.
                let fit = match forward {
                    true => model::word_rules_landing(row, from, to, true),
                    false => (0..4)
                        .filter(|class| model::word_rules_landing(row, from, to, false) >> class & 1 != 0)
                        .fold(0, |fit, class| fit | 0b11 << (2 * class)),
                };
                if fit == 0 {
                    // No way of telling words apart puts it there: not a key to predict.
                    self.bound[*key] = Some(false);
                    return;
                }
                self.bound[*key] = Some(true);
                let known = if self.words == 0 { u8::MAX } else { self.words };
                // What contradicts everything seen so far is believed over it.
                self.words = if known & fit == 0 { fit } else { known & fit };
                self.fitted = Some(seen.seq);
            }
            (Seen::Line { home, ctrl }, _) => {
                // In the same box, text unchanged: the start (or end) of the cursor's row, or
                // of its line. Only where the two differ: on a row that runs on.
                let Some(shown) = field::box_shown(surface, pane).filter(|_| text() == seen.text) else {
                    return;
                };
                let field = effective_cursor(surface, pane)
                    .and_then(|cursor| field::detect(surface, pane, cursor, &self.wrap, &self.look));
                let Some(field) = field.filter(|field| (field.top..=field.bottom).contains(&seen.at.1)) else {
                    return;
                };
                let row_end = |row: u16| field.row_text_end(surface, row);
                let ends = |(first, last): (u16, u16)| match home {
                    true => (field.row_left(first), first),
                    false => (row_end(last), last),
                };
                let y = seen.at.1;
                let line = field.line_rows(y, row_end, |row| field.first_word(surface, row)).map(ends);
                let row = ends((y, y));
                let whole = match line {
                    Some(line) if line != row && shown.cursor == line => Some(true),
                    Some(line) if line != row && shown.cursor == row => Some(false),
                    _ => None,
                };
                if let Some(whole) = whole {
                    self.learn(line_gesture(*home, *ctrl), Place::Text, Effect::Line(whole));
                }
            }
            (Seen::Cut(gesture), _) => {
                // The row before and after, cell for cell (a wide character is not taken
                // apart: such a row teaches nothing).
                let cells = |text: &str| text.chars().collect::<Vec<char>>();
                let (mut before, after) = (cells(&seen.text), cells(&text()));
                let Some(to) = cursor.filter(|to| to.1 == seen.at.1) else {
                    return;
                };
                let (left, _) = seen.span;
                let (at, to) = (usize::from(seen.at.0.saturating_sub(left)), usize::from(to.0.saturating_sub(left)));
                if before.iter().any(|c| unicode_width::UnicodeWidthChar::width(*c) != Some(1)) {
                    return;
                }
                // (Blanks typed at the end of the line do not show: the cursor is past them.)
                before.resize(before.len().max(at), ' ');
                // What is left when the cells `from..until` go, with the cursor at `from`.
                let cut = |from: usize, until: usize| {
                    let mut left: Vec<char> = before[..from].to_vec();
                    left.extend(&before[until.min(before.len())..]);
                    while left.last().is_some_and(|c| c.is_whitespace()) {
                        left.pop();
                    }
                    from < until && until <= before.len() && left == after && to == from
                };
                let effect = match gesture {
                    Gesture::Delete => cut(at, at + 1).then_some(Cut::Char),
                    Gesture::CtrlK => cut(at, before.len()).then_some(Cut::ToEnd),
                    Gesture::CtrlU => cut(0, at).then_some(Cut::ToStart),
                    Gesture::CtrlW | Gesture::AltBackspace => {
                        let row: Vec<String> = before.iter().map(char::to_string).collect();
                        let row: Vec<&str> = row.iter().map(String::as_str).collect();
                        let fit = (0..model::word_rules(false))
                            .filter(|class| cut(model::word_target(&row, at, false, *class), at))
                            .fold(0, |fit, class| fit | 1 << class);
                        // Narrowed by each one seen; one that fits none of what is left is
                        // believed over it.
                        let known = match self.effect(*gesture, Place::Text) {
                            Some(Effect::Cut(Cut::Word { classes })) if classes & fit != 0 => classes,
                            _ => u8::MAX,
                        };
                        (fit != 0).then_some(Cut::Word { classes: known & fit })
                    }
                    _ => None,
                };
                if let Some(effect) = effect {
                    self.learn(*gesture, Place::Text, Effect::Cut(effect));
                }
            }
            (Seen::Probe { first, style, symbol }, _) => {
                if cursor != Some((seen.at.0 + 1, seen.at.1)) {
                    return;
                }
                let moved = field::cell_data(surface, first + 1, seen.at.1)
                    .is_some_and(|cell| cell.symbol == *symbol && (cell.fg, cell.modifier) == *style);
                self.look.learn(*style, !moved);
                // And the key itself shows what typed text is drawn in.
                let key = field::cell_data(surface, seen.at.0, seen.at.1).map(|cell| (cell.fg, cell.modifier));
                self.look.typed = key.filter(|typed| typed != style || moved).or(self.look.typed);
            }
            _ => {}
        }
    }

    /// A prediction built on `ops` (each with its event) was wrong: what those keys were
    /// taken to do is seen anew. Nothing else is forgotten.
    pub fn failed<'a>(&mut self, ops: impl Iterator<Item = (u64, &'a PredictedOp)>) {
        for (seq, op) in ops {
            match op {
                // (Unless the frame that proved it wrong was also the one the rules were
                // just fitted to.)
                PredictedOp::Word { .. } if self.fitted != Some(seq) => self.words = u8::MAX,
                PredictedOp::Up => self.effects.retain(|((gesture, _), _)| *gesture != Gesture::Up),
                PredictedOp::Down => self.effects.retain(|((gesture, _), _)| *gesture != Gesture::Down),
                PredictedOp::Clear => self.effects.retain(|(_, effect)| *effect != Effect::ClearBox),
                PredictedOp::Home(ctrl) | PredictedOp::End(ctrl) => {
                    let key = line_gesture(matches!(op, PredictedOp::Home(_)), *ctrl);
                    self.effects.retain(|((gesture, _), _)| *gesture != key);
                }
                PredictedOp::Cut(cut) => self.effects.retain(|(_, effect)| {
                    !matches!(effect, Effect::Cut(known) if std::mem::discriminant(known) == std::mem::discriminant(cut))
                }),
                _ => {}
            }
        }
    }
}

/// The text of `row` between `span`'s columns, without the blanks at its end.
pub(super) fn span_text(surface: &PaneSurfaceFrame, (left, right): (u16, u16), row: u16) -> String {
    let text: String = (left..right).filter_map(|x| field::cell_at(surface, x, row)).collect();
    text.trim_end().to_owned()
}

/// The key that goes to a line's start or end: Home, End, Ctrl-A, Ctrl-E.
pub(super) fn line_gesture(home: bool, ctrl: bool) -> Gesture {
    match (home, ctrl) {
        (true, false) => Gesture::Home,
        (false, false) => Gesture::End,
        (true, true) => Gesture::CtrlA,
        (false, true) => Gesture::CtrlE,
    }
}
