//! Golden synthetic frames of the observed agents' input boxes (design §2) and the soft-wrap,
//! placeholder and software-cursor paths they drive, plus adversarial non-boxes.

use super::field::{detect, effective_cursor, CursorSource, FillCursor, GrowthDir, InputField, WrapMode};
use super::*;
use crate::protocol::{
    CellData, CursorState, FrameData, PaneSurfaceScrollMetrics, SurfaceGraphicsScene,
};

const GEN: u64 = 3;
const W: u16 = 40;
const DIM: u16 = ratatui::style::Modifier::DIM.bits();
const REVERSED: u16 = ratatui::style::Modifier::REVERSED.bits();
const DARK_GRAY: u32 = 0x00_00_00_09;
const CODEX_BAND: u32 = 0x02_37_36_34;
const OPENCODE_CANVAS: u32 = 0x02_0A_0A_0A;
const OPENCODE_CARD: u32 = 0x02_1E_1E_1E;
const OPENCODE_HINT: u32 = 0x02_80_80_80;

/// A pane-sized grid of styled cells and a cursor, built row by row.
#[derive(Clone)]
pub(super) struct Screen {
    width: u16,
    height: u16,
    cells: Vec<CellData>,
    cursor: (u16, u16),
    visible: bool,
    scroll: u64,
}

impl Screen {
    fn new(height: u16, bg: u32) -> Screen {
        Screen::sized(W, height, bg)
    }

    pub(super) fn sized(width: u16, height: u16, bg: u32) -> Screen {
        Screen {
            width,
            height,
            cells: vec![styled(" ", 0, bg, 0); usize::from(width) * usize::from(height)],
            cursor: (0, 0),
            visible: true,
            scroll: 0,
        }
    }

    pub(super) fn at(&mut self, x: u16, y: u16) -> &mut CellData {
        &mut self.cells[usize::from(y) * usize::from(self.width) + usize::from(x)]
    }

    /// `text` from column `x` on row `y`, one cell per char, keeping each cell's background.
    pub(super) fn text(mut self, x: u16, y: u16, text: &str, fg: u32, modifier: u16) -> Screen {
        for (column, c) in (x..self.width).zip(text.chars()) {
            let cell = self.at(column, y);
            cell.symbol = c.to_string();
            cell.fg = fg;
            cell.modifier = modifier;
        }
        self
    }

    pub(super) fn rule(self, y: u16) -> Screen {
        let rule = "─".repeat(usize::from(self.width));
        self.text(0, y, &rule, DARK_GRAY, 0)
    }

    pub(super) fn bg(mut self, columns: std::ops::Range<u16>, rows: std::ops::RangeInclusive<u16>, bg: u32) -> Screen {
        for y in rows {
            for x in columns.clone() {
                self.at(x, y).bg = bg;
            }
        }
        self
    }

    pub(super) fn cursor(mut self, x: u16, y: u16) -> Screen {
        self.cursor = (x, y);
        self
    }

    pub(super) fn hidden(mut self) -> Screen {
        self.visible = false;
        self
    }

    pub(super) fn reverse(mut self, x: u16, y: u16) -> Screen {
        self.at(x, y).modifier |= REVERSED;
        self
    }

    pub(super) fn surface(&self, revision: u64) -> PaneSurfaceFrame {
        let inner = SurfaceRect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        };
        PaneSurfaceFrame {
            boot_id: "boot".into(),
            projection_revision: 1,
            surface_revision: revision,
            frame: FrameData {
                cells: self.cells.clone(),
                width: self.width,
                height: self.height,
                cursor: Some(CursorState {
                    x: self.cursor.0,
                    y: self.cursor.1,
                    visible: self.visible,
                    shape: 0,
                }),
                hyperlinks: Vec::new(),
                graphics: Vec::new(),
            },
            panes: vec![PaneSurfacePane {
                pane_id: "p".into(),
                content_revision: 1,
                rect: inner,
                inner_rect: inner,
                scrollbar_rect: None,
                scroll: (self.scroll > 0).then_some(PaneSurfaceScrollMetrics {
                    offset_from_bottom: self.scroll,
                    max_offset_from_bottom: self.scroll,
                    viewport_rows: u64::from(self.height),
                }),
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
}

fn styled(symbol: &str, fg: u32, bg: u32, modifier: u16) -> CellData {
    CellData {
        symbol: symbol.to_owned(),
        fg,
        bg,
        modifier,
        skip: false,
        hyperlink: None,
    }
}

fn field_of(surface: &PaneSurfaceFrame) -> Option<InputField> {
    let pane = &surface.panes[0];
    let cursor = effective_cursor(surface, pane)?;
    detect(surface, pane, cursor, &field::WrapCalibration::default(), &field::Look::default())
}

fn predictor() -> Predictor {
    let mut predictor = Predictor::new(PredictMode::On);
    predictor.on_link(&ClientEndpointId::Local, GEN, Some(100), true);
    predictor
}

fn key(c: char) -> ClientPaneInputEvent {
    ClientPaneInputEvent::Key {
        code: ClientKeyCode::Char(c),
        modifiers: 0,
        kind: ClientKeyKind::Press,
        repeat_count: 1,
        shifted_codepoint: None,
        generated_text: None,
        tracks_release: false,
        physical_key_id: None,
        windows_record: None,
    }
}

fn backspace() -> ClientPaneInputEvent {
    ClientPaneInputEvent::Key {
        code: ClientKeyCode::Backspace,
        modifiers: 0,
        kind: ClientKeyKind::Press,
        repeat_count: 1,
        shifted_codepoint: None,
        generated_text: None,
        tracks_release: false,
        physical_key_id: None,
        windows_record: None,
    }
}

fn typed(text: &str) -> Vec<ClientPaneInputEvent> {
    text.chars().map(key).collect()
}

fn tap(p: &mut Predictor, events: &[ClientPaneInputEvent], surface: &PaneSurfaceFrame) -> bool {
    p.tap(&ClientEndpointId::Local, GEN, "p", events, Some(surface), Instant::now())
}

fn paint(p: &mut Predictor, surface: &PaneSurfaceFrame) -> PaintOutput {
    p.paint(&ClientEndpointId::Local, GEN, surface, Instant::now())
}

fn ack(p: &mut Predictor, seq: u64, revision: u64) {
    p.on_echo_ack(
        &ClientEndpointId::Local,
        GEN,
        EchoAck {
            pane_id: "p".into(),
            input_seq: seq,
            surface_revision: revision,
        },
    );
}

/// The painted cells that are not blank, as (x, y, symbol).
fn text_cells(output: &PaintOutput) -> Vec<(u16, u16, &str)> {
    output
        .cells
        .iter()
        .filter(|cell| cell.symbol != " ")
        .map(|cell| (cell.x, cell.y, cell.symbol.as_str()))
        .collect()
}

fn cell_at(output: &PaintOutput, x: u16, y: u16) -> Option<&PaintCell> {
    output.cells.iter().find(|cell| (cell.x, cell.y) == (x, y))
}

/// Claude Code: `─` rules, `❯` + NBSP prompt, a hint footer, blank rows below (grows down).
fn claude(text: &str) -> Screen {
    let width = u16::try_from(text.chars().count()).unwrap();
    Screen::new(12, 0)
        .text(0, 0, "earlier output", 0, 0)
        .rule(1)
        .text(0, 2, "❯\u{a0}", 0, 0)
        .text(2, 2, text, 0, 0)
        .rule(3)
        .text(2, 4, "? for shortcuts", DARK_GRAY, 0)
        .cursor(2 + width, 2)
}

#[test]
fn claude_box_is_a_word_wrapping_rule_box_growing_down() {
    let field = field_of(&claude("").surface(1)).expect("box");
    assert_eq!(field.framing, FramingKind::RuleBox);
    assert_eq!((field.top, field.bottom), (2, 2));
    assert_eq!((field.left, field.cont_left, field.wrap_right), (2, 2, W - 2));
    assert!(!field.wrap_exact);
    assert_eq!((field.chrome_top, field.chrome_bottom), (1, 4));
    assert_eq!(field.wrap_mode, WrapMode::Word);
    assert_eq!(field.growth, GrowthDir::Down);
    assert_eq!(field.fill, FillCursor::Unknown);
    assert!(!field.placeholder);
}

#[test]
fn claude_typing_paints_styled_cells_on_the_box() {
    let mut p = predictor();
    let s = claude("").surface(1);
    assert!(tap(&mut p, &typed("hi"), &s));
    let out = paint(&mut p, &s);
    assert_eq!(text_cells(&out), vec![(2, 2, "h"), (3, 2, "i")]);
    let style = cell_at(&out, 2, 2).unwrap().style.expect("framed cells carry a style");
    assert_eq!((style.fg, style.bg, style.modifier), (0, 0, 0));
    assert_eq!(out.cursor, Some((4, 2)));
    ack(&mut p, 2, 2);
    let out = paint(&mut p, &claude("hi").surface(2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
    assert!(!p.any_prediction(&ClientEndpointId::Local));
}

#[test]
fn enter_in_an_agent_box_is_not_predicted() {
    let mut p = predictor();
    let s = claude("hi").surface(1);
    let mut enter = key('x');
    if let ClientPaneInputEvent::Key { code, .. } = &mut enter {
        *code = ClientKeyCode::Enter;
    }
    // Settled text, then typed text still in flight: Enter submits or breaks the line.
    assert!(!tap(&mut p, std::slice::from_ref(&enter), &s));
    assert!(paint(&mut p, &s).cursor.is_none());
    let mut p = predictor();
    tap(&mut p, &typed("!"), &s);
    tap(&mut p, &[enter], &s);
    assert_eq!(paint(&mut p, &s).cursor, Some((5, 2)), "frozen after the typed text");
}

/// Claude's box after wrapping: content rows 2..=`rows.len() + 1`, each `rows[i]` from
/// column 2, the cursor at `cursor`.
fn claude_rows(rows: &[&str], cursor: (u16, u16)) -> Screen {
    let mut screen = Screen::new(12, 0)
        .text(0, 0, "earlier output", 0, 0)
        .rule(1)
        .text(0, 2, "❯\u{a0}", 0, 0);
    let mut y = 2;
    for row in rows {
        screen = screen.text(2, y, row, 0, 0);
        y += 1;
    }
    screen
        .rule(y)
        .text(2, y + 1, "? for shortcuts", DARK_GRAY, 0)
        .cursor(cursor.0, cursor.1)
}

/// 33 letters and a space: from column 2 the cursor lands on column 36.
fn words() -> String {
    format!("{} ", "x".repeat(33))
}

#[test]
fn an_unseen_box_stops_short_of_its_edge_and_its_first_wrap_is_dropped_not_withdrawn() {
    let field = field_of(&claude("").surface(1)).unwrap();
    assert_eq!((field.wrap_right, field.wrap_exact), (W - 2, false));
    let mut p = predictor();
    let base = words();
    let s = claude(&base).surface(1);
    // Claude wraps at pane_w - 2: "cc" ends at that floor; "d" goes unpredicted.
    assert!(tap(&mut p, &typed("cc"), &s));
    tap(&mut p, &typed("d"), &s);
    let out = paint(&mut p, &s);
    assert_eq!(text_cells(&out), vec![(36, 2, "c"), (37, 2, "c")]);
    // "d" wrapped the word "ccd" to a new row.
    let wrapped = claude_rows(&[&base, "ccd"], (5, 3)).surface(2);
    ack(&mut p, 3, 2);
    let out = paint(&mut p, &wrapped);
    assert!(out.judgments.is_empty(), "reflowed, not wrong: {:?}", out.judgments);
    assert!(out.cells.is_empty());
    // The wrap taught the box: word wrap, growing down, wrap edge exactly pane_w - 2.
    let mut calibration = field::WrapCalibration::default();
    let base_field = field_of(&s).unwrap();
    calibration.observe(None, false, &s, &s.panes[0]);
    calibration.observe(Some(&base_field), false, &wrapped, &wrapped.panes[0]);
    let cursor = effective_cursor(&wrapped, &wrapped.panes[0]).unwrap();
    let learned = detect(&wrapped, &wrapped.panes[0], cursor, &calibration, &field::Look::default()).unwrap();
    assert_eq!(learned.wrap_mode, WrapMode::Word);
    assert_eq!(learned.growth, GrowthDir::Down);
    assert_eq!((learned.cont_left, learned.wrap_right, learned.wrap_exact), (2, W - 2, true));
    // The next key types visibly on the wrapped row.
    assert!(tap(&mut p, &typed("e"), &wrapped));
    assert_eq!(text_cells(&paint(&mut p, &wrapped)), vec![(5, 3, "e")]);
}

#[test]
fn a_calibrated_box_predicts_the_next_wrap_and_backspace_undoes_it() {
    let mut p = predictor();
    let base = words();
    // Wrap #1, observed.
    tap(&mut p, &typed("ccd"), &claude(&base).surface(1));
    ack(&mut p, 3, 2);
    paint(&mut p, &claude_rows(&[&base, "ccd"], (5, 3)).surface(2));
    // Row 3 filled to the edge with the cursor on it: seen once, the box is Edge.
    let filled_row = format!("{} zz", "w".repeat(33));
    let filled = claude_rows(&[&base, &filled_row], (W - 2, 3)).surface(4);
    // Seen at the edge: the next key wraps the unfinished word "zz", predicted.
    assert!(tap(&mut p, &typed("f"), &filled));
    let out = paint(&mut p, &filled);
    assert_eq!(text_cells(&out)[..3], [(2, 4, "z"), (3, 4, "z"), (4, 4, "f")]);
    assert_eq!(cell_at(&out, 36, 3).map(|cell| cell.symbol.as_str()), Some(" "));
    assert_eq!(cell_at(&out, 0, 5).map(|cell| cell.symbol.as_str()), Some("─"), "rule moved down");
    assert_eq!(cell_at(&out, 2, 6).map(|cell| cell.symbol.as_str()), Some("?"), "footer moved");
    assert_eq!(out.cursor, Some((5, 4)));
    // Backspace right after restores the row and the box exactly.
    assert!(tap(&mut p, &[backspace()], &filled));
    let out = paint(&mut p, &filled);
    assert_eq!(cell_at(&out, 36, 3).map(|cell| cell.symbol.as_str()), Some("z"));
    assert_eq!(cell_at(&out, 0, 4).map(|cell| cell.symbol.as_str()), Some("─"));
    assert_eq!(out.cursor, Some((W - 2, 3)));
    ack(&mut p, 5, 5);
    let settled = claude_rows(&[&base, &filled_row], (W - 2, 3)).surface(5);
    assert_eq!(paint(&mut p, &settled).judgments, vec![Judgment::Confirmed]);
}

/// Codex: no glyph frame, a tinted full-width band with padding rows, `› ` prompt, a dim
/// placeholder, a two-row footer pinned to the bottom (grows up).
fn codex(text: Option<&str>) -> Screen {
    let screen = Screen::new(12, 0)
        .text(0, 0, "transcript", 0, 0)
        .bg(0..W, 7..=9, CODEX_BAND)
        .text(0, 8, "› ", 0, 0)
        .text(2, 11, "? for shortcuts", DARK_GRAY, 0);
    match text {
        None => screen
            .text(2, 8, "Ask Codex to do anything", 0, DIM)
            .cursor(2, 8),
        Some(text) => {
            let width = u16::try_from(text.chars().count()).unwrap();
            screen.text(2, 8, text, 0, 0).cursor(2 + width, 8)
        }
    }
}

#[test]
fn codex_band_is_a_bg_card_growing_up_with_a_placeholder() {
    let field = field_of(&codex(None).surface(1)).expect("band");
    assert_eq!(field.framing, FramingKind::BgCard);
    assert_eq!((field.chrome_top, field.top, field.bottom, field.chrome_bottom), (7, 8, 8, 9));
    assert_eq!((field.left, field.wrap_right), (2, W - 2));
    assert_eq!(field.growth, GrowthDir::Up);
    assert_eq!(field.fill_bg, Some(CODEX_BAND));
    assert!(field.placeholder);
}

#[test]
fn the_first_key_blanks_the_placeholder_on_the_band_background() {
    let mut p = predictor();
    let s = codex(None).surface(1);
    assert!(tap(&mut p, &typed("h"), &s));
    let out = paint(&mut p, &s);
    assert_eq!(text_cells(&out), vec![(2, 8, "h")]);
    let blanked: Vec<_> = out.cells.iter().filter(|cell| cell.symbol == " ").collect();
    assert_eq!(blanked.len(), usize::from(W - 3));
    assert!(blanked
        .iter()
        .all(|cell| cell.y == 8 && cell.style.is_some_and(|style| style.bg == CODEX_BAND)));
    let typed_style = cell_at(&out, 2, 8).unwrap().style.unwrap();
    assert_eq!((typed_style.bg, typed_style.modifier), (CODEX_BAND, 0));
    ack(&mut p, 1, 2);
    let out = paint(&mut p, &codex(Some("h")).surface(2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
}

#[test]
fn backspace_in_an_empty_box_changes_nothing_and_typing_goes_on() {
    let mut p = predictor();
    let s = codex(None).surface(1);
    assert!(!tap(&mut p, &[backspace()], &s));
    let out = paint(&mut p, &s);
    assert!(out.cells.is_empty());
    assert_eq!(out.cursor, Some((2, 8)));
    // Typed, erased and one Backspace too many: the box is empty again, the cursor at its start.
    assert!(tap(&mut p, &typed("h"), &s));
    tap(&mut p, &[backspace(), backspace()], &s);
    let out = paint(&mut p, &s);
    assert_eq!(out.cursor, Some((2, 8)));
    assert_eq!(text_cells(&out)[0], (2, 8, "A"), "the placeholder is back");
    assert!(tap(&mut p, &typed("i"), &s));
    assert_eq!(text_cells(&paint(&mut p, &s)), vec![(2, 8, "i")]);
    // The server agrees at each step.
    ack(&mut p, 4, 2);
    assert_eq!(paint(&mut p, &codex(None).surface(2)).judgments, vec![Judgment::Confirmed]);
    ack(&mut p, 5, 3);
    assert_eq!(paint(&mut p, &codex(Some("i")).surface(3)).judgments, vec![Judgment::Confirmed]);
}

/// Codex after its box grew: `rows[i]` on band rows from 7 - (rows - 1), the prompt on the
/// first, the band's padding rows around them.
fn codex_rows(rows: &[&str], cursor: (u16, u16)) -> Screen {
    let count = u16::try_from(rows.len()).unwrap();
    let top = 9 - count;
    let mut screen = Screen::new(12, 0)
        .text(0, 0, "transcript", 0, 0)
        .bg(0..W, top - 1..=9, CODEX_BAND)
        .text(0, top, "› ", 0, 0)
        .text(2, 11, "? for shortcuts", DARK_GRAY, 0);
    for (y, row) in (top..).zip(rows) {
        screen = screen.text(2, y, row, 0, 0);
    }
    screen.cursor(cursor.0, cursor.1)
}

#[test]
fn codex_moves_the_cursor_to_a_new_row_on_an_exact_fill_and_the_next_letter_pulls_the_word() {
    let mut p = predictor();
    // 36 cells of text end on column 38: the uncalibrated floor. "z" is not predicted.
    let text = format!("{} xy", "x".repeat(33));
    let at_floor = codex(Some(&text)).surface(1);
    assert!(!tap(&mut p, &typed("z"), &at_floor));
    // Codex wraps at pane_w - 1: "z" fills the row and the box grows up for the cursor.
    let filled = format!("{text}z");
    let grown = codex_rows(&[&filled, ""], (2, 8)).surface(2);
    ack(&mut p, 1, 2);
    paint(&mut p, &grown);
    assert!(tap(&mut p, &typed("1"), &grown));
    let out = paint(&mut p, &grown);
    assert_eq!(
        text_cells(&out),
        vec![(2, 8, "x"), (3, 8, "y"), (4, 8, "z"), (5, 8, "1")]
    );
    assert!(cell_at(&out, 36, 7).is_some_and(|cell| cell.symbol == " "
        && cell.style.is_some_and(|style| style.bg == CODEX_BAND)));
    assert_eq!(out.cursor, Some((6, 8)));
    ack(&mut p, 2, 3);
    let pulled = format!("{} ", "x".repeat(33));
    let settled = codex_rows(&[&pulled, "xyz1"], (6, 8)).surface(3);
    assert_eq!(paint(&mut p, &settled).judgments, vec![Judgment::Confirmed]);
}

/// agy: `─` rules, a colored `> ` prompt, a grey (ANSI 8) placeholder.
fn agy() -> Screen {
    Screen::new(12, 0)
        .rule(1)
        .text(0, 2, "> ", 0x01_00_00_05, 0)
        .text(2, 2, "Auto mode: edits & safe commands", 0x01_00_00_08, 0)
        .rule(3)
        .cursor(2, 2)
}

#[test]
fn agy_placeholder_is_replaced_by_the_first_key() {
    let s = agy().surface(1);
    let field = field_of(&s).expect("box");
    assert_eq!((field.left, field.growth), (2, GrowthDir::Down));
    // Grey, not dim: nothing says it is a hint until a key has been seen to replace it.
    assert!(!field.placeholder);
    let mut p = predictor();
    let typed_h = Screen::new(12, 0)
        .rule(1)
        .text(0, 2, "> ", 0x01_00_00_05, 0)
        .text(2, 2, "h", 0, 0)
        .rule(3)
        .cursor(3, 2);
    learn_hint(&mut p, &agy(), &typed_h);
    let s = agy().surface(3);
    tap(&mut p, &typed("ls"), &s);
    let out = paint(&mut p, &s);
    assert_eq!(text_cells(&out), vec![(2, 2, "l"), (3, 2, "s")]);
    assert_eq!(out.cursor, Some((4, 2)));
}

/// Types `h` at `empty`, whose hint is in a style not seen before: unpredicted, and the echo
/// (`typed_h`) shows the hint gave way. Then erases it. Leaves the pane on `empty` at
/// revision 3 with both keys acked.
fn learn_hint(p: &mut Predictor, empty: &Screen, typed_h: &Screen) {
    assert!(!tap(p, &typed("h"), &empty.surface(1)), "a hint in an unknown style is not guessed at");
    let miss = p.tap_miss(&ClientEndpointId::Local, "p").map(|miss| miss.0);
    assert_eq!(miss, Some("unknown_text_after_cursor"));
    ack(p, 1, 2);
    paint(p, &typed_h.surface(2));
    assert!(tap(p, &[backspace()], &typed_h.surface(2)));
    ack(p, 2, 3);
    assert_eq!(paint(p, &empty.surface(3)).judgments, vec![Judgment::Confirmed]);
}

/// pi: `─` rules, no prompt, the hardware cursor hidden on a one-cell reverse-video cursor,
/// a footer pinned to the bottom (grows up).
fn pi(text: &str) -> Screen {
    let width = u16::try_from(text.chars().count()).unwrap();
    Screen::new(12, 0)
        .text(0, 0, "transcript", 0, 0)
        .rule(8)
        .text(0, 9, text, 0, 0)
        .reverse(width, 9)
        .rule(10)
        .text(0, 11, "~/proj  model", DARK_GRAY, 0)
        .cursor(width, 9)
        .hidden()
}

#[test]
fn pi_software_cursor_moves_with_the_prediction() {
    let s = pi("hello").surface(1);
    let cursor = effective_cursor(&s, &s.panes[0]).expect("software cursor");
    assert_eq!(cursor.source, CursorSource::SoftwareReversed);
    let field = field_of(&s).expect("box");
    assert_eq!((field.left, field.growth), (0, GrowthDir::Up));
    let mut p = predictor();
    assert!(tap(&mut p, &typed("x"), &s));
    let out = paint(&mut p, &s);
    let typed_cell = cell_at(&out, 5, 9).unwrap();
    assert_eq!(typed_cell.symbol, "x");
    assert_eq!(typed_cell.style.unwrap().modifier & REVERSED, 0);
    let cursor_cell = cell_at(&out, 6, 9).expect("predicted software cursor");
    assert_ne!(cursor_cell.style.unwrap().modifier & REVERSED, 0);
    assert_eq!(out.cursor, None, "the hidden hardware cursor stays hidden");
    ack(&mut p, 1, 2);
    let out = paint(&mut p, &pi("hellox").surface(2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
}

#[test]
fn pi_trust_dialog_selection_row_is_not_a_cursor() {
    let mut screen = pi("").text(0, 9, "> Yes, trust this folder", 0, 0);
    for x in 0..24 {
        screen = screen.reverse(x, 9);
    }
    let s = screen.surface(1);
    assert!(effective_cursor(&s, &s.panes[0]).is_none());
    let mut p = predictor();
    assert!(!tap(&mut p, &typed("y"), &s));
    assert!(paint(&mut p, &s).cells.is_empty());
}

/// opencode: a centered card on a tinted canvas with a heavy left bar, two-cell padding, a
/// spacer and status row inside, a shadow below (fixed: it never grows).
fn opencode() -> Screen {
    Screen::new(18, OPENCODE_CANVAS)
        .bg(10..34, 3..=6, OPENCODE_CARD)
        .text(9, 3, "┃┃┃┃", 0x02_50_80_F0, 0)
        .text(9, 4, "┃", 0x02_50_80_F0, 0)
        .text(12, 4, "Ask anything...", OPENCODE_HINT, 0)
        .text(12, 6, "Build  model", 0, 0)
        .text(9, 7, "╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀", 0, 0)
        .cursor(12, 4)
}

#[test]
fn opencode_card_trims_padding_spacer_and_shadow() {
    let mut screen = opencode();
    // Only the bar column carries the bar; the rest of row 3 is card padding.
    for x in 10..13 {
        screen.at(x, 3).symbol = " ".into();
    }
    let s = screen.surface(1);
    let field = field_of(&s).expect("card");
    assert_eq!(field.framing, FramingKind::BgCard);
    assert_eq!((field.top, field.bottom, field.chrome_bottom), (4, 4, 7));
    // Text stops two columns short of the padded edge until the card is seen to wrap.
    assert_eq!((field.left, field.wrap_right), (12, 30));
    assert_eq!(field.growth, GrowthDir::Fixed);
    assert!(!field.placeholder, "a grey hint is not known for one before it gives way");
    let mut p = predictor();
    let mut typed_h = screen.clone().text(12, 4, "h              ", 0, 0).cursor(13, 4);
    typed_h.at(12, 4).fg = 0x02_EE_EE_EE;
    learn_hint(&mut p, &screen, &typed_h);
    let s = screen.surface(3);
    tap(&mut p, &typed("h"), &s);
    let out = paint(&mut p, &s);
    assert_eq!(text_cells(&out), vec![(12, 4, "h")]);
    assert!(out
        .cells
        .iter()
        .all(|cell| (12..34).contains(&cell.x) && cell.style.is_some_and(|s| s.bg == OPENCODE_CARD)));
}

#[test]
fn hermes_character_wrap_is_learned_from_one_grown_frame() {
    // Before: one row filled to the edge. After: the box grew, the word split across rows,
    // its tail at column 0.
    let text = "y".repeat(usize::from(W - 2));
    let before = Screen::new(12, 0)
        .rule(1)
        .text(0, 2, "❯ ", 0, 0)
        .text(2, 2, &text, 0, 0)
        .rule(3)
        .cursor(W - 1, 2)
        .surface(1);
    let after = Screen::new(12, 0)
        .rule(1)
        .text(0, 2, "❯ ", 0, 0)
        .text(2, 2, &text, 0, 0)
        .text(0, 3, "yz", 0, 0)
        .rule(4)
        .cursor(2, 3)
        .surface(2);
    let base = field_of(&before).unwrap();
    let mut calibration = field::WrapCalibration::default();
    calibration.observe(None, false, &before, &before.panes[0]);
    calibration.observe(Some(&base), false, &after, &after.panes[0]);
    let cursor = effective_cursor(&after, &after.panes[0]).unwrap();
    let learned = detect(&after, &after.panes[0], cursor, &calibration, &field::Look::default()).unwrap();
    assert_eq!(learned.wrap_mode, WrapMode::Char);
    assert_eq!(learned.cont_left, 0);
    assert_eq!(learned.growth, GrowthDir::Down);
    // Hermes wraps at the full pane width.
    assert_eq!((learned.wrap_right, learned.wrap_exact), (W, true));
}

#[test]
fn an_ambiguous_last_column_cursor_is_not_predicted_from() {
    let text = "y".repeat(usize::from(W - 2));
    let s = Screen::new(12, 0)
        .rule(1)
        .text(0, 2, "❯ ", 0, 0)
        .text(2, 2, &text, 0, 0)
        .rule(3)
        .cursor(W - 1, 2)
        .surface(1);
    let mut p = predictor();
    assert!(!tap(&mut p, &typed("z"), &s));
}

#[test]
fn bash_line_is_unframed() {
    let s = Screen::new(12, 0)
        .text(0, 5, "user@host:~/proj$ ", 0, 0)
        .cursor(18, 5)
        .surface(1);
    assert!(field_of(&s).is_none());
    let mut p = predictor();
    tap(&mut p, &typed("ls"), &s);
    let out = paint(&mut p, &s);
    assert_eq!(text_cells(&out), vec![(18, 5, "l"), (19, 5, "s")]);
    assert!(out.cells.iter().all(|cell| cell.style.is_none()));
}

/// A predictor on a link slow enough for predictions to be underlined.
fn slow_predictor() -> Predictor {
    let mut predictor = Predictor::new(PredictMode::On);
    predictor.on_link(&ClientEndpointId::Local, GEN, Some(300), true);
    predictor
}

fn left() -> ClientPaneInputEvent {
    let mut left = backspace();
    if let ClientPaneInputEvent::Key { code, .. } = &mut left {
        *code = ClientKeyCode::Left;
    }
    left
}

fn bash(text: &str) -> Screen {
    let width = u16::try_from(text.chars().count()).unwrap();
    Screen::new(12, 0)
        .text(0, 5, "user@host:~/proj$ ", 0, 0)
        .text(18, 5, text, 0, 0)
        .cursor(18 + width, 5)
}

/// The painted cells of row 5 from column 18, as (symbol, underlined).
fn marks(output: &PaintOutput) -> Vec<(&str, bool)> {
    let mut cells: Vec<_> = output.cells.iter().filter(|cell| cell.y == 5).collect();
    cells.sort_by_key(|cell| cell.x);
    cells.iter().map(|cell| (cell.symbol.as_str(), cell.underline)).collect()
}

#[test]
fn an_unconfirmed_backspace_underlines_the_blank_it_leaves() {
    let s = bash("ls").surface(1);
    let mut p = slow_predictor();
    assert!(tap(&mut p, &[backspace()], &s));
    assert_eq!(marks(&paint(&mut p, &s)), vec![(" ", true)]);
    // Retyped before the echo: the typed character's rendering wins.
    tap(&mut p, &typed("x"), &s);
    assert_eq!(marks(&paint(&mut p, &s)), vec![("x", true)]);
    tap(&mut p, &[backspace(), backspace()], &s);
    assert_eq!(marks(&paint(&mut p, &s)), vec![(" ", true), (" ", true)]);
    // Confirmed: nothing is painted any more.
    ack(&mut p, 4, 2);
    let out = paint(&mut p, &bash("").surface(2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
    assert!(out.cells.is_empty());
    // Where typed predictions are not underlined (a fast link), neither is the blank.
    let mut p = predictor();
    tap(&mut p, &[backspace()], &s);
    assert_eq!(marks(&paint(&mut p, &s)), vec![(" ", false)]);
}

#[test]
fn a_typed_character_erased_again_leaves_an_underlined_blank() {
    let s = bash("").surface(1);
    let mut p = slow_predictor();
    tap(&mut p, &typed("ab"), &s);
    tap(&mut p, &[backspace()], &s);
    assert_eq!(marks(&paint(&mut p, &s)), vec![("a", true), (" ", true)]);
}

#[test]
fn a_mid_line_backspace_underlines_the_cell_the_shifted_text_vacates() {
    let s = bash("abc").surface(1);
    let mut p = slow_predictor();
    tap(&mut p, &[left(), backspace()], &s);
    // "ac": the 'c' the server already showed moved left, unmarked; its old cell is blank.
    assert_eq!(marks(&paint(&mut p, &s)), vec![("c", false), (" ", true)]);
    // A wrong prediction is withdrawn whole, marks included.
    ack(&mut p, 2, 2);
    let out = paint(&mut p, &bash("abc").surface(2));
    assert_eq!(out.judgments, vec![Judgment::Wrong]);
    assert!(out.cells.is_empty());
}

const CLAUDE_FG: u32 = 0x02_FC_E8_C3;
const CLAUDE_BG: u32 = 0x02_1C_1B_19;

/// Claude Code 2.1.337 as a live session drew it: every cell in explicit theme colours, the
/// terminal cursor hidden on the cell after the text, and that cell drawn with the two
/// colours swapped (no reverse-video attribute).
fn claude_live(text: &str) -> Screen {
    let width = u16::try_from(text.chars().count()).unwrap();
    let mut screen = Screen::new(12, CLAUDE_BG);
    for cell in &mut screen.cells {
        cell.fg = CLAUDE_FG;
    }
    let mut screen = screen
        .text(0, 0, "earlier output", CLAUDE_FG, 0)
        .rule(1)
        .text(0, 2, "❯\u{a0}", CLAUDE_FG, 0)
        .text(2, 2, text, CLAUDE_FG, 0)
        .rule(3)
        .text(2, 4, "⏵⏵ auto mode on", CLAUDE_FG, 0)
        .cursor(2 + width, 2)
        .hidden();
    let cursor = screen.at(2 + width, 2);
    (cursor.fg, cursor.bg) = (CLAUDE_BG, CLAUDE_FG);
    screen
}

fn colours(output: &PaintOutput, x: u16, y: u16) -> Option<(u32, u32)> {
    let style = cell_at(output, x, y)?.style?;
    Some((style.fg, style.bg))
}

#[test]
fn claudes_colour_swapped_cell_is_its_cursor() {
    let s = claude_live("").surface(1);
    let cursor = effective_cursor(&s, &s.panes[0]).expect("a software cursor");
    assert_eq!(cursor.at(), (2, 2));
    assert!(matches!(cursor.source, CursorSource::SoftwarePainted { .. }));
    let field = field_of(&s).expect("box");
    assert_eq!((field.framing, field.left, field.fill_bg), (FramingKind::RuleBox, 2, Some(CLAUDE_BG)));
    // A highlighted row (several swapped cells) is a selection, not a cursor.
    let mut menu = claude_live("");
    for x in 3..9 {
        let cell = menu.at(x, 2);
        (cell.fg, cell.bg) = (CLAUDE_BG, CLAUDE_FG);
    }
    let menu = menu.surface(1);
    assert!(effective_cursor(&menu, &menu.panes[0]).is_none());
    // Nor a hidden cursor on an ordinary cell.
    let mut plain = claude_live("");
    let cell = plain.at(2, 2);
    (cell.fg, cell.bg) = (CLAUDE_FG, CLAUDE_BG);
    let plain = plain.surface(1);
    assert!(effective_cursor(&plain, &plain.panes[0]).is_none());
}

#[test]
fn typing_in_claudes_box_moves_the_swapped_cursor_cell() {
    let mut p = predictor();
    let s = claude_live("").surface(1);
    assert!(tap(&mut p, &typed("hi"), &s));
    let out = paint(&mut p, &s);
    assert_eq!(text_cells(&out), vec![(2, 2, "h"), (3, 2, "i")]);
    // Typed text in the box's own colours, the cursor cell after it swapped.
    assert_eq!(colours(&out, 2, 2), Some((CLAUDE_FG, CLAUDE_BG)));
    assert_eq!(colours(&out, 3, 2), Some((CLAUDE_FG, CLAUDE_BG)));
    assert_eq!(colours(&out, 4, 2), Some((CLAUDE_BG, CLAUDE_FG)));
    assert_eq!(out.cursor, None, "the terminal cursor stays hidden");
    ack(&mut p, 2, 2);
    let out = paint(&mut p, &claude_live("hi").surface(2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
    assert!(!p.any_prediction(&ClientEndpointId::Local));
    // Backspace moves it back.
    let s2 = claude_live("hi").surface(2);
    assert!(tap(&mut p, &[backspace()], &s2));
    let out = paint(&mut p, &s2);
    assert_eq!(colours(&out, 3, 2), Some((CLAUDE_BG, CLAUDE_FG)));
    assert_eq!(colours(&out, 4, 2), Some((CLAUDE_FG, CLAUDE_BG)));
    // A cursor the server shows elsewhere is still a wrong prediction.
    ack(&mut p, 3, 3);
    assert_eq!(paint(&mut p, &claude_live("hi").surface(3)).judgments, vec![Judgment::Wrong]);
}

/// Claude Code as a client that reports its own theme sees it: every cell in default colours
/// except the cursor cell, which carries the two theme colours explicitly.
fn claude_default_colours(text: &str) -> Screen {
    let width = u16::try_from(text.chars().count()).unwrap();
    let mut screen = Screen::new(12, 0)
        .text(0, 0, "earlier output", 0, 0)
        .rule(1)
        .text(0, 2, "❯\u{a0}", 0, 0)
        .text(2, 2, text, 0, 0)
        .rule(3)
        .text(2, 4, "⏵⏵ auto mode on", 0, 0)
        .cursor(2 + width, 2)
        .hidden();
    let cursor = screen.at(2 + width, 2);
    (cursor.fg, cursor.bg) = (CLAUDE_BG, CLAUDE_FG);
    screen
}

#[test]
fn a_hidden_cursor_on_the_one_cell_with_its_own_background_is_a_cursor() {
    let s = claude_default_colours("").surface(1);
    let cursor = effective_cursor(&s, &s.panes[0]).expect("a software cursor");
    assert_eq!(cursor.at(), (2, 2));
    let mut p = predictor();
    assert!(tap(&mut p, &typed("hi"), &s));
    let out = paint(&mut p, &s);
    assert_eq!(text_cells(&out), vec![(2, 2, "h"), (3, 2, "i")]);
    // Typed text in the box's default colours, the cursor's own colours on the cell after it.
    assert_eq!(colours(&out, 2, 2), Some((0, 0)));
    assert_eq!(colours(&out, 4, 2), Some((CLAUDE_BG, CLAUDE_FG)));
    ack(&mut p, 2, 2);
    let out = paint(&mut p, &claude_default_colours("hi").surface(2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
    // Mid-text the character under the cursor carries the cursor's colours.
    let mut mid = claude_default_colours("hi");
    let (end, on_i) = (mid.at(4, 2).clone(), mid.at(3, 2).clone());
    (mid.at(4, 2).fg, mid.at(4, 2).bg) = (on_i.fg, on_i.bg);
    (mid.at(3, 2).fg, mid.at(3, 2).bg) = (end.fg, end.bg);
    let mid = mid.cursor(3, 2).hidden().surface(3);
    assert_eq!(effective_cursor(&mid, &mid.panes[0]).map(|c| c.at()), Some((3, 2)));
    // A coloured row (a selection, a status bar) is not a cursor.
    let mut bar = claude_default_colours("");
    for x in 3..12 {
        bar.at(x, 2).bg = CLAUDE_FG;
    }
    let bar = bar.surface(1);
    assert!(effective_cursor(&bar, &bar.panes[0]).is_none());
}

#[test]
fn a_server_cursor_drawn_partway_is_painted_over() {
    // "hi" with the painted cursor after it; Left twice puts the predicted one on 'h'.
    let s = claude_default_colours("hi").surface(1);
    let mut p = predictor();
    assert!(tap(&mut p, &[left(), left()], &s));
    // A frame partway through (one Left applied, its ack not here yet): the server's own
    // painted cursor is on 'i'.
    let mut partway = claude_default_colours("hi");
    let (end, on_i) = (partway.at(4, 2).clone(), partway.at(3, 2).clone());
    (partway.at(4, 2).fg, partway.at(4, 2).bg) = (on_i.fg, on_i.bg);
    (partway.at(3, 2).fg, partway.at(3, 2).bg) = (end.fg, end.bg);
    let partway = partway.cursor(3, 2).hidden().surface(2);
    let out = paint(&mut p, &partway);
    assert!(out.judgments.is_empty());
    assert_eq!(colours(&out, 2, 2), Some((CLAUDE_BG, CLAUDE_FG)), "the predicted cursor, on 'h'");
    assert_eq!(colours(&out, 3, 2), Some((0, 0)), "no second cursor on 'i'");
    assert_eq!(cell_at(&out, 3, 2).map(|cell| cell.symbol.as_str()), Some("i"));
    assert_eq!(colours(&out, 4, 2), Some((0, 0)));
}

#[test]
fn a_line_break_in_a_box_grows_it_once_a_second_row_was_seen() {
    let ctrl_j = ctrl_j();
    // A one-row box: where a new row would start has not been seen. Not guessed, but the
    // epoch is kept: what is typed after the frame arrives shows at once.
    let mut p = predictor();
    let one = claude("ab").surface(1);
    assert!(tap(&mut p, &typed("c"), &one));
    assert!(!tap(&mut p, std::slice::from_ref(&ctrl_j), &one));
    assert_eq!(p.tap_miss(&ClientEndpointId::Local, "p").map(|miss| miss.0), Some("edit_not_modeled"));
    ack(&mut p, 2, 2);
    let two = claude_rows(&["abc", ""], (2, 3)).surface(2);
    paint(&mut p, &two);
    assert!(tap(&mut p, &typed("d"), &two));
    assert_eq!(text_cells(&paint(&mut p, &two)), vec![(2, 3, "d")], "shown: the epoch was kept");
    // With two rows seen, the next break is predicted: a third row, the rule and the
    // footer moved down, the cursor at the row's start.
    assert!(tap(&mut p, std::slice::from_ref(&ctrl_j), &two));
    let out = paint(&mut p, &two);
    assert_eq!(out.cursor, Some((2, 4)));
    assert_eq!(cell_at(&out, 0, 5).map(|cell| cell.symbol.as_str()), Some("─"), "rule moved down");
    assert!(tap(&mut p, &typed("e"), &two));
    ack(&mut p, 5, 3);
    let three = claude_rows(&["abc", "d", "e"], (3, 4)).surface(3);
    assert_eq!(paint(&mut p, &three).judgments, vec![Judgment::Confirmed]);
    // Backspace right after a predicted break takes it back.
    assert!(tap(&mut p, std::slice::from_ref(&ctrl_j), &three));
    assert!(tap(&mut p, &[backspace()], &three));
    assert_eq!(paint(&mut p, &three).cursor, Some((3, 4)));
}

fn ctrl_j() -> ClientPaneInputEvent {
    let mut key = key('j');
    if let ClientPaneInputEvent::Key { modifiers, .. } = &mut key {
        *modifiers = 2;
    }
    key
}

/// A predictor that has seen one line break in Claude's box: "ab", Ctrl-J, and the frame.
fn seen_a_break() -> Predictor {
    let mut p = predictor();
    let one = claude("ab").surface(1);
    // The first break in a pane is tried, unpainted, until a frame shows what it does.
    tap(&mut p, &[ctrl_j()], &one);
    assert!(paint(&mut p, &one).cells.is_empty() && paint(&mut p, &one).cursor.is_none());
    ack(&mut p, 1, 2);
    paint(&mut p, &claude_rows(&["ab", ""], (2, 3)).surface(2));
    p
}

#[test]
fn a_break_seen_once_is_predicted_in_a_fresh_one_row_box() {
    let mut p = seen_a_break();
    // The prompt was submitted; the box is one row again, with new text.
    let fresh = claude("xy").surface(3);
    assert!(tap(&mut p, &[ctrl_j()], &fresh));
    let out = paint(&mut p, &fresh);
    assert_eq!(out.cursor, Some((2, 3)), "the start of the new row");
    assert_eq!(cell_at(&out, 0, 4).map(|cell| cell.symbol.as_str()), Some("─"), "rule moved down");
    assert!(tap(&mut p, &typed("z"), &fresh));
    ack(&mut p, 3, 4);
    let done = claude_rows(&["xy", "z"], (3, 3)).surface(4);
    assert_eq!(paint(&mut p, &done).judgments, vec![Judgment::Confirmed]);
    // Shift-Enter and Alt-Enter are the same key to the box.
    for modifiers in [1, 4] {
        let mut p = seen_a_break();
        let mut key = enter();
        if let ClientPaneInputEvent::Key { modifiers: held, .. } = &mut key {
            *held = modifiers;
        }
        assert!(tap(&mut p, &[key], &fresh), "modifiers {modifiers}");
        assert_eq!(paint(&mut p, &fresh).cursor, Some((2, 3)));
    }
    // Not in the middle of the text: what moves down with the break is not modeled.
    let mut p = seen_a_break();
    tap(&mut p, &[left()], &fresh);
    assert!(!tap(&mut p, &[ctrl_j()], &fresh));
}

fn arrow(code: ClientKeyCode) -> ClientPaneInputEvent {
    key_code(code)
}

#[test]
fn up_and_down_move_between_the_rows_of_a_box_known_to_hold_one_text() {
    let mut p = seen_a_break();
    // Three rows of one text, the cursor at the end of the last.
    let s = claude_rows(&["alpha beta", "cd", "efgh"], (6, 4)).surface(3);
    let cursor_after = |p: &mut Predictor, key: ClientKeyCode| {
        tap(p, &[arrow(key)], &s);
        let out = paint(p, &s);
        assert!(out.cells.is_empty(), "a cursor move changes no cell");
        out.cursor
    };
    assert_eq!(cursor_after(&mut p, ClientKeyCode::Up), Some((4, 3)), "clamped to the row's text");
    assert_eq!(cursor_after(&mut p, ClientKeyCode::Up), Some((6, 2)), "back at the column it left");
    assert_eq!(cursor_after(&mut p, ClientKeyCode::Down), Some((4, 3)));
    assert_eq!(cursor_after(&mut p, ClientKeyCode::Down), Some((6, 4)));
    // The server agrees.
    ack(&mut p, 5, 4);
    let s = at_revision(s, 4);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    // Down from the last row (and Up from the first) leaves the text: history, or another
    // field. Not guessed, nothing painted, and what is typed next proves itself first.
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Down)], &s));
    assert_eq!(p.tap_miss(&ClientEndpointId::Local, "p").map(|miss| miss.0), Some("leaves_the_text"));
    assert!(paint(&mut p, &s).cursor.is_none());
    ack(&mut p, 6, 4);
    paint(&mut p, &s);
    assert!(tap(&mut p, &typed("x"), &s));
    assert!(paint(&mut p, &s).cells.is_empty(), "hidden after it");
    // A cursor the server put elsewhere: corrected, with no withdrawal and no pause.
    let mut p = seen_a_break();
    tap(&mut p, &[arrow(ClientKeyCode::Up)], &s);
    ack(&mut p, 2, 5);
    let elsewhere = claude_rows(&["alpha beta", "cd", "efgh"], (2, 3)).surface(5);
    assert_eq!(paint(&mut p, &elsewhere).judgments, vec![Judgment::Wrong]);
    // The column the editor keeps is no longer known: sideways first, then Down again.
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Down)], &elsewhere));
    ack(&mut p, 3, 6);
    let below = claude_rows(&["alpha beta", "cd", "efgh"], (2, 4)).surface(6);
    paint(&mut p, &below);
    tap(&mut p, &[arrow(ClientKeyCode::Right)], &below);
    let predicted = tap(&mut p, &[arrow(ClientKeyCode::Up)], &below);
    assert!(predicted, "still predicting: {:?}", p.tap_miss(&ClientEndpointId::Local, "p"));
}

fn miss(p: &Predictor) -> Option<&'static str> {
    p.tap_miss(&ClientEndpointId::Local, "p").map(|miss| miss.0)
}

#[test]
fn up_on_the_first_row_and_down_on_the_last_do_what_the_box_was_seen_to_do() {
    // Codex, live: Up inside the first row puts the cursor at the start of its text, Down
    // inside the last row at the end of its text; at those ends the keys do nothing (or
    // recall history). Seen once each, then predicted.
    let rows = ["ab", "cdef", "gh"];
    let mut p = predictor();
    let at = |cursor: (u16, u16), revision: u64| codex_rows(&rows, cursor).surface(revision);
    // Never seen: not guessed, nothing painted.
    let s = at((3, 8), 1);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Down)], &s));
    assert!(paint(&mut p, &s).cursor.is_none());
    ack(&mut p, 1, 2);
    paint(&mut p, &at((4, 8), 2));
    let s = at((3, 6), 3);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &s));
    assert!(paint(&mut p, &s).cursor.is_none());
    ack(&mut p, 2, 4);
    paint(&mut p, &at((2, 6), 4));
    // Each of those broke the epoch; a confirmed move over the text shows the next one.
    let s = at((4, 6), 5);
    paint(&mut p, &s);
    tap(&mut p, &[arrow(ClientKeyCode::Left)], &s);
    ack(&mut p, 3, 6);
    let s = at((3, 6), 6);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    // Seen: Up from inside the first row goes to the start of its text.
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Up)], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2, 6)));
    // Already there, Up leaves the text: no guess, and nothing more from this buffer.
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &s));
    assert_eq!(miss(&p), Some("leaves_the_text"));
    assert!(!tap(&mut p, &typed("x"), &s));
    assert_eq!(miss(&p), Some("stopped_until_settled"));
    assert_eq!(paint(&mut p, &s).cursor, Some((2, 6)), "frozen where the server will show it");
    ack(&mut p, 6, 7);
    paint(&mut p, &at((2, 6), 7));
    // Down from inside the last row: the end of its text.
    let s = at((4, 8), 8);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Left)], &s), "{:?}", miss(&p));
    ack(&mut p, 7, 9);
    let s = at((3, 8), 9);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Down)], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((4, 8)));
    ack(&mut p, 8, 10);
    assert_eq!(paint(&mut p, &at((4, 8), 10)).judgments, vec![Judgment::Confirmed]);
    // A server that does otherwise: corrected softly.
    let s = at((3, 8), 11);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Down)], &s), "{:?}", miss(&p));
    ack(&mut p, 9, 12);
    let s = at((3, 8), 12);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Wrong]);
    // And what was learned is forgotten: not guessed again until seen again.
    tap(&mut p, &[arrow(ClientKeyCode::Left)], &s);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Down)], &s));
    assert_eq!(miss(&p), Some("leaves_the_text"));
}

#[test]
fn up_and_down_return_to_the_column_the_run_started_from_or_are_not_guessed() {
    // Claude Code, live: Down from the end of "cdef" lands on the end of "gh"; Up from
    // there returns to the end of "cdef", not to the column above. The editor keeps the
    // column across frames, so the predictor does across buffers.
    let rows = ["ab", "cdef", "gh"];
    let mut p = seen_a_break();
    let s = claude_rows(&rows, (6, 3)).surface(3);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Down)], &s));
    assert_eq!(paint(&mut p, &s).cursor, Some((4, 4)));
    ack(&mut p, 2, 4);
    let s = claude_rows(&rows, (4, 4)).surface(4);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Up)], &s));
    assert_eq!(paint(&mut p, &s).cursor, Some((6, 3)), "the column it came from");
    ack(&mut p, 3, 5);
    let s = claude_rows(&rows, (6, 3)).surface(5);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    // An Up or Down that was not followed here (a key the model does not know came between)
    // may have left a column behind: the next one is not guessed, until a key that drops it.
    let mut ctrl_p = key('p');
    if let ClientPaneInputEvent::Key { modifiers, .. } = &mut ctrl_p {
        *modifiers = 2;
    }
    tap(&mut p, &[ctrl_p], &s);
    ack(&mut p, 4, 6);
    let s = claude_rows(&rows, (4, 2)).surface(6);
    paint(&mut p, &s);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Down)], &s));
    assert!(paint(&mut p, &s).cursor.is_none());
    ack(&mut p, 5, 7);
    let s = claude_rows(&rows, (6, 3)).surface(7);
    paint(&mut p, &s);
    tap(&mut p, &[arrow(ClientKeyCode::Left)], &s);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Down)], &s), "{:?}", miss(&p));
}

#[test]
fn an_edge_key_sent_behind_a_key_still_in_flight_teaches_nothing() {
    // Antigravity, live: Right at the end of "ab" went to the start of the next row and Up
    // from there to the start of "ab"; Up on the first row itself does nothing. The frame
    // at the time of the Up still showed the cursor at the end of "ab".
    let rows = ["ab", "cdef", "gh"];
    let mut p = seen_a_break();
    let s = claude_rows(&rows, (4, 2)).surface(3);
    paint(&mut p, &s);
    let mut ctrl_k = key('k');
    if let ClientPaneInputEvent::Key { modifiers, .. } = &mut ctrl_k {
        *modifiers = 2;
    }
    tap(&mut p, &[ctrl_k], &s);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &s));
    ack(&mut p, 3, 4);
    let s = claude_rows(&rows, (2, 2)).surface(4);
    paint(&mut p, &s);
    // Nothing was learned: Up inside the first row is still not guessed.
    let s = claude_rows(&rows, (4, 2)).surface(5);
    paint(&mut p, &s);
    tap(&mut p, &[arrow(ClientKeyCode::Left)], &s);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &s));
    assert_eq!(miss(&p), Some("leaves_the_text"));
}

fn alt(c: char) -> ClientPaneInputEvent {
    let mut event = key(c);
    if let ClientPaneInputEvent::Key { modifiers, .. } = &mut event {
        *modifiers = 4;
    }
    event
}

#[test]
fn word_jumps_follow_the_rule_the_pane_was_seen_to_use() {
    // Live (Claude Code, bash): Alt-B from the end of this text stops at columns 24, 22,
    // 19, 17, 13, 8, 4, 0 of it: words are letters and digits. Antigravity stops at 24, 22,
    // 17, 13, ...: `_` belongs to a word there. Nothing is guessed before a jump was seen,
    // and only where the rules that fit what was seen agree.
    let text = "foo bar-baz  qux.x_y /p/q";
    let at = |column: u16, revision: u64| claude_rows(&[text], (2 + column, 2)).surface(revision);
    let mut p = predictor();
    let s = at(25, 1);
    assert!(!tap(&mut p, &[alt('b')], &s));
    assert_eq!(miss(&p), Some("unmodeled"));
    assert!(paint(&mut p, &s).cursor.is_none());
    ack(&mut p, 1, 2);
    let s = at(24, 2);
    paint(&mut p, &s);
    // Seen: to the start of "q". Three ways of telling words still fit, and from "q" they
    // differ ("/" is a word of its own in one): one is tried, unpainted, and the frame tells.
    assert!(tap(&mut p, &[alt('b')], &s));
    assert_eq!(miss(&p), Some("awaiting_confirmation"));
    assert!(paint(&mut p, &s).cursor.is_none());
    ack(&mut p, 2, 3);
    let s = at(22, 3);
    paint(&mut p, &s);
    // From "p" two are left, and differ ("y" or "x_y").
    assert!(tap(&mut p, &[alt('b')], &s));
    assert_eq!(miss(&p), Some("awaiting_confirmation"));
    ack(&mut p, 3, 4);
    let s = at(19, 4);
    paint(&mut p, &s);
    // (A confirmed move shows the epoch the first, unknown key hid.)
    tap(&mut p, &[arrow(ClientKeyCode::Left)], &s);
    ack(&mut p, 4, 5);
    let s = at(18, 5);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    // One rule is left: words are letters and digits.
    assert!(tap(&mut p, &[alt('b')], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2 + 17, 2)));
    ack(&mut p, 5, 6);
    let s = at(17, 6);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    // Alt-F shares the rule; where a jump forward lands (the end of this word, or the start
    // of the next) is not known yet, and here the two differ: tried unpainted.
    assert!(tap(&mut p, &[alt('f')], &s));
    assert_eq!(miss(&p), Some("awaiting_confirmation"));
    ack(&mut p, 6, 7);
    let s = at(18, 7);
    paint(&mut p, &s);
    // Seen: to the end of "x". From there, the end of "y".
    tap(&mut p, &[arrow(ClientKeyCode::Left)], &s);
    ack(&mut p, 7, 8);
    let s = at(17, 8);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[alt('f')], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2 + 18, 2)));
    // A server that lands elsewhere (the end of "x_y"): a cursor correction, and the rule is
    // fitted to that frame instead. Three ways of telling words apart land there, and back
    // from it they differ again: not guessed, but still a word jump (no unknown key).
    ack(&mut p, 8, 9);
    let s = at(20, 9);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Wrong]);
    assert!(tap(&mut p, &[alt('b')], &s));
    assert_eq!(miss(&p), Some("awaiting_confirmation"), "tried unpainted");
    // Where they agree (from the end of the text, over "q") it is predicted.
    ack(&mut p, 9, 10);
    let s = at(25, 11);
    paint(&mut p, &at(17, 10));
    paint(&mut p, &s);
    assert!(tap(&mut p, &[alt('b')], &s), "{:?}", miss(&p));
}

#[test]
fn a_word_jump_is_not_guessed_across_rows_or_for_a_key_the_program_ignores() {
    let rows = ["ab cd", "ef gh"];
    let mut p = seen_a_break();
    let s = claude_rows(&rows, (7, 3)).surface(3);
    paint(&mut p, &s);
    assert!(!tap(&mut p, &[alt('b')], &s));
    ack(&mut p, 2, 4);
    let s = claude_rows(&rows, (5, 3)).surface(4);
    paint(&mut p, &s);
    // Seen: to the start of "gh". The next one reaches the row's start, where the jump may
    // go on into the row above: not guessed.
    tap(&mut p, &[alt('b')], &s);
    ack(&mut p, 3, 5);
    let s = claude_rows(&rows, (2, 3)).surface(5);
    paint(&mut p, &s);
    assert!(!tap(&mut p, &[alt('b')], &s));
    // A key that moved nothing teaches nothing.
    let mut p = predictor();
    let s = claude_rows(&["ab cd"], (7, 2)).surface(1);
    assert!(!tap(&mut p, &[alt('f')], &s));
    ack(&mut p, 1, 2);
    let s = at_revision(s, 2);
    paint(&mut p, &s);
    assert!(!tap(&mut p, &[alt('f')], &s));
    assert_eq!(miss(&p), Some("unmodeled"));
}

#[test]
fn an_edge_key_seen_to_do_nothing_keeps_the_epoch_and_the_column() {
    // Antigravity, live: Up on the first row and Down on the last do nothing while the box
    // holds typed text. Seen once, the key is expected to change nothing: no epoch break,
    // and the column of the run of moves is still known.
    let rows = ["ab", "cdef", "gh"];
    let at = |cursor: (u16, u16), revision: u64| claude_rows(&rows, cursor).surface(revision);
    let mut p = seen_a_break();
    let s = at((4, 4), 3);
    paint(&mut p, &s);
    tap(&mut p, &[arrow(ClientKeyCode::Left)], &s);
    ack(&mut p, 2, 4);
    let s = at((3, 4), 4);
    paint(&mut p, &s);
    // Not seen yet: leaves the text, as far as is known.
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Down)], &s));
    assert_eq!(miss(&p), Some("leaves_the_text"));
    ack(&mut p, 3, 5);
    let s = at((3, 4), 5);
    paint(&mut p, &s);
    // Seen: nothing happened. The next one is expected to do the same, and Up after it
    // is predicted, on the column the run started from.
    tap(&mut p, &[arrow(ClientKeyCode::Left)], &s);
    ack(&mut p, 4, 6);
    let s = at((2, 4), 6);
    paint(&mut p, &s);
    tap(&mut p, &[arrow(ClientKeyCode::Right)], &s);
    ack(&mut p, 5, 7);
    let s = at((3, 4), 7);
    paint(&mut p, &s);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Down)], &s));
    assert_eq!(miss(&p), Some("nothing_to_change"));
    // Until the frame shows it did nothing, no more is predicted.
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &s));
    assert_eq!(miss(&p), Some("stopped_until_settled"));
    ack(&mut p, 7, 8);
    let s = at((3, 3), 8);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Left)], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2, 3)), "the epoch was not broken");
}

#[test]
fn a_frame_after_an_unfollowed_up_or_down_shows_the_kept_column() {
    // Right after attaching (nothing typed here yet) the column the editor keeps is not
    // known. Between the rows of one text the key is merely not followed; the frame after
    // it, with the cursor short of its row's end, shows the column.
    let rows = ["abcdef", "cd", "efghij"];
    let at = |cursor: (u16, u16), revision: u64| claude_rows(&rows, cursor).surface(revision);
    let mut p = seen_a_break();
    let mut ctrl_p = key('p');
    if let ClientPaneInputEvent::Key { modifiers, .. } = &mut ctrl_p {
        *modifiers = 2;
    }
    let s = at((5, 4), 3);
    paint(&mut p, &s);
    tap(&mut p, &[ctrl_p], &s);
    ack(&mut p, 2, 4);
    let s = at((5, 4), 4);
    paint(&mut p, &s);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &s));
    assert_eq!(miss(&p), Some("column_not_known"));
    ack(&mut p, 3, 5);
    // At the end of "cd": clamped, the column may be further right. Still not known.
    let s = at((4, 3), 5);
    paint(&mut p, &s);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &s));
    ack(&mut p, 4, 6);
    // Inside "abcdef" at column 5: that is the column.
    let s = at((5, 2), 6);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Down)], &s), "{:?}", miss(&p));
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Down)], &s), "{:?}", miss(&p));
    // (Hidden: the unknown key before broke the epoch. The frame agrees with the guess.)
    ack(&mut p, 6, 7);
    assert_eq!(paint(&mut p, &at((5, 4), 7)).judgments, vec![Judgment::Confirmed]);
}

fn ctrl(c: char) -> ClientPaneInputEvent {
    let mut event = key(c);
    if let ClientPaneInputEvent::Key { modifiers, .. } = &mut event {
        *modifiers = 2;
    }
    event
}

#[test]
fn ctrl_c_empties_a_box_only_where_it_was_seen_to() {
    // Live: Ctrl-C with text in the box empties it in Claude Code and Codex (the hint
    // comes back); in Antigravity it changes nothing. Not guessed until seen in this pane.
    let mut p = predictor();
    let hello = codex(Some("hello")).surface(1);
    assert!(!tap(&mut p, &[ctrl('c')], &hello));
    assert_eq!(miss(&p), Some("unmodeled"));
    assert!(paint(&mut p, &hello).cells.is_empty());
    ack(&mut p, 1, 2);
    paint(&mut p, &codex(None).surface(2));
    // Seen. Typed text (its echo shows the epoch the unknown key hid), then Ctrl-C: the
    // text is blanked, the cursor back at the start, and typing goes on from there.
    let empty = codex(None).surface(3);
    tap(&mut p, &typed("ab"), &empty);
    ack(&mut p, 3, 4);
    let ab = codex(Some("ab")).surface(4);
    assert_eq!(paint(&mut p, &ab).judgments, vec![Judgment::Confirmed]);
    assert!(tap(&mut p, &[ctrl('c')], &ab), "{:?}", miss(&p));
    let out = paint(&mut p, &ab);
    assert_eq!(out.cursor, Some((2, 8)));
    let blanked: Vec<u16> = out.cells.iter().filter(|cell| cell.symbol.trim().is_empty()).map(|cell| cell.x).collect();
    assert_eq!(blanked, vec![2, 3], "{:?}", out.cells);
    assert!(tap(&mut p, &typed("x"), &ab), "{:?}", miss(&p));
    assert!(text_cells(&paint(&mut p, &ab)).contains(&(2, 8, "x")));
    // The server agrees: the hint is back under what was blanked, then "x".
    ack(&mut p, 4, 5);
    assert_eq!(paint(&mut p, &codex(None).surface(5)).judgments, vec![Judgment::Confirmed]);
    ack(&mut p, 5, 6);
    let x = codex(Some("x")).surface(6);
    assert_eq!(paint(&mut p, &x).judgments, vec![Judgment::Confirmed]);
    // Never on an empty box: there the key is the program's own (exit, on a second press).
    ack(&mut p, 5, 6);
    let empty = codex(None).surface(7);
    paint(&mut p, &empty);
    assert!(!tap(&mut p, &[ctrl('c')], &empty));
    assert!(paint(&mut p, &empty).cells.is_empty());
    // A program that keeps the text teaches nothing.
    let mut p = predictor();
    let hello = claude("hello").surface(1);
    assert!(!tap(&mut p, &[ctrl('c')], &hello));
    ack(&mut p, 1, 2);
    let hello = at_revision(hello, 2);
    paint(&mut p, &hello);
    assert!(!tap(&mut p, &[ctrl('c')], &hello));
    // And on a shell line it is a signal: never guessed, whatever was seen.
    let mut p = predictor();
    let shell = bash("sleep 9").surface(1);
    assert!(!tap(&mut p, &[ctrl('c')], &shell));
    ack(&mut p, 1, 2);
    paint(&mut p, &bash("").surface(2));
    let again = bash("ls").surface(3);
    assert!(!tap(&mut p, &[ctrl('c')], &again));
    assert_eq!(miss(&p), Some("unmodeled"));
}

#[test]
fn esc_twice_empties_a_box_where_seen_and_one_esc_never_does() {
    // Live: two Esc presses close together empty the box in Claude Code and Antigravity;
    // one Esc, or two a few seconds apart, change nothing. Codex ignores both.
    let esc = || key_code(ClientKeyCode::Esc);
    let now = Instant::now();
    let at = |ms: u64| now + Duration::from_millis(ms);
    let tap_at = |p: &mut Predictor, event: ClientPaneInputEvent, surface: &PaneSurfaceFrame, ms: u64| {
        p.tap(&ClientEndpointId::Local, GEN, "p", &[event], Some(surface), at(ms))
    };
    let mut p = predictor();
    let hello = claude("hello").surface(1);
    // One Esc: not guessed, and seen to change nothing.
    assert!(!tap_at(&mut p, esc(), &hello, 0));
    ack(&mut p, 1, 2);
    let hello = at_revision(hello, 2);
    paint(&mut p, &hello);
    // A pair: not guessed either, and seen to empty the box.
    assert!(!tap_at(&mut p, esc(), &hello, 5_000));
    assert!(!tap_at(&mut p, esc(), &hello, 5_200));
    ack(&mut p, 3, 3);
    let empty = claude("").surface(3);
    paint(&mut p, &empty);
    // Seen both. Typed text, then the pair: the first press changes nothing, the second
    // blanks the text.
    tap_at(&mut p, key('a'), &empty, 6_000);
    tap_at(&mut p, key('b'), &empty, 6_010);
    ack(&mut p, 5, 4);
    let ab = claude("ab").surface(4);
    paint(&mut p, &ab);
    assert!(!tap_at(&mut p, esc(), &ab, 7_000));
    assert_eq!(miss(&p), None, "a key expected to change nothing");
    assert!(paint(&mut p, &ab).cells.is_empty());
    assert!(tap_at(&mut p, esc(), &ab, 7_200), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &ab).cursor, Some((2, 2)));
    ack(&mut p, 7, 5);
    assert_eq!(paint(&mut p, &claude("").surface(5)).judgments, vec![Judgment::Confirmed]);
    // Two presses far apart are two single ones.
    tap_at(&mut p, key('c'), &claude("").surface(5), 8_000);
    ack(&mut p, 8, 6);
    let c = claude("c").surface(6);
    paint(&mut p, &c);
    assert!(!tap_at(&mut p, esc(), &c, 9_000));
    assert!(!tap_at(&mut p, esc(), &c, 12_000));
    assert!(paint(&mut p, &c).cells.is_empty());
}

#[test]
fn a_frame_that_may_show_the_key_after_its_ack_is_not_painted_over() {
    // Recorded (Antigravity, End then Backspace held at 50 ms): the frame of End's ack already
    // showed the first Backspace. Taking it to show none put every later blank one cell too
    // far left, each "confirmed" by a frame equally one key ahead, until one was not.
    let now = Instant::now();
    let run = |gap_ms: u64| {
        let at = |ms: u64| now + Duration::from_millis(ms);
        let mut p = predictor();
        let typed_out = claude("hello world").surface(1);
        p.tap(&ClientEndpointId::Local, GEN, "p", &[ctrl('k')], Some(&typed_out), at(0));
        p.tap(&ClientEndpointId::Local, GEN, "p", &[backspace()], Some(&typed_out), at(gap_ms));
        // The ack of the first key, and its frame: "d" is gone already.
        ack(&mut p, 1, 2);
        let acked = claude("hello worl").surface(2);
        p.paint(&ClientEndpointId::Local, GEN, &acked, at(gap_ms + 10));
        p.tap(&ClientEndpointId::Local, GEN, "p", &[backspace()], Some(&acked), at(gap_ms + 50));
        let painted = p.paint(&ClientEndpointId::Local, GEN, &acked, at(gap_ms + 60));
        (p, painted)
    };
    // The frames that follow show the ack's frame was one key ahead.
    let ahead = |p: &mut Predictor| {
        ack(p, 3, 3);
        paint(p, &claude("hello wor").surface(3)).judgments
    };
    // Sent right behind the acked key: the frame may show it or not. Nothing is painted
    // (here the unknown key hid the epoch besides), and the guess goes without a withdrawal.
    let (mut p, painted) = run(50);
    assert!(painted.cells.is_empty() && painted.cursor.is_none(), "{painted:?}");
    assert!(!ahead(&mut p).contains(&Judgment::Wrong));
    // Sent well after it, the ack's frame is taken to show the acked key and no more: frames
    // like these would then be a wrong prediction.
    let (mut p, _) = run(400);
    assert!(ahead(&mut p).contains(&Judgment::Wrong));
}

#[test]
fn an_edge_key_that_recalls_history_teaches_nothing() {
    // Claude Code, live: Up on the first row recalls the previous prompt, whatever the
    // column; the cursor lands at the end of the recalled text.
    let mut p = seen_a_break();
    let s = claude("xy").surface(3);
    for (seq, revision) in [(2, 4), (3, 6)] {
        let typed_row = at_revision(claude_rows(&["xy"], (3, 2)).surface(1), revision - 1);
        paint(&mut p, &typed_row);
        assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &typed_row), "seen {seq}: still not guessed");
        assert!(paint(&mut p, &typed_row).cursor.is_none());
        ack(&mut p, seq, revision);
        paint(&mut p, &at_revision(claude_rows(&["reply ok"], (10, 2)).surface(1), revision));
    }
    // Nor does a recalled text that happens to put the cursor at the row's start.
    let mut p = seen_a_break();
    paint(&mut p, &s);
    let inside = claude_rows(&["xy"], (3, 2)).surface(3);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &inside));
    ack(&mut p, 2, 4);
    paint(&mut p, &claude_rows(&["reply ok"], (2, 2)).surface(4));
    let again = claude_rows(&["xy"], (3, 2)).surface(5);
    paint(&mut p, &again);
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &again));
}

#[test]
fn up_and_down_are_not_guessed_in_a_box_whose_rows_may_be_separate_fields() {
    // Two rows in one frame, never seen to grow from typing: a form, for all that is known.
    let s = claude_rows(&["user", "pass"], (6, 3)).surface(1);
    let mut p = predictor();
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &s));
    assert!(paint(&mut p, &s).cursor.is_none());
    ack(&mut p, 1, 2);
    let moved = claude_rows(&["user", "pass"], (6, 2)).surface(2);
    paint(&mut p, &moved);
    tap(&mut p, &typed("x"), &moved);
    assert!(paint(&mut p, &moved).cells.is_empty(), "the epoch broke: typing there is hidden");
    // On a shell line they are history.
    let shell = bash("ls").surface(1);
    let mut p = predictor();
    assert!(!tap(&mut p, &[arrow(ClientKeyCode::Up)], &shell));
    assert_eq!(p.tap_miss(&ClientEndpointId::Local, "p").map(|miss| miss.0), Some("unmodeled"));
}

#[test]
fn an_unpredicted_tap_says_why_without_quoting_the_screen() {
    // A hidden cursor on an ordinary cell: no cursor to predict from.
    let mut plain = claude_default_colours("secret");
    let cell = plain.at(8, 2);
    (cell.fg, cell.bg) = (0, 0);
    let plain = plain.surface(1);
    let mut p = predictor();
    assert!(!tap(&mut p, &typed("x"), &plain));
    let (reason, dump) = p.tap_miss(&ClientEndpointId::Local, "p").expect("a reason");
    assert_eq!(reason, "no_cursor");
    let dump = dump.expect("the cursor's surroundings").to_string();
    assert!(dump.contains("\"why\":\"hidden_cursor_on_plain_cell\""), "{dump}");
    assert!(dump.contains("\"visible\":false") && dump.contains("\"rule_above\":true"), "{dump}");
    for text in ["secret", "auto mode", "earlier", "❯"] {
        assert!(!dump.contains(text), "{text:?} leaked: {dump}");
    }
    // Other reasons carry no dump.
    let s = claude("").surface(1);
    let mut p = predictor();
    tap(&mut p, &[enter()], &s);
    assert_eq!(p.tap_miss(&ClientEndpointId::Local, "p").map(|miss| miss.0), Some("unmodeled"));
    tap(&mut p, &typed("x"), &s);
    assert_eq!(p.tap_miss(&ClientEndpointId::Local, "p").map(|miss| miss.0), Some("unsettled"));
    ack(&mut p, 2, 1);
    paint(&mut p, &s);
    assert!(tap(&mut p, &typed("y"), &s));
    assert_eq!(p.tap_miss(&ClientEndpointId::Local, "p").map(|miss| miss.0), Some("hidden_epoch"));
    let mut p = predictor();
    assert!(tap(&mut p, &typed("z"), &s));
    assert!(p.tap_miss(&ClientEndpointId::Local, "p").is_none(), "predicted and shown");
}

/// A predictor whose pane echoed a key typed in a hidden epoch at `empty`, the box drawn by
/// `typed_h` once `h` is in it, and then went back to `empty` after Enter (4 events).
fn echoed_in_box(empty: &Screen, typed_h: &Screen) -> Predictor {
    let mut p = predictor();
    tap(&mut p, &[enter()], &empty.surface(1));
    ack(&mut p, 1, 1);
    paint(&mut p, &empty.surface(1));
    assert!(tap(&mut p, &typed("h"), &empty.surface(1)));
    assert!(paint(&mut p, &empty.surface(1)).cells.is_empty(), "hidden: not known to echo yet");
    ack(&mut p, 2, 2);
    assert_eq!(paint(&mut p, &typed_h.surface(2)).judgments, vec![Judgment::Confirmed]);
    tap(&mut p, &[backspace(), enter()], &typed_h.surface(2));
    ack(&mut p, 4, 4);
    paint(&mut p, &empty.surface(4));
    p
}

#[test]
fn an_empty_box_whose_placeholder_echoed_before_shows_the_first_key_at_once() {
    let mut p = echoed_in_box(&codex(None), &codex(Some("h")));
    let empty = codex(None).surface(4);
    assert!(tap(&mut p, &typed("y"), &empty));
    assert_eq!(text_cells(&paint(&mut p, &empty)), vec![(2, 8, "y")]);
    // The same band asking for something else is another field.
    let mut p = echoed_in_box(&codex(None), &codex(Some("h")));
    let other = Screen::new(12, 0)
        .bg(0..W, 7..=9, CODEX_BAND)
        .text(0, 8, "› ", 0, 0)
        .text(2, 8, "Paste your API key", 0, DIM)
        .cursor(2, 8)
        .surface(4);
    paint(&mut p, &other);
    tap(&mut p, &typed("s"), &other);
    assert!(paint(&mut p, &other).cells.is_empty());
}

#[test]
fn an_empty_box_with_no_hint_is_remembered_by_the_text_under_it() {
    let mut p = echoed_in_box(&claude(""), &claude("h"));
    let empty = claude("").surface(4);
    assert!(tap(&mut p, &typed("y"), &empty));
    assert_eq!(text_cells(&paint(&mut p, &empty)), vec![(2, 2, "y")]);
    // What follows a wide gap in that text is a status that comes and goes: not keyed on.
    let mut p = echoed_in_box(&claude(""), &claude("h"));
    let status = claude("").text(24, 4, "1 warning", DARK_GRAY, 0).surface(4);
    paint(&mut p, &status);
    assert!(tap(&mut p, &typed("y"), &status));
    assert_eq!(text_cells(&paint(&mut p, &status)), vec![(2, 2, "y")]);
    // The same box over other text is another field (a dialog, a key entry).
    for footer in ["Enter to confirm · Esc to cancel", ""] {
        let mut p = echoed_in_box(&claude(""), &claude("h"));
        let mut other = claude("");
        for x in 0..W {
            *other.at(x, 4) = styled(" ", 0, 0, 0);
        }
        let other = other.text(2, 4, footer, DARK_GRAY, 0).surface(4);
        paint(&mut p, &other);
        tap(&mut p, &typed("s"), &other);
        assert!(paint(&mut p, &other).cells.is_empty(), "{footer:?}");
    }
    // Trusted and wrong (nothing echoed): forgotten.
    let mut p = echoed_in_box(&claude(""), &claude("h"));
    tap(&mut p, &typed("s"), &empty);
    ack(&mut p, 5, 5);
    assert_eq!(paint(&mut p, &claude("").surface(5)).judgments, vec![Judgment::Wrong]);
    tap(&mut p, &typed("e"), &claude("").surface(5));
    assert!(paint(&mut p, &claude("").surface(5)).cells.is_empty());
}

fn key_code(code: ClientKeyCode) -> ClientPaneInputEvent {
    let mut key = backspace();
    if let ClientPaneInputEvent::Key { code: slot, .. } = &mut key {
        *slot = code;
    }
    key
}

#[test]
fn home_and_end_move_a_painted_cursor_within_a_one_row_box() {
    let s = claude_default_colours("hi").surface(1);
    let mut p = predictor();
    assert!(tap(&mut p, &[key_code(ClientKeyCode::Home)], &s));
    let out = paint(&mut p, &s);
    assert_eq!(colours(&out, 2, 2), Some((CLAUDE_BG, CLAUDE_FG)), "the cursor's colours on 'h'");
    assert_eq!(colours(&out, 4, 2), Some((0, 0)), "and off the cell it left");
    assert!(text_cells(&out).iter().all(|(x, _, s)| (*x, *s) == (2, "h")), "no text changed");
    assert!(tap(&mut p, &[key_code(ClientKeyCode::End)], &s));
    assert_eq!(colours(&paint(&mut p, &s), 4, 2), Some((CLAUDE_BG, CLAUDE_FG)));
    // On a wrapped box Home may mean the row or the whole text: not guessed.
    let base = words();
    let wrapped = claude_rows(&[&base, "ccd"], (5, 3)).surface(1);
    let mut p = predictor();
    assert!(!tap(&mut p, &[key_code(ClientKeyCode::Home)], &wrapped));
    assert_eq!(p.tap_miss(&ClientEndpointId::Local, "p").map(|miss| miss.0), Some("edit_not_modeled"));
    assert!(paint(&mut p, &wrapped).cursor.is_none());
}

/// Codex 0.172.0 as a live session drew it: the alternate screen, no background band, a
/// visible cursor, a bold `›` and a dim placeholder in an otherwise plain row.
fn codex_live(text: Option<&str>, placeholder: &str) -> PaneSurfaceFrame {
    let screen = Screen::new(12, 0)
        .text(2, 2, "/model - choose what model to use", 0, DIM)
        .text(0, 8, "›", 0, 1)
        .text(2, 10, "GPT default · ~/work", 0, DIM);
    let screen = match text {
        None => screen.text(2, 8, placeholder, 0, DIM).cursor(2, 8),
        Some(text) => {
            let width = u16::try_from(text.chars().count()).unwrap();
            screen.text(2, 8, text, 0, 0).cursor(2 + width, 8)
        }
    };
    let mut surface = screen.surface(1);
    surface.panes[0].alternate_screen_active = true;
    surface
}

const ASK: &str = "Ask Codex to do anything";

fn at_revision(mut surface: PaneSurfaceFrame, revision: u64) -> PaneSurfaceFrame {
    surface.surface_revision = revision;
    surface
}

fn enter() -> ClientPaneInputEvent {
    let mut enter = backspace();
    if let ClientPaneInputEvent::Key { code, .. } = &mut enter {
        *code = ClientKeyCode::Enter;
    }
    enter
}

#[test]
fn the_first_key_on_a_plain_line_replaces_its_placeholder() {
    let empty = codex_live(None, ASK);
    assert!(field_of(&empty).is_none(), "no box: a plain line with a prompt");
    let mut p = predictor();
    assert!(tap(&mut p, &typed("h"), &empty));
    let out = paint(&mut p, &empty);
    assert_eq!(text_cells(&out), vec![(2, 8, "h")]);
    let blanked = out.cells.iter().filter(|cell| cell.symbol == " ").count();
    assert_eq!(blanked, usize::from(W - 3), "the hint is blanked to the end of the row");
    ack(&mut p, 1, 2);
    let out = paint(&mut p, &at_revision(codex_live(Some("h"), ASK), 2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
}

#[test]
fn erasing_the_last_character_expects_no_blank_where_a_placeholder_returns() {
    // The buffer starts on a frame that shows text: what an empty line looks like is not known.
    let mut p = predictor();
    let typed_h = codex_live(Some("h"), ASK);
    assert!(tap(&mut p, &[backspace()], &typed_h));
    ack(&mut p, 1, 2);
    let out = paint(&mut p, &at_revision(codex_live(None, ASK), 2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed], "the placeholder is not a wrong guess");
    // Several Backspaces in flight, one frame for all of them: the placeholder is back over
    // every cell they blanked.
    let mut p = predictor();
    let typed_hey = codex_live(Some("hey"), ASK);
    assert!(tap(&mut p, &[backspace(), backspace(), backspace(), backspace()], &typed_hey));
    ack(&mut p, 4, 2);
    let out = paint(&mut p, &at_revision(codex_live(None, ASK), 2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
    // The cursor is still judged: a line that did not empty is wrong.
    let mut p = predictor();
    tap(&mut p, &[backspace()], &typed_h);
    ack(&mut p, 1, 2);
    let out = paint(&mut p, &at_revision(codex_live(Some("h"), ASK), 2));
    assert_eq!(out.judgments, vec![Judgment::Wrong]);
    // Text that is not the last character is still checked cell by cell.
    let mut p = predictor();
    let typed_hi = codex_live(Some("hi"), ASK);
    tap(&mut p, &[backspace()], &typed_hi);
    ack(&mut p, 1, 2);
    let mut lying = at_revision(codex_live(Some("h"), ASK), 2);
    lying.frame.cells[8 * usize::from(W) + 3].symbol = "x".into();
    assert_eq!(paint(&mut p, &lying).judgments, vec![Judgment::Wrong]);
}

#[test]
fn typed_erased_and_typed_again_in_one_frame_is_not_wrong() {
    let mut p = predictor();
    let empty = codex_live(None, ASK);
    let mut keys = typed("h");
    keys.push(backspace());
    keys.extend(typed("i"));
    assert!(tap(&mut p, &keys, &empty));
    assert_eq!(text_cells(&paint(&mut p, &empty)), vec![(2, 8, "i")]);
    ack(&mut p, 3, 2);
    let out = paint(&mut p, &at_revision(codex_live(Some("i"), ASK), 2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
}

/// A predictor whose pane echoed a key typed at the empty line showing `placeholder`, in a
/// hidden epoch, and then went back to that empty line after Enter (4 events, revision 4).
fn echoed_at(placeholder: &str) -> Predictor {
    let mut p = predictor();
    tap(&mut p, &[enter()], &codex_live(None, placeholder));
    ack(&mut p, 1, 1);
    let empty = codex_live(None, placeholder);
    paint(&mut p, &empty);
    assert!(tap(&mut p, &typed("h"), &empty));
    assert!(paint(&mut p, &empty).cells.is_empty(), "hidden: not known to echo yet");
    ack(&mut p, 2, 2);
    let out = paint(&mut p, &at_revision(codex_live(Some("h"), placeholder), 2));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
    tap(&mut p, &[backspace(), enter()], &at_revision(codex_live(Some("h"), placeholder), 2));
    ack(&mut p, 4, 4);
    paint(&mut p, &at_revision(codex_live(None, placeholder), 4));
    p
}

#[test]
fn an_empty_line_whose_placeholder_echoed_before_shows_the_first_key_at_once() {
    let mut p = echoed_at(ASK);
    let empty = at_revision(codex_live(None, ASK), 4);
    assert!(tap(&mut p, &typed("y"), &empty));
    assert_eq!(text_cells(&paint(&mut p, &empty)), vec![(2, 8, "y")]);
    // Another field behind the same prompt glyph (a key, a password) is not that line.
    for other in ["Paste your API key here", ""] {
        let mut p = echoed_at(ASK);
        let field = at_revision(codex_live(None, other), 4);
        paint(&mut p, &field);
        tap(&mut p, &typed("s"), &field);
        assert!(paint(&mut p, &field).cells.is_empty(), "{other:?}");
    }
    // Text after the cursor that is not a placeholder: not an empty line.
    let mut p = echoed_at(ASK);
    let mut typed_over = at_revision(codex_live(None, ASK), 4);
    for cell in &mut typed_over.frame.cells[8 * usize::from(W) + 2..8 * usize::from(W) + 30] {
        cell.modifier = 0;
    }
    paint(&mut p, &typed_over);
    tap(&mut p, &typed("s"), &typed_over);
    assert!(paint(&mut p, &typed_over).cells.is_empty());
}

#[test]
fn a_remembered_placeholder_line_that_does_not_echo_is_forgotten() {
    let mut p = echoed_at(ASK);
    let empty = at_revision(codex_live(None, ASK), 4);
    tap(&mut p, &typed("s"), &empty);
    assert_eq!(text_cells(&paint(&mut p, &empty)), vec![(2, 8, "s")]);
    ack(&mut p, 5, 5);
    let silent = at_revision(codex_live(None, ASK), 5);
    assert_eq!(paint(&mut p, &silent).judgments, vec![Judgment::Wrong]);
    tap(&mut p, &typed("e"), &silent);
    assert!(paint(&mut p, &silent).cells.is_empty());
}

/// A terminal or agent theme: the colours every cell of a fixture carries. None of these
/// values is known to the predictor.
#[derive(Clone, Copy, Debug)]
struct Theme {
    name: &'static str,
    fg: u32,
    bg: u32,
    card: u32,
    prompt: u32,
    hint: (u32, u16),
    cursor: (u32, u32),
}

const THEMES: [Theme; 6] = [
    Theme {
        name: "dark truecolor",
        fg: 0x02_FC_E8_C3,
        bg: 0x02_1C_1B_19,
        card: 0x02_37_36_34,
        prompt: 0x02_B1_B9_F9,
        hint: (0x02_80_80_80, 0),
        cursor: (0x02_1C_1B_19, 0x02_FC_E8_C3),
    },
    Theme {
        name: "light truecolor",
        fg: 0x02_1E_1E_1E,
        bg: 0x02_FA_FA_FA,
        card: 0x02_EC_EC_EC,
        prompt: 0x02_57_3A_C8,
        hint: (0x02_AA_AA_AA, 0),
        cursor: (0x02_FF_FF_FF, 0x02_00_00_00),
    },
    Theme {
        name: "tinted (solarized-like)",
        fg: 0x02_83_94_96,
        bg: 0x02_00_2B_36,
        card: 0x02_07_36_42,
        prompt: 0x02_B5_89_00,
        hint: (0x02_58_6E_75, 0),
        cursor: (0x02_00_2B_36, 0x02_26_8B_D2),
    },
    Theme {
        name: "16-colour",
        fg: 0x00_00_00_08,
        bg: 0x00_00_00_01,
        card: 0x00_00_00_05,
        prompt: 0x00_00_00_03,
        hint: (0x00_00_00_09, 0),
        cursor: (0x00_00_00_01, 0x00_00_00_08),
    },
    Theme {
        name: "256-colour",
        fg: 0x01_00_00_FA,
        bg: 0x01_00_00_EA,
        card: 0x01_00_00_EC,
        prompt: 0x01_00_00_21,
        hint: (0x01_00_00_F4, 0),
        cursor: (0x01_00_00_EA, 0x01_00_00_FA),
    },
    Theme {
        name: "default colours with explicit ones",
        fg: 0,
        bg: 0,
        card: 0x02_37_36_34,
        prompt: 0,
        hint: (0, DIM),
        cursor: (0x02_1C_1B_19, 0x02_FC_E8_C3),
    },
];

impl Theme {
    fn screen(&self) -> Screen {
        let mut screen = Screen::new(12, self.bg);
        for cell in &mut screen.cells {
            cell.fg = self.fg;
        }
        screen
    }

    /// A Claude-style ruled box: a coloured prompt, `text`, and the cursor painted on the
    /// cell after it (the terminal cursor hidden there).
    fn ruled(&self, text: &str) -> Screen {
        let width = u16::try_from(text.chars().count()).unwrap();
        let mut screen = self
            .screen()
            .rule(1)
            .text(0, 2, "❯\u{a0}", self.prompt, 1)
            .text(2, 2, text, self.fg, 0)
            .rule(3)
            .text(2, 4, "⏵⏵ auto mode on", self.hint.0, self.hint.1)
            .cursor(2 + width, 2)
            .hidden();
        let cursor = screen.at(2 + width, 2);
        (cursor.fg, cursor.bg) = self.cursor;
        screen
    }

    /// A Codex-style band: a prompt, then `text` or the hint, and a visible cursor.
    fn band(&self, text: Option<&str>) -> Screen {
        let screen = self
            .screen()
            .bg(0..W, 7..=9, self.card)
            .text(0, 8, "› ", self.prompt, 1)
            .text(2, 11, "model · ~/work", self.hint.0, self.hint.1);
        match text {
            None => screen.text(2, 8, "Ask Codex to do anything", self.hint.0, self.hint.1).cursor(2, 8),
            Some(text) => {
                let width = u16::try_from(text.chars().count()).unwrap();
                screen.text(2, 8, text, self.fg, 0).cursor(2 + width, 8)
            }
        }
    }

    /// A shell line: a coloured prompt, then `text` and a visible cursor.
    fn shell(&self, text: &str) -> Screen {
        let width = u16::try_from(text.chars().count()).unwrap();
        self.screen()
            .text(0, 5, "user@host:~$ ", self.prompt, 0)
            .text(13, 5, text, self.fg, 0)
            .cursor(13 + width, 5)
    }
}

#[test]
fn a_painted_cursor_in_a_ruled_box_is_followed_in_any_theme() {
    for theme in THEMES {
        let name = theme.name;
        let s = theme.ruled("").surface(1);
        let cursor = effective_cursor(&s, &s.panes[0]).unwrap_or_else(|| panic!("{name}: no cursor"));
        assert_eq!(cursor.at(), (2, 2), "{name}");
        let mut p = predictor();
        assert!(tap(&mut p, &typed("hi"), &s), "{name}");
        let out = paint(&mut p, &s);
        assert_eq!(text_cells(&out), vec![(2, 2, "h"), (3, 2, "i")], "{name}");
        // Typed text in the row's own colours (not the prompt's, not the cursor's), the
        // cursor's colours on the cell after it.
        assert_eq!(colours(&out, 2, 2), Some((theme.fg, theme.bg)), "{name}");
        assert_eq!(colours(&out, 4, 2), Some(theme.cursor), "{name}");
        ack(&mut p, 2, 2);
        let typed_hi = theme.ruled("hi").surface(2);
        assert_eq!(paint(&mut p, &typed_hi).judgments, vec![Judgment::Confirmed], "{name}");
        // Home: the cursor's colours move onto 'h'; the cell it left is plain again.
        assert!(tap(&mut p, &[key_code(ClientKeyCode::Home)], &typed_hi), "{name}");
        let out = paint(&mut p, &typed_hi);
        assert_eq!(colours(&out, 2, 2), Some(theme.cursor), "{name}");
        assert_eq!(colours(&out, 4, 2).map(|c| c.1), Some(theme.bg), "{name}");
        // A row of cells in the cursor's background is a selection, not a cursor.
        let mut menu = theme.ruled("");
        for x in 3..9 {
            menu.at(x, 2).bg = theme.cursor.1;
        }
        let menu = menu.surface(1);
        assert!(effective_cursor(&menu, &menu.panes[0]).is_none(), "{name}");
    }
}

#[test]
fn a_band_with_a_hint_is_typed_into_in_any_theme() {
    for theme in THEMES {
        let name = theme.name;
        let (empty, typed_h) = (theme.band(None), theme.band(Some("h")));
        let field = field_of(&empty.surface(1)).unwrap_or_else(|| panic!("{name}: no box"));
        assert_eq!((field.framing, field.fill_bg), (FramingKind::BgCard, Some(theme.card)), "{name}");
        let mut p = predictor();
        let at = if theme.hint.1 & DIM != 0 {
            // A dim hint says what it is.
            1
        } else {
            // A hint only coloured apart is learned from the first key's echo.
            learn_hint(&mut p, &empty, &typed_h);
            3
        };
        let s = empty.surface(at);
        assert!(tap(&mut p, &typed("h"), &s), "{name}");
        let out = paint(&mut p, &s);
        assert_eq!(text_cells(&out), vec![(2, 8, "h")], "{name}");
        // The hint is blanked on the band's background; the key is in the colour typed
        // text was seen in, where one was (else the row's).
        assert!(out.cells.iter().all(|cell| cell.style.is_some_and(|style| style.bg == theme.card)), "{name}");
        assert_eq!(colours(&out, 2, 8).map(|c| c.0), Some(theme.fg), "{name}");
        ack(&mut p, at, at + 1);
        assert_eq!(paint(&mut p, &typed_h.surface(at + 1)).judgments, vec![Judgment::Confirmed], "{name}");
        // Erased again: the hint returns, and that is no wrong guess.
        assert!(tap(&mut p, &[backspace()], &typed_h.surface(at + 1)), "{name}");
        ack(&mut p, at + 1, at + 2);
        assert_eq!(paint(&mut p, &empty.surface(at + 2)).judgments, vec![Judgment::Confirmed], "{name}");
    }
}

#[test]
fn a_shell_line_is_typed_and_edited_in_any_theme() {
    for theme in THEMES {
        let name = theme.name;
        let mut p = predictor();
        let s = theme.shell("").surface(1);
        assert!(field_of(&s).is_none(), "{name}");
        assert!(tap(&mut p, &typed("ls"), &s), "{name}");
        let out = paint(&mut p, &s);
        assert_eq!(text_cells(&out), vec![(13, 5, "l"), (14, 5, "s")], "{name}");
        assert!(out.cells.iter().all(|cell| cell.style.is_none()), "{name}: the line's own styles");
        ack(&mut p, 2, 2);
        let typed_ls = theme.shell("ls").surface(2);
        assert_eq!(paint(&mut p, &typed_ls).judgments, vec![Judgment::Confirmed], "{name}");
        // Mid-line: the text after the cursor is the line's own (the style typed text has),
        // and moves along.
        assert!(tap(&mut p, &[left(), key('x')], &typed_ls), "{name}");
        let out = paint(&mut p, &typed_ls);
        assert_eq!(text_cells(&out), vec![(14, 5, "x"), (15, 5, "s")], "{name}");
        ack(&mut p, 4, 3);
        let mut done = theme.shell("lxs");
        done = done.cursor(15, 5);
        assert_eq!(paint(&mut p, &done.surface(3)).judgments, vec![Judgment::Confirmed], "{name}");
    }
}

#[test]
fn a_suggestion_coloured_apart_is_learned_from_how_it_behaves() {
    // fish in a light theme: "gi" typed, " status" suggested in a grey no table knows.
    let theme = THEMES[1];
    let suggest = |typed: &str, rest: &str| {
        let width = u16::try_from(typed.chars().count()).unwrap();
        theme.shell(typed).text(13 + width, 5, rest, theme.hint.0, 0).cursor(13 + width, 5)
    };
    let mut p = predictor();
    let s1 = suggest("gi", "t status").surface(1);
    assert!(!tap(&mut p, &typed("t"), &s1), "not guessed");
    ack(&mut p, 1, 2);
    // The echo: "git", and the suggestion did not move along (it starts one character on).
    let s2 = suggest("git", " status").surface(2);
    paint(&mut p, &s2);
    // Now it is known: typing writes over it, Backspace and End are left to the shell.
    assert!(tap(&mut p, &typed(" "), &s2));
    assert_eq!(paint(&mut p, &s2).cells.len(), 1, "one cell written, nothing shifted");
    assert!(!tap(&mut p, &[backspace()], &s2));
    // Text in the same colour as what was typed is the line's own from the start.
    let mut p = predictor();
    let plain = theme.shell("gitx").cursor(15, 5).surface(1);
    assert!(tap(&mut p, &typed("y"), &plain));
    assert_eq!(text_cells(&paint(&mut p, &plain)), vec![(15, 5, "y"), (16, 5, "t"), (17, 5, "x")]);
    // And text that did move along is learned as such: the same style at a line's start.
    let mut p = predictor();
    let recalled = theme.shell("make").cursor(13, 5).surface(1);
    assert!(!tap(&mut p, &typed("x"), &recalled), "no text before the cursor to compare with");
    ack(&mut p, 1, 2);
    paint(&mut p, &theme.shell("xmake").cursor(14, 5).surface(2));
    let again = theme.shell("xmake").cursor(13, 5).surface(2);
    assert!(tap(&mut p, &[left()], &theme.shell("xmake").cursor(14, 5).surface(2)));
    ack(&mut p, 2, 3);
    paint(&mut p, &at_revision(again.clone(), 3));
    assert!(tap(&mut p, &typed("y"), &at_revision(again, 3)));
}

#[test]
fn a_concealed_echo_never_reveals_a_hidden_epoch() {
    // A field that echoes what is typed in its own background colour (SGR 8 as the server
    // resolves it, or an application doing the same): the text is in the frame, not shown.
    let theme = THEMES[0];
    for hidden_attribute in [false, true] {
        let mut p = predictor();
        let empty = theme.shell("");
        tap(&mut p, &[enter()], &empty.surface(1));
        ack(&mut p, 1, 1);
        paint(&mut p, &empty.surface(1));
        assert!(tap(&mut p, &typed("s"), &empty.surface(1)));
        let mut echoed = theme.shell("s");
        if hidden_attribute {
            echoed.at(13, 5).modifier |= ratatui::style::Modifier::HIDDEN.bits();
        } else {
            echoed.at(13, 5).fg = theme.bg;
        }
        ack(&mut p, 2, 2);
        assert_eq!(paint(&mut p, &echoed.surface(2)).judgments, vec![Judgment::Confirmed]);
        tap(&mut p, &typed("e"), &echoed.surface(2));
        assert!(paint(&mut p, &echoed.surface(2)).cells.is_empty(), "the next key stays hidden");
    }
}

#[test]
fn password_and_pager_prompts_are_not_boxes() {
    let password = Screen::new(12, 0)
        .text(0, 4, "Password: ", 0, 0)
        .cursor(10, 4)
        .surface(1);
    assert!(field_of(&password).is_none());
    let less = Screen::new(12, 0)
        .text(0, 0, "line one", 0, 0)
        .text(0, 11, "(END)", 0, REVERSED)
        .cursor(5, 11)
        .surface(1);
    assert!(field_of(&less).is_none());
}

#[test]
fn a_scrolled_back_pane_has_no_cursor() {
    let mut screen = claude("");
    screen.scroll = 3;
    let s = screen.surface(1);
    assert!(effective_cursor(&s, &s.panes[0]).is_none());
    let mut p = predictor();
    assert!(!tap(&mut p, &typed("a"), &s));
}

#[test]
fn a_box_that_vanishes_breaks_the_epoch() {
    let mut p = predictor();
    let boxed = claude("").surface(1);
    tap(&mut p, &typed("a"), &boxed);
    ack(&mut p, 1, 2);
    paint(&mut p, &claude("a").surface(2));
    // The agent exited: a shell line at the same spot. What is typed next proves itself first.
    let shell = Screen::new(12, 0)
        .text(0, 2, "$ ", 0, 0)
        .cursor(2, 2)
        .surface(3);
    tap(&mut p, &typed("l"), &shell);
    assert!(paint(&mut p, &shell).cells.is_empty());
}

/// pi after growing: `rows` bottom-pinned above the lower rule (row 10), the software cursor
/// at `cursor`.
fn pi_rows(rows: &[&str], cursor: (u16, u16)) -> Screen {
    let count = u16::try_from(rows.len()).unwrap();
    let top = 10 - count;
    let mut screen = Screen::new(12, 0)
        .text(0, 0, "transcript", 0, 0)
        .rule(top - 1);
    for (y, row) in (top..).zip(rows) {
        screen = screen.text(0, y, row, 0, 0);
    }
    screen
        .rule(10)
        .text(0, 11, "~/proj  model", DARK_GRAY, 0)
        .reverse(cursor.0, cursor.1)
        .cursor(cursor.0, cursor.1)
        .hidden()
}

#[test]
fn pi_learns_its_wrap_edge_then_predicts_an_upward_wrap() {
    let mut p = predictor();
    let first = format!("{} ab", "x".repeat(33));
    // Uncalibrated: "cd" reach the floor (pane_w - 2), "ef" go unpredicted.
    tap(&mut p, &typed("cdef"), &pi(&first).surface(1));
    // pi wraps at pane_w - 1: "abcdef" moved up a row... the box grew up.
    let lead = format!("{} ", "x".repeat(33));
    let wrapped = pi_rows(&[&lead, "abcdef"], (6, 9)).surface(2);
    ack(&mut p, 4, 2);
    assert!(paint(&mut p, &wrapped).judgments.is_empty(), "reflowed");
    // A row seen holding text to pane_w - 1, the cursor right after it: the edge is exact.
    let full = format!("abcdef {} zz", "y".repeat(29));
    let edge = pi_rows(&[&lead, &full], (W - 1, 9)).surface(3);
    assert!(tap(&mut p, &typed("g"), &edge));
    let out = paint(&mut p, &edge);
    let symbol = |x: u16, y: u16| cell_at(&out, x, y).map(|cell| cell.symbol.as_str());
    assert_eq!(symbol(0, 6), Some("─"), "the upper rule moved up");
    assert_eq!(symbol(0, 7), Some("x"));
    assert_eq!(symbol(0, 8), Some("a"));
    assert_eq!(symbol(37, 8), Some(" "), "the unfinished word left the row");
    assert_eq!((symbol(0, 9), symbol(1, 9), symbol(2, 9)), (Some("z"), Some("z"), Some("g")));
    let cursor = cell_at(&out, 3, 9).expect("software cursor");
    assert_ne!(cursor.style.unwrap().modifier & REVERSED, 0);
    assert_eq!(out.cursor, None);
    let kept = format!("abcdef {} ", "y".repeat(29));
    let settled = pi_rows(&[&lead, &kept, "zzg"], (3, 9)).surface(4);
    ack(&mut p, 5, 4);
    assert_eq!(paint(&mut p, &settled).judgments, vec![Judgment::Confirmed]);
}

/// agy wraps at pane_w - 1. A word ending flush with that edge, then " hello": the frame
/// looks like a split word, but it is a word wrap at the typed space.
fn agy_exact_fit_then_word(space_typed: bool, flush_with_pane: bool) -> InputField {
    let end = if flush_with_pane { W } else { W - 1 };
    let text = format!("{} {}", "a".repeat(5), "b".repeat(usize::from(end - 2 - 6)));
    let before = Screen::new(12, 0)
        .rule(1)
        .text(0, 2, "> ", 0, 0)
        .text(2, 2, &text, 0, 0)
        .rule(3)
        .cursor(end.min(W - 1), 2)
        .surface(1);
    let after = Screen::new(12, 0)
        .rule(1)
        .text(0, 2, "> ", 0, 0)
        .text(2, 2, &text, 0, 0)
        .text(2, 3, "hello", 0, 0)
        .rule(4)
        .cursor(7, 3)
        .surface(2);
    let base = field_of(&before).unwrap();
    let mut calibration = field::WrapCalibration::default();
    calibration.observe(None, false, &before, &before.panes[0]);
    calibration.observe(Some(&base), space_typed, &after, &after.panes[0]);
    let cursor = effective_cursor(&after, &after.panes[0]).unwrap();
    detect(&after, &after.panes[0], cursor, &calibration, &field::Look::default()).unwrap()
}

#[test]
fn an_exact_fit_word_then_a_space_and_a_word_stays_word_wrap() {
    // Short of the pane edge: never a split, space or not.
    let learned = agy_exact_fit_then_word(false, false);
    assert_eq!(learned.wrap_mode, WrapMode::Word);
    assert_eq!((learned.wrap_right, learned.wrap_exact), (W - 1, false));
    // Flush with the pane edge, but a space was typed: word wrap, no tight overflow bound.
    let learned = agy_exact_fit_then_word(true, true);
    assert_eq!(learned.wrap_mode, WrapMode::Word);
    assert_eq!((learned.wrap_right, learned.wrap_exact), (W, false));
}

/// pi with 37 letters: the software cursor on column 37; the next two keys reach column 39.
fn hinted_pi(hint: Option<&str>) -> PaintOutput {
    let mut p = predictor();
    if let Some(hint) = hint {
        p.on_editor_hint(&ClientEndpointId::Local, GEN, "p", 1, Some(hint));
    }
    let s = pi(&"x".repeat(37)).surface(1);
    tap(&mut p, &typed("ab"), &s);
    paint(&mut p, &s)
}

#[test]
fn an_editor_hint_gives_the_exact_wrap_width_before_any_wrap() {
    // Unseen and unhinted, text stops two columns short of the pane edge.
    assert_eq!(text_cells(&hinted_pi(None)), vec![(37, 9, "a")]);
    // pi says it wraps at width 39: both keys are predicted.
    let hint = "v=1:seq=3:keys=37:row=0:rows=1:col=37:width=39:lrow=0:ac=0:pre=:post=";
    assert_eq!(
        text_cells(&hinted_pi(Some(hint))),
        vec![(37, 9, "a"), (38, 9, "b")]
    );
}

#[test]
fn a_hint_that_does_not_fit_the_box_is_ignored() {
    // Wrong column (stale), wrong row count, too wide, and an unknown version.
    for hint in [
        "v=1:row=0:rows=1:col=5:width=39",
        "v=1:row=0:rows=2:col=37:width=39",
        "v=1:row=0:rows=1:col=37:width=60",
        "v=2:row=0:rows=1:col=37:width=39",
    ] {
        assert_eq!(text_cells(&hinted_pi(Some(hint))), vec![(37, 9, "a")], "{hint}");
    }
}

// ---- Review 4: defects, each first seen failing ----

/// Taps `events` at `ms` after a fixed start, so that tests can space keys in time.
fn tap_ms(p: &mut Predictor, events: &[ClientPaneInputEvent], surface: &PaneSurfaceFrame, ms: u64) -> bool {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let at = *START.get_or_init(Instant::now) + Duration::from_millis(ms);
    p.tap(&ClientEndpointId::Local, GEN, "p", events, Some(surface), at)
}

fn modified(code: ClientKeyCode, modifiers: u8, count: u16) -> ClientPaneInputEvent {
    let mut event = key_code(code);
    if let ClientPaneInputEvent::Key { modifiers: slot, repeat_count, .. } = &mut event {
        (*slot, *repeat_count) = (modifiers, count);
    }
    event
}

#[test]
fn a_second_word_jump_in_flight_does_not_lose_what_the_first_shows() {
    // Two word jumps a fifth of a second apart, well inside one round trip: the frame of the
    // first one's ack still shows what that key does.
    let text = "alpha beta gamma delta";
    let at = |column: u16, revision: u64| claude_rows(&[text], (2 + column, 2)).surface(revision);
    let mut p = predictor();
    let s = at(22, 1);
    assert!(!tap_ms(&mut p, &[alt('b')], &s, 0));
    assert!(!tap_ms(&mut p, &[alt('b')], &s, 200));
    ack(&mut p, 1, 2);
    paint(&mut p, &at(17, 2));
    ack(&mut p, 2, 3);
    let s = at(11, 3);
    paint(&mut p, &s);
    assert!(tap_ms(&mut p, &[alt('b')], &s, 2_000), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2 + 6, 2)), "no epoch was broken: the jump shows");
}

#[test]
fn word_rules_that_disagree_are_narrowed_though_another_jump_is_in_flight() {
    // "foo-bar baz qux": from "baz" the rules differ ("bar" or "foo-bar"). That jump is not
    // guessed; the one pressed right behind it must not lose what its frame shows.
    let text = "foo-bar baz qux";
    let at = |column: u16, revision: u64| claude_rows(&[text], (2 + column, 2)).surface(revision);
    let mut p = predictor();
    let s = at(15, 1);
    tap_ms(&mut p, &[alt('b')], &s, 0);
    ack(&mut p, 1, 2);
    let s = at(12, 2);
    paint(&mut p, &s);
    assert!(tap_ms(&mut p, &[alt('b')], &s, 1_000), "{:?}", miss(&p));
    ack(&mut p, 2, 3);
    let s = at(8, 3);
    paint(&mut p, &s);
    // The rules differ here: tried unpainted, not shown.
    tap_ms(&mut p, &[alt('b')], &s, 2_000);
    assert_eq!(miss(&p), Some("awaiting_confirmation"));
    tap_ms(&mut p, &[alt('b')], &s, 2_200);
    assert!(paint(&mut p, &s).cursor.is_none());
    ack(&mut p, 3, 4);
    paint(&mut p, &at(4, 4));
    ack(&mut p, 4, 5);
    paint(&mut p, &at(0, 5));
    // Seen: "bar", not "foo-bar". From "baz" again it is now predicted.
    tap_ms(&mut p, &[alt('f')], &at(0, 5), 4_000);
    ack(&mut p, 5, 6);
    paint(&mut p, &at(3, 6));
    let s = at(8, 7);
    paint(&mut p, &s);
    assert!(tap_ms(&mut p, &[alt('b')], &s, 6_000), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2 + 4, 2)));
}

#[test]
fn an_unrelated_cursor_correction_leaves_the_word_rule() {
    let text = "alpha beta gamma";
    let at = |column: u16, revision: u64| claude_rows(&[text], (2 + column, 2)).surface(revision);
    let mut p = predictor();
    tap_ms(&mut p, &[alt('b')], &at(16, 1), 0);
    ack(&mut p, 1, 2);
    let s = at(11, 2);
    paint(&mut p, &s);
    // Left, and the server puts the cursor somewhere else: a correction of that key only.
    assert!(tap_ms(&mut p, &[arrow(ClientKeyCode::Left)], &s, 1_000));
    ack(&mut p, 2, 3);
    let s = at(13, 3);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Wrong]);
    assert!(tap_ms(&mut p, &[alt('b')], &s, 2_000), "{:?}", miss(&p));
}

#[test]
fn word_jumps_are_learned_on_a_shell_line_too() {
    let at = |column: u16, revision: u64| {
        let mut screen = bash("foo bar baz");
        screen = screen.cursor(18 + column, 5);
        screen.surface(revision)
    };
    let mut p = predictor();
    tap_ms(&mut p, &[alt('b')], &at(11, 1), 0);
    ack(&mut p, 1, 2);
    let s = at(8, 2);
    paint(&mut p, &s);
    assert!(tap_ms(&mut p, &[alt('b')], &s, 1_000), "{:?}", miss(&p));
}

#[test]
fn word_jump_keys_in_the_forms_a_terminal_may_send() {
    use super::{classify, InputClass};
    let word = |forward, key, count| InputClass::Word { forward, key, count };
    // Held, and coalesced into one event (the Windows console does).
    assert_eq!(classify(&modified(ClientKeyCode::Left, 4, 3)), word(false, 1, 3));
    assert_eq!(classify(&modified(ClientKeyCode::Right, 2, 2)), word(true, 2, 2));
    // Meta for Alt (`CSI 1;9D`).
    assert_eq!(classify(&modified(ClientKeyCode::Left, 0x20, 1)), word(false, 1, 1));
    // Caps Lock, or Shift held with it.
    assert_eq!(classify(&modified(ClientKeyCode::Char('B'), 4, 1)), word(false, 0, 1));
    assert_eq!(classify(&modified(ClientKeyCode::Char('F'), 5, 1)), word(true, 0, 1));
    // Two Esc presses a terminal joined into Alt+Esc (macOS keeps `ESC ESC` whole).
    assert_eq!(classify(&modified(ClientKeyCode::Esc, 4, 1)), InputClass::Clear { key: 1 });
    // Cmd+arrows are not word jumps (line start and end on a Mac).
    assert_eq!(classify(&modified(ClientKeyCode::Left, 8, 1)), InputClass::EpochBreak);
}

#[test]
fn the_kept_column_survives_a_frame_that_settles_only_the_first_of_two_moves() {
    let rows = ["abcdef", "xy", "123456"];
    let mut p = seen_a_break();
    let s = claude_rows(&rows, (8, 2)).surface(3);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Down)], &s));
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Down)], &s));
    assert_eq!(paint(&mut p, &s).cursor, Some((8, 4)));
    ack(&mut p, 2, 4);
    let out = paint(&mut p, &claude_rows(&rows, (4, 3)).surface(4));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
    assert_eq!(out.cursor, Some((8, 4)), "still the column the run started from");
}

#[test]
fn a_clearing_key_is_learned_though_its_ack_comes_before_its_frame() {
    let mut p = predictor();
    let hello = codex(Some("hello")).surface(1);
    tap(&mut p, &[ctrl('c')], &hello);
    // The ack names revision 2; the frame painted meanwhile is still the old one.
    ack(&mut p, 1, 2);
    paint(&mut p, &hello);
    paint(&mut p, &codex(None).surface(2));
    let empty = codex(None).surface(3);
    tap(&mut p, &typed("ab"), &empty);
    ack(&mut p, 3, 4);
    let ab = codex(Some("ab")).surface(4);
    paint(&mut p, &ab);
    assert!(tap(&mut p, &[ctrl('c')], &ab), "{:?}", miss(&p));
}

#[test]
fn a_hint_is_learned_though_a_second_key_follows_the_first_at_once() {
    // "hi" typed into a hint in a style not seen before, without waiting a round trip.
    let typed_text = |text: &str, revision: u64| {
        let width = u16::try_from(text.len()).unwrap();
        Screen::new(12, 0)
            .rule(1)
            .text(0, 2, "> ", 0x01_00_00_05, 0)
            .text(2, 2, text, 0, 0)
            .rule(3)
            .cursor(2 + width, 2)
            .surface(revision)
    };
    let mut p = predictor();
    let empty = agy().surface(1);
    tap_ms(&mut p, &typed("h"), &empty, 0);
    tap_ms(&mut p, &typed("i"), &empty, 200);
    ack(&mut p, 1, 2);
    paint(&mut p, &typed_text("h", 2));
    // (A third key, built on the frame that shows the first.)
    tap_ms(&mut p, &typed("!"), &typed_text("h", 2), 400);
    ack(&mut p, 3, 3);
    paint(&mut p, &typed_text("hi!", 3));
    // Erased again (by whatever means): the hint is back, and now known for one.
    let empty = agy().surface(4);
    paint(&mut p, &empty);
    assert!(tap_ms(&mut p, &typed("x"), &empty, 3_000), "{:?}", miss(&p));
}

#[test]
fn one_esc_breaks_the_epoch_whatever_was_learned() {
    // Esc then "b" may be a split Alt-B, or vi's normal mode: nothing typed after one Esc is
    // shown before it echoes. (Two Esc presses clear the box here, and were seen to.)
    let now = Instant::now();
    let at = |ms: u64| now + Duration::from_millis(ms);
    let esc = || key_code(ClientKeyCode::Esc);
    let send = |p: &mut Predictor, event: ClientPaneInputEvent, surface: &PaneSurfaceFrame, ms: u64| {
        p.tap(&ClientEndpointId::Local, GEN, "p", &[event], Some(surface), at(ms))
    };
    let mut p = predictor();
    let hello = claude("hello").surface(1);
    send(&mut p, esc(), &hello, 0);
    ack(&mut p, 1, 2);
    let hello = at_revision(hello, 2);
    paint(&mut p, &hello);
    send(&mut p, esc(), &hello, 5_000);
    send(&mut p, esc(), &hello, 5_200);
    ack(&mut p, 3, 3);
    let empty = claude("").surface(3);
    paint(&mut p, &empty);
    send(&mut p, key('a'), &empty, 6_000);
    ack(&mut p, 4, 4);
    let a = claude("a").surface(4);
    paint(&mut p, &a);
    send(&mut p, esc(), &a, 7_000);
    send(&mut p, key('b'), &a, 8_000);
    assert!(paint(&mut p, &a).cells.is_empty(), "nothing after one Esc is shown unproven");
    // The pair still clears, and shows.
    let mut p2 = predictor();
    let hello = claude("hello").surface(1);
    send(&mut p2, esc(), &hello, 5_000);
    send(&mut p2, esc(), &hello, 5_200);
    ack(&mut p2, 2, 2);
    let empty = claude("").surface(2);
    paint(&mut p2, &empty);
    send(&mut p2, key('a'), &empty, 6_000);
    ack(&mut p2, 3, 3);
    let a = claude("a").surface(3);
    paint(&mut p2, &a);
    send(&mut p2, esc(), &a, 7_000);
    assert!(send(&mut p2, esc(), &a, 7_200), "{:?}", miss(&p2));
    assert_eq!(paint(&mut p2, &a).cursor, Some((2, 2)));
}

#[test]
fn what_was_learned_about_a_box_does_not_follow_the_pane_into_a_shell() {
    // Word jumps learned in an agent's box; the agent exits and the pane shows a shell line.
    let text = "alpha beta gamma";
    let mut p = predictor();
    tap_ms(&mut p, &[alt('b')], &claude_rows(&[text], (18, 2)).surface(1), 0);
    ack(&mut p, 1, 2);
    let s = claude_rows(&[text], (13, 2)).surface(2);
    paint(&mut p, &s);
    assert!(tap_ms(&mut p, &[alt('b')], &s, 1_000));
    ack(&mut p, 2, 3);
    paint(&mut p, &claude_rows(&[text], (8, 2)).surface(3));
    let shell = bash("foo bar baz").surface(4);
    paint(&mut p, &shell);
    // Typing there builds a buffer on the new framing: the profile starts over.
    tap_ms(&mut p, &typed("x"), &shell, 3_000);
    ack(&mut p, 3, 5);
    let shell = bash("foo bar bazx").surface(5);
    paint(&mut p, &shell);
    assert!(!tap_ms(&mut p, &[alt('b')], &shell, 5_000), "not known for this program");
}

#[test]
fn a_break_is_learned_from_a_frame_that_already_shows_the_next_letter() {
    let mut p = predictor();
    let one = claude("ab").surface(1);
    tap_ms(&mut p, &[ctrl_j()], &one, 0);
    tap_ms(&mut p, &typed("x"), &one, 40);
    ack(&mut p, 2, 2);
    paint(&mut p, &claude_rows(&["ab", "x"], (3, 3)).surface(2));
    let fresh = claude("cd").surface(3);
    paint(&mut p, &fresh);
    assert!(tap_ms(&mut p, &[ctrl_j()], &fresh, 3_000), "{:?}", miss(&p));
}

#[test]
fn an_edge_key_in_an_empty_box_teaches_nothing_about_a_box_with_text() {
    // Down in an empty box (its hint showing) does nothing. With text in the box the same
    // key may do something else: not taken for known.
    let hint = || {
        Screen::new(12, 0)
            .text(0, 0, "earlier output", 0, 0)
            .rule(1)
            .text(0, 2, "❯\u{a0}", 0, 0)
            .text(2, 2, "Try \"fix lint errors\"", 0, DIM)
            .rule(3)
            .text(2, 4, "? for shortcuts", DARK_GRAY, 0)
            .cursor(2, 2)
    };
    let mut p = seen_a_break();
    let empty = hint().surface(3);
    paint(&mut p, &empty);
    tap_ms(&mut p, &[arrow(ClientKeyCode::Down)], &empty, 0);
    ack(&mut p, 2, 4);
    paint(&mut p, &hint().surface(4));
    let rows = claude_rows(&["ab", "cdef"], (4, 3)).surface(5);
    paint(&mut p, &rows);
    tap_ms(&mut p, &[arrow(ClientKeyCode::Left)], &rows, 2_000);
    assert!(!tap_ms(&mut p, &[arrow(ClientKeyCode::Down)], &rows, 2_200));
    assert_eq!(miss(&p), Some("leaves_the_text"));
}


#[test]
fn the_trace_names_a_key_but_never_what_was_typed() {
    let shapes = super::key_shapes(&[alt('b'), key('s'), modified(ClientKeyCode::Left, 4, 2)]).to_string();
    assert_eq!(
        shapes,
        r#"[{"code":"Char('b')","modifiers":4,"repeat":1},{"code":"Char","modifiers":0,"repeat":1},{"code":"Left","modifiers":4,"repeat":2}]"#
    );
}

#[test]
fn a_frame_that_says_nothing_about_the_keys_in_flight_is_not_taken_to_show_none() {
    // Recorded (Codex, typing through a wrap): the frame showed the cursor on the new row
    // with nothing left of it, and the last typed letters were not on that row. "None of
    // the keys in flight shows" fits any such frame; it was taken for certain, and the
    // frame after it (one key in) made a wrong prediction of it.
    let mut pane = super::PaneState::default();
    pane.acked_text.push_back("al".into());
    let pending: Vec<super::SentEvent> =
        "pha".chars().enumerate().map(|(i, c)| (i as u64 + 1, Some(vec![PredictedOp::Insert(c.to_string())]))).collect();
    let pending: Vec<&super::SentEvent> = pending.iter().collect();
    let wrapped = claude_rows(&["one two three", ""], (2, 3)).surface(1);
    let rect = wrapped.panes[0].inner_rect;
    assert_eq!(pane.shown_of(&pending, &wrapped, rect, (2, 3), false), (0, false));
    // Where the line does show typed text, the count is certain as before.
    let shown = claude_rows(&["one two three", "alp"], (5, 3)).surface(1);
    assert_eq!(pane.shown_of(&pending, &shown, rect, (5, 3), false), (1, true));
}

#[test]
fn key_releases_between_presses_change_nothing() {
    // A terminal that reports releases (kitty event types, as Ghostty does) sends one after
    // each press: an event of its own, acked like any other, that does nothing.
    let release = |mut event: ClientPaneInputEvent| {
        if let ClientPaneInputEvent::Key { kind, .. } = &mut event {
            *kind = ClientKeyKind::Release;
        }
        event
    };
    // Word jumps are learned through them.
    let text = "alpha beta gamma delta";
    let at = |column: u16, revision: u64| claude_rows(&[text], (2 + column, 2)).surface(revision);
    let mut p = predictor();
    let s = at(22, 1);
    tap_ms(&mut p, &[alt('b')], &s, 0);
    tap_ms(&mut p, &[release(alt('b'))], &s, 60);
    tap_ms(&mut p, &[alt('b')], &s, 200);
    tap_ms(&mut p, &[release(alt('b'))], &s, 260);
    ack(&mut p, 2, 2);
    paint(&mut p, &at(17, 2));
    ack(&mut p, 4, 3);
    let s = at(11, 3);
    paint(&mut p, &s);
    assert!(tap_ms(&mut p, &[alt('b')], &s, 2_000), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2 + 6, 2)));
    // And two Esc presses are still a pair.
    let esc = || key_code(ClientKeyCode::Esc);
    let mut p = predictor();
    let hello = claude("hello").surface(1);
    tap_ms(&mut p, &[esc()], &hello, 5_000);
    tap_ms(&mut p, &[release(esc())], &hello, 5_050);
    tap_ms(&mut p, &[esc()], &hello, 5_200);
    tap_ms(&mut p, &[release(esc())], &hello, 5_250);
    ack(&mut p, 4, 2);
    let empty = claude("").surface(2);
    paint(&mut p, &empty);
    tap_ms(&mut p, &typed("a"), &empty, 6_000);
    ack(&mut p, 5, 3);
    let a = claude("a").surface(3);
    paint(&mut p, &a);
    tap_ms(&mut p, &[esc()], &a, 7_000);
    tap_ms(&mut p, &[release(esc())], &a, 7_050);
    assert!(tap_ms(&mut p, &[esc()], &a, 7_200), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &a).cursor, Some((2, 2)));
}

// ---- Held keys, trial word jumps, cutting keys ----

#[test]
fn backspace_gives_a_wrapped_word_back_to_the_row_above() {
    // The reverse of a word wrap: the last row's one word, erased down to what fits behind
    // the row above, goes back there and the box loses the row. The buffer lives through
    // it, so a held Backspace keeps painting.
    let mut p = predictor();
    let base = words();
    tap(&mut p, &typed("ccd"), &claude(&base).surface(1));
    ack(&mut p, 3, 2);
    paint(&mut p, &claude_rows(&[&base, "ccd"], (5, 3)).surface(2));
    let filled_row = format!("{} zz", "w".repeat(33));
    let filled = claude_rows(&[&base, &filled_row], (W - 2, 3)).surface(4);
    assert!(tap(&mut p, &typed("f"), &filled));
    ack(&mut p, 4, 5);
    let above = format!("{} ", "w".repeat(33));
    let wrapped = claude_rows(&[&base, &above, "zzf"], (5, 4)).surface(5);
    assert_eq!(paint(&mut p, &wrapped).judgments, vec![Judgment::Confirmed]);
    // "zz" fits behind the row above again: back it goes, and the box shrinks.
    assert!(tap(&mut p, &[backspace()], &wrapped), "{:?}", miss(&p));
    let out = paint(&mut p, &wrapped);
    assert_eq!(out.cursor, Some((W - 2, 3)));
    assert_eq!(cell_at(&out, 36, 3).map(|cell| cell.symbol.as_str()), Some("z"));
    assert_eq!(cell_at(&out, 0, 4).map(|cell| cell.symbol.as_str()), Some("─"), "rule moved up");
    // More Backspaces go on from there, in the same buffer.
    assert!(tap(&mut p, &[backspace(), backspace()], &wrapped), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &wrapped).cursor, Some((36, 3)));
    ack(&mut p, 7, 6);
    let joined = claude_rows(&[&base, &above], (36, 3)).surface(6);
    assert_eq!(paint(&mut p, &joined).judgments, vec![Judgment::Confirmed]);
}


#[test]
fn a_word_key_not_seen_yet_rides_on_the_rule_another_key_showed() {
    // Alt-B was seen to jump by words. Ctrl-Left has not been seen either way: it is tried,
    // unpainted, and once a frame agrees the next press shows at once.
    let text = "alpha beta gamma delta";
    let at = |column: u16, revision: u64| claude_rows(&[text], (2 + column, 2)).surface(revision);
    let mut p = predictor();
    tap_ms(&mut p, &[alt('b')], &at(22, 1), 0);
    ack(&mut p, 1, 2);
    let s = at(17, 2);
    paint(&mut p, &s);
    let ctrl_left = || modified(ClientKeyCode::Left, 2, 1);
    assert!(tap_ms(&mut p, &[ctrl_left()], &s, 1_000), "{:?}", miss(&p));
    assert_eq!(miss(&p), Some("awaiting_confirmation"));
    assert!(paint(&mut p, &s).cursor.is_none(), "a trial is not painted");
    // The second press, before the first one's frame.
    assert!(tap_ms(&mut p, &[ctrl_left()], &s, 1_200));
    ack(&mut p, 2, 3);
    let out = paint(&mut p, &at(11, 3));
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
    assert_eq!(out.cursor, Some((2 + 6, 2)), "and the second press shows");
    // A key that turns out not to jump is dropped without a withdrawal, and not tried again.
    let mut p = predictor();
    tap_ms(&mut p, &[alt('b')], &at(22, 1), 0);
    ack(&mut p, 1, 2);
    let s = at(17, 2);
    paint(&mut p, &s);
    tap_ms(&mut p, &[ctrl_left()], &s, 1_000);
    ack(&mut p, 2, 3);
    let out = paint(&mut p, &at(17, 3));
    assert!(!out.judgments.contains(&Judgment::Wrong), "{:?}", out.judgments);
    assert!(!tap_ms(&mut p, &[ctrl_left()], &at(17, 3), 3_000));
}

#[test]
fn a_jump_forward_is_tried_where_the_rules_differ() {
    // Only jumps back were seen: whether one forward lands at the end of the word or the
    // start of the next is open. The first is tried unpainted; its frame settles it.
    let text = "alpha beta gamma delta";
    let at = |column: u16, revision: u64| claude_rows(&[text], (2 + column, 2)).surface(revision);
    let mut p = predictor();
    tap_ms(&mut p, &[alt('b')], &at(22, 1), 0);
    ack(&mut p, 1, 2);
    let s = at(17, 2);
    paint(&mut p, &s);
    tap_ms(&mut p, &[alt('b')], &s, 1_000);
    ack(&mut p, 2, 3);
    let s = at(11, 3);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    // From "gamma": its end, or the start of "delta".
    assert!(tap_ms(&mut p, &[alt('f')], &s, 2_000), "{:?}", miss(&p));
    assert_eq!(miss(&p), Some("awaiting_confirmation"));
    assert!(paint(&mut p, &s).cursor.is_none());
    ack(&mut p, 3, 4);
    let s = at(16, 4);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    // Now known: to the end of the word. Back and forward again, painted.
    tap_ms(&mut p, &[alt('b')], &s, 4_000);
    ack(&mut p, 4, 5);
    let s = at(11, 5);
    paint(&mut p, &s);
    assert!(tap_ms(&mut p, &[alt('f')], &s, 6_000), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2 + 16, 2)));
}

#[test]
fn cutting_keys_are_predicted_once_seen_to_cut() {
    // Ctrl-K, Ctrl-U, Ctrl-W, Alt-Backspace and Delete on a shell line (bash: Ctrl-W takes
    // everything back to a blank, Alt-Backspace only letters and digits).
    let line = |text: &str, column: u16, revision: u64| bash(text).cursor(18 + column, 5).surface(revision);
    let alt_backspace = || modified(ClientKeyCode::Backspace, 4, 1);
    let delete = || key_code(ClientKeyCode::Delete);
    // Each one seen once: (key, text, cursor) -> (text, cursor).
    type Cut = (ClientPaneInputEvent, (&'static str, u16), (&'static str, u16));
    let seen: [Cut; 5] = [
        (ctrl('k'), ("foo bar-baz qux", 8), ("foo bar-", 8)),
        (ctrl('u'), ("foo bar-baz qux", 8), ("baz qux", 0)),
        (ctrl('w'), ("foo bar-baz qux", 11), ("foo  qux", 4)),
        (alt_backspace(), ("foo bar-baz qux", 11), ("foo bar- qux", 8)),
        (delete(), ("foo bar-baz qux", 4), ("foo ar-baz qux", 4)),
    ];
    let mut p = predictor();
    let mut seq = 0;
    let mut revision = 1;
    for (event, (text, column), (after, to)) in &seen {
        let s = line(text, *column, revision);
        paint(&mut p, &s);
        assert!(!tap_ms(&mut p, std::slice::from_ref(event), &s, 10_000 * seq), "not guessed before it was seen");
        seq += 1;
        revision += 1;
        ack(&mut p, seq, revision);
        paint(&mut p, &line(after, *to, revision));
        revision += 1;
    }
    // Typed text shows the epoch the unknown keys hid.
    let s = line("one two-three", 13, revision);
    paint(&mut p, &s);
    tap_ms(&mut p, &typed("x"), &s, 90_000);
    seq += 1;
    revision += 1;
    ack(&mut p, seq, revision);
    let s = line("one two-threex", 14, revision);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    // Alt-Backspace: "threex" goes; the blanks are underlined like Backspace's.
    assert!(tap_ms(&mut p, &[alt_backspace()], &s, 91_000), "{:?}", miss(&p));
    let out = paint(&mut p, &s);
    assert_eq!(out.cursor, Some((18 + 8, 5)));
    assert!(out.cells.iter().any(|cell| cell.x == 18 + 8 && cell.symbol.trim().is_empty()), "{:?}", out.cells);
    // Ctrl-W from there: "two-" back to the blank.
    assert!(tap_ms(&mut p, &[ctrl('w')], &s, 91_200), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((18 + 4, 5)));
    // Ctrl-U: the rest.
    assert!(tap_ms(&mut p, &[ctrl('u')], &s, 91_400), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((18, 5)));
    seq += 3;
    revision += 1;
    ack(&mut p, seq, revision);
    assert_eq!(paint(&mut p, &line("", 0, revision)).judgments, vec![Judgment::Confirmed]);
    // A key that did something else teaches nothing.
    let mut p = predictor();
    let s = line("foo bar", 3, 1);
    tap_ms(&mut p, &[ctrl('k')], &s, 0);
    ack(&mut p, 1, 2);
    let s = line("foo bar", 7, 2);
    paint(&mut p, &s);
    assert!(!tap_ms(&mut p, &[ctrl('k')], &line("foo bar", 3, 3), 5_000));
}

#[test]
fn a_key_sent_behind_another_is_learned_from_the_two_frames_around_it() {
    // Ctrl-W, then Alt-Backspace 300 ms later, inside one round trip: where the second was
    // sent from is not known when it is sent. The frame that shows just the first key is
    // its "before"; the frame that shows just the second, its "after".
    let line = |text: &str, column: u16, revision: u64| bash(text).cursor(18 + column, 5).surface(revision);
    let alt_backspace = || modified(ClientKeyCode::Backspace, 4, 1);
    let mut p = predictor();
    let s = line("aa bb-cc dd", 11, 1);
    tap_ms(&mut p, &[ctrl('w')], &s, 0);
    tap_ms(&mut p, &[alt_backspace()], &s, 300);
    ack(&mut p, 1, 2);
    paint(&mut p, &line("aa bb-cc", 9, 2));
    ack(&mut p, 2, 3);
    paint(&mut p, &line("aa bb-", 6, 3));
    // Both were seen: typed text first (the unknown keys hid the epoch), then each predicts.
    let s = line("aa bb-", 6, 3);
    tap_ms(&mut p, &typed("x"), &s, 5_000);
    ack(&mut p, 3, 4);
    let s = line("aa bb-x", 7, 4);
    assert_eq!(paint(&mut p, &s).judgments, vec![Judgment::Confirmed]);
    assert!(tap_ms(&mut p, &[alt_backspace()], &s, 6_000), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((18 + 6, 5)));
    ack(&mut p, 4, 5);
    let s = line("aa bb", 5, 6);
    paint(&mut p, &line("aa bb-", 6, 5));
    paint(&mut p, &s);
    assert!(tap_ms(&mut p, &[ctrl('w')], &s, 8_000), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((18 + 3, 5)));
}

// ---- Mac report at 150 ms: wrapped lines, rows, first submit, first break ----

/// A shell line that fills the pane's width and runs on into the next row.
fn bash_wrapped(tail: &str, cursor: (u16, u16)) -> Screen {
    Screen::new(12, 0)
        .text(0, 5, "user@host:~/proj$ ", 0, 0)
        .text(18, 5, &"w".repeat(usize::from(W - 18)), 0, 0)
        .text(0, 6, tail, 0, 0)
        .cursor(cursor.0, cursor.1)
}

#[test]
fn home_and_end_on_a_shell_line_that_wraps() {
    // Recorded on the Mac (bash, a 174-key line in a 157-column pane): Ctrl-A was refused,
    // which broke the epoch, and everything after it stayed hidden.
    let mut p = predictor();
    let s = bash_wrapped("tail", (4, 6)).surface(1);
    assert!(tap(&mut p, &[key_code(ClientKeyCode::Home)], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((18, 5)), "the start of the line's first row");
    // What is typed there reflows the line: not predicted, but no epoch is broken.
    assert!(!tap(&mut p, &typed("x"), &s));
    assert_eq!(miss(&p), Some("stopped_until_settled"));
    ack(&mut p, 2, 2);
    let mut shifted = bash_wrapped("wtail", (19, 5));
    shifted = shifted.text(18, 5, "x", 0, 0);
    let s = shifted.surface(2);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[key_code(ClientKeyCode::End)], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((5, 6)), "the end of its last row, shown at once");
}

#[test]
fn arrows_cross_the_rows_of_a_box_that_holds_one_text() {
    // Recorded (Claude, two breaks, then Left held): at a row's start Left was refused and
    // the keys behind it waited. It goes to the end of the row above; Right, back.
    let mut p = seen_a_break();
    let s = claude_rows(&["ab", "cd"], (3, 3)).surface(3);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Left), arrow(ClientKeyCode::Left)], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((4, 2)));
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Right)], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2, 3)));
    ack(&mut p, 4, 4);
    assert_eq!(paint(&mut p, &at_revision(claude_rows(&["ab", "cd"], (2, 3)).surface(1), 4)).judgments, vec![Judgment::Confirmed]);
}

/// A predictor that has seen Claude's box wrap: `words()` and "ccd" on a second row, three
/// keys sent and acked, the wrap edge known.
fn seen_a_wrap() -> Predictor {
    let mut p = predictor();
    let s = claude(&words()).surface(1);
    tap(&mut p, &typed("cc"), &s);
    tap(&mut p, &typed("d"), &s);
    ack(&mut p, 3, 2);
    paint(&mut p, &wrapped_at((5, 3), 2));
    p
}

fn wrapped_at(cursor: (u16, u16), revision: u64) -> PaneSurfaceFrame {
    claude_rows(&[&words(), "ccd"], cursor).surface(revision)
}

#[test]
fn home_and_ctrl_a_on_a_wrapped_row_are_learned_apart() {
    // Recorded on the Mac and here (Claude): Home goes to the start of the cursor's row,
    // Ctrl-A to the start of the line it is a row of. Home taught Ctrl-A the row, and
    // Ctrl-A was then painted a row too low.
    let mut p = seen_a_wrap();
    // Not seen: not guessed.
    assert!(!tap(&mut p, &[key_code(ClientKeyCode::Home)], &wrapped_at((5, 3), 2)));
    assert_eq!(miss(&p), Some("edit_not_modeled"));
    ack(&mut p, 4, 3);
    paint(&mut p, &wrapped_at((2, 3), 3));
    let s = wrapped_at((5, 3), 4);
    paint(&mut p, &s);
    // Home was seen to go to the row's start. Ctrl-A was not seen at all.
    assert!(!tap(&mut p, &[ctrl('a')], &s), "Home does not teach Ctrl-A");
    assert_eq!(miss(&p), Some("edit_not_modeled"));
    ack(&mut p, 5, 5);
    paint(&mut p, &wrapped_at((2, 2), 5));
    let s = wrapped_at((5, 3), 6);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[ctrl('a')], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2, 2)), "the line's start");
    ack(&mut p, 6, 7);
    let s = wrapped_at((5, 3), 7);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[key_code(ClientKeyCode::Home)], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2, 3)), "the row's start");
}

#[test]
fn end_in_a_box_of_typed_breaks_stays_on_its_line() {
    // Recorded on the Mac (Claude and Codex, "ab", Ctrl-J, "cd", Ctrl-J, "e", then Ctrl-E
    // from the first row): Ctrl-E, seen to reach the end of a wrapped text, was painted at
    // the end of the last row, and the Backspace after it erased there. Rows a break made
    // are lines of their own.
    let mut p = seen_a_wrap();
    tap(&mut p, &[ctrl('e')], &wrapped_at((4, 2), 2));
    ack(&mut p, 4, 3);
    // Seen: from the first row of a wrapped text to the end of its last.
    paint(&mut p, &wrapped_at((5, 3), 3));
    let broken = |cursor: (u16, u16), revision: u64| claude_rows(&["ab", "cd", "e"], cursor).surface(revision);
    let s = broken((3, 2), 4);
    paint(&mut p, &s);
    tap(&mut p, &[ctrl('e'), backspace()], &s);
    let out = paint(&mut p, &s);
    // (Erasing on a row above the last is not predicted.)
    assert_eq!(out.cursor, Some((4, 2)), "the end of the first row: {:?}", miss(&p));
    assert!(out.cells.iter().all(|cell| cell.y == 2), "nothing is erased on another row");
    // Home and End need no learning where a row is its whole line.
    let mut p = seen_a_break();
    let s = claude_rows(&["ab", "cdef"], (4, 3)).surface(3);
    paint(&mut p, &s);
    assert!(tap(&mut p, &[key_code(ClientKeyCode::Home)], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((2, 3)));
    // Already there: some applications go on to the line above. Not guessed.
    assert!(!tap(&mut p, &[ctrl('a')], &s));
}

#[test]
fn right_stops_at_the_end_of_a_line_typed_where_a_longer_row_was() {
    // Recorded on the Mac (Claude): a wrapped text was erased, "one two three four" typed
    // on the row its second row had been on, and Right held past its end painted the
    // cursor two cells beyond it. How far a row of the wrapped text reached was kept.
    let mut p = seen_a_wrap();
    let s = wrapped_at((5, 3), 2);
    // Left over the start of the second row, onto the end of the first.
    let left = || arrow(ClientKeyCode::Left);
    assert!(tap(&mut p, &[left(), left(), left(), left()], &s), "{:?}", miss(&p));
    ack(&mut p, 7, 3);
    paint(&mut p, &wrapped_at((35, 2), 3));
    let one = claude("one").surface(4);
    paint(&mut p, &one);
    tap(&mut p, &[arrow(ClientKeyCode::Left)], &one);
    for _ in 0..3 {
        tap(&mut p, &[arrow(ClientKeyCode::Right)], &one);
    }
    assert_eq!(paint(&mut p, &one).cursor, Some((5, 2)));
}

#[test]
fn the_first_epoch_of_a_session_teaches_its_prompt_too() {
    // Recorded: the first keys after the first submit of a session were hidden, those after
    // the second shown. The box a session starts in is shown from the start, so nothing
    // "revealed" it; the literal echo of what is typed there proves it all the same.
    let mut p = predictor();
    let empty = codex(None).surface(1);
    assert!(tap(&mut p, &typed("hi"), &empty));
    ack(&mut p, 2, 2);
    let hi = codex(Some("hi")).surface(2);
    assert_eq!(paint(&mut p, &hi).judgments, vec![Judgment::Confirmed]);
    tap(&mut p, &[enter()], &hi);
    ack(&mut p, 3, 3);
    let again = codex(None).surface(3);
    paint(&mut p, &again);
    assert!(tap(&mut p, &typed("x"), &again));
    assert!(text_cells(&paint(&mut p, &again)).contains(&(2, 8, "x")), "shown at once");
}

#[test]
fn the_first_break_in_a_pane_is_tried_and_what_follows_it_shows_once_it_holds() {
    let mut p = predictor();
    let one = claude("ab").surface(1);
    assert!(tap(&mut p, &[ctrl_j()], &one), "{:?}", miss(&p));
    assert!(tap(&mut p, &typed("c"), &one), "{:?}", miss(&p));
    assert!(paint(&mut p, &one).cells.is_empty(), "unpainted until a frame agrees");
    ack(&mut p, 1, 2);
    let broken = claude_rows(&["ab", ""], (2, 3)).surface(2);
    let out = paint(&mut p, &broken);
    assert_eq!(out.judgments, vec![Judgment::Confirmed]);
    assert!(text_cells(&out).contains(&(2, 3, "c")), "{:?}", text_cells(&out));
    // A box that does something else with the key: dropped without a withdrawal.
    let mut p = predictor();
    tap(&mut p, &[ctrl_j()], &one);
    ack(&mut p, 1, 2);
    let out = paint(&mut p, &at_revision(claude("").surface(1), 2));
    assert!(!out.judgments.contains(&Judgment::Wrong), "{:?}", out.judgments);
}

#[test]
fn backspace_crosses_the_rows_of_a_shell_line_that_wraps() {
    // Recorded on the Mac: erasing a wrapped shell line stopped being predicted at the start
    // of its second row (the key was refused there, which broke the epoch).
    let mut p = predictor();
    let s = bash_wrapped("t", (1, 6)).surface(1);
    assert!(tap(&mut p, &[backspace(), backspace(), backspace()], &s), "{:?}", miss(&p));
    let out = paint(&mut p, &s);
    assert_eq!(out.cursor, Some((W - 2, 5)), "two cells into the row above");
    ack(&mut p, 3, 2);
    let mut erased = Screen::new(12, 0).text(0, 5, "user@host:~/proj$ ", 0, 0);
    erased = erased.text(18, 5, &"w".repeat(usize::from(W - 20)), 0, 0).cursor(W - 2, 5);
    assert_eq!(paint(&mut p, &erased.surface(2)).judgments, vec![Judgment::Confirmed]);
}

#[test]
fn a_wrapped_shell_line_whose_row_ends_in_a_typed_blank_is_still_one_line() {
    // Recorded (bash, words): the wrap fell behind a space, so the first row's last cell
    // was blank and the line was taken for two. Backspace at the second row's start was
    // refused and the rest of the erase stayed hidden.
    let row = format!("{} ", "w".repeat(usize::from(W - 19)));
    let screen = |tail: &str, cursor: (u16, u16)| {
        Screen::new(12, 0)
            .text(0, 5, "user@host:~/proj$ ", 0, 0)
            .text(18, 5, &row, 0, 0)
            .text(0, 6, tail, 0, 0)
            .cursor(cursor.0, cursor.1)
    };
    let mut p = predictor();
    let s = screen("", (0, 6)).surface(1);
    assert!(tap(&mut p, &[backspace(), backspace()], &s), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &s).cursor, Some((W - 2, 5)));
    // A line one cell short of the edge with nothing under it is one row: End stays on it.
    let mut p = predictor();
    let s = screen("", (W - 1, 5)).surface(1);
    tap(&mut p, &[key_code(ClientKeyCode::End)], &s);
    assert_ne!(paint(&mut p, &s).cursor.map(|at| at.1), Some(6));
}

#[test]
fn a_box_that_echoed_with_text_in_it_is_known_when_it_stands_empty_without_a_hint() {
    // Recorded (Claude): a session's first box shows a hint, the box after the first submit
    // none, so its first keys were hidden. The box that echoed is the same box.
    let mut p = predictor();
    let hinted = claude("").text(2, 2, "Try \"fix lint errors\"", 0, DIM).surface(1);
    assert!(tap(&mut p, &typed("hi"), &hinted), "{:?}", miss(&p));
    ack(&mut p, 2, 2);
    let hi = claude("hi").surface(2);
    assert_eq!(paint(&mut p, &hi).judgments, vec![Judgment::Confirmed]);
    tap(&mut p, &[enter()], &hi);
    ack(&mut p, 3, 3);
    let again = claude("").surface(3);
    paint(&mut p, &again);
    assert!(tap(&mut p, &typed("x"), &again));
    assert!(text_cells(&paint(&mut p, &again)).contains(&(2, 2, "x")), "{:?}", miss(&p));
}

#[test]
fn end_after_a_key_that_was_not_followed_goes_no_further_than_the_text_shown() {
    // Recorded (Claude and agy): "world", a clearing key, "xy", then End was shown at the
    // end of "world": how far the text reached was remembered across the key that cut it.
    let mut p = predictor();
    let world = claude("world").surface(1);
    assert!(tap(&mut p, &[arrow(ClientKeyCode::Left), arrow(ClientKeyCode::Right)], &world));
    ack(&mut p, 2, 2);
    paint(&mut p, &at_revision(claude("world").surface(1), 2));
    tap(&mut p, &[ctrl('c')], &world);
    ack(&mut p, 3, 3);
    let xy = claude("xy").surface(3);
    paint(&mut p, &xy);
    tap(&mut p, &[key_code(ClientKeyCode::End)], &xy);
    assert_ne!(paint(&mut p, &xy).cursor, Some((7, 2)), "{:?}", miss(&p));
}


#[test]
fn a_cursor_that_comes_back_does_not_confirm_the_keys_that_brought_it_back() {
    // Recorded on the Mac and here (Codex, six Lefts then six Rights at 40 ms): the frame
    // of the first Left's ack shows the cursor where Left, Left, Right would leave it too.
    // It was taken to show all three; the next Right then started from a frame that showed
    // only two, a cell short, and the cursor stayed a cell short until judged wrong.
    let at = |cursor: u16, revision: u64| claude("abcdef").cursor(cursor, 2).surface(revision);
    let mut p = predictor();
    let s = at(8, 1);
    let (left, right) = (|| arrow(ClientKeyCode::Left), || arrow(ClientKeyCode::Right));
    assert!(tap(&mut p, &[left(), left(), right()], &s));
    ack(&mut p, 1, 2);
    paint(&mut p, &at(7, 2));
    // The second Left shows: the third key is still to come.
    let behind = at(6, 3);
    paint(&mut p, &behind);
    assert!(tap(&mut p, &[right()], &behind), "{:?}", miss(&p));
    assert_eq!(paint(&mut p, &behind).cursor, Some((8, 2)));
}

#[test]
fn right_after_a_backspace_that_joined_two_rows_stops_at_the_text_end() {
    // Recorded here (Codex, a wrapped text erased, a line typed, Right held past its end):
    // the Backspace that took the last row away counted the cursor's way back up the row as
    // text typed, twice, and Right went past the end of what was typed after it.
    let mut p = predictor();
    let text = format!("{} xy", "x".repeat(33));
    tap(&mut p, &typed("z"), &codex(Some(&text)).surface(1));
    let grown = codex_rows(&[&format!("{text}z"), ""], (2, 8)).surface(2);
    ack(&mut p, 1, 2);
    paint(&mut p, &grown);
    assert!(tap(&mut p, &[backspace()], &grown), "{:?}", miss(&p));
    let joined = paint(&mut p, &grown).cursor;
    assert_eq!(joined, Some((38, 8)));
    tap(&mut p, &[arrow(ClientKeyCode::Right)], &grown);
    assert_eq!(paint(&mut p, &grown).cursor, joined);
}

#[test]
fn delete_and_ctrl_k_change_the_text_though_the_cursor_stays() {
    // Recorded here and on the Mac (Claude, Delete pressed three times in a line): seen
    // to take one character each time, and never predicted. A key that leaves the cursor
    // where it was passed for one that did nothing.
    let line = |text: &str, column: u16, revision: u64| bash(text).cursor(18 + column, 5).surface(revision);
    let delete = || key_code(ClientKeyCode::Delete);
    let mut p = predictor();
    let s = line("abcdef", 2, 1);
    paint(&mut p, &s);
    tap(&mut p, &[delete()], &s);
    ack(&mut p, 1, 2);
    paint(&mut p, &line("abdef", 2, 2));
    tap(&mut p, &[ctrl('k')], &line("abdef", 2, 2));
    ack(&mut p, 2, 3);
    paint(&mut p, &line("ab", 2, 3));
    // Typed text shows the epoch the unknown keys hid.
    tap(&mut p, &typed("x"), &line("ab", 2, 3));
    ack(&mut p, 3, 4);
    let s = line("abxyz", 2, 4);
    paint(&mut p, &line("abx", 3, 4));
    paint(&mut p, &s);
    assert!(tap(&mut p, &[delete()], &s), "{:?}", miss(&p));
    let out = paint(&mut p, &s);
    assert_eq!(out.cursor, Some((20, 5)));
    assert!(text_cells(&out).contains(&(20, 5, "y")), "{:?}", text_cells(&out));
    assert!(tap(&mut p, &[ctrl('k')], &s), "{:?}", miss(&p));
    assert!(paint(&mut p, &s).cells.iter().any(|cell| cell.x == 20 && cell.symbol.trim().is_empty()));
}
