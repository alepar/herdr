//! Predictive local echo core: the `x-mosh.echo-ack.v1` payload and the per-pane prediction
//! state machine. Pure: no I/O, time and SRTT are inputs; the only environment read is
//! `PredictMode::get` (and `trace.rs`, the opt-in recorder the outage facade drives). Mounted as a `#[path]` child of `outage.rs` (no upstream line).
//!
//! Owns: `EchoAck` and the echo kind/capability strings; the prediction mode and its single
//! read point; the (endpoint, connection generation) keying of prediction state.
//! Does not own: link transport, painting onto the frame, or the server-side ack emission.

use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crossterm::event::KeyModifiers;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::client::endpoint::ClientEndpointId;
use crate::protocol::{
    ClientKeyCode, ClientKeyKind, ClientPaneInputEvent, PaneSurfaceFrame, PaneSurfacePane,
    SurfaceRect,
};

/// Input-field geometry and the effective cursor.
#[path = "predict/field.rs"]
mod field;
/// Judging checkpoints against acked frames; the reveal-credit rule.
#[path = "predict/judge.rs"]
mod judge;
/// The edit buffer, checkpoints and epochs.
#[path = "predict/model.rs"]
mod model;

#[path = "predict/trace.rs"]
pub(crate) mod trace;

#[path = "predict/hint.rs"]
mod hint;
/// What a pane's program was seen to do: one profile, one queue of observations.
#[path = "predict/profile.rs"]
mod profile;

use field::{effective_cursor, CursorSource, FramingKind, InputField};
use judge::Verdict;
pub(crate) use model::Style as CellStyle;
use profile::{Gesture, Observation, Place, Profile, Seen};
use model::{EditBuffer, EpochTracker, LastKey, PredictedOp, Refusal, WithdrawalBreaker};

pub(crate) const ECHO_ACK_KIND: &str = "x-mosh.echo-ack.v1";
pub(crate) const ECHO_SUBSCRIBE_KIND: &str = "x-mosh.echo-subscribe.v1";
pub(crate) const ECHO_CAPABILITY: &str = "x-mosh-echo-v1";

const MODE_ENV: &str = "HERDR_MOSH_PREDICT";
const ADAPTIVE_THRESHOLD: Duration = Duration::from_millis(60);
const UNDERLINE_THRESHOLD: Duration = Duration::from_millis(160);
const MIN_ACK_TIMEOUT: Duration = Duration::from_secs(1);
/// Each no-ack timeout doubles the endpoint's timeout floor, up to this.
const MAX_ACK_TIMEOUT: Duration = Duration::from_secs(8);
/// A pane whose input has gone unanswered while the link stayed silent this long refuses
/// typing: an outage, and what is typed into it would arrive unseen when the link resumes.
const REFUSE_AFTER: Duration = Duration::from_secs(2);
/// Typing is refused no sooner than this after it began to show as unconfirmed (the no-ack
/// timeout): on a slow link, whose timeout reaches `REFUSE_AFTER`, the underline still comes
/// first.
const REFUSE_MARGIN: Duration = Duration::from_secs(1);
/// Prompts a pane remembers as echoing, and the least cells one must have: `"$ "`, `"> "` and
/// the like are too common to tell a shell from a program reading a secret behind one.
const MAX_PROMPTS: usize = 8;
/// The frame of an ack shows the acked key and nothing sent after it only if the next key
/// left well after it: an ack trails its key (the server's echo delay, 50 ms), and a key
/// sent within that time may be in the frame too. Twice that delay.
const EXACT_GAP: Duration = Duration::from_millis(100);
/// Two Esc presses this close together are one gesture (where a program empties its input
/// box on it).
const ESC_PAIR: Duration = Duration::from_millis(500);
const MIN_PROMPT_CELLS: u16 = 8;

/// The server's report that it applied `input_seq` events for `pane_id` and rendered
/// `surface_revision` after them.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct EchoAck {
    pub pane_id: String,
    pub input_seq: u64,
    pub surface_revision: u64,
}

impl EchoAck {
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn decode(data: &str) -> Option<EchoAck> {
        serde_json::from_str(data).ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PredictMode {
    Off,
    On,
    Adaptive,
}

impl PredictMode {
    fn parse(value: Option<&str>) -> PredictMode {
        match value {
            Some("on") => PredictMode::On,
            Some("adaptive") => PredictMode::Adaptive,
            _ => PredictMode::Off,
        }
    }

    /// `HERDR_MOSH_PREDICT` (`off` default | `on` | `adaptive`), read once per process.
    pub fn get() -> PredictMode {
        static MODE: OnceLock<PredictMode> = OnceLock::new();
        *MODE.get_or_init(|| PredictMode::parse(std::env::var(MODE_ENV).ok().as_deref()))
    }

    /// Whether a prediction may be created at this smoothed RTT.
    fn allows(self, srtt: Option<Duration>) -> bool {
        match self {
            PredictMode::Off => false,
            PredictMode::On => srtt.is_some(),
            PredictMode::Adaptive => srtt.is_some_and(|srtt| srtt > ADAPTIVE_THRESHOLD),
        }
    }
}

/// Held keys repeat their transition at most this many times; more breaks the epoch.
const MAX_REPEAT: u16 = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
enum InputClass {
    /// Text the pane will echo at its cursor.
    Printable(String),
    /// Unmodified Backspace, repeated `n` times.
    Backspace(u16),
    /// Unmodified Left arrow, repeated `n` times.
    Left(u16),
    /// Unmodified Right arrow, repeated `n` times.
    Right(u16),
    /// Unmodified Up or Down arrow, repeated `n` times: a row up or down inside an input
    /// box; history anywhere else.
    Up(u16),
    Down(u16),
    /// A word left or right: `key` 0 Alt-B/F, 1 Alt-arrows, 2 Ctrl-arrows (programs take
    /// some of them and not others).
    Word { forward: bool, key: usize, count: u16 },
    /// Ctrl-C (`key` 0) or the second Esc of a pair (1): empties an input box that holds
    /// text, in programs seen to do that. A signal in a shell.
    Clear { key: usize },
    /// Esc alone.
    Escape,
    /// A key that removes text around the cursor in programs seen to take it so: Delete,
    /// Ctrl-K, Ctrl-U, Ctrl-W, Alt-Backspace.
    Cut(Gesture),
    /// To the start of the line's text: Home, or (`true`) Ctrl-A.
    Home(bool),
    /// To the end of the line's text: End, or (`true`) Ctrl-E.
    End(bool),
    /// A line break: Ctrl-J, Shift-Enter, Alt-Enter. An edit in an input box; on a shell
    /// line the same as Enter.
    Newline,
    /// Moves the cursor or changes echo semantics in a way we do not model.
    EpochBreak,
    /// Bulk input (paste): drop every outstanding prediction.
    ClearPane,
    /// Does not affect echo (key releases, modifier-only keys, mouse).
    Ignore,
}

fn classify(event: &ClientPaneInputEvent) -> InputClass {
    match event {
        ClientPaneInputEvent::Key {
            code,
            modifiers,
            kind,
            repeat_count,
            generated_text,
            ..
        } => {
            if *kind == ClientKeyKind::Release || *code == ClientKeyCode::Null {
                return InputClass::Ignore;
            }
            let unmodified = KeyModifiers::from_bits_truncate(*modifiers).is_empty();
            let count = *repeat_count;
            if unmodified && (1..=MAX_REPEAT).contains(&count) {
                // Word-wise variants (Ctrl/Alt) follow agent-specific rules: never modeled.
                match code {
                    ClientKeyCode::Backspace => return InputClass::Backspace(count),
                    ClientKeyCode::Left => return InputClass::Left(count),
                    ClientKeyCode::Up => return InputClass::Up(count),
                    ClientKeyCode::Down => return InputClass::Down(count),
                    ClientKeyCode::Right => return InputClass::Right(count),
                    _ => {}
                }
            }
            // The line editor's own cursor keys (readline, and the agents' boxes follow it).
            let held = KeyModifiers::from_bits_truncate(*modifiers);
            let control = held == KeyModifiers::CONTROL;
            let alt = held == KeyModifiers::ALT || held == KeyModifiers::META;
            let alt_shift = held == KeyModifiers::ALT | KeyModifiers::SHIFT || held == KeyModifiers::META | KeyModifiers::SHIFT;
            match code {
                ClientKeyCode::Home if unmodified && count == 1 => return InputClass::Home(false),
                ClientKeyCode::End if unmodified && count == 1 => return InputClass::End(false),
                ClientKeyCode::Char('a') if control && count == 1 => return InputClass::Home(true),
                ClientKeyCode::Char('e') if control && count == 1 => return InputClass::End(true),
                ClientKeyCode::Char('b') if control && count == 1 => return InputClass::Left(1),
                ClientKeyCode::Char('f') if control && count == 1 => return InputClass::Right(1),
                ClientKeyCode::Char('j') if control && count == 1 => return InputClass::Newline,
                ClientKeyCode::Char('c') if control && count == 1 => return InputClass::Clear { key: 0 },
                ClientKeyCode::Char('k') if control && count == 1 => return InputClass::Cut(Gesture::CtrlK),
                ClientKeyCode::Char('u') if control && count == 1 => return InputClass::Cut(Gesture::CtrlU),
                ClientKeyCode::Char('w') if control && count == 1 => return InputClass::Cut(Gesture::CtrlW),
                ClientKeyCode::Delete if unmodified && count == 1 => return InputClass::Cut(Gesture::Delete),
                ClientKeyCode::Backspace if alt && count == 1 => return InputClass::Cut(Gesture::AltBackspace),
                ClientKeyCode::Esc if unmodified && count == 1 => return InputClass::Escape,
                // Two Esc presses, joined into Alt+Esc by a terminal that keeps `ESC ESC`
                // whole (macOS).
                ClientKeyCode::Esc if alt && count == 1 => return InputClass::Clear { key: 1 },
                ClientKeyCode::Left | ClientKeyCode::Right if control && (1..=MAX_REPEAT).contains(&count) => {
                    return InputClass::Word { forward: *code == ClientKeyCode::Right, key: 2, count }
                }
                // Alt (or Meta, as `CSI 1;9D` has it) with an arrow, or with B or F in
                // either case: Caps Lock and Shift change nothing about it.
                ClientKeyCode::Left | ClientKeyCode::Right if alt && (1..=MAX_REPEAT).contains(&count) => {
                    return InputClass::Word { forward: *code == ClientKeyCode::Right, key: 1, count }
                }
                ClientKeyCode::Char('b' | 'B' | 'f' | 'F') if (alt || alt_shift) && (1..=MAX_REPEAT).contains(&count) => {
                    let forward = matches!(code, ClientKeyCode::Char('f' | 'F'));
                    return InputClass::Word { forward, key: 0, count };
                }
                ClientKeyCode::Enter
                    if count == 1
                        && matches!(
                            KeyModifiers::from_bits_truncate(*modifiers),
                            KeyModifiers::SHIFT | KeyModifiers::ALT
                        ) =>
                {
                    return InputClass::Newline
                }
                _ => {}
            }
            let mut mods = KeyModifiers::from_bits_truncate(*modifiers);
            mods.remove(KeyModifiers::SHIFT);
            if !mods.is_empty() || count > 1 {
                return InputClass::EpochBreak;
            }
            let text = match (generated_text.as_deref(), code) {
                (Some(text), _) if !text.is_empty() => text.to_owned(),
                (_, ClientKeyCode::Char(c)) => c.to_string(),
                _ => return InputClass::EpochBreak,
            };
            printable_or_break(text)
        }
        ClientPaneInputEvent::TextCommit(text) => printable_or_break(text.clone()),
        ClientPaneInputEvent::Paste(_) => InputClass::ClearPane,
        ClientPaneInputEvent::Mouse { .. } => InputClass::Ignore,
    }
}

/// Where the text of an unframed line that fills more than one row starts and ends, `row`
/// being one of its rows: rows filled to the pane's last column run on into the next, and
/// the first one starts at the end of a prompt. `None` for a line on one row, or one whose
/// start or end the frame does not show plainly.
fn line_extent(surface: &PaneSurfaceFrame, rect: SurfaceRect, row: u16) -> Option<((u16, u16), (u16, u16))> {
    let right = rect.x.saturating_add(rect.width);
    let last_row = rect.y.saturating_add(rect.height.saturating_sub(1));
    let shown = |x: u16, y: u16| field::cell_at(surface, x, y).is_some_and(|symbol| !symbol.trim().is_empty());
    // A row runs on when its last cell is taken. The last cell may also be a blank that was
    // typed: then the one before it is taken, and the line is seen to go on below (the
    // cursor is there, or text is).
    let full = |y: u16| {
        shown(right - 1, y)
            || (right >= rect.x + 2 && shown(right - 2, y) && (y < row || (rect.x..right).any(|x| shown(x, y + 1))))
    };
    let mut first = row;
    while first > rect.y && full(first - 1) {
        first -= 1;
    }
    let mut last = row;
    while last < last_row && full(last) {
        last += 1;
    }
    let (left, hard) = field::prompt_left(surface, rect, first, right)?;
    let end = (rect.x..right).rev().find(|x| shown(*x, last));
    let end = end.map_or(rect.x, |x| x + 1);
    (hard && first != last && end < right).then_some(((left, first), (end, last)))
}

/// The keys of `events` as the trace may name them: code, modifiers and repeat count, so a
/// capture shows which forms a terminal sends. A plain character is only "Char", and text
/// only "Text": what is typed is never written out.
pub(crate) fn key_shapes(events: &[ClientPaneInputEvent]) -> serde_json::Value {
    let shape = |event: &ClientPaneInputEvent| match event {
        ClientPaneInputEvent::Key { kind, .. } if *kind == ClientKeyKind::Release => None,
        ClientPaneInputEvent::Key { code, modifiers, repeat_count, .. } => {
            let mut held = KeyModifiers::from_bits_truncate(*modifiers);
            held.remove(KeyModifiers::SHIFT);
            let code = match code {
                ClientKeyCode::Char(_) if held.is_empty() => "Char".to_owned(),
                other => format!("{other:?}"),
            };
            Some(serde_json::json!({ "code": code, "modifiers": modifiers, "repeat": repeat_count }))
        }
        ClientPaneInputEvent::TextCommit(_) => Some("Text".into()),
        ClientPaneInputEvent::Paste(_) => Some("Paste".into()),
        ClientPaneInputEvent::Mouse { .. } => None,
    };
    events.iter().filter_map(shape).collect()
}

/// What identifies an empty one-row box: its framing, its prompt and `hint` (the hint it
/// shows or, for one that shows none, "|" and the text under it).
fn box_signature(surface: &PaneSurfaceFrame, rect: SurfaceRect, field: &InputField, hint: &str) -> Option<String> {
    let from = SurfaceRect { x: field.inner_left, ..rect };
    let prompt = prompt_signature(surface, from, field.top, field.left, hint)?;
    Some(format!("{:?}:{prompt}", field.framing))
}

/// What identifies an empty line: the text of `row` from the pane's left edge up to `left`,
/// where typing starts (the prompt), and the `hint` shown after it. `None` when the two are
/// under `MIN_PROMPT_CELLS` wide together.
fn prompt_signature(
    surface: &PaneSurfaceFrame,
    rect: SurfaceRect,
    row: u16,
    left: u16,
    hint: &str,
) -> Option<String> {
    let prompt: Option<String> = (rect.x..left).map(|x| field::cell_at(surface, x, row)).collect();
    let prompt = prompt?;
    // Indentation does not make a prompt longer.
    let cells = prompt.trim_start().chars().count() + hint.chars().count();
    (cells >= usize::from(MIN_PROMPT_CELLS)).then(|| prompt + hint)
}

/// How many acked events' text is kept to tell what a frame shows.
const RECENT_TEXT: usize = 4;

/// What `ops` typed, when all they did was type (`""` for an event with no op); `None` for
/// anything else.
fn typed_text(ops: &[PredictedOp]) -> Option<String> {
    ops.iter()
        .map(|op| match op {
            PredictedOp::Insert(grapheme) => Some(grapheme.as_str()),
            _ => None,
        })
        .collect()
}

/// Whether `line` can end in the end of `typed`: as much of it as the line could hold, at
/// most its last six characters. A line that cannot rules that much typing out; that it can
/// proves little by itself, which is why only a single candidate counts as certain.
fn tail_matches(line: &str, typed: &str) -> bool {
    let available = line.chars().count();
    let all: Vec<char> = typed.chars().collect();
    let keep = all.len().min(6).min(available);
    let tail: String = all[all.len() - keep..].iter().collect();
    line.ends_with(&tail)
}

/// An unmodified, unrepeated Enter press.
fn is_enter(event: &ClientPaneInputEvent) -> bool {
    matches!(
        event,
        ClientPaneInputEvent::Key { code: ClientKeyCode::Enter, modifiers: 0, kind, repeat_count: 1, .. }
            if *kind != ClientKeyKind::Release
    )
}

fn printable_or_break(text: String) -> InputClass {
    if text.is_empty() || text.chars().any(char::is_control) {
        InputClass::EpochBreak
    } else {
        InputClass::Printable(text)
    }
}

/// An event sent to a pane: its seq and its ops (`None`: one the model cannot follow).
type SentEvent = (u64, Option<Vec<PredictedOp>>);


#[derive(Debug, Default)]
struct PaneState {
    sent: u64,
    ack: Option<(u64, u64)>,
    epochs: EpochTracker,
    inner_rect: Option<SurfaceRect>,
    /// The in-flight predictions; `None` when none are.
    buffer: Option<EditBuffer>,
    /// Where the current epoch's first prediction started; bounds Backspace and Left on a row
    /// without a recognizable prompt.
    epoch_origin: Option<(u16, u16)>,
    breaker: WithdrawalBreaker,
    /// The framing of the box the last buffer edited.
    framing: Option<FramingKind>,
    /// What the pane's program was seen to do, and the keys whose frames are awaited.
    profile: Profile,
    /// A blank was typed since the buffer's base frame: a row ending flush with the box edge
    /// may then have word-wrapped at that space, not split a word.
    space_typed: bool,
    /// Events sent and not acked yet, with their ops (`None`: an event the model cannot
    /// follow), oldest first.
    unacked: VecDeque<SentEvent>,
    /// The newest event acked, as `unacked` held it.
    last_acked: Option<SentEvent>,
    /// What the newest acked events typed, oldest first; emptied by one that typed no text.
    acked_text: VecDeque<String>,
    /// The application's editor hint and the surface revision it applies from.
    hint: Option<(u64, hint::EditorHint)>,
    /// Since when input sent to the pane has waited for an ack; `None` when none is expected
    /// or one just arrived.
    waiting_since: Option<Instant>,
    /// An Enter typed on a shell line, not echoed yet: its seq, when it was typed, and where
    /// the cursor is shown meanwhile. A guess that is never judged: the frame of its ack
    /// replaces it, wherever the cursor is then.
    entered: Option<(u64, Instant, (u16, u16))>,
    /// Shell prompts (the row's text up to where typing starts) at which a hidden epoch was
    /// revealed by a literal echo, oldest first: an epoch that starts at one starts visible.
    prompts: VecDeque<String>,
    /// The epoch shown on the strength of a remembered prompt, and that prompt, until the
    /// epoch's predictions are confirmed or withdrawn.
    trusted: Option<(u64, String)>,
    /// What the line looked like where the current epoch began, when that was an empty line
    /// at a prompt (`prompt_signature`): remembered once the epoch proves it echoes.
    origin_prompt: Option<String>,
    /// Why the last key tapped was not predicted, or not shown (a reason code for the trace),
    /// with the cursor's surroundings where none was found.
    miss: Option<(&'static str, Option<serde_json::Value>)>,
    /// The column a run of Up and Down keeps returning to in the program's editor, as far
    /// as the keys sent tell: `None` unknown (an Up or Down went unpredicted, or nothing
    /// was typed yet), `Some(None)` none (the last key typed or moved sideways).
    column: Option<Option<u16>>,
    /// The first of the Up and Down keys sent last, while nothing else was sent since.
    vertical: Option<u64>,
    /// The first of the keys that typed text sent last, while nothing else was sent since.
    typing_from: Option<u64>,
    /// How many rows the box had in the last frame, and the newest ack then.
    rows_seen: Option<(u16, u64)>,
    /// When the last events were sent.
    sent_at: VecDeque<(u64, Instant)>,
    /// The last Esc sent: its event, when, and whether it went to a box seen to hold text.
    esc_at: Option<(u64, Instant, bool)>,
    /// That Esc may be the first of a pair that clears the box: nothing is predicted after
    /// it, and the next key says which it was.
    esc_open: bool,
    /// How far right the text of the line being edited is known to reach (blanks typed at
    /// its end do not show in a frame); kept across buffers of one epoch.
    reach: Option<(u16, u16)>,
}

impl PaneState {
    /// How long the pane's input has waited with nothing heard from the link (`heard`: the
    /// last ack or new frame); `None` when no ack is expected.
    fn silence(&self, heard: Option<Instant>, now: Instant) -> Option<Duration> {
        let since = self.waiting_since?;
        Some(now.saturating_duration_since(heard.map_or(since, |heard| heard.max(since))))
    }

    /// Records event `seq` as sent.
    fn in_flight(&mut self, seq: u64, ops: Option<Vec<PredictedOp>>) {
        if self.unacked.len() >= model::MAX_CHECKPOINTS {
            self.unacked.pop_front();
        }
        self.unacked.push_back((seq, ops));
    }

    /// What event `seq` typed, when it was text.
    fn last_key(&self, seq: u64) -> Option<LastKey> {
        let (_, ops) = self
            .unacked
            .iter()
            .chain(self.last_acked.as_ref())
            .find(|(sent, _)| *sent == seq)?;
        LastKey::of(ops.as_deref()?)
    }

    /// Drops every prediction and starts a new epoch, hidden until one prediction in it is
    /// confirmed: a clear, like an epoch break, can precede a no-echo prompt. True when a
    /// visible prediction was dropped, so the frame painted with it needs recomposing.
    fn clear(&mut self) -> bool {
        let dropped_visible = self.visible() || self.entered.is_some();
        self.column = None;
        self.vertical = None;
        (self.esc_at, self.esc_open) = (None, false);
        self.profile.forget_pending();
        self.trusted = None;
        self.reach = None;
        self.entered = None;
        self.buffer = None;
        self.epochs.reset();
        self.epoch_origin = None;
        dropped_visible
    }

    /// Drops every prediction as wrong. A withdrawn visible prediction counts toward pausing
    /// the pane.
    fn wrong(&mut self, now: Instant) {
        self.forget_failed();
        let withdrawn = self.visible();
        // Shown because its prompt echoed before, and wrong: the prompt proves nothing (a
        // no-echo read behind the same text).
        // (Only that epoch's predictions: a later one, a password probe say, is not its.)
        let judged = self.judged_epoch();
        if let Some((_, prompt)) = self.trusted.take_if(|(epoch, _)| Some(*epoch) == judged) {
            self.prompts.retain(|known| *known != prompt);
        }
        self.clear();
        if withdrawn {
            self.breaker.record(now);
        }
    }

    /// The predictions the newest ack covers were wrong: what the keys behind them were
    /// taken to do in this pane is seen anew (and nothing else is forgotten).
    fn forget_failed(&mut self) {
        let acked = self.ack.map_or(0, |(seq, _)| seq);
        if let Some(buffer) = &self.buffer {
            let covered = buffer.checkpoints.iter().take_while(|checkpoint| checkpoint.seq <= acked);
            self.profile.failed(covered.map(|checkpoint| (checkpoint.seq, &checkpoint.op)));
        }
        self.column = None;
    }

    /// The epoch of the predictions in flight.
    fn judged_epoch(&self) -> Option<u64> {
        Some(self.buffer.as_ref()?.checkpoints.front()?.epoch)
    }

    fn remember(&mut self, prompt: String) {
        if self.prompts.contains(&prompt) {
            return;
        }
        if self.prompts.len() >= MAX_PROMPTS {
            self.prompts.pop_front();
        }
        self.prompts.push_back(prompt);
    }

    /// A hidden epoch that began at `origin` in `field` was just revealed by a literal echo:
    /// remembers the empty line or box it began at (`origin_prompt`: one prompt delimiter,
    /// long enough with its hint to be told from others).
    fn learn_prompt(&mut self, field: &InputField, origin: Option<(u16, u16)>) {
        if !field.hard_left || origin != Some((field.left, field.top)) {
            return;
        }
        if let Some(prompt) = self.origin_prompt.clone() {
            self.remember(prompt);
        }
    }

    /// A buffer is being built on an empty line or box with this `signature` (none when it
    /// is not one). Where the epoch begins there, the signature is kept for `learn_prompt`.
    /// Where the pane has echoed typing at it before, on a frame that shows every key sent
    /// applied (`acked`), the epoch starts visible instead of waiting for its first echo.
    fn start_epoch_at(&mut self, signature: Option<String>, epoch_begins: bool, acked: bool) {
        if epoch_begins {
            self.origin_prompt = signature.clone();
        }
        let epoch = self.epochs.current();
        if acked && self.epochs.is_hidden(epoch) {
            if let Some(prompt) = signature.filter(|prompt| self.prompts.contains(prompt)) {
                self.epochs.reveal(epoch);
                self.trusted = Some((epoch, prompt));
            }
        }
    }

    /// Where Enter, event `before + 1`, moves the cursor of a plain shell line: the pane's
    /// left edge on the next row, or on the same row when it is the pane's last (the screen
    /// scrolls). `None` wherever that is not known: a hidden epoch, an input box (Enter
    /// submits or breaks the line), a full-screen application, a row without a prompt, a
    /// cursor the frame does not show yet.
    fn enter_cursor(
        &self,
        surface: &PaneSurfaceFrame,
        surface_pane: &PaneSurfacePane,
        before: u64,
        now: Instant,
    ) -> Option<(u16, u16)> {
        if surface_pane.alternate_screen_active
            || self.entered.is_some()
            || self.breaker.suppressed(now)
            || self.epochs.is_hidden(self.epochs.current())
        {
            return None;
        }
        let rect = surface_pane.inner_rect;
        let (col, row) = match &self.buffer {
            Some(buffer) => buffer.cursor().filter(|_| !buffer.field.framed())?,
            None => {
                let settled = match self.ack {
                    Some((seq, revision)) => seq >= before && surface.surface_revision >= revision,
                    None => before == 0,
                };
                let cursor = effective_cursor(surface, surface_pane)
                    .filter(|cursor| settled && cursor.source == CursorSource::Hardware)?;
                if self.profile.detect(surface, surface_pane, cursor).is_some() {
                    return None;
                }
                cursor.at()
            }
        };
        field::prompt_left(surface, rect, row, col)?;
        let last_row = rect.y.saturating_add(rect.height.saturating_sub(1));
        Some((rect.x, row.saturating_add(1).min(last_row)))
    }

    /// The pane's shape changed: drop every prediction and give the pane a fresh start.
    fn reshape(&mut self) -> bool {
        self.breaker.reset();
        self.profile.reset();
        self.framing = None;
        self.clear()
    }

    /// An event the model does not follow went to the pane: in-flight predictions stay, but
    /// none is added until they settle and the cursor is known again.
    fn stop(&mut self) {
        if let Some(buffer) = self.buffer.as_mut() {
            buffer.stop();
        }
    }

    /// Starts a new hidden epoch; predictions in flight stay painted, their cursor with them
    /// (`EditBuffer::shown_cursor`), but none is added until they settle and the cursor is
    /// known again.
    fn break_epoch(&mut self) {
        self.epochs.break_epoch();
        self.epoch_origin = None;
        self.reach = None;
        if let Some(buffer) = self.buffer.as_mut() {
            buffer.stop();
        }
    }

    /// Whether `surface` shows event `key` applied and nothing sent after it: the frame of
    /// its ack, with no key behind it, or none close enough to be in that frame too.
    fn shows_just(&self, key: u64, surface: &PaneSurfaceFrame) -> bool {
        let this = self.sent_at.iter().find(|(sent, _)| *sent == key).map(|(_, at)| *at);
        let next = self.sent_at.iter().find(|(sent, _)| *sent > key).map(|(_, at)| *at);
        self.ack.is_some_and(|(seq, revision)| {
            let alone = next.is_none() && surface.surface_revision >= revision;
            let apart = next.zip(this).is_some_and(|(next, this)| next.duration_since(this) >= EXACT_GAP);
            self.key_at(seq) == key && (alone || (apart && surface.surface_revision == revision))
        })
    }

    /// The newest key sent at or before event `seq`: `seq` itself, unless it was a release.
    fn key_at(&self, seq: u64) -> u64 {
        let keys = self.sent_at.iter().rev().map(|(sent, _)| *sent);
        { keys }.find(|sent| *sent <= seq).unwrap_or(seq)
    }

    /// Where the next key acts, when that is known: the buffer's cursor, or the frame's once
    /// every key sent before (`sent` of them) shows in it.
    fn cursor_now(&self, shown: Option<(&PaneSurfaceFrame, &PaneSurfacePane)>, sent: u64) -> Option<(u16, u16)> {
        if let Some(buffer) = &self.buffer {
            return buffer.cursor();
        }
        let (surface, surface_pane) = shown?;
        let current = sent == 0
            || self
                .ack
                .is_some_and(|(seq, revision)| {
                    self.key_at(seq) == self.key_at(sent) && surface.surface_revision >= revision
                });
        effective_cursor(surface, surface_pane).filter(|_| current).map(|cursor| cursor.at())
    }

    /// The span of row `at.1` that holds the line being edited: a box's row, or a shell line
    /// from the end of its prompt. `None` where the frame shows neither.
    fn line_span(&self, shown: Option<(&PaneSurfaceFrame, &PaneSurfacePane)>, at: (u16, u16)) -> Option<(u16, u16)> {
        if let Some(buffer) = &self.buffer {
            return Some((buffer.field.row_left(at.1), buffer.field.wrap_right));
        }
        let (surface, surface_pane) = shown?;
        let cursor = effective_cursor(surface, surface_pane)?;
        if let Some(field) = self.profile.detect(surface, surface_pane, cursor) {
            return Some((field.row_left(at.1), field.wrap_right));
        }
        let rect = surface_pane.inner_rect;
        let (left, hard) = field::prompt_left(surface, rect, at.1, at.0)?;
        (hard && cursor.source == CursorSource::Hardware).then_some((left, rect.x.saturating_add(rect.width)))
    }

    /// Whether the pane shows a line of text being edited (as far as its last frame tells).
    fn on_a_line(&self, shown: Option<(&PaneSurfaceFrame, &PaneSurfacePane)>) -> bool {
        self.buffer.is_some()
            || shown.is_some_and(|(surface, surface_pane)| {
                effective_cursor(surface, surface_pane)
                    .is_some_and(|cursor| self.line_span(shown, cursor.at()).is_some())
            })
    }

    /// The input box being typed into, when it is one: the buffer's, else the one the frame
    /// shows around the cursor.
    fn in_box(&self, shown: Option<(&PaneSurfaceFrame, &PaneSurfacePane)>) -> Option<InputField> {
        if let Some(buffer) = &self.buffer {
            return buffer.field.framed().then_some(buffer.field);
        }
        let (surface, surface_pane) = shown?;
        let cursor = effective_cursor(surface, surface_pane)?;
        self.profile.detect(surface, surface_pane, cursor)
    }

    /// Whether any in-flight prediction belongs to a visible epoch.
    fn visible(&self) -> bool {
        self.buffer.as_ref().is_some_and(|buffer| {
            !buffer.provisional
                && buffer
                    .checkpoints
                    .iter()
                    .any(|checkpoint| !self.epochs.is_hidden(checkpoint.epoch))
        })
    }

    /// The events sent after the one acked, up to `through`, oldest first: `None` unless
    /// every one is known.
    fn pending(&self, acked: u64, through: u64) -> Option<Vec<&SentEvent>> {
        let events: Vec<_> = self
            .unacked
            .iter()
            .filter(|(seq, _)| *seq > acked && *seq <= through)
            .collect();
        (u64::try_from(events.len()).ok()? == through - acked).then_some(events)
    }

    /// How many of `pending` (events sent after the acked one) the frame already shows, and
    /// whether that is certain. The frame of an ack shows every event through it, and often
    /// some sent after: the server renders what it has when it renders. Typed text tells:
    /// the frame shows as many more as make the text left of the cursor end in what the
    /// last acked events and those typed. Certain when exactly one count does and every
    /// pending key typed text; keys that type nothing leave no trace, and for those the
    /// frame of the ack itself (`exact`) is taken to show none of them, a newer frame not.
    /// What is built on an uncertain count stays unpainted until a frame confirms it.
    fn shown_of(
        &self,
        pending: &[&SentEvent],
        surface: &PaneSurfaceFrame,
        rect: SurfaceRect,
        (col, row): (u16, u16),
        exact: bool,
    ) -> (usize, bool) {
        let left: String = (rect.x..col)
            .filter_map(|x| field::cell_at(surface, x, row))
            .collect();
        let any_typed = pending
            .iter()
            .any(|(_, ops)| ops.as_deref().and_then(typed_text).is_some_and(|text| !text.is_empty()));
        // Counts the line can end in: with what was typed before the pending keys first;
        // where that is not on the line at all (it wrapped away), with the pending keys alone.
        let candidates = |history: String| {
            let mut typed = history;
            let mut matches = Vec::new();
            if tail_matches(&left, &typed) {
                matches.push(0);
            }
            let mut all_typed = true;
            for (count, (_, ops)) in pending.iter().enumerate() {
                let Some(text) = ops.as_deref().and_then(typed_text).filter(|text| !text.is_empty()) else {
                    all_typed = false;
                    break;
                };
                typed.push_str(&text);
                if tail_matches(&left, &typed) {
                    matches.push(count + 1);
                }
            }
            (matches, all_typed)
        };
        let (mut matches, mut all_typed) = candidates(self.acked_text.iter().map(String::as_str).collect());
        if matches.is_empty() {
            (matches, all_typed) = candidates(String::new());
            // With nothing known of the line before the pending keys, "none of them shows"
            // always fits: alone, it tells nothing (a row that just wrapped is empty left of
            // the cursor whatever was typed).
            all_typed &= matches != [0];
        }
        match matches.as_slice() {
            [shown] => (*shown, all_typed || exact),
            [.., shown] => (*shown, false),
            // Typed keys in flight and no telling how many show: not even on the ack's frame.
            [] => (0, exact && !any_typed),
        }
    }
}

#[derive(Debug)]
struct EndpointState {
    generation: u64,
    srtt: Option<Duration>,
    echo: bool,
    /// A no-ack timeout fired and no ack has arrived since: create no predictions.
    stalled: bool,
    /// Lower bound of the no-ack timeout; doubles on each timeout.
    timeout_floor: Duration,
    /// An ack arrived since the last tap or paint (acks carry no time of their own).
    acked: bool,
    /// When the link was last heard from: an ack, or a frame with a new revision.
    heard: Option<Instant>,
    /// The revision of the last surface seen.
    revision: Option<u64>,
    /// When a new frame first arrived with a prediction's ack overdue: the link is up, so
    /// the ack is missing, not delayed by an outage.
    overdue_since: Option<Instant>,
    /// The last paint marked a pane as refusing input.
    refusing: bool,
    panes: HashMap<String, PaneState>,
}

impl EndpointState {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            srtt: None,
            echo: false,
            stalled: false,
            timeout_floor: MIN_ACK_TIMEOUT,
            acked: false,
            heard: None,
            revision: None,
            overdue_since: None,
            refusing: false,
            panes: HashMap::new(),
        }
    }

    fn timeout(&self) -> Duration {
        self.srtt
            .map_or(self.timeout_floor, |srtt| (srtt * 4).max(self.timeout_floor))
    }

    /// The silence after which a pane refuses typing: `REFUSE_AFTER`, but always
    /// `REFUSE_MARGIN` past the no-ack timeout, where predictions begin to show unconfirmed.
    fn refuse_after(&self) -> Duration {
        REFUSE_AFTER.max(self.timeout() + REFUSE_MARGIN)
    }

    /// Stamps an ack that arrived since the last call as heard at `now`.
    fn stamp_ack(&mut self, now: Instant) {
        if std::mem::take(&mut self.acked) {
            self.heard = Some(now);
        }
    }
}

/// One predicted cell, relative to the pane surface origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaintCell {
    pub x: u16,
    pub y: u16,
    pub symbol: String,
    pub underline: bool,
    /// Colors and modifiers to draw with; `None` keeps the frame cell's own.
    pub style: Option<CellStyle>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PaintOutput {
    pub cells: Vec<PaintCell>,
    pub cursor: Option<(u16, u16)>,
    /// What judging this paint decided, for the trace.
    pub judgments: Vec<Judgment>,
    /// The focused pane refuses typing (an outage): where its cursor is, to mark it.
    pub refused: Option<(u16, u16)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Judgment {
    Confirmed,
    Wrong,
    Timeout,
}

#[derive(Debug)]
pub(crate) struct Predictor {
    mode: PredictMode,
    endpoints: HashMap<ClientEndpointId, EndpointState>,
}

impl Predictor {
    pub fn new(mode: PredictMode) -> Predictor {
        Predictor {
            mode,
            endpoints: HashMap::new(),
        }
    }

    /// State for `generation`; a newer generation replaces the old state (counts reset only
    /// then), a stale one yields `None`.
    fn state(
        &mut self,
        endpoint: &ClientEndpointId,
        generation: u64,
    ) -> Option<&mut EndpointState> {
        let state = self
            .endpoints
            .entry(endpoint.clone())
            .or_insert_with(|| EndpointState::new(generation));
        if generation > state.generation {
            *state = EndpointState::new(generation);
        }
        (generation == state.generation).then_some(state)
    }

    pub fn on_link(
        &mut self,
        endpoint: &ClientEndpointId,
        generation: u64,
        srtt_ms: Option<u64>,
        echo: bool,
    ) {
        let Some(state) = self.state(endpoint, generation) else {
            return;
        };
        state.srtt = srtt_ms.map(Duration::from_millis);
        state.echo = echo;
        if !echo {
            for pane in state.panes.values_mut() {
                pane.clear();
            }
        }
    }

    pub fn on_echo_ack(&mut self, endpoint: &ClientEndpointId, generation: u64, ack: EchoAck) {
        let Some(state) = self.state(endpoint, generation) else {
            return;
        };
        // Any ack proves the server acks this connection: a stall was lateness, not absence.
        state.stalled = false;
        state.acked = true;
        state.overdue_since = None;
        let pane = state.panes.entry(ack.pane_id).or_default();
        pane.waiting_since = None;
        if pane.ack.is_none_or(|(seq, _)| ack.input_seq >= seq) {
            pane.ack = Some((ack.input_seq, ack.surface_revision));
        }
        while pane
            .unacked
            .front()
            .is_some_and(|(seq, _)| *seq <= ack.input_seq)
        {
            pane.last_acked = pane.unacked.pop_front();
            match pane.last_acked.as_ref().and_then(|(_, ops)| typed_text(ops.as_deref()?)) {
                Some(text) if text.is_empty() => {}
                Some(text) => {
                    if pane.acked_text.len() >= RECENT_TEXT {
                        pane.acked_text.pop_front();
                    }
                    pane.acked_text.push_back(text);
                }
                None => pane.acked_text.clear(),
            }
        }
    }

    /// The server's `x-mosh.editor-hint.v1`: the pane's current editor hint (OSC 7502), or
    /// none. A hint that does not parse counts as none.
    pub fn on_editor_hint(
        &mut self,
        endpoint: &ClientEndpointId,
        generation: u64,
        pane_id: &str,
        surface_revision: u64,
        raw: Option<&str>,
    ) {
        let Some(state) = self.state(endpoint, generation) else {
            return;
        };
        let pane = state.panes.entry(pane_id.to_owned()).or_default();
        pane.hint = raw
            .and_then(hint::parse)
            .map(|hint| (surface_revision, hint));
    }

    /// Drops from `events` what a pane in an outage refuses: typing (key presses, committed
    /// text, pastes) once its input has gone unanswered for `EndpointState::refuse_after`
    /// with the link silent. Call before `tap`, which must not see what was dropped (it was never sent).
    /// Key releases and mouse events pass. True when something was dropped.
    ///
    /// Only where acks are expected (prediction on, an echoing server) and one is
    /// outstanding: a pane nothing was typed into never refuses.
    pub fn refuse(
        &self,
        endpoint: &ClientEndpointId,
        generation: u64,
        pane_id: &str,
        events: &mut Vec<ClientPaneInputEvent>,
        now: Instant,
    ) -> bool {
        let refuses = self.mode != PredictMode::Off
            && self
                .endpoints
                .get(endpoint)
                .filter(|state| state.generation == generation && state.echo && !state.acked)
                .and_then(|state| {
                    let silence = state.panes.get(pane_id)?.silence(state.heard, now)?;
                    Some(silence > state.refuse_after())
                })
                .unwrap_or(false);
        if !refuses {
            return false;
        }
        let before = events.len();
        events.retain(|event| match event {
            ClientPaneInputEvent::Key { kind, .. } => *kind == ClientKeyKind::Release,
            ClientPaneInputEvent::TextCommit(_) | ClientPaneInputEvent::Paste(_) => false,
            ClientPaneInputEvent::Mouse { .. } => true,
        });
        events.len() != before
    }

    /// Counts every event (`sent += events.len()`) and creates predictions for printable
    /// ones when allowed. Returns true when the frame needs recomposing: a prediction (visible
    /// or hidden) was added, or a visible one was dropped.
    pub fn tap(
        &mut self,
        endpoint: &ClientEndpointId,
        generation: u64,
        pane_id: &str,
        events: &[ClientPaneInputEvent],
        surface: Option<&PaneSurfaceFrame>,
        now: Instant,
    ) -> bool {
        let mode = self.mode;
        let Some(state) = self.state(endpoint, generation) else {
            return false;
        };
        state.stamp_ack(now);
        if let Some(surface) = surface {
            state.revision.get_or_insert(surface.surface_revision);
        }
        let may_predict = state.echo && !state.stalled && mode.allows(state.srtt);
        let gate = if mode == PredictMode::Off {
            "off"
        } else if !state.echo {
            "server_does_not_ack"
        } else if state.stalled {
            "stalled_after_timeout"
        } else if !may_predict {
            "link_too_fast_or_unknown"
        } else {
            "no_surface"
        };
        let pane = state.panes.entry(pane_id.to_owned()).or_default();
        pane.miss = None;
        if !events.is_empty() {
            pane.waiting_since.get_or_insert(now);
        }
        let surface_pane = surface.and_then(|surface| {
            surface
                .panes
                .iter()
                .find(|candidate| candidate.pane_id == pane_id)
                .map(|candidate| (surface, candidate))
        });
        let mut recompose = false;
        if let Some((_, surface_pane)) = surface_pane {
            if pane
                .inner_rect
                .is_some_and(|known| known != surface_pane.inner_rect)
            {
                recompose |= pane.reshape();
            }
        }
        for event in events {
            let before = pane.sent;
            pane.sent += 1;
            let mut class = classify(event);
            // (A release is an event of its own, acked like any other, that does nothing:
            // it is not a key sent after the one before.)
            if class != InputClass::Ignore {
                if pane.sent_at.len() >= model::MAX_CHECKPOINTS {
                    pane.sent_at.pop_front();
                }
                pane.sent_at.push_back((pane.sent, now));
            }
            // How far the text reaches is known only while every key is followed: one that
            // is not may have cut it short (a cleared box, a cut to the line's end).
            let known_reach = if class == InputClass::Ignore { None } else { pane.reach.take() };
            let newline = class == InputClass::Newline;
            let vertical = matches!(class, InputClass::Up(_) | InputClass::Down(_));
            let in_box = (newline || vertical).then(|| pane.in_box(surface_pane)).flatten();
            if newline && in_box.is_none() {
                // Not an edit there: the shell runs the line.
                class = InputClass::EpochBreak;
            }
            if vertical && !(in_box.is_some() && may_predict) {
                // History in a shell; and where the move cannot be followed, the key may
                // take the cursor anywhere.
                class = InputClass::EpochBreak;
            }
            // One Esc may have been the first of a pair: this key says which it was. Anything
            // but the second Esc, and the epoch breaks as for any key that may change what
            // typing does (vi's normal mode, a split Alt sequence).
            let second_esc = class == InputClass::Escape
                && pane.esc_at.is_some_and(|(seq, at, _)| {
                    seq == pane.key_at(before) && now.duration_since(at) <= ESC_PAIR
                });
            if std::mem::take(&mut pane.esc_open) && !second_esc && class != InputClass::Ignore {
                pane.break_epoch();
                pane.column = None;
            }
            let at = pane.cursor_now(surface_pane, before);
            let (mut trial, mut calm) = (false, false);
            let prev = pane.key_at(before);
            let watched = |seen: Seen, field: Option<InputField>, at: (u16, u16), span: (u16, u16)| {
                surface_pane.map(|(surface, _)| Observation {
                    seq: before + 1,
                    seen,
                    field,
                    at,
                    span,
                    text: profile::span_text(surface, span, at.1),
                    prev,
                    known: true,
                })
            };
            // Sent behind keys still in flight: where from is seen in the frame of the key
            // before it.
            let unseen = |seen: Seen| Observation {
                seq: before + 1,
                seen,
                field: None,
                at: (0, 0),
                span: (0, 0),
                text: String::new(),
                prev,
                known: false,
            };
            if let InputClass::Word { forward, key, .. } = class {
                // What the key does here is seen in the frame after it, when it is sent
                // from a known cursor.
                let span = at.and_then(|at| pane.line_span(surface_pane, at));
                let seen = at.zip(span).and_then(|(at, span)| watched(Seen::Word { key, forward }, None, at, span));
                pane.profile.watch(seen.unwrap_or_else(|| unseen(Seen::Word { key, forward })));
                // A key not seen either way yet, where another was seen to jump, is taken
                // for one on trial: predicted unpainted, and shown once a frame agrees. Not
                // behind painted text, which the trial would hide with it.
                let (rules, presumed) = pane.profile.word_rules(key, forward);
                calm = pane.buffer.as_ref().is_none_or(EditBuffer::cursor_only);
                trial = presumed && rules != 0 && calm;
                if rules == 0 || !may_predict || (presumed && !calm) {
                    // Not seen to jump yet. On a line of text it is a key the model does
                    // not follow, and no more; anywhere else, a key like any other.
                    if may_predict && pane.on_a_line(surface_pane) {
                        pane.in_flight(before + 1, None);
                        pane.stop();
                        pane.column = None;
                        pane.vertical = None;
                        pane.miss = Some(("unmodeled", None));
                        continue;
                    }
                    class = InputClass::EpochBreak;
                }
            }
            if let InputClass::Home(ctrl) | InputClass::End(ctrl) = class {
                // In a box of several rows: the row's own end, or the whole text's, as the
                // frame after it shows.
                let home = matches!(class, InputClass::Home(_));
                if pane.in_box(surface_pane).is_some_and(|field| field.framed() && field.top != field.bottom) {
                    let span = at.and_then(|at| pane.line_span(surface_pane, at));
                    let seen = at.zip(span).and_then(|(at, span)| watched(Seen::Line { home, ctrl }, None, at, span));
                    pane.profile.watch(seen.unwrap_or_else(|| unseen(Seen::Line { home, ctrl })));
                }
            }
            if let InputClass::Cut(gesture) = class {
                // On a one-row line, from a known cursor: the frame after it shows what went.
                let span = at.and_then(|at| pane.line_span(surface_pane, at));
                let seen = at.zip(span).and_then(|(at, span)| watched(Seen::Cut(gesture), None, at, span));
                pane.profile.watch(seen.unwrap_or_else(|| unseen(Seen::Cut(gesture))));
                if pane.profile.effect(gesture, Place::Text).is_none() || !may_predict {
                    class = InputClass::EpochBreak;
                }
            }
            if matches!(class, InputClass::Escape | InputClass::Clear { .. }) {
                // In a box that holds text, as the frame shows it with nothing in flight:
                // what the key does there is seen in the frame after it.
                let field = pane.in_box(surface_pane).filter(InputField::framed);
                let holds = field.zip(surface_pane).zip(at).filter(|((field, (surface, _)), _)| {
                    pane.buffer.is_none()
                        && !field.placeholder
                        && (field.top != field.bottom || field.row_text_end(surface, field.top) > field.left)
                });
                let held = holds.is_some();
                let learned = [Gesture::CtrlC, Gesture::EscPair].map(|gesture| pane.profile.effect(gesture, Place::Text).is_some());
                if class == InputClass::Escape {
                    if second_esc {
                        class = InputClass::Clear { key: 1 };
                    } else {
                        pane.esc_at = Some((before + 1, now, held));
                        if learned[1] && may_predict && field.is_some_and(|field| !field.placeholder) {
                            // Perhaps the first of a pair seen to clear this box: sent as a
                            // key that changes nothing, with nothing predicted after it
                            // until the next key says which it was.
                            pane.in_flight(before + 1, Some(Vec::new()));
                            pane.esc_open = true;
                            continue;
                        }
                        class = InputClass::EpochBreak;
                    }
                }
                if let InputClass::Clear { key } = class {
                    let gesture = if key == 0 { Gesture::CtrlC } else { Gesture::EscPair };
                    // (A pair counts when its first Esc went to a box with text.)
                    let first = pane.esc_at.take().filter(|_| second_esc);
                    let from = match first {
                        Some((_, _, held)) => field.zip(at.or(Some((0, 0)))).filter(|_| held),
                        None => field.zip(at).filter(|_| held),
                    };
                    if let Some(seen) = from.and_then(|(field, at)| {
                        watched(Seen::Clear(gesture), Some(field), at, (field.row_left(at.1), field.wrap_right))
                    }) {
                        pane.profile.watch(seen);
                    }
                    if !(learned[key] && may_predict && field.is_some()) {
                        class = InputClass::EpochBreak;
                    }
                }
            }
            if let (Some(field), true) = (in_box, vertical) {
                // From the first or the last row of a box that holds text: the frame after
                // it shows what the key does there. Only a single press tells.
                let up = class == InputClass::Up(1);
                let single = matches!(class, InputClass::Up(1) | InputClass::Down(1));
                let edge = at.filter(|(_, row)| {
                    single && !field.placeholder && *row == if up { field.top } else { field.bottom }
                });
                if let Some(seen) = edge.and_then(|at| {
                    watched(Seen::Edge { up }, Some(field), at, (field.row_left(at.1), field.wrap_right))
                }) {
                    pane.profile.watch(seen);
                }
            }
            if vertical {
                pane.vertical.get_or_insert(before + 1);
            } else if class != InputClass::Ignore {
                pane.vertical = None;
            }
            match &class {
                InputClass::Printable(_) => _ = pane.typing_from.get_or_insert(before + 1),
                InputClass::Ignore => {}
                _ => pane.typing_from = None,
            }
            match class {
                // The editor may put the cursor on a column kept from a move not seen here.
                // Between the rows of one text that is all that is not known: the key is
                // not followed, and the frame after it shows the column (see `paint`).
                InputClass::Up(_) | InputClass::Down(_) if pane.column.is_none() => {
                    let up = matches!(class, InputClass::Up(_));
                    let between = in_box.filter(|field| field.multiline).zip(pane.cursor_now(surface_pane, before));
                    if between.is_some_and(|(field, (_, row))| if up { row > field.top } else { row < field.bottom }) {
                        pane.in_flight(before + 1, None);
                        if let Some(buffer) = pane.buffer.as_mut() {
                            buffer.stop();
                        }
                        pane.miss = Some(("column_not_known", None));
                        continue;
                    }
                    class = InputClass::EpochBreak;
                }
                InputClass::Up(_) | InputClass::Down(_) | InputClass::Ignore => {}
                InputClass::EpochBreak => pane.column = None,
                _ => pane.column = Some(None),
            }
            if let Some(field) = in_box.filter(|_| newline) {
                // The frame after it shows what a break does in this box.
                if let Some(seen) = watched(Seen::Break, Some(field), at.unwrap_or((field.left, field.top)), (field.left, field.wrap_right)) {
                    pane.profile.watch(seen);
                }
            }
            let ops = match class {
                InputClass::Ignore => {
                    pane.in_flight(before + 1, Some(Vec::new()));
                    continue;
                }
                InputClass::ClearPane => {
                    pane.miss = Some(("paste", None));
                    pane.in_flight(before + 1, None);
                    recompose |= pane.clear();
                    continue;
                }
                InputClass::EpochBreak => {
                    pane.in_flight(before + 1, None);
                    let entered = surface_pane
                        .filter(|_| may_predict && (newline || is_enter(event)))
                        .and_then(|(surface, shown)| pane.enter_cursor(surface, shown, before, now));
                    pane.break_epoch();
                    pane.miss = Some(("unmodeled", None));
                    if let (Some(cursor), Some((_, shown))) = (entered, surface_pane) {
                        pane.miss = None;
                        pane.inner_rect = Some(shown.inner_rect);
                        pane.entered = Some((before + 1, now, cursor));
                        recompose = true;
                    }
                    continue;
                }
                InputClass::Printable(text) => {
                    pane.space_typed |= text.chars().any(char::is_whitespace);
                    text.graphemes(true)
                    .map(|grapheme| PredictedOp::Insert(grapheme.to_owned()))
                    .collect()
                },
                InputClass::Backspace(count) => vec![PredictedOp::Backspace; usize::from(count)],
                InputClass::Left(count) => vec![PredictedOp::Left; usize::from(count)],
                InputClass::Right(count) => vec![PredictedOp::Right; usize::from(count)],
                InputClass::Newline => vec![PredictedOp::Newline],
                InputClass::Up(count) => vec![PredictedOp::Up; usize::from(count)],
                InputClass::Down(count) => vec![PredictedOp::Down; usize::from(count)],
                InputClass::Home(ctrl) => vec![PredictedOp::Home(ctrl)],
                InputClass::Clear { .. } => vec![PredictedOp::Clear],
                // (Turned into a pair's second press, a no-op or an unknown key above.)
                InputClass::Escape => continue,
                InputClass::Word { forward, key, count } => {
                    let rules = pane.profile.word_rules(key, forward).0;
                    vec![PredictedOp::Word { forward, rules, guess: calm }; usize::from(count)]
                }
                InputClass::Cut(gesture) => match pane.profile.effect(gesture, Place::Text) {
                    Some(profile::Effect::Cut(cut)) => vec![PredictedOp::Cut(cut)],
                    _ => Vec::new(),
                },
                InputClass::End(ctrl) => vec![PredictedOp::End(ctrl)],
            };
            pane.in_flight(before + 1, Some(ops.clone()));
            match surface_pane.filter(|_| may_predict) {
                Some((surface, surface_pane)) => {
                    pane.reach = known_reach;
                    recompose |= predict_ops(pane, surface, surface_pane, ops, before, now);
                    if let Some(buffer) = pane.buffer.as_mut().filter(|buffer| trial && !buffer.provisional) {
                        buffer.provisional = true;
                        pane.miss.get_or_insert(("awaiting_confirmation", None));
                    }
                    // (A key seen to do nothing at the box's edge leaves the column as it was.)
                    let stayed = pane.miss.as_ref().is_some_and(|(reason, _)| *reason == "nothing_to_change");
                    if vertical && !stayed {
                        let followed = pane.miss.as_ref().is_none_or(|(reason, _)| {
                            matches!(*reason, "hidden_epoch" | "awaiting_confirmation")
                        });
                        pane.column = pane.buffer.as_ref().filter(|_| followed).map(EditBuffer::goal);
                    }
                    let followed = pane.miss.as_ref().is_none_or(|(reason, _)| {
                        matches!(*reason, "hidden_epoch" | "awaiting_confirmation" | "nothing_to_change")
                    });
                    // (Of a one-row field only: a box's rows move as it grows and shrinks.)
                    pane.reach = pane
                        .buffer
                        .as_ref()
                        .filter(|buffer| followed && buffer.field.top == buffer.field.bottom)
                        .map(EditBuffer::reach);
                }
                // Unpredicted, the key still edits: what is in flight no longer ends at the
                // buffer's cursor.
                None => {
                    pane.miss = Some((gate, None));
                    pane.stop();
                }
            }
        }
        recompose
    }

    /// Judges predictions against `surface` (the only place judging happens), applies the
    /// no-ack timeout to predictions no ack covers, and returns the cells and cursor to paint.
    ///
    /// An ack overdue while the link is silent is an outage: predictions stay, underlined as
    /// unconfirmed, typing goes on being predicted, and after `refuse_after` the pane refuses
    /// typing (`refuse`) and `refused` marks its cursor. The first ack or frame ends it.
    ///
    /// An ack still overdue a timeout after a new frame showed the link up is a timeout: it
    /// clears every pane (the next epoch is hidden, as after any clear), doubles the timeout
    /// floor and stalls the endpoint: no new predictions until an ack arrives. A server that
    /// stops acking therefore stays unpredicted, while a late ack re-arms prediction with a
    /// longer timeout.
    pub fn paint(
        &mut self,
        endpoint: &ClientEndpointId,
        generation: u64,
        surface: &PaneSurfaceFrame,
        now: Instant,
    ) -> PaintOutput {
        let mode = self.mode;
        let Some(state) = self.state(endpoint, generation) else {
            return PaintOutput::default();
        };
        state.stamp_ack(now);
        let new_frame = state.revision.replace(surface.surface_revision)
            != Some(surface.surface_revision);
        if new_frame {
            state.heard = Some(now);
        }
        let underline = state.srtt.is_some_and(|srtt| srtt > UNDERLINE_THRESHOLD);
        let timeout = state.timeout();
        let refuse_after = state.refuse_after();
        let may_refuse = mode != PredictMode::Off && state.echo;
        let (heard, overdue_since) = (state.heard, state.overdue_since);
        let mut overdue = false;
        let mut timed_out = false;
        let mut output = PaintOutput::default();
        let mut cursor_focused = false;
        for (pane_id, pane) in &mut state.panes {
            let Some(surface_pane) = surface.panes.iter().find(|p| &p.pane_id == pane_id) else {
                // No ack is expected for a pane that is not shown.
                pane.waiting_since = None;
                if pane.buffer.is_some() || pane.entered.is_some() {
                    pane.clear();
                }
                continue;
            };
            if pane.sent > pane.ack.map_or(0, |(seq, _)| seq) {
                pane.waiting_since.get_or_insert(now);
            } else {
                pane.waiting_since = None;
            }
            pane.profile.wrap.glance(surface, surface_pane);
            // A box one row taller than in the frame before, with nothing but text typed
            // since a frame that already showed every other key: it wrapped.
            let rows = field::box_shown(surface, surface_pane).map(|shown| shown.rows.1 - shown.rows.0 + 1);
            let acked = pane.ack.map_or(0, |(seq, _)| seq);
            if let Some((rows, (before, as_of))) = rows.zip(pane.rows_seen) {
                if rows == before + 1 && pane.typing_from.is_some_and(|from| as_of + 1 >= from) {
                    pane.profile.wrap.soft_wrap(surface, surface_pane);
                }
            }
            pane.rows_seen = rows.map(|rows| (rows, acked));
            // Every watched key the ack has reached: what its frame shows it did.
            if let Some(acked) = pane.ack {
                let mut profile = std::mem::take(&mut pane.profile);
                let acked = (pane.key_at(acked.0), acked.1);
                profile.observe(acked, surface, surface_pane, |key| pane.shows_just(key, surface));
                pane.profile = profile;
            }
            // An Up or Down that was not followed here, now shown with nothing after it (or
            // only more of them in flight, which keep the same column): a cursor short of
            // its row's end is on the column the editor keeps.
            let shows_vertical = pane.ack.zip(pane.vertical).is_some_and(|((seq, _), run)| {
                seq >= run && pane.shows_just(pane.key_at(seq), surface)
            });
            if pane.column.is_none() && shows_vertical && pane.buffer.is_none() {
                let shown = Some((surface, surface_pane));
                let cursor = effective_cursor(surface, surface_pane).map(|cursor| cursor.at());
                if let Some((field, (x, y))) = pane.in_box(shown).zip(cursor) {
                    if field.framed() && field.multiline && x < field.row_text_end(surface, y) {
                        pane.column = Some(Some(x));
                    }
                }
            }
            let silence = pane.silence(heard, now);
            // The link is silent past the ack timeout: what is painted may never have arrived.
            let unconfirmed = silence.is_some_and(|silence| silence > timeout);
            // A predicted Enter lasts until the frame of its ack, or a frame that shows the
            // link up with that ack overdue: the real cursor is then the better guess.
            if let Some((seq, typed_at, _)) = pane.entered {
                let echoed = pane.ack.is_some_and(|(acked, revision)| {
                    acked >= seq && surface.surface_revision >= revision
                });
                let overdue = new_frame && now.saturating_duration_since(typed_at) > timeout;
                if echoed || overdue || pane.inner_rect.is_some_and(|rect| rect != surface_pane.inner_rect) {
                    pane.entered = None;
                }
            }
            let entered = pane.entered.map(|(_, _, cursor)| cursor);
            if entered.is_some() && (!cursor_focused || surface_pane.focused) {
                cursor_focused = surface_pane.focused;
                output.cursor = entered;
            }
            if may_refuse
                && surface_pane.focused
                && silence.is_some_and(|silence| silence > refuse_after)
            {
                let predicted = pane
                    .buffer
                    .as_ref()
                    .filter(|_| pane.visible())
                    .and_then(EditBuffer::shown_cursor);
                let rect = surface_pane.inner_rect;
                let right = rect.x.saturating_add(rect.width.saturating_sub(1));
                output.refused = entered
                    .or(predicted)
                    .or_else(|| effective_cursor(surface, surface_pane).map(|cursor| cursor.at()))
                    .map(|(x, y)| (x.min(right), y));
            }
            if pane.buffer.is_none() {
                continue;
            }
            if pane.inner_rect != Some(surface_pane.inner_rect) {
                pane.reshape();
                continue;
            }
            let origin = pane.epoch_origin;
            let base_field = pane.buffer.as_ref().map(|buffer| buffer.base_field);
            let judged = pane.judged_epoch();
            // Where typed characters are expected, to copy their style once a frame shows them.
            let typed: Vec<((u16, u16), String)> = pane
                .buffer
                .iter()
                .flat_map(|buffer| &buffer.checkpoints)
                .filter_map(|checkpoint| match &checkpoint.op {
                    PredictedOp::Insert(grapheme) => Some((checkpoint.credit_cell?, grapheme.clone())),
                    _ => None,
                })
                .collect();
            let hidden = judged.filter(|epoch| pane.epochs.is_hidden(*epoch));
            let verdict = judge::judge(
                &mut pane.buffer,
                &mut pane.epochs,
                pane.ack,
                origin,
                surface,
                surface_pane,
            );
            if let (Some(epoch), Some(field)) = (hidden, base_field.as_ref()) {
                if !pane.epochs.is_hidden(epoch) {
                    pane.learn_prompt(field, origin);
                }
            }
            // And an epoch that was shown from its start (a session's first) proves its
            // prompt the same way: by typed text the frame shows literally.
            if let (Verdict::Confirmed { echoed: true, .. }, None, Some(field)) = (&verdict, hidden, base_field.as_ref()) {
                pane.learn_prompt(field, origin);
                // The frame shows this very box echoing: with the same framing, prompt and
                // text under it, it is known when it stands empty and shows no hint too (as
                // it does after a submit, where the session's first box showed a hint).
                let one_row = field.framed() && field.hard_left && field.top == field.bottom;
                let bare = field::footer_text(surface, field)
                    .filter(|_| one_row)
                    .and_then(|footer| box_signature(surface, surface_pane.inner_rect, field, &format!("|{footer}")));
                if let Some(prompt) = bare {
                    pane.remember(prompt);
                }
            }
            if verdict != Verdict::Pending {
                // An acked frame where the box grew a row shows how this box wraps.
                pane.profile.wrap.observe(
                    base_field.as_ref(),
                    pane.space_typed,
                    surface,
                    surface_pane,
                );
            }
            match verdict {
                Verdict::Pending => {
                    // A buffer stopped at a box's wrap edge, and a frame with the cursor on
                    // another row: the text reflowed. What was painted at the old edge goes
                    // at once, not when the ack comes.
                    let reflowed = pane.buffer.as_ref().is_some_and(|buffer| {
                        buffer.at_edge
                            && surface.surface_revision > buffer.base_revision
                            && buffer.checkpoints.back().is_some_and(|last| {
                                effective_cursor(surface, surface_pane)
                                    .is_some_and(|cursor| cursor.y != last.cursor_after.1)
                            })
                    });
                    if reflowed {
                        pane.reach = None;
                        pane.buffer = None;
                        continue;
                    }
                    if pane
                        .buffer
                        .as_ref()
                        .is_some_and(|buffer| judge::out_of_band(buffer, surface, surface_pane))
                    {
                        if pane.buffer.as_ref().is_some_and(|buffer| buffer.provisional) {
                            pane.reach = None;
                            pane.buffer = None;
                            continue;
                        }
                        pane.wrong(now);
                        output.judgments.push(Judgment::Wrong);
                        continue;
                    }
                }
                Verdict::Confirmed { through, .. } => {
                    // A frame matching later keys than its ack proves them rendered: the next
                    // key may start from this surface's cursor without waiting for their acks.
                    if pane.ack.is_some_and(|(seq, _)| through > seq) {
                        pane.ack = Some((through, surface.surface_revision));
                    }
                    output.judgments.push(Judgment::Confirmed);
                    let shown = typed.iter().rev().find_map(|((x, y), grapheme)| {
                        field::cell_data(surface, *x, *y).filter(|cell| cell.symbol == *grapheme)
                    });
                    if let Some(cell) = shown {
                        pane.profile.look.typed = Some((cell.fg, cell.modifier));
                    }
                    // The remembered prompt held for this epoch: nothing later can undo that.
                    pane.trusted.take_if(|(epoch, _)| Some(*epoch) == judged);
                }
                // The epoch stays as it was: the frame shows the typed text, reflowed.
                Verdict::Reflowed => continue,
                Verdict::Wrong if pane.buffer.as_ref().is_some_and(|buffer| buffer.provisional) => {
                    // The guess it was built on did not hold. Nothing of it was painted.
                    pane.reach = None;
                    pane.buffer = None;
                    pane.column = None;
                    continue;
                }
                // The buffer stopped at a key it could not model, and that key (or one after
                // it) is not acked yet: this frame may show it already, moving what was
                // predicted. Not known to be wrong; withdrawn, and the frame takes over.
                Verdict::Wrong
                    if pane.ack.is_some_and(|(seq, _)| seq < pane.sent)
                        && pane.buffer.as_ref().is_some_and(|buffer| {
                            buffer.cursor().is_none()
                                && buffer.checkpoints.back().is_some_and(|last| last.seq < pane.sent)
                        }) =>
                {
                    pane.reach = None;
                    pane.buffer = None;
                    pane.column = None;
                    continue;
                }
                Verdict::Wrong => {
                    output.judgments.push(Judgment::Wrong);
                    if pane.buffer.as_ref().is_some_and(EditBuffer::cursor_only) {
                        // Only the cursor was guessed, and it is elsewhere: the frame's own
                        // takes over. No text was withdrawn, so the epoch stays as it was
                        // and the pane is not counted as one prediction does not fit.
                        // What was taken for known about the editor's moves may be what failed.
                        pane.forget_failed();
                        pane.buffer = None;
                        pane.reach = None;
                    } else {
                        pane.wrong(now);
                    }
                    continue;
                }
            }
            let visible = pane.visible();
            let Some(buffer) = pane.buffer.as_ref() else {
                continue;
            };
            // Only predictions no ack covers can time out; a covered one waits for the surface
            // to reach the ack's revision, where `judge` settles it.
            let ack_seq = pane.ack.map(|(seq, _)| seq);
            if buffer.checkpoints.iter().any(|checkpoint| {
                ack_seq.is_none_or(|acked| checkpoint.seq > acked)
                    && now.saturating_duration_since(checkpoint.created_at) > timeout
            }) {
                overdue = true;
                // The link has been up for a whole timeout since, and still no ack.
                if overdue_since.is_some_and(|at| now.saturating_duration_since(at) > timeout) {
                    pane.clear();
                    timed_out = true;
                    continue;
                }
            }
            if !visible {
                continue;
            }
            output
                .cells
                .extend(buffer.painted().into_iter().map(|cell| PaintCell {
                    x: cell.x,
                    y: cell.y,
                    symbol: cell.symbol.to_owned(),
                    underline: (underline || unconfirmed) && cell.typed,
                    style: cell.style,
                }));
            // A cursor the server has drawn somewhere since the base frame (a frame partway
            // through the keys in flight) is painted over: only the predicted one shows.
            if buffer.source != CursorSource::Hardware {
                let drawn = surface.frame.cursor.as_ref().map(|cursor| (cursor.x, cursor.y));
                let stale = drawn
                    .filter(|at| Some(*at) != buffer.shown_cursor())
                    .and_then(|(x, y)| buffer.unpainted(x, y));
                if let Some(cell) = stale {
                    output.cells.push(PaintCell {
                        x: cell.x,
                        y: cell.y,
                        symbol: cell.symbol.to_owned(),
                        underline: false,
                        style: cell.style,
                    });
                }
            }
            // A software cursor is painted as a cell; the hidden hardware one stays put.
            if buffer.source == CursorSource::Hardware
                && (!cursor_focused || surface_pane.focused)
            {
                cursor_focused = surface_pane.focused;
                let right = surface_pane
                    .inner_rect
                    .x
                    .saturating_add(surface_pane.inner_rect.width.saturating_sub(1));
                output.cursor =
                    entered.or_else(|| buffer.shown_cursor().map(|(x, y)| (x.min(right), y)));
            }
        }
        state.refusing = output.refused.is_some();
        if !overdue {
            state.overdue_since = None;
        } else if new_frame {
            state.overdue_since.get_or_insert(now);
        }
        if timed_out {
            state.overdue_since = None;
            state.stalled = true;
            state.timeout_floor = (state.timeout_floor * 2).min(MAX_ACK_TIMEOUT);
            for pane in state.panes.values_mut() {
                pane.clear();
            }
            return PaintOutput {
                judgments: vec![Judgment::Timeout],
                refused: output.refused,
                ..PaintOutput::default()
            };
        }
        output
    }

    /// Why the last `tap` for `pane_id` left its last key unpredicted or unshown: a reason
    /// code, and for a missing cursor the styles (never the text) of the cells around it.
    /// `None` when the key was predicted and shown.
    pub fn tap_miss(
        &self,
        endpoint: &ClientEndpointId,
        pane_id: &str,
    ) -> Option<(&'static str, Option<&serde_json::Value>)> {
        let (reason, dump) = self.endpoints.get(endpoint)?.panes.get(pane_id)?.miss.as_ref()?;
        Some((reason, dump.as_ref()))
    }

    /// Whether anything painted depends on the next paint: a prediction, or a refusal mark.
    pub fn any_prediction(&self, endpoint: &ClientEndpointId) -> bool {
        self.endpoints.get(endpoint).is_some_and(|state| {
            state.refusing
                || state
                    .panes
                    .values()
                    .any(|pane| pane.buffer.is_some() || pane.entered.is_some())
        })
    }
}

/// Applies `ops` (one key's transitions) as checkpoints at the pane's predicted cursor.
/// `before` is the pane's sent count before this event; the event's own seq is `before + 1`.
/// Stops at the first op that cannot be modeled, breaking the epoch when the op leaves what the
/// model can follow. True when a checkpoint that changes the paint was added.
fn predict_ops(
    pane: &mut PaneState,
    surface: &PaneSurfaceFrame,
    surface_pane: &PaneSurfacePane,
    ops: Vec<PredictedOp>,
    before: u64,
    now: Instant,
) -> bool {
    let rect = surface_pane.inner_rect;
    pane.inner_rect = Some(rect);
    pane.miss = None;
    if pane.breaker.suppressed(now) {
        pane.miss = Some(("paused_after_withdrawals", None));
        pane.stop();
        return false;
    }
    if pane.buffer.is_none() {
        // Nothing outstanding: trust the real cursor once every earlier event is acked and
        // rendered. While some are in flight, the frame of the last ack shows exactly the
        // events through it: the rest are replayed onto it, when each is modelable.
        let in_flight = match pane.ack {
            Some((seq, revision)) if seq >= before => {
                (surface.surface_revision >= revision).then(Vec::new)
            }
            Some((seq, revision)) if surface.surface_revision >= revision => {
                pane.pending(seq, before).map(|pending| pending.into_iter().cloned().collect())
            }
            Some(_) => None,
            None => (before == 0).then(Vec::new),
        };
        let Some(in_flight): Option<Vec<SentEvent>> = in_flight else {
            pane.miss = Some(("unsettled", None));
            return false;
        };
        let Some(cursor) = effective_cursor(surface, surface_pane) else {
            pane.miss = Some(("no_cursor", Some(field::diagnose(surface, surface_pane))));
            return false;
        };
        let (col, row) = cursor.at();
        // Of the events still in flight, those the frame does not show yet are replayed
        // onto it: each must be one the model follows.
        let pending: Vec<_> = in_flight.iter().collect();
        let exact = pane.ack.is_some_and(|(_, revision)| surface.surface_revision == revision);
        let (shown, by_text) = pane.shown_of(&pending, surface, rect, (col, row), false);
        // Keys that type nothing leave no trace in a frame: how many of them it shows is
        // known only on the frame of the ack itself, and only when the next key left well
        // after the acked one (else that key may be in the frame too).
        let sent = |seq: u64| pane.sent_at.iter().find(|(sent, _)| *sent == seq).map(|(_, at)| *at);
        let close = in_flight.iter().find(|(seq, _)| sent(*seq).is_some()).is_some_and(|(seq, _)| {
            sent(*seq)
                .zip(sent(pane.key_at(*seq - 1)))
                .is_none_or(|(next, acked)| next.duration_since(acked) < EXACT_GAP)
        });
        let certain = by_text || (!close && pane.shown_of(&pending, surface, rect, (col, row), exact).1);
        let provisional = !in_flight.is_empty() && !certain;
        // And no later frame can tell either: each shows some state, not which key made it,
        // and one that is a key ahead agrees with a guess that is a key behind. Where typed
        // text is in flight too, a frame that shows it does tell.
        let typed_in_flight = in_flight
            .iter()
            .any(|(_, ops)| ops.as_deref().and_then(typed_text).is_some_and(|text| !text.is_empty()));
        let unproven = provisional && !typed_in_flight;
        let replay: Option<Vec<(u64, Vec<PredictedOp>)>> = in_flight[shown..]
            .iter()
            .map(|(seq, ops)| ops.clone().map(|ops| (*seq, ops)))
            .collect();
        let Some(replay) = replay else {
            pane.miss = Some(("unsettled", None));
            return false;
        };
        let detected = pane.profile.detect(surface, surface_pane, cursor);
        // What was learned about the field's styles holds for one background: on another
        // (a theme change) it is learned again.
        let field_bg = detected.as_ref().map_or_else(
            || field::cell_data(surface, col, row).map(|cell| cell.bg),
            |field| field.fill_bg,
        );
        if pane.profile.look.field_bg != field_bg {
            pane.profile.look = field::Look { field_bg, ..field::Look::default() };
        }
        let framing = detected.map_or(FramingKind::Unframed, |field| field.framing);
        if pane.framing.is_some_and(|known| known != framing) {
            // The box appeared, vanished or changed (a dialog, the agent exited): what was
            // learned about it is void, and what is typed next proves itself before showing.
            pane.profile.reset();
            pane.profile.look.field_bg = field_bg;
            pane.breaker.reset();
            (pane.column, pane.vertical, pane.esc_at, pane.esc_open) = (None, None, None, false);
            pane.epochs.break_epoch();
            pane.epoch_origin = None;
        }
        pane.framing = Some(framing);
        // A settled frame shows where the box's text fits and how it wrapped.
        pane.profile.wrap.observe(None, false, surface, surface_pane);
        // A hint the surface has caught up with refines the detected box.
        let hint = pane
            .hint
            .filter(|(revision, _)| surface.surface_revision >= *revision)
            .map(|(_, hint)| hint);
        let framed = pane.profile.detect(surface, surface_pane, cursor)
            .map(|found| match &hint {
                Some(hint) => field::apply_hint(found, hint, cursor),
                None => found,
            });
        let epoch_begins = pane.epoch_origin.is_none();
        let origin = *pane.epoch_origin.get_or_insert((col, row));
        if epoch_begins {
            pane.origin_prompt = None;
        }
        // Whether the frame shows every key sent applied (the Enter that began this epoch
        // among them), with none replayed onto it.
        let acked = replay.is_empty() && pane.ack.is_some_and(|(seq, _)| seq >= before);
        let field = match framed {
            // On the last column of a full-width row the cursor may sit after the last
            // character (pending wrap) or on it: unknown until the next frame.
            Some(field)
                if col + 1 == field.wrap_right
                    && field.wrap_right == rect.x.saturating_add(rect.width)
                    && field::cell_at(surface, col, row).is_some_and(|s| !field::is_blank(s)) =>
            {
                pane.miss = Some(("cursor_on_last_column", None));
                return false;
            }
            Some(field) => {
                // An empty box, told from other fields by its framing, its prompt and the hint
                // it shows; one with no hint, by the text under it instead.
                let prompt_end = (col, row) == (field.left, field.top) && field.top == field.bottom;
                let hint_from = col + u16::from(cursor.source != CursorSource::Hardware);
                let signature = Some(())
                    .filter(|()| prompt_end)
                    .and_then(|()| field::hint_text(surface, hint_from, field.inner_right, row, &pane.profile.look))
                    .and_then(|hint| match (field.placeholder, hint.is_empty()) {
                        (true, false) => Some(hint),
                        (false, true) => Some(format!("|{}", field::footer_text(surface, &field)?)),
                        _ => None,
                    })
                    .and_then(|hint| box_signature(surface, rect, &field, &hint));
                pane.start_epoch_at(signature, epoch_begins, acked);
                field
            }
            // A software cursor is trusted only inside a box.
            None if cursor.source != CursorSource::Hardware => {
                pane.miss = Some(("no_cursor", Some(field::diagnose(surface, surface_pane))));
                return false;
            }
            None => {
                // Without a recognizable prompt, edits stay right of where this epoch began.
                // (A row below it in the same epoch is the line wrapped: its text starts at
                // the pane's edge.)
                let origin_x = match origin.1.cmp(&row) {
                    std::cmp::Ordering::Equal => origin.0,
                    std::cmp::Ordering::Less => rect.x,
                    std::cmp::Ordering::Greater => col,
                };
                // A later row of a line that wraps holds its text from the pane's edge.
                let line = line_extent(surface, rect, row);
                let origin_x = if line.is_some_and(|(start, _)| row > start.1) { rect.x } else { origin_x };
                let (left, hard_left) =
                    field::prompt_left(surface, rect, row, col).unwrap_or((origin_x, false));
                // The cursor at the end of the row's one prompt, the rest of the row blank or
                // a hint: an empty line.
                let right = rect.x.saturating_add(rect.width);
                let hint = Some(())
                    .filter(|()| hard_left && left == col)
                    .and_then(|()| field::hint_text(surface, col, right, row, &pane.profile.look));
                let signature = hint
                    .as_deref()
                    .and_then(|hint| prompt_signature(surface, rect, row, left, hint));
                pane.start_epoch_at(signature, epoch_begins, acked);
                let mut field = InputField::unframed(rect, row, left, hard_left);
                // A hint is replaced whole by the first key, as in a box.
                field.placeholder = hint.is_some_and(|hint| !hint.is_empty());
                field.line = line;
                field
            }
        };
        // Text after the cursor in one style never seen typed over: whether it gives way to
        // a key or moves along is not guessed. This key goes unpredicted, and its echo tells.
        let after_from = col + u16::from(cursor.source != CursorSource::Hardware);
        let before_style = field::style_before(surface, field.row_left(row), col, row);
        let after =
            field::after_cursor(surface, after_from, field.inner_right, row, before_style, &pane.profile.look);
        // (Keys that move the cursor away from it do not depend on it.)
        let edits = ops.iter().any(|op| {
            !matches!(
                op,
                PredictedOp::Left
                    | PredictedOp::Home(_)
                    | PredictedOp::Up
                    | PredictedOp::Down
                    | PredictedOp::Word { forward: false, .. }
            )
        });
        if let (field::After::Unknown { style, first }, true) = (after, edits) {
            pane.miss = Some(("unknown_text_after_cursor", None));
            let symbol = field::cell_at(surface, first, row).map(str::to_owned);
            // Only a key typed on the frame it shows on tells: its echo is looked at.
            if let ([PredictedOp::Insert(grapheme)], Some(symbol), true) = (ops.as_slice(), symbol, replay.is_empty()) {
                if grapheme.width() == 1 {
                    pane.profile.watch(Observation {
                        seq: before + 1,
                        seen: Seen::Probe { first, style, symbol },
                        field: None,
                        at: (col, row),
                        span: (col, col),
                        text: String::new(),
                        prev: before,
                        known: true,
                    });
                }
            }
            return false;
        }
        let last_key = pane.ack.and_then(|(seq, _)| pane.last_key(seq));
        let mut buffer =
            EditBuffer::new(surface, field, (col, row), cursor.source, last_key, &pane.profile.look);
        buffer.provisional = provisional;
        buffer.unproven = unproven;
        // (Not in a wrapped box: its rows move as it grows.)
        if let Some(reach) = pane.reach.filter(|_| field.top == field.bottom) {
            buffer.extend_reach(reach);
        }
        pane.space_typed = false;
        let epoch = pane.epochs.current();
        for (seq, ops) in replay {
            for op in ops {
                pane.space_typed |= matches!(&op, PredictedOp::Insert(g) if field::is_blank(g));
                let Some((col, row)) = buffer.cursor() else {
                    return false;
                };
                let credit = match &op {
                    PredictedOp::Insert(grapheme) => {
                        judge::can_earn_credit(surface, col, row, grapheme)
                    }
                    _ => false,
                };
                if buffer.push(op, seq, epoch, now, credit).is_err() {
                    pane.miss = Some(("keys_in_flight_not_modeled", None));
                    return false;
                }
            }
        }
        pane.buffer = Some(buffer);
    }
    let Some(buffer) = pane.buffer.as_mut() else {
        return false;
    };
    if let (None, Some(Some(goal))) = (buffer.goal(), pane.column) {
        buffer.keep_column(goal);
    }
    // A key not seen in this pane yet is tried only while nothing but the cursor is shown.
    buffer.trial = buffer.cursor_only();
    let epoch = pane.epochs.current();
    let mut added = false;
    let mut miss = None;
    for op in ops {
        let Some((col, row)) = buffer.cursor() else {
            miss = Some("stopped_until_settled");
            break;
        };
        // Only typed text can prove echo; outside the frame nothing is known.
        let credit = match &op {
            PredictedOp::Insert(grapheme) => judge::can_earn_credit(surface, col, row, grapheme),
            _ => false,
        };
        let vertical = matches!(op, PredictedOp::Up | PredictedOp::Down);
        match buffer.push(op, before + 1, epoch, now, credit) {
            // An op that changed nothing leaves the frame as painted.
            Ok(()) => {
                let noop = buffer.checkpoints.back().is_some_and(|last| last.noop);
                // A word jump where the rules differ took one rule's word: unpainted until
                // a frame agrees.
                buffer.provisional |= buffer.guessed;
                // Home or End took the cursor to another row of a shell line that wraps:
                // shown there, and no more is predicted until the frame is.
                if !buffer.field.framed() && buffer.cursor().is_some_and(|(_, y)| y != buffer.field.top) {
                    buffer.stop();
                }
                if noop && vertical {
                    // Up or Down at the box's edge, seen to do nothing there. Where it does
                    // something after all (history being browsed) the text changes: no
                    // more is predicted until the frame shows it did not.
                    buffer.stop();
                }
                added |= !noop;
                miss = noop.then_some("nothing_to_change");
            }
            Err(Refusal::Stop) => {
                miss = Some("edit_not_modeled");
                break;
            }
            // Inside a box an unmodeled edit (a reflow, a row crossing) is only that: a box
            // that opens or closes breaks the epoch through its framing.
            Err(Refusal::Break) if buffer.field.framed() => {
                miss = Some("edit_not_modeled");
                break;
            }
            Err(Refusal::Break) => {
                miss = Some("edit_not_modeled");
                pane.epochs.break_epoch();
                pane.epoch_origin = None;
                break;
            }
            Err(Refusal::Leave) => {
                // What the key does out there is unknown, and so is where the next one
                // edits: nothing more is predicted from this buffer.
                miss = Some("leaves_the_text");
                buffer.stop();
                pane.epochs.break_epoch();
                pane.epoch_origin = None;
                break;
            }
        }
    }
    let unconfirmed = buffer.provisional;
    if buffer.checkpoints.is_empty() {
        pane.buffer = None;
    }
    if added && pane.epochs.is_hidden(epoch) {
        miss = Some("hidden_epoch");
    } else if added && unconfirmed {
        miss = Some("awaiting_confirmation");
    }
    pane.miss = miss.map(|reason| (reason, None));
    added
}

/// Golden synthetic frames of agent input boxes and soft-wrap scenarios.
#[cfg(test)]
#[path = "predict/frames_tests.rs"]
mod frames_tests;

/// Simulated sessions over a simulated link, scored against design §7.2's bars.
#[cfg(test)]
#[path = "predict/replay_tests.rs"]
mod replay_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        CellData, ClientMouseKind, ClientMousePosition, CursorState, FrameData,
        SurfaceGraphicsScene,
    };

    const GEN: u64 = 7;
    const W: u16 = 10;

    fn ep() -> ClientEndpointId {
        ClientEndpointId::Local
    }

    fn cell(symbol: &str) -> CellData {
        CellData {
            symbol: symbol.to_owned(),
            fg: 0,
            bg: 0,
            modifier: 0,
            skip: false,
            hyperlink: None,
        }
    }

    fn rect(x: u16, y: u16, width: u16, height: u16) -> SurfaceRect {
        SurfaceRect {
            x,
            y,
            width,
            height,
        }
    }

    /// One pane "p" covering the whole 10x3 surface unless `inner` says otherwise.
    fn surface_with(
        revision: u64,
        cursor: Option<(u16, u16)>,
        inner: SurfaceRect,
        cells: &[(u16, u16, &str)],
    ) -> PaneSurfaceFrame {
        let mut data = vec![cell(" "); usize::from(W) * 3];
        for (x, y, symbol) in cells {
            data[usize::from(*y) * usize::from(W) + usize::from(*x)] = cell(symbol);
        }
        PaneSurfaceFrame {
            boot_id: "boot".into(),
            projection_revision: 1,
            surface_revision: revision,
            frame: FrameData {
                cells: data,
                width: W,
                height: 3,
                cursor: cursor.map(|(x, y)| CursorState {
                    x,
                    y,
                    visible: true,
                    shape: 0,
                }),
                hyperlinks: Vec::new(),
                graphics: Vec::new(),
            },
            panes: vec![crate::protocol::PaneSurfacePane {
                pane_id: "p".into(),
                content_revision: 1,
                rect: inner,
                inner_rect: inner,
                scrollbar_rect: None,
                scroll: None,
                focused: true,
                mouse_reporting: false,
                sgr_pixel_mouse: false,
                alternate_screen_active: false,
                pixel_width: 0,
                pixel_height: 0,
            }],
            splits: Vec::new(),
            popup: None,
            graphics: SurfaceGraphicsScene::default(),
        }
    }

    fn surface(revision: u64, cursor: (u16, u16), cells: &[(u16, u16, &str)]) -> PaneSurfaceFrame {
        surface_with(revision, Some(cursor), rect(0, 0, W, 3), cells)
    }

    fn key_with(code: ClientKeyCode, modifiers: u8, kind: ClientKeyKind) -> ClientPaneInputEvent {
        ClientPaneInputEvent::Key {
            code,
            modifiers,
            kind,
            repeat_count: 1,
            shifted_codepoint: None,
            generated_text: None,
            tracks_release: false,
            physical_key_id: None,
            windows_record: None,
        }
    }

    fn ch(c: char) -> ClientPaneInputEvent {
        key_with(ClientKeyCode::Char(c), 0, ClientKeyKind::Press)
    }

    fn backspace() -> ClientPaneInputEvent {
        key_with(ClientKeyCode::Backspace, 0, ClientKeyKind::Press)
    }

    fn left() -> ClientPaneInputEvent {
        key_with(ClientKeyCode::Left, 0, ClientKeyKind::Press)
    }

    fn right() -> ClientPaneInputEvent {
        key_with(ClientKeyCode::Right, 0, ClientKeyKind::Press)
    }

    /// `text` laid out from column `x` on row `y`, one cell per char.
    fn line(x: u16, y: u16, text: &str) -> Vec<(u16, u16, &str)> {
        text.char_indices()
            .zip(x..)
            .map(|((at, c), col)| (col, y, &text[at..at + c.len_utf8()]))
            .collect()
    }

    fn enter() -> ClientPaneInputEvent {
        key_with(ClientKeyCode::Enter, 0, ClientKeyKind::Press)
    }

    fn ctrl(c: char) -> ClientPaneInputEvent {
        key_with(ClientKeyCode::Char(c), 2, ClientKeyKind::Press)
    }

    fn home() -> ClientPaneInputEvent {
        key_with(ClientKeyCode::Home, 0, ClientKeyKind::Press)
    }

    fn end() -> ClientPaneInputEvent {
        key_with(ClientKeyCode::End, 0, ClientKeyKind::Press)
    }

    fn text(s: &str) -> ClientPaneInputEvent {
        ClientPaneInputEvent::TextCommit(s.to_owned())
    }

    fn ack(seq: u64, revision: u64) -> EchoAck {
        EchoAck {
            pane_id: "p".into(),
            input_seq: seq,
            surface_revision: revision,
        }
    }

    /// A predictor with echo on and the given SRTT.
    fn predictor(mode: PredictMode, srtt_ms: Option<u64>) -> Predictor {
        let mut predictor = Predictor::new(mode);
        predictor.on_link(&ep(), GEN, srtt_ms, true);
        predictor
    }

    fn type_events(
        predictor: &mut Predictor,
        events: &[ClientPaneInputEvent],
        surface: &PaneSurfaceFrame,
        now: Instant,
    ) -> bool {
        predictor.tap(&ep(), GEN, "p", events, Some(surface), now)
    }

    fn painted(output: &PaintOutput) -> Vec<(u16, u16, &str)> {
        output
            .cells
            .iter()
            .map(|c| (c.x, c.y, c.symbol.as_str()))
            .collect()
    }

    /// The painted cells that are not blank.
    fn text_of(output: &PaintOutput) -> Vec<(u16, u16, &str)> {
        let mut cells = painted(output);
        cells.retain(|(_, _, symbol)| *symbol != " ");
        cells
    }

    #[test]
    fn input_classes() {
        assert_eq!(classify(&ch('a')), InputClass::Printable("a".into()));
        let mut shifted = key_with(ClientKeyCode::Char('a'), 1, ClientKeyKind::Press);
        if let ClientPaneInputEvent::Key { generated_text, .. } = &mut shifted {
            *generated_text = Some("A".into());
        }
        assert_eq!(classify(&shifted), InputClass::Printable("A".into()));
        assert_eq!(classify(&text("hi")), InputClass::Printable("hi".into()));
        assert_eq!(
            classify(&ClientPaneInputEvent::Paste("x".into())),
            InputClass::ClearPane
        );
        // A release must not predict a second character.
        assert_eq!(
            classify(&key_with(
                ClientKeyCode::Char('a'),
                0,
                ClientKeyKind::Release
            )),
            InputClass::Ignore
        );
        assert_eq!(
            classify(&key_with(ClientKeyCode::Null, 0, ClientKeyKind::Press)),
            InputClass::Ignore
        );
        assert_eq!(classify(&enter()), InputClass::EpochBreak);
        assert_eq!(
            classify(&key_with(ClientKeyCode::Left, 0, ClientKeyKind::Press)),
            InputClass::Left(1)
        );
        assert_eq!(classify(&backspace()), InputClass::Backspace(1));
        assert_eq!(
            classify(&key_with(ClientKeyCode::Right, 0, ClientKeyKind::Repeat)),
            InputClass::Right(1)
        );
        let held = |count| {
            let mut key = key_with(ClientKeyCode::Backspace, 0, ClientKeyKind::Repeat);
            if let ClientPaneInputEvent::Key { repeat_count, .. } = &mut key {
                *repeat_count = count;
            }
            classify(&key)
        };
        assert_eq!(held(16), InputClass::Backspace(16));
        assert_eq!(held(17), InputClass::EpochBreak, "past the repeat bound");
        // Word-wise erasing and selecting variants are not modeled.
        for (code, modifiers) in [
            (ClientKeyCode::Backspace, 1),
            (ClientKeyCode::Backspace, 2),
            (ClientKeyCode::Left, 1),
            (ClientKeyCode::Right, 1),
            (ClientKeyCode::Left, 6),
        ] {
            assert_eq!(
                classify(&key_with(code.clone(), modifiers, ClientKeyKind::Press)),
                InputClass::EpochBreak,
                "{code:?} with modifiers {modifiers}"
            );
        }
        // Word jumps: Ctrl- and Alt-arrows, Alt-B and Alt-F.
        let word = |code, modifiers| classify(&key_with(code, modifiers, ClientKeyKind::Press));
        assert_eq!(word(ClientKeyCode::Left, 2), InputClass::Word { forward: false, key: 2, count: 1 });
        assert_eq!(word(ClientKeyCode::Right, 4), InputClass::Word { forward: true, key: 1, count: 1 });
        assert_eq!(word(ClientKeyCode::Char('b'), 4), InputClass::Word { forward: false, key: 0, count: 1 });
        assert_eq!(word(ClientKeyCode::Char('f'), 4), InputClass::Word { forward: true, key: 0, count: 1 });
        assert_eq!(classify(&key_with(ClientKeyCode::Home, 0, ClientKeyKind::Press)), InputClass::Home(false));
        assert_eq!(classify(&key_with(ClientKeyCode::End, 0, ClientKeyKind::Press)), InputClass::End(false));
        for (c, class) in [
            ('a', InputClass::Home(true)),
            ('e', InputClass::End(true)),
            ('b', InputClass::Left(1)),
            ('f', InputClass::Right(1)),
        ] {
            assert_eq!(classify(&ctrl(c)), class, "ctrl-{c}");
            // Ctrl+Alt and Ctrl+Shift are other keys.
            for modifiers in [2 | 4, 2 | 1] {
                let key = key_with(ClientKeyCode::Char(c), modifiers, ClientKeyKind::Press);
                assert_eq!(classify(&key), InputClass::EpochBreak, "{c} with {modifiers}");
            }
        }
        // Kill and word keys are not modeled.
        assert_eq!(classify(&ctrl('d')), InputClass::EpochBreak);
        // Cutting keys, learned per pane like the word jumps.
        assert_eq!(classify(&ctrl('k')), InputClass::Cut(Gesture::CtrlK));
        assert_eq!(classify(&ctrl('u')), InputClass::Cut(Gesture::CtrlU));
        assert_eq!(classify(&ctrl('w')), InputClass::Cut(Gesture::CtrlW));
        assert_eq!(classify(&key_with(ClientKeyCode::Delete, 0, ClientKeyKind::Press)), InputClass::Cut(Gesture::Delete));
        assert_eq!(
            classify(&key_with(ClientKeyCode::Backspace, 4, ClientKeyKind::Press)),
            InputClass::Cut(Gesture::AltBackspace)
        );
        assert_eq!(
            classify(&key_with(ClientKeyCode::Home, 1, ClientKeyKind::Press)),
            InputClass::EpochBreak,
            "shift-home selects"
        );
        assert_eq!(classify(&key_with(ClientKeyCode::Up, 0, ClientKeyKind::Press)), InputClass::Up(1));
        assert_eq!(classify(&key_with(ClientKeyCode::Down, 0, ClientKeyKind::Press)), InputClass::Down(1));
        assert_eq!(classify(&key_with(ClientKeyCode::Esc, 0, ClientKeyKind::Press)), InputClass::Escape);
        assert_eq!(classify(&ctrl('c')), InputClass::Clear { key: 0 });
        assert_eq!(
            classify(&key_with(ClientKeyCode::Tab, 0, ClientKeyKind::Press)),
            InputClass::EpochBreak
        );
        // Ctrl+C is not text.
        assert_eq!(
            classify(&key_with(ClientKeyCode::Char('c'), 4, ClientKeyKind::Press)),
            InputClass::EpochBreak
        );
        assert_eq!(
            classify(&text("a\nb")),
            InputClass::EpochBreak,
            "control characters are not echoed text"
        );
        assert_eq!(
            classify(&ClientPaneInputEvent::Mouse {
                kind: ClientMouseKind::Moved,
                position: ClientMousePosition::Cell { column: 0, row: 0 },
                geometry: None,
                modifiers: 0,
                lines: 0,
            }),
            InputClass::Ignore
        );
    }

    #[test]
    fn typing_predicts_then_ack_and_surface_confirm() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        assert!(type_events(&mut p, &[ch('a'), ch('b')], &surface(1, (0, 0), &[]), now));
        let out = p.paint(&ep(), GEN, &surface(1, (0, 0), &[]), now);
        assert_eq!(painted(&out), vec![(0, 0, "a"), (1, 0, "b")]);
        assert_eq!(out.cursor, Some((2, 0)));
        assert!(p.any_prediction(&ep()));
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        let out = p.paint(&ep(), GEN, &surface(2, (2, 0), &[(0, 0, "a"), (1, 0, "b")]), now);
        assert!(out.cells.is_empty());
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn epoch_break_and_hidden_epoch_then_confirm_reveals() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::Adaptive, Some(100));
        // The first epoch is visible.
        type_events(&mut p, &[ch('a')], &surface(1, (0, 0), &[]), now);
        assert_eq!(painted(&p.paint(&ep(), GEN, &surface(1, (0, 0), &[]), now)).len(), 1);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        p.paint(&ep(), GEN, &surface(2, (1, 0), &[(0, 0, "a")]), now);
        // Enter breaks the epoch; the next one is hidden until one prediction confirms.
        type_events(&mut p, &[enter()], &surface(2, (1, 0), &[(0, 0, "a")]), now);
        p.on_echo_ack(&ep(), GEN, ack(2, 3));
        let s3 = surface(3, (0, 1), &[(0, 0, "a")]);
        assert!(type_events(&mut p, &[ch('b')], &s3, now), "hidden still counts as added");
        assert!(p.any_prediction(&ep()));
        assert!(p.paint(&ep(), GEN, &s3, now).cells.is_empty(), "hidden epoch paints nothing");
        p.on_echo_ack(&ep(), GEN, ack(3, 4));
        let s4 = surface(4, (1, 1), &[(0, 0, "a"), (0, 1, "b")]);
        assert!(p.paint(&ep(), GEN, &s4, now).cells.is_empty());
        assert!(!p.any_prediction(&ep()), "confirmed");
        // Confirmation revealed the epoch: the next prediction in it is painted.
        type_events(&mut p, &[ch('c')], &s4, now);
        assert_eq!(painted(&p.paint(&ep(), GEN, &s4, now)), vec![(1, 1, "c")]);
    }

    #[test]
    fn on_mode_hides_the_epoch_after_a_break_until_confirmed() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[enter()], &surface(1, (0, 0), &[]), now);
        p.on_echo_ack(&ep(), GEN, ack(1, 1));
        let s1 = surface(1, (0, 1), &[]);
        assert!(type_events(&mut p, &[ch('b')], &s1, now), "hidden still counts as added");
        assert!(p.any_prediction(&ep()));
        assert!(p.paint(&ep(), GEN, &s1, now).cells.is_empty(), "hidden epoch paints nothing");
        // One confirmation reveals the epoch: the next prediction in it is painted at once.
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        let s2 = surface(2, (1, 1), &[(0, 1, "b")]);
        assert!(p.paint(&ep(), GEN, &s2, now).cells.is_empty());
        assert!(!p.any_prediction(&ep()), "confirmed");
        type_events(&mut p, &[ch('c')], &s2, now);
        assert_eq!(painted(&p.paint(&ep(), GEN, &s2, now)), vec![(1, 1, "c")]);
    }

    #[test]
    fn a_space_at_a_no_echo_prompt_is_wrong_and_never_reveals() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        // Enter, then a no-echo prompt: the user types a space and a secret.
        type_events(&mut p, &[enter()], &surface(1, (0, 0), &[]), now);
        p.on_echo_ack(&ep(), GEN, ack(1, 1));
        let s1 = surface(1, (0, 1), &[]);
        assert!(type_events(&mut p, &[ch(' '), ch('s')], &s1, now));
        assert!(p.paint(&ep(), GEN, &s1, now).cells.is_empty());
        // The server echoes nothing: the blank cell matches the space, but the cursor did not
        // move, so the space's own ack judges the epoch wrong.
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        let out = p.paint(&ep(), GEN, &surface(2, (0, 1), &[]), now);
        assert!(painted(&out).is_empty(), "the secret stays hidden: {out:?}");
        assert_eq!(out.judgments, vec![Judgment::Wrong]);
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn a_match_that_changed_the_cell_still_reveals_the_epoch() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[enter()], &surface(1, (0, 0), &[]), now);
        p.on_echo_ack(&ep(), GEN, ack(1, 1));
        // A space after a typed letter lands on a blank cell, so only the letter earns credit.
        let s1 = surface(1, (0, 1), &[]);
        type_events(&mut p, &[ch('l'), ch(' '), ch('s')], &s1, now);
        p.on_echo_ack(&ep(), GEN, ack(3, 2));
        let s2 = surface(2, (2, 1), &[(0, 1, "l")]);
        assert_eq!(painted(&p.paint(&ep(), GEN, &s2, now)), vec![(2, 1, "s")]);
    }

    #[test]
    fn a_mask_or_a_match_without_cursor_movement_does_not_reveal_a_hidden_epoch() {
        let now = Instant::now();
        for (typed, echoed, cursor) in [
            // A masking prompt echoes a mask for each key; the user typed the mask first.
            ('*', "*", (1, 1)),
            ('•', "•", (1, 1)),
            ('●', "●", (1, 1)),
            ('·', "·", (1, 1)),
            // The cell changed to the guess, but the cursor did not move past it.
            ('a', "a", (0, 1)),
        ] {
            let mut p = predictor(PredictMode::On, Some(100));
            type_events(&mut p, &[enter()], &surface(1, (0, 0), &[]), now);
            p.on_echo_ack(&ep(), GEN, ack(1, 1));
            let s1 = surface(1, (0, 1), &[]);
            type_events(&mut p, &[ch(typed), ch('s')], &s1, now);
            p.on_echo_ack(&ep(), GEN, ack(2, 2));
            let s2 = surface(2, cursor, &[(0, 1, echoed)]);
            let out = p.paint(&ep(), GEN, &s2, now);
            assert!(painted(&out).is_empty(), "{typed:?}: {out:?}");
        }
    }

    #[test]
    fn on_mode_hides_the_epoch_after_a_paste() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ClientPaneInputEvent::Paste("pw".into())], &s1, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let s2 = surface(2, (2, 0), &[(0, 0, "p"), (1, 0, "w")]);
        assert!(type_events(&mut p, &[ch('x')], &s2, now));
        assert!(p.paint(&ep(), GEN, &s2, now).cells.is_empty());
    }

    #[test]
    fn the_epoch_after_echo_loss_is_hidden() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a')], &s1, now);
        p.on_link(&ep(), GEN, Some(100), false);
        p.on_link(&ep(), GEN, Some(100), true);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let s2 = surface(2, (1, 0), &[(0, 0, "a")]);
        assert!(type_events(&mut p, &[ch('b')], &s2, now));
        assert!(p.paint(&ep(), GEN, &s2, now).cells.is_empty());
    }

    #[test]
    fn unacked_unpredicted_event_blocks_prediction_from_stale_cursor() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (0, 0), &[]);
        // Enter is in flight, so the surface cursor does not reflect it yet.
        assert!(!type_events(&mut p, &[enter(), ch('x')], &s, now));
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn paste_clears_pane() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a')], &s, now);
        assert!(p.any_prediction(&ep()));
        type_events(&mut p, &[ClientPaneInputEvent::Paste("long".into())], &s, now);
        assert!(!p.any_prediction(&ep()));
        assert!(p.paint(&ep(), GEN, &s, now).cells.is_empty());
    }

    #[test]
    fn paste_over_a_visible_prediction_asks_for_a_recompose() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (0, 0), &[]);
        let paste = || ClientPaneInputEvent::Paste("long".into());
        // Nothing painted: nothing to take back.
        assert!(!type_events(&mut p, &[paste()], &s, now));
        // Hidden (after the paste's clear): dropping it changes nothing on screen.
        type_events(&mut p, &[ch('a')], &s, now);
        assert!(!type_events(&mut p, &[paste()], &s, now));
        // Visible: the frame painted with it must be recomposed without it.
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[ch('a')], &s, now);
        assert!(type_events(&mut p, &[paste()], &s, now));
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn rect_change_clears_pane() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a')], &s, now);
        let resized = surface_with(1, Some((0, 0)), rect(0, 0, 8, 3), &[]);
        let out = p.paint(&ep(), GEN, &resized, now);
        assert!(out.cells.is_empty());
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn right_edge_stops_prediction() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (W - 2, 0), &[]);
        type_events(&mut p, &[ch('a'), ch('b'), ch('c')], &s, now);
        let out = p.paint(&ep(), GEN, &s, now);
        // The last column is left to the frame: what the cursor does there is the
        // application's affair (park, wrap at once, scroll).
        assert_eq!(painted(&out), vec![(W - 2, 0, "a")]);
        assert_eq!(out.cursor, Some((W - 1, 0)), "at the edge the cursor stays where it was");
        // The line wrapped: typing is predicted again on the row the frame shows, with no
        // wrong guess on the way and the epoch as it was.
        p.on_echo_ack(&ep(), GEN, ack(3, 2));
        let wrapped = surface(2, (1, 1), &[(W - 2, 0, "a"), (W - 1, 0, "b"), (0, 1, "c")]);
        assert_eq!(p.paint(&ep(), GEN, &wrapped, now).judgments, vec![Judgment::Confirmed]);
        assert!(type_events(&mut p, &[ch('d')], &wrapped, now));
        assert_eq!(painted(&p.paint(&ep(), GEN, &wrapped, now)), vec![(1, 1, "d")]);
        // And the cursor keys work on the wrapped row, back to its start.
        p.on_echo_ack(&ep(), GEN, ack(4, 3));
        let more = surface(3, (2, 1), &[(W - 2, 0, "a"), (W - 1, 0, "b"), (0, 1, "c"), (1, 1, "d")]);
        p.paint(&ep(), GEN, &more, now);
        assert!(type_events(&mut p, &[left(), left()], &more, now));
        assert_eq!(p.paint(&ep(), GEN, &more, now).cursor, Some((0, 1)));
    }

    #[test]
    fn keys_in_flight_are_replayed_onto_the_acked_frame() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        // Typed with no surface to predict on: in flight, unpredicted.
        p.tap(&ep(), GEN, "p", &[ch('a'), ch('b')], None, now);
        // The frame of the first ack shows "a"; "b" is still on its way.
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let acked = surface(2, (3, 0), &line(0, 0, "$ a"));
        assert!(type_events(&mut p, &[ch('c')], &acked, now));
        let out = p.paint(&ep(), GEN, &acked, now);
        assert_eq!(painted(&out), vec![(3, 0, "b"), (4, 0, "c")]);
        assert_eq!(out.cursor, Some((5, 0)));
    }

    #[test]
    fn keys_in_flight_behind_an_unmodeled_one_are_not_replayed() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        p.tap(&ep(), GEN, "p", &[ch('a'), enter()], None, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let acked = surface(2, (3, 0), &line(0, 0, "$ a"));
        assert!(!type_events(&mut p, &[ch('c')], &acked, now));
    }

    #[test]
    fn a_frame_showing_more_keys_than_its_ack_is_not_typed_over_twice() {
        let now = Instant::now();
        // "ab" in flight; the ack names 'a', but the frame was rendered with 'b' in it.
        let mut p = predictor(PredictMode::On, Some(100));
        p.tap(&ep(), GEN, "p", &[ch('a'), ch('b')], None, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let later = surface(3, (4, 0), &line(0, 0, "$ ab"));
        assert!(type_events(&mut p, &[ch('c')], &later, now));
        let out = p.paint(&ep(), GEN, &later, now);
        assert_eq!(painted(&out), vec![(4, 0, "c")], "not \"abbc\": 'b' is in the frame");
        // Where the text cannot tell how many keys the frame shows (the same letter again),
        // nothing is painted on the guess until a frame confirms it; then typing shows.
        let mut p = predictor(PredictMode::On, Some(100));
        let keys = "aaaaaa".chars().map(ch).collect::<Vec<_>>();
        p.tap(&ep(), GEN, "p", &keys, None, now);
        p.on_echo_ack(&ep(), GEN, ack(5, 2));
        let five = surface(2, (7, 0), &line(0, 0, "$ aaaaa"));
        assert!(type_events(&mut p, &[ch('b')], &five, now));
        let reason = p.tap_miss(&ep(), "p").map(|miss| miss.0);
        assert_eq!(reason, Some("awaiting_confirmation"));
        assert!(p.paint(&ep(), GEN, &five, now).cells.is_empty());
        // The guess was wrong (the frame showed five, not six): dropped without a withdrawal.
        p.on_echo_ack(&ep(), GEN, ack(6, 3));
        let six = surface(3, (8, 0), &line(0, 0, "$ aaaaaa"));
        assert!(p.paint(&ep(), GEN, &six, now).cells.is_empty());
        p.on_echo_ack(&ep(), GEN, ack(7, 4));
        let out = p.paint(&ep(), GEN, &surface(4, (9, 0), &line(0, 0, "$ aaaaaab")), now);
        assert!(out.judgments.is_empty() && out.cells.is_empty(), "{out:?}");
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn typing_on_after_a_refused_key_predicts_again_without_a_pause() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (4, 0), &line(0, 0, "$ ab"));
        // Ctrl-K is not modeled; the typist goes straight on.
        let ctrl_k = key_with(ClientKeyCode::Char('k'), 2, ClientKeyKind::Press);
        type_events(&mut p, &[ch('c'), ctrl_k, ch('d')], &s1, now);
        assert_eq!(p.tap_miss(&ep(), "p").map(|miss| miss.0), Some("stopped_until_settled"));
        // The frame of Ctrl-K's ack arrives while 'd' and 'e' are still in flight: they are
        // replayed onto it, and what is typed next is predicted again.
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        let s2 = surface(2, (5, 0), &line(0, 0, "$ abc"));
        p.paint(&ep(), GEN, &s2, now);
        type_events(&mut p, &[ch('e')], &s2, now);
        p.on_echo_ack(&ep(), GEN, ack(3, 3));
        let s3 = surface(3, (6, 0), &line(0, 0, "$ abcd"));
        p.paint(&ep(), GEN, &s3, now);
        assert!(type_events(&mut p, &[ch('f')], &s3, now));
        let out = p.paint(&ep(), GEN, &s3, now);
        assert_eq!(text_of(&out), vec![(6, 0, "e"), (7, 0, "f")], "{out:?}");
    }

    #[test]
    fn cells_alone_never_settle_arrows_the_ack_does_not_cover() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (7, 0), &line(0, 0, "$ hello"));
        type_events(&mut p, &[left(), left()], &s, now);
        // An unmodeled key: the buffer stops.
        p.tap(&ep(), GEN, "p", &[ch('x')], None, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        // Only the first Left is rendered; the second changes no cell either.
        p.paint(&ep(), GEN, &surface(2, (6, 0), &line(0, 0, "$ hello")), now);
        let pane = &p.endpoints[&ep()].panes["p"];
        assert_eq!(pane.ack, Some((1, 2)), "the frame proves the first Left only");
    }

    #[test]
    fn wide_characters_advance_two() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (0, 0), &[]);
        type_events(&mut p, &[text("世"), ch('a')], &s, now);
        let out = p.paint(&ep(), GEN, &s, now);
        assert_eq!(painted(&out), vec![(0, 0, "世"), (2, 0, "a")]);
        assert_eq!(out.cursor, Some((3, 0)));
        // A wide character that does not fit stops at the edge.
        let mut p = predictor(PredictMode::On, Some(100));
        let edge = surface(1, (W - 1, 0), &[]);
        assert!(!type_events(&mut p, &[text("世")], &edge, now));
    }

    #[test]
    fn ack_ahead_of_surface_leaves_prediction_pending() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a')], &s1, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 5));
        // The surface predates the ack's render: not judged, still painted, not wrong.
        let out = p.paint(&ep(), GEN, &surface(4, (0, 0), &[]), now);
        assert_eq!(painted(&out), vec![(0, 0, "a")]);
        assert!(p.any_prediction(&ep()));
        // Once the surface catches up and holds the text, it confirms.
        let out = p.paint(&ep(), GEN, &surface(5, (1, 0), &[(0, 0, "a")]), now);
        assert!(out.cells.is_empty());
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn wrong_prediction_clears_pane() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a'), ch('b')], &s1, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        // The pane echoed 'z', not 'a': everything is dropped, including 'b'.
        let out = p.paint(&ep(), GEN, &surface(2, (1, 0), &[(0, 0, "z")]), now);
        assert!(out.cells.is_empty());
        assert!(!p.any_prediction(&ep()));
        // The epoch after a wrong prediction is hidden until confirmed.
        p.on_echo_ack(&ep(), GEN, ack(2, 3));
        let s3 = surface(3, (2, 0), &[(0, 0, "z"), (1, 0, "b")]);
        type_events(&mut p, &[ch('c')], &s3, now);
        assert!(p.any_prediction(&ep()));
        assert!(p.paint(&ep(), GEN, &s3, now).cells.is_empty());
    }

    /// A frame with a new revision and nothing else new: the link is up, the ack is not here.
    fn unrelated(revision: u64) -> PaneSurfaceFrame {
        surface(revision, (0, 0), &[(5, 2, "x")])
    }

    #[test]
    fn an_ack_missing_while_frames_arrive_times_out_and_stalls_until_an_ack() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a')], &s, now);
        // 100 ms SRTT: the deadline is the 1 s floor, not 4 x SRTT.
        let out = p.paint(&ep(), GEN, &s, now + Duration::from_millis(900));
        assert_eq!(out.cells.len(), 1);
        // A frame arrives with the ack overdue: the link is up. The ack gets one more
        // timeout to follow it (a resume delivers the frame first).
        let out = p.paint(&ep(), GEN, &unrelated(2), now + Duration::from_millis(1100));
        assert_eq!((out.cells.len(), out.judgments.len()), (1, 0));
        let out = p.paint(&ep(), GEN, &unrelated(3), now + Duration::from_millis(2000));
        assert_eq!((out.cells.len(), out.judgments.len()), (1, 0));
        let out = p.paint(&ep(), GEN, &unrelated(4), now + Duration::from_millis(2200));
        assert_eq!(out.judgments, vec![Judgment::Timeout]);
        assert!(out.cells.is_empty());
        assert!(!p.any_prediction(&ep()));
        // Stalled: no ack has arrived, so a server that never acks is not predicted again,
        // even though echo and SRTT still allow it.
        assert!(!type_events(&mut p, &[ch('b')], &s, now + Duration::from_secs(2)));
        assert!(!type_events(&mut p, &[ch('c')], &s, now + Duration::from_secs(30)));
        // A new generation starts unstalled.
        p.on_link(&ep(), GEN + 1, Some(100), true);
        assert!(p.tap(&ep(), GEN + 1, "p", &[ch('d')], Some(&s), now));
    }

    /// Acks stop while frames keep arriving; a late ack re-arms prediction.
    #[test]
    fn a_late_ack_after_a_timeout_rearms_prediction() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[ch('a')], &surface(1, (0, 0), &[]), now);
        p.paint(&ep(), GEN, &unrelated(2), at(1100));
        let out = p.paint(&ep(), GEN, &unrelated(3), at(2200));
        assert_eq!(out.judgments, vec![Judgment::Timeout]);
        // Typed while stalled: counted, not predicted.
        assert!(!type_events(&mut p, &[ch('b')], &unrelated(3), at(3000)));
        // The server applied both keys and acks them.
        p.on_echo_ack(&ep(), GEN, ack(2, 4));
        let s3 = surface(4, (2, 0), &[(0, 0, "a"), (1, 0, "b")]);
        assert!(p.paint(&ep(), GEN, &s3, at(6000)).judgments.is_empty());
        // Re-armed. The epoch after the timeout's clear is hidden until confirmed.
        assert!(type_events(&mut p, &[ch('c')], &s3, at(6100)));
        assert!(p.paint(&ep(), GEN, &s3, at(6100)).cells.is_empty());
        p.on_echo_ack(&ep(), GEN, ack(3, 5));
        let abc = [(0, 0, "a"), (1, 0, "b"), (2, 0, "c")];
        let s4 = surface(5, (3, 0), &abc);
        let out = p.paint(&ep(), GEN, &s4, at(6300));
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        // Confirmed: the epoch is visible again.
        assert!(type_events(&mut p, &[ch('d')], &s4, at(6400)));
        let out = p.paint(&ep(), GEN, &s4, at(6400));
        assert_eq!(painted(&out), vec![(3, 0, "d")]);
        // The timeout floor doubled to 2 s: frames 1.5 s and 2.6 s after the key, the ack
        // still missing, are no timeout yet (the first was not overdue).
        p.paint(&ep(), GEN, &surface(6, (3, 0), &abc), at(7900));
        let out = p.paint(&ep(), GEN, &surface(7, (3, 0), &abc), at(9000));
        assert_eq!(painted(&out), vec![(3, 0, "d")]);
        assert!(out.judgments.is_empty());
    }

    /// SRTT jumps from 200 ms to 2 s faster than the smoothed estimate follows: nothing is
    /// heard while a key's echo is on its way, which is waited out, not timed out.
    #[test]
    fn an_rtt_jump_is_waited_out_unconfirmed() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut p = predictor(PredictMode::On, Some(150));
        let mut revision = 1;
        let mut typed: Vec<(u16, u16, &str)> = Vec::new();
        let keys = ["a", "b", "c", "d"];
        let mut timeouts = 0;
        let mut start = 0;
        for (i, key) in keys.iter().enumerate() {
            let col = u16::try_from(i).unwrap();
            let s = surface(revision, (col, 0), &typed);
            let predicted = type_events(&mut p, &[text(key)], &s, at(start));
            // Every ack re-arms: prediction is never off for the session.
            assert!(predicted, "key {key} was not predicted");
            // The ack and echo arrive 2.05 s later; paint every 100 ms meanwhile.
            let mut timed_out = false;
            for tick in (100..=2000).step_by(100).chain([2040]) {
                let out = p.paint(&ep(), GEN, &s, at(start + tick));
                timed_out |= out.judgments.contains(&Judgment::Timeout);
                assert_eq!(out.cells.len(), 1, "key {key} stays painted");
                assert_eq!(out.cells[0].underline, tick > 1000, "{tick} ms");
                // A 2 s round trip is as long as the silence that refuses typing.
                assert_eq!(out.refused.is_some(), tick > 2000, "{tick} ms");
            }
            timeouts += usize::from(timed_out);
            revision += 1;
            p.on_echo_ack(&ep(), GEN, ack(u64::try_from(i).unwrap() + 1, revision));
            typed.push((col, 0, key));
            let echoed = surface(revision, (col + 1, 0), &typed);
            let out = p.paint(&ep(), GEN, &echoed, at(start + 2050));
            assert!(!out.judgments.contains(&Judgment::Wrong));
            start += 2100;
        }
        assert_eq!(timeouts, 0);
    }

    /// The epoch Enter began stays hidden through a slow echo: a no-echo prompt never shows
    /// the secret.
    #[test]
    fn a_password_typed_after_a_slow_enter_is_never_painted() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        // `sudo` + Enter outlast the ack timeout on a slow link, then the ack arrives; a
        // no-echo prompt is up.
        type_events(&mut p, &[ch('x'), enter()], &s1, now);
        let out = p.paint(&ep(), GEN, &s1, at(1100));
        assert_eq!((painted(&out), out.judgments.len()), (vec![(0, 0, "x")], 0));
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        let prompt = surface(2, (0, 1), &[(0, 0, "x")]);
        p.paint(&ep(), GEN, &prompt, at(1500));
        // The password: predicted (re-armed) but hidden, then judged wrong when the ack shows
        // the prompt did not echo it.
        assert!(type_events(&mut p, &[text("pw")], &prompt, at(1600)));
        assert!(p.paint(&ep(), GEN, &prompt, at(1700)).cells.is_empty());
        p.on_echo_ack(&ep(), GEN, ack(3, 3));
        let out = p.paint(&ep(), GEN, &surface(3, (0, 1), &[(0, 0, "x")]), at(1900));
        assert!(out.cells.is_empty());
        assert_eq!(out.judgments, vec![Judgment::Wrong]);
    }

    #[test]
    fn a_silent_link_keeps_predictions_underlined_and_goes_on_predicting() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let underlined = |out: &PaintOutput| out.cells.iter().map(|c| c.underline).collect::<Vec<_>>();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a')], &s1, now);
        assert_eq!(underlined(&p.paint(&ep(), GEN, &s1, at(900))), vec![false]);
        // Past the ack timeout with nothing heard: unconfirmed, not withdrawn.
        let out = p.paint(&ep(), GEN, &s1, at(1100));
        assert_eq!((painted(&out), underlined(&out)), (vec![(0, 0, "a")], vec![true]));
        assert!(out.judgments.is_empty() && out.refused.is_none());
        assert!(type_events(&mut p, &[ch('b')], &s1, at(2000)));
        let out = p.paint(&ep(), GEN, &s1, at(2000));
        assert_eq!(painted(&out), vec![(0, 0, "a"), (1, 0, "b")]);
        assert_eq!((underlined(&out), out.cursor), (vec![true, true], Some((2, 0))));
        // Resume: both keys were queued, and are judged as usual. The epoch stays visible.
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        let s2 = surface(2, (2, 0), &line(0, 0, "ab"));
        assert_eq!(p.paint(&ep(), GEN, &s2, at(9000)).judgments, vec![Judgment::Confirmed]);
        assert!(type_events(&mut p, &[ch('c')], &s2, at(9100)));
        let out = p.paint(&ep(), GEN, &s2, at(9100));
        assert_eq!((painted(&out), underlined(&out)), (vec![(2, 0, "c")], vec![false]));
    }

    fn release() -> ClientPaneInputEvent {
        key_with(ClientKeyCode::Char('b'), 0, ClientKeyKind::Release)
    }

    /// Whether typing into pane "p" at `now` is refused.
    fn refused(p: &Predictor, now: Instant) -> bool {
        let mut events = vec![ch('b'), text("c"), ClientPaneInputEvent::Paste("d".into()), release()];
        let dropped = p.refuse(&ep(), GEN, "p", &mut events, now);
        assert_eq!(events.len(), if dropped { 1 } else { 4 }, "releases pass");
        dropped
    }

    #[test]
    fn after_five_silent_seconds_typing_is_refused_until_the_link_is_heard() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        assert!(!refused(&p, at(60_000)), "nothing typed: no ack is expected");
        type_events(&mut p, &[ch('a')], &s1, now);
        assert!(!refused(&p, at(1900)));
        assert!(p.paint(&ep(), GEN, &s1, at(1900)).refused.is_none());
        assert!(refused(&p, at(2100)));
        // What was painted stays, frozen and underlined; the cursor is marked.
        let out = p.paint(&ep(), GEN, &s1, at(2100));
        assert_eq!(painted(&out), vec![(0, 0, "a")]);
        assert!(out.cells[0].underline && out.judgments.is_empty());
        assert_eq!((out.cursor, out.refused), (Some((1, 0)), Some((1, 0))));
        // The first ack ends it, before any paint.
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        assert!(!refused(&p, at(2200)));
        let s2 = surface(2, (1, 0), &line(0, 0, "a"));
        let out = p.paint(&ep(), GEN, &s2, at(2200));
        assert_eq!((out.judgments, out.refused), (vec![Judgment::Confirmed], None));
        assert!(!refused(&p, at(60_000)), "all acked: nothing is expected");
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn on_a_slow_link_typing_is_refused_a_second_after_it_shows_unconfirmed() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        // 4 x 500 ms: unconfirmed from 2 s, so refused from 3 s, not 2 s.
        let mut p = predictor(PredictMode::On, Some(500));
        let s1 = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a')], &s1, now);
        assert!(!refused(&p, at(2900)));
        assert!(p.paint(&ep(), GEN, &s1, at(2900)).refused.is_none());
        assert!(refused(&p, at(3100)));
        assert!(p.paint(&ep(), GEN, &s1, at(3100)).refused.is_some());
    }

    #[test]
    fn a_new_frame_shows_the_link_up_and_restarts_the_silence() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut p = predictor(PredictMode::On, Some(100));
        // An unmodeled key: nothing is painted, but its ack is awaited.
        type_events(&mut p, &[enter()], &surface(1, (0, 0), &[]), now);
        p.paint(&ep(), GEN, &surface(1, (0, 0), &[]), at(100));
        p.paint(&ep(), GEN, &surface(2, (0, 0), &[(5, 2, "x")]), at(1500));
        assert!(!refused(&p, at(3000)));
        assert!(refused(&p, at(3600)));
        // The mark is on the frame's own cursor when nothing is predicted.
        let out = p.paint(&ep(), GEN, &surface(2, (0, 0), &[(5, 2, "x")]), at(3600));
        assert_eq!((out.refused, out.cursor), (Some((0, 0)), None));
        assert!(p.any_prediction(&ep()), "the mark needs the next paint");
    }

    #[test]
    fn typing_is_never_refused_where_no_ack_is_expected() {
        let now = Instant::now();
        let late = now + Duration::from_secs(60);
        let s1 = surface(1, (0, 0), &[]);
        // Prediction off.
        let mut p = predictor(PredictMode::Off, Some(100));
        type_events(&mut p, &[ch('a')], &s1, now);
        assert!(!refused(&p, late));
        assert!(p.paint(&ep(), GEN, &s1, late).refused.is_none());
        // A server that does not ack echo.
        let mut p = Predictor::new(PredictMode::On);
        p.on_link(&ep(), GEN, Some(100), false);
        type_events(&mut p, &[ch('a')], &s1, now);
        assert!(!refused(&p, late));
        // Another pane, and a pane no longer shown.
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[ch('a')], &s1, now);
        let mut events = vec![ch('b')];
        assert!(!p.refuse(&ep(), GEN, "q", &mut events, late));
        let mut elsewhere = surface(1, (0, 0), &[]);
        elsewhere.panes[0].pane_id = "q".into();
        p.paint(&ep(), GEN, &elsewhere, now + Duration::from_secs(1));
        assert!(!refused(&p, late));
    }

    #[test]
    fn a_hidden_epoch_stays_hidden_through_an_outage() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut p = hidden_epoch_at_row_1(now);
        let s1 = surface(1, (0, 1), &[]);
        assert!(type_events(&mut p, &[ch('p'), ch('w')], &s1, now));
        for ms in [500, 1100, 5100] {
            let out = p.paint(&ep(), GEN, &s1, at(ms));
            assert!(out.cells.is_empty() && out.cursor.is_none(), "{ms}: {out:?}");
        }
        // Refused, the mark sits on the real cursor: nothing typed shows.
        assert_eq!(p.paint(&ep(), GEN, &s1, at(5100)).refused, Some((0, 1)));
    }

    #[test]
    fn covered_prediction_waiting_on_the_surface_does_not_time_out() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[ch('a')], &surface(1, (0, 0), &[]), now);
        p.on_echo_ack(&ep(), GEN, ack(1, 5));
        // Past the 1 s timeout, but the ack covers 'a': only the surface (revision 4 < 5) lags.
        let out = p.paint(&ep(), GEN, &surface(4, (0, 0), &[]), now + Duration::from_millis(1500));
        assert_eq!(painted(&out), vec![(0, 0, "a")]);
        assert!(!out.judgments.contains(&Judgment::Timeout));
        // The surface catches up and confirms; prediction is still on for the generation.
        let s5 = surface(5, (1, 0), &[(0, 0, "a")]);
        let out = p.paint(&ep(), GEN, &s5, now + Duration::from_millis(1600));
        assert!(out.cells.is_empty());
        assert!(!p.any_prediction(&ep()));
        assert!(type_events(&mut p, &[ch('b')], &s5, now + Duration::from_millis(1700)));
    }

    #[test]
    fn uncovered_prediction_behind_a_covered_one_still_times_out() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a'), ch('b')], &s1, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 5));
        // 'b' (seq 2) is uncovered by any ack after 1 s, and still is a timeout after a frame
        // showed the link up: timeout, stalled until the next ack.
        p.paint(&ep(), GEN, &surface(3, (0, 0), &[]), now + Duration::from_millis(1100));
        let out = p.paint(&ep(), GEN, &surface(4, (0, 0), &[]), now + Duration::from_millis(2200));
        assert_eq!(out.judgments, vec![Judgment::Timeout]);
        assert!(!p.any_prediction(&ep()));
        assert!(!type_events(&mut p, &[ch('c')], &s1, now + Duration::from_secs(2)));
    }

    #[test]
    fn timeout_scales_with_srtt() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(500));
        let s = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a')], &s, now);
        // 4 x 500 ms = 2 s: a frame at 1.9 s does not find the ack overdue, one at 2.1 s does,
        // and 2 s after that it is a timeout.
        let at = |ms| now + Duration::from_millis(ms);
        assert_eq!(p.paint(&ep(), GEN, &unrelated(2), at(1900)).cells.len(), 1);
        assert_eq!(p.paint(&ep(), GEN, &unrelated(3), at(2100)).cells.len(), 1);
        assert_eq!(p.paint(&ep(), GEN, &unrelated(4), at(4000)).cells.len(), 1);
        assert!(p.paint(&ep(), GEN, &unrelated(5), at(4200)).cells.is_empty());
    }

    #[test]
    fn generation_change_resets_counts() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (0, 0), &[]);
        type_events(&mut p, &[enter()], &s, now);
        // Enter is unacked, so 'x' is not predicted on generation GEN.
        assert!(!type_events(&mut p, &[ch('x')], &s, now));
        // A new generation starts from zero sent and no ack: prediction works again.
        p.on_link(&ep(), GEN + 1, Some(100), true);
        assert!(p.tap(&ep(), GEN + 1, "p", &[ch('x')], Some(&s), now));
        // Events from the superseded generation are ignored.
        assert!(!type_events(&mut p, &[ch('y')], &s, now));
        assert_eq!(painted(&p.paint(&ep(), GEN + 1, &s, now)), vec![(0, 0, "x")]);
    }

    #[test]
    fn mode_thresholds() {
        let now = Instant::now();
        let s = surface(1, (0, 0), &[]);
        let predicts = |mode, srtt| {
            let mut p = predictor(mode, srtt);
            type_events(&mut p, &[ch('a')], &s, now)
        };
        assert!(!predicts(PredictMode::Off, Some(500)));
        assert!(predicts(PredictMode::On, Some(10)));
        assert!(!predicts(PredictMode::On, None), "unknown SRTT");
        assert!(!predicts(PredictMode::Adaptive, Some(50)));
        assert!(!predicts(PredictMode::Adaptive, Some(60)), "strictly above 60 ms");
        assert!(predicts(PredictMode::Adaptive, Some(70)));
        let underlined = |srtt| {
            let mut p = predictor(PredictMode::On, Some(srtt));
            type_events(&mut p, &[ch('a')], &s, now);
            p.paint(&ep(), GEN, &s, now).cells[0].underline
        };
        assert!(!underlined(150));
        assert!(!underlined(160), "strictly above 160 ms");
        assert!(underlined(170));
    }

    #[test]
    fn mode_parse() {
        assert_eq!(PredictMode::parse(None), PredictMode::Off);
        assert_eq!(PredictMode::parse(Some("on")), PredictMode::On);
        assert_eq!(PredictMode::parse(Some("adaptive")), PredictMode::Adaptive);
        assert_eq!(PredictMode::parse(Some("off")), PredictMode::Off);
        assert_eq!(PredictMode::parse(Some("ON")), PredictMode::Off);
        assert_eq!(PredictMode::parse(Some("")), PredictMode::Off);
    }

    #[test]
    fn echo_ack_round_trips() {
        let original = ack(42, 9);
        let json = original.encode();
        assert_eq!(
            json,
            r#"{"pane_id":"p","input_seq":42,"surface_revision":9}"#
        );
        assert_eq!(EchoAck::decode(&json), Some(original));
    }

    #[test]
    fn malformed_echo_ack_is_none() {
        assert_eq!(EchoAck::decode(""), None);
        assert_eq!(EchoAck::decode("not json"), None);
        assert_eq!(EchoAck::decode(r#"{"pane_id":"p","input_seq":1}"#), None);
        assert_eq!(
            EchoAck::decode(r#"{"pane_id":"p","input_seq":-1,"surface_revision":1}"#),
            None
        );
    }

    #[test]
    fn no_predictions_without_echo() {
        let now = Instant::now();
        let mut p = Predictor::new(PredictMode::On);
        p.on_link(&ep(), GEN, Some(100), false);
        let s = surface(1, (0, 0), &[]);
        assert!(!type_events(&mut p, &[ch('a')], &s, now));
        assert!(!p.any_prediction(&ep()));
        // Turning echo off drops what exists.
        p.on_link(&ep(), GEN, Some(100), true);
        p.on_echo_ack(&ep(), GEN, ack(1, 1));
        assert!(type_events(&mut p, &[ch('a')], &s, now));
        p.on_link(&ep(), GEN, Some(100), false);
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn counting_runs_without_prediction() {
        let now = Instant::now();
        // Echo off: events still count, so a later prediction carries the right seq.
        let mut p = Predictor::new(PredictMode::On);
        p.on_link(&ep(), GEN, Some(100), false);
        let s = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a'), ch('b'), ch('c')], &s, now);
        p.on_link(&ep(), GEN, Some(100), true);
        p.on_echo_ack(&ep(), GEN, ack(3, 1));
        assert!(type_events(&mut p, &[ch('d')], &s, now));
        // An ack for 3 events must not cover the 4th event's prediction.
        let out = p.paint(&ep(), GEN, &surface(1, (0, 0), &[]), now);
        assert_eq!(painted(&out), vec![(0, 0, "d")]);
        p.on_echo_ack(&ep(), GEN, ack(4, 2));
        p.paint(&ep(), GEN, &surface(2, (1, 0), &[(0, 0, "d")]), now);
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn backspace_and_retype_stay_in_the_visible_epoch() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        let keys = [ch('a'), ch('b'), ch('c'), backspace(), ch('d')];
        assert!(type_events(&mut p, &keys, &s1, now));
        let out = p.paint(&ep(), GEN, &s1, now);
        assert_eq!(painted(&out), vec![(0, 0, "a"), (1, 0, "b"), (2, 0, "d")]);
        assert_eq!(out.cursor, Some((3, 0)));
        // A partial ack (through 'c') settles without a wrong judgment.
        p.on_echo_ack(&ep(), GEN, ack(3, 2));
        let s2 = surface(2, (3, 0), &line(0, 0, "abc"));
        let out = p.paint(&ep(), GEN, &s2, now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert_eq!(painted(&out), vec![(2, 0, "d")]);
        // The final ack shows "abd".
        p.on_echo_ack(&ep(), GEN, ack(5, 3));
        let out = p.paint(&ep(), GEN, &surface(3, (3, 0), &line(0, 0, "abd")), now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn a_frame_rendering_later_keys_than_its_ack_settles_them_together() {
        let now = Instant::now();
        // 'a' then Backspace, rendered in one revision that only the first key's ack names.
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a'), backspace()], &s1, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let out = p.paint(&ep(), GEN, &surface(2, (0, 0), &[]), now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert!(!p.any_prediction(&ep()));
        // "ab" rendered together under the ack for 'a'.
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[ch('a'), ch('b')], &s1, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let s2 = surface(2, (2, 0), &line(0, 0, "ab"));
        let out = p.paint(&ep(), GEN, &s2, now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert!(!p.any_prediction(&ep()));
        // The frame proved 'b' rendered: the next key predicts before 'b's own ack arrives.
        assert!(type_events(&mut p, &[ch('c')], &s2, now));
        assert_eq!(painted(&p.paint(&ep(), GEN, &s2, now)), vec![(2, 0, "c")]);
    }

    #[test]
    fn backspace_stops_at_the_prompt() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        // Confirmed text after a "$ " prompt: Backspace may erase it, never the prompt.
        let s = surface(1, (4, 0), &line(0, 0, "$ ab"));
        assert!(type_events(&mut p, &[backspace(), backspace()], &s, now));
        let out = p.paint(&ep(), GEN, &s, now);
        assert_eq!(painted(&out), vec![(2, 0, " "), (3, 0, " ")]);
        assert_eq!(out.cursor, Some((2, 0)));
        assert!(!type_events(&mut p, &[backspace()], &s, now), "the prompt is not erased");
        // Bash ignores the key too: what is in flight stays, and typing goes on from there.
        let out = p.paint(&ep(), GEN, &s, now);
        assert_eq!((painted(&out).len(), out.cursor), (2, Some((2, 0))));
        assert!(type_events(&mut p, &[ch('x')], &s, now));
        assert_eq!(text_of(&p.paint(&ep(), GEN, &s, now)), vec![(2, 0, "x")]);
        // Also with the NBSP some prompts use.
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (3, 0), &[(0, 0, "❯"), (1, 0, "\u{a0}"), (2, 0, "a")]);
        assert!(type_events(&mut p, &[backspace()], &s, now));
        assert!(!type_events(&mut p, &[backspace()], &s, now));
    }

    #[test]
    fn backspace_at_the_prompt_edge_is_absorbed_and_the_cursor_stays_there() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(300));
        let s1 = surface(1, (2, 0), &line(0, 0, "$ "));
        // "ab" typed, then Backspace held past the prompt edge, all before any echo.
        let keys = [ch('a'), ch('b'), backspace(), backspace(), backspace(), left()];
        type_events(&mut p, &keys, &s1, now);
        let out = p.paint(&ep(), GEN, &s1, now);
        assert_eq!(out.cursor, Some((2, 0)), "frozen at the prompt edge");
        assert!(text_of(&out).is_empty());
        // The lagging echoes arrive: the cursor never follows the server's, which is ahead.
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        let out = p.paint(&ep(), GEN, &surface(2, (4, 0), &line(0, 0, "$ ab")), now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert_eq!(out.cursor, Some((2, 0)));
        assert_eq!(painted(&out), vec![(2, 0, " "), (3, 0, " ")]);
        // The absorbed keys did not break the epoch: typing goes on, visibly.
        let s2 = surface(2, (4, 0), &line(0, 0, "$ ab"));
        assert!(type_events(&mut p, &[ch('x')], &s2, now));
        let out = p.paint(&ep(), GEN, &s2, now);
        assert_eq!(text_of(&out), vec![(2, 0, "x")]);
        assert_eq!(out.cursor, Some((3, 0)));
        p.on_echo_ack(&ep(), GEN, ack(7, 3));
        let out = p.paint(&ep(), GEN, &surface(3, (3, 0), &line(0, 0, "$ x")), now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn an_absorbed_backspace_the_server_did_apply_is_wrong() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        // "> " looked like a prompt, but it was part of a longer line the server edits.
        let s1 = surface(1, (2, 0), &line(0, 0, "> "));
        assert!(!type_events(&mut p, &[backspace()], &s1, now), "nothing to repaint");
        assert!(p.any_prediction(&ep()));
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let out = p.paint(&ep(), GEN, &surface(2, (1, 0), &line(0, 0, ">")), now);
        assert_eq!(out.judgments, vec![Judgment::Wrong]);
    }

    #[test]
    fn an_absorbed_key_the_ack_does_not_cover_is_not_settled_early() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (2, 0), &line(0, 0, "$ "));
        type_events(&mut p, &[ch('a'), backspace(), backspace()], &s1, now);
        // The frame shows 'a' erased; nothing in it shows the second Backspace applied.
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        p.paint(&ep(), GEN, &surface(2, (2, 0), &line(0, 0, "$ ")), now);
        assert_eq!(p.endpoints[&ep()].panes["p"].ack, Some((2, 2)));
        assert!(p.any_prediction(&ep()));
    }

    #[test]
    fn a_second_prompt_glyph_on_the_line_is_not_a_known_edge() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        // Backspace after "> " would erase the redirect's space: not a no-op.
        let s = surface(1, (8, 0), &line(0, 0, "$ ls > a"));
        assert!(type_events(&mut p, &[backspace()], &s, now));
        assert!(!type_events(&mut p, &[backspace()], &s, now));
        // The refused key broke the epoch: nothing more is predicted, the cursor stays.
        assert!(!type_events(&mut p, &[ch('x')], &s, now));
        assert_eq!(p.paint(&ep(), GEN, &s, now).cursor, Some((7, 0)));
    }

    #[test]
    fn an_unmodeled_key_freezes_visible_predictions_and_their_cursor() {
        let now = Instant::now();
        let ctrl_c = key_with(ClientKeyCode::Char('c'), 4, ClientKeyKind::Press);
        let up = key_with(ClientKeyCode::Up, 0, ClientKeyKind::Press);
        let tab = key_with(ClientKeyCode::Tab, 0, ClientKeyKind::Press);
        // (Enter on a shell line moves the cursor too: see the `enter_` tests.)
        for unmodeled in [up, tab, ctrl_c] {
            let mut p = predictor(PredictMode::On, Some(300));
            let s1 = surface(1, (2, 0), &line(0, 0, "$ "));
            type_events(&mut p, &[ch('l'), ch('s'), unmodeled.clone()], &s1, now);
            let out = p.paint(&ep(), GEN, &s1, now);
            assert_eq!(painted(&out), vec![(2, 0, "l"), (3, 0, "s")], "{unmodeled:?}");
            assert_eq!(out.cursor, Some((4, 0)), "{unmodeled:?}: not the server's (2, 0)");
            // A partial echo: what is still in flight stays, the cursor with it.
            p.on_echo_ack(&ep(), GEN, ack(1, 2));
            let out = p.paint(&ep(), GEN, &surface(2, (3, 0), &line(0, 0, "$ l")), now);
            assert_eq!(painted(&out), vec![(3, 0, "s")], "{unmodeled:?}");
            assert_eq!(out.cursor, Some((4, 0)), "{unmodeled:?}");
            // Nothing typed after the key is shown until the server's frame settles it.
            let s2 = surface(2, (3, 0), &line(0, 0, "$ l"));
            assert!(!type_events(&mut p, &[ch('x')], &s2, now), "{unmodeled:?}");
            // The frame the key produced retires the predictions; the real cursor returns.
            p.on_echo_ack(&ep(), GEN, ack(4, 3));
            let mut cells = line(0, 0, "$ ls");
            cells.extend(line(0, 1, "$ x"));
            let out = p.paint(&ep(), GEN, &surface(3, (3, 1), &cells), now);
            assert_eq!(out.judgments, vec![Judgment::Confirmed], "{unmodeled:?}");
            assert!(out.cells.is_empty() && out.cursor.is_none(), "{unmodeled:?}");
        }
    }

    #[test]
    fn enter_at_a_shell_prompt_moves_the_cursor_to_the_next_row() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(300));
        let s1 = surface(1, (2, 0), &line(0, 0, "$ "));
        assert!(type_events(&mut p, &[ch('l'), ch('s'), enter()], &s1, now));
        // The submitted line stays as painted; only the cursor moves.
        let out = p.paint(&ep(), GEN, &s1, now);
        assert_eq!(painted(&out), vec![(2, 0, "l"), (3, 0, "s")]);
        assert_eq!(out.cursor, Some((0, 1)));
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let out = p.paint(&ep(), GEN, &surface(2, (3, 0), &line(0, 0, "$ l")), now);
        assert_eq!((painted(&out), out.cursor), (vec![(3, 0, "s")], Some((0, 1))));
        // What is typed next is in the hidden epoch.
        let s2 = surface(2, (3, 0), &line(0, 0, "$ l"));
        assert!(!type_events(&mut p, &[ch('x')], &s2, now));
        // Enter's frame: output was printed, the cursor is elsewhere. Nothing was wrong.
        p.on_echo_ack(&ep(), GEN, ack(3, 3));
        let mut cells = line(0, 0, "$ ls");
        cells.extend(line(0, 1, "out"));
        cells.extend(line(0, 2, "$ "));
        let out = p.paint(&ep(), GEN, &surface(3, (2, 2), &cells), now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert!(out.cells.is_empty() && out.cursor.is_none());
    }

    #[test]
    fn enter_on_a_settled_line_is_predicted_and_never_judged() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(300));
        let s1 = surface(1, (4, 0), &line(0, 0, "$ ls"));
        assert!(type_events(&mut p, &[enter()], &s1, now), "the cursor moves: recompose");
        let out = p.paint(&ep(), GEN, &s1, now);
        assert!(out.cells.is_empty());
        assert_eq!(out.cursor, Some((0, 1)));
        assert!(p.any_prediction(&ep()), "painted through compose");
        // A second Enter before the first is echoed: its row is not known.
        assert!(!type_events(&mut p, &[enter()], &s1, now));
        assert_eq!(p.paint(&ep(), GEN, &s1, now).cursor, Some((0, 1)));
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let out = p.paint(&ep(), GEN, &surface(2, (2, 2), &line(0, 2, "$ ")), now);
        assert!(out.cursor.is_none() && out.judgments.is_empty(), "{out:?}");
        assert!(!p.any_prediction(&ep()));
        // On the pane's last row the screen scrolls: the cursor stays on the row.
        let mut p = predictor(PredictMode::On, Some(300));
        let last = surface(1, (2, 2), &line(0, 2, "$ "));
        assert!(type_events(&mut p, &[enter()], &last, now));
        assert_eq!(p.paint(&ep(), GEN, &last, now).cursor, Some((0, 2)));
    }

    #[test]
    fn enter_is_not_predicted_where_its_effect_is_unknown() {
        let now = Instant::now();
        let prompt = surface(1, (2, 0), &line(0, 0, "$ "));
        // No prompt on the row: not a shell line as far as the frame shows.
        let mut p = predictor(PredictMode::On, Some(300));
        let bare = surface(1, (3, 0), &line(0, 0, "abc"));
        assert!(!type_events(&mut p, &[enter()], &bare, now));
        assert!(p.paint(&ep(), GEN, &bare, now).cursor.is_none());
        // A full-screen application.
        let mut p = predictor(PredictMode::On, Some(300));
        let mut alternate = surface(1, (2, 0), &line(0, 0, "$ "));
        alternate.panes[0].alternate_screen_active = true;
        assert!(!type_events(&mut p, &[enter()], &alternate, now));
        // A modified Enter.
        let mut p = predictor(PredictMode::On, Some(300));
        let modified = key_with(ClientKeyCode::Enter, 2, ClientKeyKind::Press);
        assert!(!type_events(&mut p, &[modified], &prompt, now));
        // A hidden epoch: the prompt after an Enter has not proved it echoes.
        let mut p = predictor(PredictMode::On, Some(300));
        type_events(&mut p, &[enter()], &prompt, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let next = surface(2, (2, 1), &line(0, 1, "$ "));
        p.paint(&ep(), GEN, &next, now);
        assert!(!type_events(&mut p, &[enter()], &next, now));
        assert!(p.paint(&ep(), GEN, &next, now).cursor.is_none());
        // Prediction off.
        let mut p = predictor(PredictMode::Off, Some(300));
        assert!(!type_events(&mut p, &[enter()], &prompt, now));
    }

    #[test]
    fn a_predicted_enter_gives_way_once_its_frame_is_overdue_on_a_live_link() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (2, 0), &line(0, 0, "$ "));
        type_events(&mut p, &[enter()], &s1, now);
        // Frames within the ack timeout are those of earlier keys: the cursor stays.
        let frame = |revision| surface(revision, (2, 0), &line(0, 0, "$ "));
        assert_eq!(p.paint(&ep(), GEN, &frame(2), at(500)).cursor, Some((0, 1)));
        // A silent link: it waits for the resume.
        assert_eq!(p.paint(&ep(), GEN, &frame(2), at(1500)).cursor, Some((0, 1)));
        // A new frame past the timeout, and still no ack: the real cursor is the better guess.
        let out = p.paint(&ep(), GEN, &frame(3), at(1600));
        assert!(out.cursor.is_none() && out.judgments.is_empty());
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn a_paste_drops_a_predicted_enter() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(300));
        let s1 = surface(1, (2, 0), &line(0, 0, "$ "));
        type_events(&mut p, &[enter()], &s1, now);
        let paste = ClientPaneInputEvent::Paste("x".into());
        assert!(type_events(&mut p, &[paste], &s1, now), "the cursor moves back: recompose");
        assert!(p.paint(&ep(), GEN, &s1, now).cursor.is_none());
    }

    const PROMPT: &str = "host:~$ ";

    /// `rows[i]` on row i after `PROMPT`, the cursor after the last row's text.
    fn shell(revision: u64, rows: &[&'static str]) -> PaneSurfaceFrame {
        shell_with(revision, PROMPT, rows)
    }

    fn shell_with(revision: u64, prompt: &'static str, rows: &[&'static str]) -> PaneSurfaceFrame {
        let mut cells = Vec::new();
        for (text, y) in rows.iter().zip(0u16..) {
            cells.extend(line(0, y, prompt));
            cells.extend(line(prompt.len() as u16, y, text));
        }
        let y = rows.len() as u16 - 1;
        let x = (prompt.len() + rows[rows.len() - 1].len()) as u16;
        surface(revision, (x, y), &cells)
    }

    /// Types `l` and Enter at `prompt`, then `x` at the next prompt, whose echo confirms the
    /// hidden epoch. Leaves the pane at a third, empty prompt on a settled frame (revision 4,
    /// 4 events acked), which is returned.
    fn confirmed_at(prompt: &'static str, now: Instant) -> (Predictor, PaneSurfaceFrame) {
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[ch('l'), enter()], &shell_with(1, prompt, &[""]), now);
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        let s2 = shell_with(2, prompt, &["l", ""]);
        p.paint(&ep(), GEN, &s2, now);
        assert!(type_events(&mut p, &[ch('x')], &s2, now));
        assert!(p.paint(&ep(), GEN, &s2, now).cells.is_empty(), "not known to echo yet");
        p.on_echo_ack(&ep(), GEN, ack(3, 3));
        let out = p.paint(&ep(), GEN, &shell_with(3, prompt, &["l", "x"]), now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        type_events(&mut p, &[enter()], &shell_with(3, prompt, &["l", "x"]), now);
        p.on_echo_ack(&ep(), GEN, ack(4, 4));
        let s4 = shell_with(4, prompt, &["l", "x", ""]);
        p.paint(&ep(), GEN, &s4, now);
        (p, s4)
    }

    fn remembered(p: &Predictor) -> Vec<&str> {
        let pane = &p.endpoints[&ep()].panes["p"];
        pane.prompts.iter().map(String::as_str).collect()
    }

    #[test]
    fn a_prompt_that_echoed_before_shows_the_first_key_at_once() {
        let now = Instant::now();
        let (mut p, s4) = confirmed_at(PROMPT, now);
        assert_eq!(remembered(&p), vec![PROMPT]);
        assert!(type_events(&mut p, &[ch('y')], &s4, now));
        let out = p.paint(&ep(), GEN, &s4, now);
        assert_eq!((painted(&out), out.cursor), (vec![(8, 2, "y")], Some((9, 2))));
        // The server agrees; the prompt stays remembered.
        p.on_echo_ack(&ep(), GEN, ack(5, 5));
        let out = p.paint(&ep(), GEN, &shell(5, &["l", "x", "y"]), now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert_eq!(remembered(&p), vec![PROMPT]);
    }

    #[test]
    fn a_remembered_prompt_is_matched_only_on_a_frame_past_the_enter() {
        let now = Instant::now();
        let (mut p, s4) = confirmed_at(PROMPT, now);
        // Enter and a key at once: the frame still shows the old, empty prompt line.
        type_events(&mut p, &[enter(), ch('y')], &s4, now);
        let out = p.paint(&ep(), GEN, &s4, now);
        assert!(out.cells.is_empty(), "{out:?}");
        // Nor with an earlier key still in flight on the acked frame.
        let (mut p, s4) = confirmed_at(PROMPT, now);
        type_events(&mut p, &[enter()], &s4, now);
        p.tap(&ep(), GEN, "p", &[ch('a')], None, now);
        p.on_echo_ack(&ep(), GEN, ack(5, 4));
        p.paint(&ep(), GEN, &s4, now);
        type_events(&mut p, &[ch('b')], &s4, now);
        assert!(p.paint(&ep(), GEN, &s4, now).cells.is_empty());
    }

    #[test]
    fn a_remembered_prompt_must_match_exactly_with_nothing_after_the_cursor() {
        let now = Instant::now();
        for (prompt, rows, cursor) in [
            // Another prompt, a password prompt, text after the cursor, the cursor elsewhere.
            ("root:~# ", ["l", "x", ""], None),
            ("Passwd: ", ["l", "x", ""], None),
            (PROMPT, ["l", "x", " z"], Some((8, 2))),
            (PROMPT, ["l", "x", ""], Some((7, 2))),
        ] {
            let (mut p, _) = confirmed_at(PROMPT, now);
            let mut frame = shell_with(4, prompt, &rows);
            if let (Some((x, y)), Some(shown)) = (cursor, frame.frame.cursor.as_mut()) {
                (shown.x, shown.y) = (x, y);
            }
            p.paint(&ep(), GEN, &frame, now);
            type_events(&mut p, &[ch('y')], &frame, now);
            let out = p.paint(&ep(), GEN, &frame, now);
            assert!(out.cells.is_empty(), "{prompt:?} {rows:?} {cursor:?}: {out:?}");
        }
    }

    #[test]
    fn a_short_prompt_is_never_remembered() {
        let now = Instant::now();
        for prompt in ["$ ", "> ", "abcd$ ", "    > "] {
            let (mut p, s4) = confirmed_at(prompt, now);
            assert!(remembered(&p).is_empty(), "{prompt:?}");
            type_events(&mut p, &[ch('y')], &s4, now);
            assert!(p.paint(&ep(), GEN, &s4, now).cells.is_empty(), "{prompt:?}");
        }
    }

    #[test]
    fn a_prompt_without_a_prompt_glyph_or_confirmed_by_a_mask_is_never_remembered() {
        let now = Instant::now();
        // A password prompt echoing for once: no prompt glyph ends it.
        let (p, _) = confirmed_at("Passwd: ", now);
        assert!(remembered(&p).is_empty());
        // A masked read at a shell-like prompt: the mask settles without proving echo.
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[enter()], &shell(1, &[""]), now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let s2 = shell(2, &["", ""]);
        p.paint(&ep(), GEN, &s2, now);
        type_events(&mut p, &[ch('*')], &s2, now);
        p.on_echo_ack(&ep(), GEN, ack(2, 3));
        let out = p.paint(&ep(), GEN, &shell(3, &["", "*"]), now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert!(remembered(&p).is_empty());
    }

    #[test]
    fn a_remembered_prompt_that_does_not_echo_is_forgotten() {
        let now = Instant::now();
        let (mut p, s4) = confirmed_at(PROMPT, now);
        // A no-echo read behind the very same prompt: the key shows until its ack.
        type_events(&mut p, &[ch('s')], &s4, now);
        assert_eq!(painted(&p.paint(&ep(), GEN, &s4, now)), vec![(8, 2, "s")]);
        p.on_echo_ack(&ep(), GEN, ack(5, 5));
        let s5 = shell(5, &["l", "x", ""]);
        let out = p.paint(&ep(), GEN, &s5, now);
        assert_eq!(out.judgments, vec![Judgment::Wrong]);
        assert!(out.cells.is_empty());
        assert!(remembered(&p).is_empty());
        // From now on what is typed there stays hidden.
        type_events(&mut p, &[ch('e')], &s5, now);
        assert!(p.paint(&ep(), GEN, &s5, now).cells.is_empty());
    }

    #[test]
    fn a_wrong_guess_in_a_later_epoch_does_not_forget_the_prompt() {
        let now = Instant::now();
        let (mut p, s4) = confirmed_at(PROMPT, now);
        // Shown on the strength of the prompt, and confirmed.
        type_events(&mut p, &[ch('y')], &s4, now);
        p.on_echo_ack(&ep(), GEN, ack(5, 5));
        let s5 = shell(5, &["l", "x", "y"]);
        assert_eq!(p.paint(&ep(), GEN, &s5, now).judgments, vec![Judgment::Confirmed]);
        // Enter; the command asks for a password, typed in the hidden epoch and judged wrong.
        type_events(&mut p, &[enter()], &s5, now);
        p.on_echo_ack(&ep(), GEN, ack(6, 6));
        let asking = surface(6, (3, 2), &line(0, 2, "pw:"));
        p.paint(&ep(), GEN, &asking, now);
        type_events(&mut p, &[ch('s')], &asking, now);
        p.on_echo_ack(&ep(), GEN, ack(7, 7));
        let out = p.paint(&ep(), GEN, &surface(7, (3, 2), &line(0, 2, "pw:")), now);
        assert_eq!(out.judgments, vec![Judgment::Wrong]);
        assert_eq!(remembered(&p), vec![PROMPT], "the shell prompt did nothing wrong");
    }

    #[test]
    fn only_the_latest_prompts_are_remembered() {
        let mut pane = PaneState::default();
        pane.remember("zero:~$ ".to_owned());
        for n in 0..MAX_PROMPTS {
            pane.remember(format!("host{n}:~$ "));
            pane.remember("host0:~$ ".to_owned());
        }
        assert_eq!(pane.prompts.len(), MAX_PROMPTS);
        assert!(!pane.prompts.contains(&"zero:~$ ".to_owned()));
        assert_eq!(pane.prompts[0], "host0:~$ ");
    }

    #[test]
    fn a_frozen_prediction_the_frame_contradicts_is_still_withdrawn() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(300));
        let s1 = surface(1, (2, 0), &line(0, 0, "$ "));
        type_events(&mut p, &[ch('l'), ch('s'), enter()], &s1, now);
        p.on_echo_ack(&ep(), GEN, ack(3, 2));
        let out = p.paint(&ep(), GEN, &surface(2, (2, 1), &line(0, 0, "$ **")), now);
        assert_eq!(out.judgments, vec![Judgment::Wrong]);
        assert!(out.cells.is_empty() && out.cursor.is_none());
        // And on the no-ack timeout (frames arrive, the ack does not).
        let mut p = predictor(PredictMode::On, Some(300));
        type_events(&mut p, &[ch('l'), ch('s'), enter()], &s1, now);
        let frame = |revision| surface(revision, (2, 0), &line(0, 0, "$ "));
        p.paint(&ep(), GEN, &frame(2), now + Duration::from_secs(2));
        let out = p.paint(&ep(), GEN, &frame(3), now + Duration::from_secs(4));
        assert_eq!(out.judgments, vec![Judgment::Timeout]);
        assert!(out.cells.is_empty() && out.cursor.is_none());
    }

    #[test]
    fn a_key_after_enter_stays_hidden_while_the_frozen_text_is_painted() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(300));
        let s1 = surface(1, (2, 0), &line(0, 0, "$ "));
        // A password typed right after Enter, before any echo.
        type_events(&mut p, &[ch('l'), ch('s'), enter(), ch('p'), ch('w')], &s1, now);
        let out = p.paint(&ep(), GEN, &s1, now);
        assert_eq!(painted(&out), vec![(2, 0, "l"), (3, 0, "s")]);
        p.on_echo_ack(&ep(), GEN, ack(3, 2));
        let mut cells = line(0, 0, "$ ls");
        cells.extend(line(0, 1, "pw:"));
        let s2 = surface(2, (3, 1), &cells);
        assert!(p.paint(&ep(), GEN, &s2, now).cells.is_empty());
        type_events(&mut p, &[ch('d')], &s2, now);
        let out = p.paint(&ep(), GEN, &s2, now);
        assert!(out.cells.is_empty() && out.cursor.is_none(), "{out:?}");
    }

    #[test]
    fn without_a_prompt_backspace_stops_where_the_epoch_began() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (3, 0), &line(0, 0, "abc"));
        assert!(!type_events(&mut p, &[backspace()], &s, now), "nothing typed yet");
        // The refusal broke the epoch; after it settles, typed text can be erased again.
        p.on_echo_ack(&ep(), GEN, ack(1, 1));
        assert!(type_events(&mut p, &[ch('d'), backspace()], &s, now));
        assert!(!type_events(&mut p, &[backspace()], &s, now));
    }

    #[test]
    fn arrows_and_mid_line_edits_shift_the_row() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (7, 0), &line(0, 0, "$ hello"));
        assert!(type_events(&mut p, &[left(), left(), left()], &s, now));
        // Cursor-only: no cells, the cursor moves.
        let out = p.paint(&ep(), GEN, &s, now);
        assert!(out.cells.is_empty());
        assert_eq!(out.cursor, Some((4, 0)));
        type_events(&mut p, &[ch('Z')], &s, now);
        let out = p.paint(&ep(), GEN, &s, now);
        assert_eq!(
            painted(&out),
            vec![(4, 0, "Z"), (5, 0, "l"), (6, 0, "l"), (7, 0, "o")]
        );
        assert_eq!(out.cursor, Some((5, 0)));
        type_events(&mut p, &[right(), right(), backspace()], &s, now);
        let out = p.paint(&ep(), GEN, &s, now);
        // "$ heZlo": the second 'l' was deleted and 'o' moved left.
        assert_eq!(
            painted(&out),
            vec![(4, 0, "Z"), (5, 0, "l"), (6, 0, "o"), (7, 0, " ")]
        );
        assert_eq!(out.cursor, Some((6, 0)));
        // Right stops at the end of the text.
        assert!(type_events(&mut p, &[right()], &s, now));
        assert!(!type_events(&mut p, &[right()], &s, now));
        // The server agrees: one ack for all of it.
        p.on_echo_ack(&ep(), GEN, ack(9, 2));
        let done = surface(2, (7, 0), &line(0, 0, "$ heZlo"));
        let out = p.paint(&ep(), GEN, &done, now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert!(!p.any_prediction(&ep()));
    }

    #[test]
    fn home_end_and_the_control_keys_move_the_cursor_within_the_line() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (7, 0), &line(0, 0, "$ hello"));
        let cursor_after = |p: &mut Predictor, key: ClientPaneInputEvent| {
            type_events(p, &[key], &s, now);
            let out = p.paint(&ep(), GEN, &s, now);
            assert!(out.cells.is_empty(), "a cursor move changes no cell: {out:?}");
            out.cursor
        };
        assert_eq!(cursor_after(&mut p, home()), Some((2, 0)));
        assert_eq!(cursor_after(&mut p, left()), Some((2, 0)), "absorbed at the prompt");
        assert_eq!(cursor_after(&mut p, ctrl('f')), Some((3, 0)));
        assert_eq!(cursor_after(&mut p, ctrl('b')), Some((2, 0)));
        assert_eq!(cursor_after(&mut p, end()), Some((7, 0)));
        assert_eq!(cursor_after(&mut p, ctrl('a')), Some((2, 0)));
        assert_eq!(cursor_after(&mut p, ctrl('e')), Some((7, 0)));
        // None of it broke the epoch: typing after a move goes through the mid-line path.
        type_events(&mut p, &[home(), ch('Z')], &s, now);
        let out = p.paint(&ep(), GEN, &s, now);
        assert_eq!(painted(&out).first(), Some(&(2, 0, "Z")));
        assert_eq!(out.cursor, Some((3, 0)));
        // The server agrees: one ack for all of it.
        p.on_echo_ack(&ep(), GEN, ack(9, 2));
        let done = surface(2, (3, 0), &line(0, 0, "$ Zhello"));
        assert_eq!(p.paint(&ep(), GEN, &done, now).judgments, vec![Judgment::Confirmed]);
        // A server that put the cursor elsewhere (another key binding) is a wrong guess.
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[home()], &s, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let stayed = surface(2, (7, 0), &line(0, 0, "$ hello"));
        assert_eq!(p.paint(&ep(), GEN, &stayed, now).judgments, vec![Judgment::Wrong]);
    }

    #[test]
    fn right_at_the_end_of_typed_text_is_absorbed() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (2, 0), &line(0, 0, "$ "));
        // Typed at the end: where the text ends is known, trailing blank included.
        type_events(&mut p, &[ch('a'), ch(' '), left(), right()], &s, now);
        assert!(!type_events(&mut p, &[right()], &s, now), "nothing changes");
        assert!(!type_events(&mut p, &[ctrl('f')], &s, now));
        assert_eq!(p.paint(&ep(), GEN, &s, now).cursor, Some((4, 0)));
        // Not a break: typing goes on, and End knows the end too.
        assert!(type_events(&mut p, &[ch('b'), home(), end()], &s, now));
        let out = p.paint(&ep(), GEN, &s, now);
        assert_eq!((text_of(&out), out.cursor), (vec![(2, 0, "a"), (4, 0, "b")], Some((5, 0))));
        // On a settled line too, to the end the frame shows. Had blanks been typed after it,
        // the cursor is put right when the frame comes: nothing is withdrawn or hidden.
        let mut p = predictor(PredictMode::On, Some(100));
        let settled = surface(1, (4, 0), &line(0, 0, "$ ab"));
        assert!(!type_events(&mut p, &[right()], &settled, now));
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let moved = surface(2, (5, 0), &line(0, 0, "$ ab"));
        assert_eq!(p.paint(&ep(), GEN, &moved, now).judgments, vec![Judgment::Wrong]);
        assert!(type_events(&mut p, &[ch('x')], &moved, now));
        assert_eq!(text_of(&p.paint(&ep(), GEN, &moved, now)), vec![(5, 0, "x")], "still shown");
    }

    #[test]
    fn a_misplaced_cursor_does_not_pause_the_pane() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        // Left, five times over: each time the application leaves the cursor where it was.
        for round in 0..5u64 {
            let s = surface(round + 1, (7, 0), &line(0, 0, "$ hello"));
            assert!(type_events(&mut p, &[left()], &s, now), "round {round}");
            p.on_echo_ack(&ep(), GEN, ack(round + 1, round + 2));
            let stayed = surface(round + 2, (7, 0), &line(0, 0, "$ hello"));
            assert_eq!(p.paint(&ep(), GEN, &stayed, now).judgments, vec![Judgment::Wrong]);
        }
    }

    #[test]
    fn a_line_break_key_is_an_edit_in_a_box_and_enter_on_a_shell_line() {
        let shift_enter = key_with(ClientKeyCode::Enter, 1, ClientKeyKind::Press);
        let alt_enter = key_with(ClientKeyCode::Enter, 4, ClientKeyKind::Press);
        for key in [ctrl('j'), shift_enter, alt_enter] {
            assert_eq!(classify(&key), InputClass::Newline, "{key:?}");
            // On a shell line: the cursor goes to the next row and the epoch after it is hidden.
            let now = Instant::now();
            let mut p = predictor(PredictMode::On, Some(100));
            let s1 = surface(1, (4, 0), &line(0, 0, "$ ls"));
            assert!(type_events(&mut p, std::slice::from_ref(&key), &s1, now));
            assert_eq!(p.paint(&ep(), GEN, &s1, now).cursor, Some((0, 1)));
            p.on_echo_ack(&ep(), GEN, ack(1, 2));
            let s2 = surface(2, (2, 1), &line(0, 1, "$ "));
            p.paint(&ep(), GEN, &s2, now);
            type_events(&mut p, &[ch('x')], &s2, now);
            assert!(p.paint(&ep(), GEN, &s2, now).cells.is_empty(), "hidden after it");
        }
    }

    #[test]
    fn end_after_a_mid_line_insert_survives_a_partial_confirmation() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (5, 0), &line(0, 0, "$ hey"));
        type_events(&mut p, &[home(), ch('i'), end(), ch('j')], &s, now);
        assert_eq!(p.paint(&ep(), GEN, &s, now).cursor, Some((7, 0)));
        // The frame after "i": End and "j" are replayed onto it, to the same places.
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        let out = p.paint(&ep(), GEN, &surface(2, (3, 0), &line(0, 0, "$ ihey")), now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
        assert_eq!((text_of(&out), out.cursor), (vec![(6, 0, "j")], Some((7, 0))));
        p.on_echo_ack(&ep(), GEN, ack(4, 3));
        let out = p.paint(&ep(), GEN, &surface(3, (7, 0), &line(0, 0, "$ iheyj")), now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed]);
    }

    #[test]
    fn blanks_typed_at_the_end_of_the_line_are_part_of_it() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        // "$ ab " with the cursor after the trailing space, which no frame can show.
        let s = surface(1, (5, 0), &line(0, 0, "$ ab"));
        type_events(&mut p, &[left(), left(), right(), right()], &s, now);
        assert_eq!(p.paint(&ep(), GEN, &s, now).cursor, Some((5, 0)), "back over the blank");
        type_events(&mut p, &[home(), end()], &s, now);
        assert_eq!(p.paint(&ep(), GEN, &s, now).cursor, Some((5, 0)), "End goes where it was");
        // And that survives a partial confirmation.
        p.on_echo_ack(&ep(), GEN, ack(5, 2));
        let out = p.paint(&ep(), GEN, &surface(2, (2, 0), &line(0, 0, "$ ab")), now);
        assert_eq!((out.judgments, out.cursor), (vec![Judgment::Confirmed], Some((5, 0))));
    }

    #[test]
    fn home_and_end_are_not_guessed_where_the_line_start_is_unknown() {
        let now = Instant::now();
        for key in [home(), end(), ctrl('a'), ctrl('e')] {
            // No prompt on the row (a full-screen editor, a pager): where text starts is not
            // known, and the key may mean anything.
            let mut p = predictor(PredictMode::On, Some(100));
            let bare = surface(1, (3, 0), &line(0, 0, "abc"));
            assert!(!type_events(&mut p, std::slice::from_ref(&key), &bare, now));
            assert!(p.paint(&ep(), GEN, &bare, now).cursor.is_none());
            assert!(!type_events(&mut p, &[ch('x')], &bare, now), "the epoch broke");
        }
        // End would accept a suggestion shown after the text.
        let mut p = predictor(PredictMode::On, Some(100));
        let mut s = surface(1, (4, 0), &line(0, 0, "$ git st"));
        for cell in &mut s.frame.cells[4..8] {
            cell.fg = 0x01_00_00_08;
        }
        assert!(!type_events(&mut p, &[end()], &s, now));
        let mut p = predictor(PredictMode::On, Some(100));
        assert!(!type_events(&mut p, &[right()], &s, now));
    }

    #[test]
    fn a_cursor_move_reveals_a_hidden_epoch_only_over_text_that_reads_as_text() {
        let now = Instant::now();
        for (text, key, to, reveals) in [
            // The cursor did cross characters of a line of text: the field shows what is typed.
            ("$ ab", home(), 2, true),
            ("$ ab", ctrl('b'), 3, true),
            ("$ ab", left(), 3, true),
            // Nothing crossed (already at the end), a mask, or one glyph repeated: no proof.
            ("$ ab", end(), 4, false),
            ("$ **", left(), 3, false),
            ("$ ••", home(), 2, false),
            ("$ xx", left(), 3, false),
        ] {
            let mut p = predictor(PredictMode::On, Some(100));
            type_events(&mut p, &[enter()], &surface(1, (0, 0), &[]), now);
            p.on_echo_ack(&ep(), GEN, ack(1, 2));
            let s = surface(2, (4, 1), &line(0, 1, text));
            p.paint(&ep(), GEN, &s, now);
            type_events(&mut p, std::slice::from_ref(&key), &s, now);
            let out = p.paint(&ep(), GEN, &s, now);
            assert!(out.cursor.is_none() && out.cells.is_empty(), "hidden: {out:?}");
            // The frame shows exactly the predicted position.
            p.on_echo_ack(&ep(), GEN, ack(2, 3));
            let moved = surface(3, (to, 1), &line(0, 1, text));
            let out = p.paint(&ep(), GEN, &moved, now);
            assert!(!out.judgments.contains(&Judgment::Wrong), "{text} {key:?}: {out:?}");
            type_events(&mut p, &[left()], &moved, now);
            let shown = p.paint(&ep(), GEN, &moved, now).cursor.is_some();
            assert_eq!(shown, reveals, "{text} {key:?}");
        }
        // A frame with the cursor elsewhere proves nothing either: wrong, and still hidden.
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[enter()], &surface(1, (0, 0), &[]), now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let s = surface(2, (4, 1), &line(0, 1, "$ ab"));
        p.paint(&ep(), GEN, &s, now);
        type_events(&mut p, &[left()], &s, now);
        p.on_echo_ack(&ep(), GEN, ack(2, 3));
        let stayed = surface(3, (4, 1), &line(0, 1, "$ ab"));
        p.paint(&ep(), GEN, &stayed, now);
        type_events(&mut p, &[left()], &stayed, now);
        assert!(p.paint(&ep(), GEN, &stayed, now).cursor.is_none());
    }

    #[test]
    fn a_mid_line_insert_that_would_reflow_breaks_the_epoch() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (W - 1, 0), &line(0, 0, "$ abcdefgh"));
        assert!(type_events(&mut p, &[left()], &s, now));
        assert!(!type_events(&mut p, &[ch('x')], &s, now));
    }

    #[test]
    fn wide_graphemes_move_and_erase_whole() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (5, 0), &[(0, 0, "$"), (1, 0, " "), (2, 0, "世"), (3, 0, ""), (4, 0, "a")]);
        type_events(&mut p, &[left(), left()], &s, now);
        assert_eq!(p.paint(&ep(), GEN, &s, now).cursor, Some((2, 0)));
        type_events(&mut p, &[right()], &s, now);
        assert_eq!(p.paint(&ep(), GEN, &s, now).cursor, Some((4, 0)));
        type_events(&mut p, &[backspace()], &s, now);
        let out = p.paint(&ep(), GEN, &s, now);
        assert_eq!(painted(&out), vec![(2, 0, "a"), (3, 0, " "), (4, 0, " ")]);
        assert_eq!(out.cursor, Some((2, 0)));
    }

    #[test]
    fn a_suggestion_after_the_cursor_is_overwritten_not_shifted() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        // fish: "$ gi" typed, "t st" suggested in grey (ANSI 8).
        let mut s = surface(1, (4, 0), &line(0, 0, "$ git st"));
        for cell in &mut s.frame.cells[4..8] {
            cell.fg = 0x01_00_00_08;
        }
        // In a style not seen typed over before: this key is not guessed, its echo tells.
        assert!(!type_events(&mut p, &[ch('t')], &s, now));
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        let mut s2 = surface(2, (5, 0), &line(0, 0, "$ git status"));
        for cell in &mut s2.frame.cells[5..12] {
            cell.fg = 0x01_00_00_08;
        }
        p.paint(&ep(), GEN, &s2, now);
        type_events(&mut p, &[ch(' ')], &s2, now);
        assert_eq!(painted(&p.paint(&ep(), GEN, &s2, now)), vec![(5, 0, " ")]);
        // Right would accept the suggestion and Backspace changes it: neither is modeled.
        assert!(!type_events(&mut p, &[backspace()], &s2, now));
        assert!(!type_events(&mut p, &[right()], &s2, now));
    }

    #[test]
    fn a_right_prompt_is_not_shifted_by_typing() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        // zsh RPROMPT "ok" at the far right, past a gap.
        let s = surface(1, (3, 0), &[(0, 0, "%"), (1, 0, " "), (2, 0, "a"), (8, 0, "o"), (9, 0, "k")]);
        type_events(&mut p, &[ch('b')], &s, now);
        assert_eq!(painted(&p.paint(&ep(), GEN, &s, now)), vec![(3, 0, "b")]);
    }

    #[test]
    fn a_cursor_off_the_predicted_position_is_wrong() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (7, 0), &line(0, 0, "$ hello"));
        type_events(&mut p, &[left()], &s, now);
        p.on_echo_ack(&ep(), GEN, ack(1, 2));
        // The cells hold (none changed) but the application left the cursor at the end.
        let out = p.paint(&ep(), GEN, &surface(2, (7, 0), &line(0, 0, "$ hello")), now);
        assert_eq!(out.judgments, vec![Judgment::Wrong]);
    }

    #[test]
    fn typing_to_the_right_edge_confirms_with_the_cursor_parked_on_the_last_column() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s = surface(1, (W - 3, 0), &[]);
        type_events(&mut p, &[ch('a'), ch('b'), ch('c')], &s, now);
        p.on_echo_ack(&ep(), GEN, ack(3, 2));
        let edge = surface(2, (W - 1, 0), &[(W - 3, 0, "a"), (W - 2, 0, "b"), (W - 1, 0, "c")]);
        let out = p.paint(&ep(), GEN, &edge, now);
        assert_eq!(out.judgments, vec![Judgment::Confirmed], "'c' was not guessed; the rest held");
    }

    /// Enter on a fresh predictor, acked: the cursor is on (0, 1) of a blank surface and the
    /// epoch is hidden.
    fn hidden_epoch_at_row_1(now: Instant) -> Predictor {
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[enter()], &surface(1, (0, 0), &[]), now);
        p.on_echo_ack(&ep(), GEN, ack(1, 1));
        p
    }

    #[test]
    fn a_typed_then_erased_character_at_a_no_echo_prompt_never_reveals() {
        let now = Instant::now();
        let mut p = hidden_epoch_at_row_1(now);
        let s1 = surface(1, (0, 1), &[]);
        // 'a' + Backspace render together: the frame matches (blank, cursor home) but the 'a'
        // no longer shows, so nothing proves echo.
        type_events(&mut p, &[ch('a'), backspace()], &s1, now);
        p.on_echo_ack(&ep(), GEN, ack(3, 2));
        let s2 = surface(2, (0, 1), &[]);
        assert_eq!(p.paint(&ep(), GEN, &s2, now).judgments, vec![Judgment::Confirmed]);
        type_events(&mut p, &[ch('s')], &s2, now);
        assert!(p.paint(&ep(), GEN, &s2, now).cells.is_empty(), "the secret stays hidden");
    }

    #[test]
    fn edits_without_typed_text_never_reveal() {
        let now = Instant::now();
        // (The text is a mask: cursor keys over it prove nothing either.)
        let s = surface(2, (4, 1), &line(0, 1, "$ **"));
        for keys in [vec![backspace()], vec![left()], vec![left(), right()]] {
            let mut p = predictor(PredictMode::On, Some(100));
            type_events(&mut p, &[enter()], &surface(1, (0, 0), &[]), now);
            p.on_echo_ack(&ep(), GEN, ack(1, 2));
            assert!(type_events(&mut p, &keys, &s, now));
            let seq = 1 + u64::try_from(keys.len()).unwrap();
            p.on_echo_ack(&ep(), GEN, ack(seq, 3));
            let echoed = match keys.len() {
                1 if keys[0] == backspace() => surface(3, (3, 1), &line(0, 1, "$ *")),
                1 => surface(3, (3, 1), &line(0, 1, "$ **")),
                _ => surface(3, (4, 1), &line(0, 1, "$ **")),
            };
            assert_eq!(
                p.paint(&ep(), GEN, &echoed, now).judgments,
                vec![Judgment::Confirmed]
            );
            type_events(&mut p, &[ch('x')], &echoed, now);
            assert!(p.paint(&ep(), GEN, &echoed, now).cells.is_empty(), "{keys:?}");
        }
    }

    #[test]
    fn coalesced_echo_reveals_at_once() {
        let now = Instant::now();
        let mut p = hidden_epoch_at_row_1(now);
        let s1 = surface(1, (0, 1), &[]);
        type_events(&mut p, &[ch('a'), ch('b'), ch('c')], &s1, now);
        // The ack names 'a' only, but the frame already shows "ab" with the cursor behind it.
        p.on_echo_ack(&ep(), GEN, ack(2, 2));
        let s2 = surface(2, (2, 1), &line(0, 1, "ab"));
        let out = p.paint(&ep(), GEN, &s2, now);
        assert_eq!(painted(&out), vec![(2, 1, "c")], "revealed: 'c' is painted");
    }

    #[test]
    fn an_out_of_band_cursor_jump_clears_before_the_ack() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a'), ch('b')], &s1, now);
        assert_eq!(painted(&p.paint(&ep(), GEN, &s1, now)).len(), 2);
        // A frame partway through (the server applied 'a') is consistent: nothing changes.
        let partial = surface(2, (1, 0), &[(0, 0, "a")]);
        let out = p.paint(&ep(), GEN, &partial, now);
        assert_eq!(painted(&out), vec![(0, 0, "a"), (1, 0, "b")]);
        // So is a frame the keys have not reached yet.
        let unchanged = surface(3, (0, 0), &[(5, 2, "x")]);
        assert!(out.judgments.is_empty());
        assert_eq!(p.paint(&ep(), GEN, &unchanged, now).cells.len(), 2);
        // Nor one with the cursor ahead of cells that have not caught up (render backpressure).
        let lagging = surface(4, (2, 0), &[(0, 0, "a")]);
        let out = p.paint(&ep(), GEN, &lagging, now);
        assert!(out.judgments.is_empty(), "{out:?}");
        // A dialog moves the cursor away: cleared at once, no ack needed.
        let dialog = surface(5, (3, 2), &line(0, 2, "OK?"));
        let out = p.paint(&ep(), GEN, &dialog, now);
        assert!(out.cells.is_empty());
        assert_eq!(out.judgments, vec![Judgment::Wrong]);
        assert!(!p.any_prediction(&ep()));
        // A vanished cursor (a loading screen) clears too.
        let mut p = predictor(PredictMode::On, Some(100));
        type_events(&mut p, &[ch('a')], &s1, now);
        let hidden = surface_with(2, None, rect(0, 0, W, 3), &[]);
        assert_eq!(p.paint(&ep(), GEN, &hidden, now).judgments, vec![Judgment::Wrong]);
    }

    #[test]
    fn an_unmodeled_key_in_flight_defers_to_the_ack() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        // "ab" then Enter: the cursor moves to row 1, which the model never predicted.
        type_events(&mut p, &[ch('a'), ch('b'), enter()], &s1, now);
        let entered = surface(2, (0, 1), &line(0, 0, "ab"));
        let out = p.paint(&ep(), GEN, &entered, now);
        assert!(out.judgments.is_empty(), "not out of band: {out:?}");
        p.on_echo_ack(&ep(), GEN, ack(3, 2));
        assert_eq!(p.paint(&ep(), GEN, &entered, now).judgments, vec![Judgment::Confirmed]);
    }

    #[test]
    fn a_key_typed_without_a_surface_stops_prediction_until_settled() {
        let now = Instant::now();
        let mut p = predictor(PredictMode::On, Some(100));
        let s1 = surface(1, (0, 0), &[]);
        type_events(&mut p, &[ch('a')], &s1, now);
        assert!(!p.tap(&ep(), GEN, "p", &[ch('b')], None, now));
        // 'c' would land at column 1, where 'b' went: not predicted.
        assert!(!type_events(&mut p, &[ch('c')], &s1, now));
    }

    type Cursor = (u16, u16);
    type Cell<'a> = (u16, u16, &'a str);

    /// Drives one pane on row 0 of a blank surface through acked rounds.
    struct Rounds {
        p: Predictor,
        seq: u64,
        revision: u64,
    }

    impl Rounds {
        fn new() -> Rounds {
            Rounds {
                p: predictor(PredictMode::On, Some(100)),
                seq: 0,
                revision: 1,
            }
        }

        /// Types `key` on `before`, then acks it with `after` (cursor, cells) as the frame.
        fn key(
            &mut self,
            key: char,
            before: &PaneSurfaceFrame,
            after: (Cursor, &[Cell<'_>]),
            t: Instant,
        ) -> (bool, PaintOutput) {
            let predicted = type_events(&mut self.p, &[ch(key)], before, t);
            let shown = self.p.paint(&ep(), GEN, before, t);
            self.seq += 1;
            self.revision += 1;
            self.p.on_echo_ack(&ep(), GEN, ack(self.seq, self.revision));
            let frame = surface(self.revision, after.0, after.1);
            self.p.paint(&ep(), GEN, &frame, t);
            (predicted, shown)
        }

        /// 'a' echoes (revealing the epoch), then a visible 'b' is erased instead of echoed.
        /// False when the pane predicted nothing.
        fn withdraw_visible(&mut self, t: Instant) -> bool {
            let blank = surface(self.revision, (0, 0), &[]);
            let (predicted, _) = self.key('a', &blank, ((1, 0), &[(0, 0, "a")]), t);
            if !predicted {
                return false;
            }
            let typed = surface(self.revision, (1, 0), &[(0, 0, "a")]);
            let (_, shown) = self.key('b', &typed, ((0, 0), &[]), t);
            assert_eq!(painted(&shown), vec![(1, 0, "b")], "visible before withdrawn");
            true
        }

        /// A hidden probe: 'a' is not echoed at all.
        fn withdraw_hidden(&mut self, t: Instant) -> bool {
            let blank = surface(self.revision, (0, 0), &[]);
            let (predicted, shown) = self.key('a', &blank, ((0, 0), &[]), t);
            assert!(shown.cells.is_empty());
            predicted
        }
    }

    #[test]
    fn repeated_visible_withdrawals_pause_the_pane() {
        let now = Instant::now();
        let at = |ms: u64| now + Duration::from_millis(ms);
        let mut r = Rounds::new();
        for round in 0..4 {
            assert!(r.withdraw_visible(at(round * 2000)), "round {round}");
        }
        // Four in 10 s: the pane is paused for 15 s.
        assert!(!r.withdraw_visible(at(7000)));
        assert!(!r.withdraw_visible(at(20_000)));
        assert!(r.withdraw_visible(at(21_000)));
        // Spread out, withdrawals never trip it.
        let mut r = Rounds::new();
        for round in 0..8 {
            assert!(r.withdraw_visible(at(round * 4000)), "round {round}");
        }
    }

    #[test]
    fn hidden_probes_never_pause_the_pane() {
        let now = Instant::now();
        let mut r = Rounds::new();
        // A password typed into a no-echo prompt: hidden guesses, all wrong, none painted.
        type_events(&mut r.p, &[enter()], &surface(1, (0, 0), &[]), now);
        r.seq += 1;
        r.p.on_echo_ack(&ep(), GEN, ack(r.seq, r.revision));
        for _ in 0..6 {
            assert!(r.withdraw_hidden(now));
        }
        assert!(r.withdraw_visible(now), "not paused");
    }

    #[test]
    fn a_resize_lifts_the_pause() {
        let now = Instant::now();
        let mut r = Rounds::new();
        for _ in 0..4 {
            assert!(r.withdraw_visible(now));
        }
        let blank = surface(r.revision, (0, 0), &[]);
        assert!(!type_events(&mut r.p, &[ch('a')], &blank, now), "paused");
        r.seq += 1;
        r.revision += 1;
        r.p.on_echo_ack(&ep(), GEN, ack(r.seq, r.revision));
        let resized = surface_with(r.revision, Some((1, 0)), rect(0, 0, 8, 3), &[(0, 0, "a")]);
        assert!(type_events(&mut r.p, &[ch('b')], &resized, now), "resumed");
    }

    #[test]
    fn echo_constants_are_stable() {
        assert_eq!(ECHO_ACK_KIND, "x-mosh.echo-ack.v1");
        assert_eq!(ECHO_SUBSCRIBE_KIND, "x-mosh.echo-subscribe.v1");
        assert_eq!(ECHO_CAPABILITY, "x-mosh-echo-v1");
    }
}
