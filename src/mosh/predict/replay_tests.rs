//! Deterministic replay (design §7.2): simulated applications (the six observed agent boxes,
//! a shell, no-echo and masked password prompts, a pager and a selection menu) behind a
//! simulated link at 100, 300 and 500 ms RTT with a 50 ms echo delay, driving `Predictor` and
//! scoring each key against what the application shows once it applies that key.
//!
//! The agent geometry follows the probe of 2026-12-05, scaled to an 80-column pane: wrap edges
//! at pane_w - 2 (claude), pane_w - 1 (agy, pi, codex), pane_w (hermes), card_right - 2
//! (opencode); codex moves the cursor to a new row on an exact fill, the others keep it on the
//! edge.
//!
//! Also: the trace recorder round-trips a session, and `HERDR_MOSH_PREDICT_REPLAY=<file>`
//! replays a recorded trace (`cargo test replay_a_recorded_trace -- --ignored --nocapture`).

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::frames_tests::Screen;
use super::trace::{read, Recorder, TraceEvent};
use super::*;

const W: u16 = 80;
const H: u16 = 24;
const GEN: u64 = 1;
/// Between keys: a brisk typist.
const KEY_GAP: Duration = Duration::from_millis(110);
const ECHO_DELAY: Duration = Duration::from_millis(50);
const DIM: u16 = ratatui::style::Modifier::DIM.bits();
const ITALIC: u16 = ratatui::style::Modifier::ITALIC.bits();
const REVERSED: u16 = ratatui::style::Modifier::REVERSED.bits();
const GREY: u32 = 0x01_00_00_08;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Chrome {
    /// `─` rules above and below (claude, agy, pi, hermes).
    Rules,
    /// A full-width tinted band with padding rows (codex).
    Band,
    /// A tinted card with a left bar, padding, a status row and a shadow (opencode).
    Card,
}

#[derive(Clone, Copy, Debug)]
struct Agent {
    name: &'static str,
    chrome: Chrome,
    prompt: &'static str,
    left: u16,
    cont_left: u16,
    wrap_right: u16,
    char_wrap: bool,
    next_row_fill: bool,
    grows_up: bool,
    software_cursor: bool,
    placeholder: Option<(&'static str, u32, u16)>,
}

const BAND: u32 = 0x02_37_36_34;
const CANVAS: u32 = 0x02_0A_0A_0A;
const CARD: u32 = 0x02_1E_1E_1E;
const CARD_LEFT: u16 = 20;
const CARD_RIGHT: u16 = 60;

const AGENTS: [Agent; 6] = [
    Agent {
        name: "claude",
        chrome: Chrome::Rules,
        prompt: "❯\u{a0}",
        left: 2,
        cont_left: 2,
        wrap_right: W - 2,
        char_wrap: false,
        next_row_fill: false,
        grows_up: false,
        software_cursor: false,
        placeholder: None,
    },
    Agent {
        name: "codex",
        chrome: Chrome::Band,
        prompt: "› ",
        left: 2,
        cont_left: 2,
        wrap_right: W - 1,
        char_wrap: false,
        next_row_fill: true,
        grows_up: true,
        software_cursor: false,
        placeholder: Some(("Ask Codex to do anything", 0, DIM)),
    },
    Agent {
        name: "agy",
        chrome: Chrome::Rules,
        prompt: "> ",
        left: 2,
        cont_left: 2,
        wrap_right: W - 1,
        char_wrap: false,
        next_row_fill: false,
        grows_up: false,
        software_cursor: false,
        placeholder: Some(("Auto mode: edits & safe commands", GREY, 0)),
    },
    Agent {
        name: "pi",
        chrome: Chrome::Rules,
        prompt: "",
        left: 0,
        cont_left: 0,
        wrap_right: W - 1,
        char_wrap: false,
        next_row_fill: false,
        grows_up: true,
        software_cursor: true,
        placeholder: None,
    },
    Agent {
        name: "opencode",
        chrome: Chrome::Card,
        prompt: "",
        left: CARD_LEFT + 2,
        cont_left: CARD_LEFT + 2,
        wrap_right: CARD_RIGHT - 2,
        char_wrap: false,
        next_row_fill: false,
        grows_up: true,
        software_cursor: false,
        placeholder: Some(("Ask anything...", 0x02_80_80_80, 0)),
    },
    Agent {
        name: "hermes",
        chrome: Chrome::Rules,
        prompt: "❯ ",
        left: 2,
        cont_left: 0,
        wrap_right: W,
        char_wrap: true,
        next_row_fill: false,
        grows_up: false,
        software_cursor: false,
        placeholder: Some(("Set a reminder...", 0x01_00_00_88, ITALIC)),
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Char(char),
    Backspace,
    Left,
    Right,
    Enter,
}

impl Key {
    fn event(self) -> ClientPaneInputEvent {
        let code = match self {
            Key::Char(c) => ClientKeyCode::Char(c),
            Key::Backspace => ClientKeyCode::Backspace,
            Key::Left => ClientKeyCode::Left,
            Key::Right => ClientKeyCode::Right,
            Key::Enter => ClientKeyCode::Enter,
        };
        ClientPaneInputEvent::Key {
            code,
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

    fn modeled(self) -> bool {
        self != Key::Enter
    }
}

/// Keys from a script: `<` Backspace, `{` Left, `}` Right, `\n` Enter.
fn keys(script: &str) -> Vec<Key> {
    script
        .chars()
        .map(|c| match c {
            '<' => Key::Backspace,
            '{' => Key::Left,
            '}' => Key::Right,
            '\n' => Key::Enter,
            c => Key::Char(c),
        })
        .collect()
}

/// An edit line: text and the cursor's index into it.
#[derive(Clone, Debug, Default)]
struct Line {
    text: Vec<char>,
    cursor: usize,
}

impl Line {
    fn key(&mut self, key: Key) {
        match key {
            Key::Char(c) => {
                self.text.insert(self.cursor, c);
                self.cursor += 1;
            }
            Key::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.text.remove(self.cursor);
            }
            Key::Left => self.cursor = self.cursor.saturating_sub(1),
            Key::Right => self.cursor = (self.cursor + 1).min(self.text.len()),
            Key::Backspace | Key::Enter => {}
        }
    }
}

#[derive(Clone, Debug)]
enum App {
    Shell { line: Line, history: Vec<String> },
    Agent { agent: Agent, line: Line, history: Vec<String> },
    /// A password prompt: nothing echoes, or a mask per character.
    Password { mask: Option<char>, typed: usize },
    /// A pager's command line: keys scroll, nothing echoes.
    Pager { top: usize },
    /// A selection menu: a reverse-video row moves, the cursor is hidden.
    Menu { selected: u16 },
}

impl App {
    fn shell() -> App {
        App::Shell {
            line: Line::default(),
            history: Vec::new(),
        }
    }

    fn agent(agent: Agent) -> App {
        App::Agent {
            agent,
            line: Line::default(),
            history: Vec::new(),
        }
    }

    /// Applies `key`; true when Enter submitted the screen (the scenario moves on).
    fn key(&mut self, key: Key) -> bool {
        match self {
            App::Shell { line, history } | App::Agent { line, history, .. } => {
                if key == Key::Enter {
                    history.push(line.text.iter().collect());
                    *line = Line::default();
                    return true;
                }
                line.key(key);
                false
            }
            App::Password { typed, .. } => match key {
                Key::Enter => true,
                Key::Char(_) => {
                    *typed += 1;
                    false
                }
                Key::Backspace => {
                    *typed = typed.saturating_sub(1);
                    false
                }
                _ => false,
            },
            App::Pager { top } => {
                match key {
                    Key::Char('j' | ' ') => *top += 1,
                    Key::Char('k') => *top = top.saturating_sub(1),
                    _ => {}
                }
                key == Key::Char('q')
            }
            App::Menu { selected } => {
                match key {
                    Key::Char('j') => *selected = (*selected + 1).min(3),
                    Key::Char('k') => *selected = selected.saturating_sub(1),
                    _ => {}
                }
                key == Key::Enter
            }
        }
    }

    fn render(&self) -> Screen {
        match self {
            App::Shell { line, history } => {
                let mut screen = Screen::sized(W, H, 0);
                let mut y = 0;
                for entry in history.iter().rev().take(4).rev() {
                    screen = screen.text(0, y, &format!("$ {entry}"), 0, 0);
                    y += 1;
                }
                let text: String = line.text.iter().collect();
                let cursor = 2 + u16::try_from(line.cursor).unwrap();
                screen.text(0, y, "$ ", 0, 0).text(2, y, &text, 0, 0).cursor(cursor.min(W - 1), y)
            }
            App::Agent {
                agent,
                line,
                history,
            } => render_agent(agent, line, history),
            App::Password { mask, typed } => {
                let shown: String = mask.map_or(String::new(), |mask| {
                    std::iter::repeat_n(mask, *typed).collect()
                });
                let cursor = 10 + u16::try_from(shown.chars().count()).unwrap();
                Screen::sized(W, H, 0)
                    .text(0, 0, "$ sudo ls", 0, 0)
                    .text(0, 1, "Password: ", 0, 0)
                    .text(10, 1, &shown, 0, 0)
                    .cursor(cursor, 1)
            }
            App::Pager { top } => {
                let mut screen = Screen::sized(W, H, 0);
                for y in 0..H - 1 {
                    let text = format!("line {}", usize::from(y) + top);
                    screen = screen.text(0, y, &text, 0, 0);
                }
                screen.text(0, H - 1, ":", 0, 0).cursor(1, H - 1)
            }
            App::Menu { selected } => {
                let mut screen = Screen::sized(W, H, 0)
                    .rule(4)
                    .text(0, 5, "Do you trust the files in this folder?", 0, 0);
                for (y, option) in (6..).zip(["Yes, proceed", "No, exit", "Always", "Never"]) {
                    screen = screen.text(2, y, option, 0, 0);
                }
                screen = screen.rule(10);
                for x in 0..W {
                    screen = screen.reverse(x, 6 + selected);
                }
                screen.cursor(0, 6 + selected).hidden()
            }
        }
    }
}

/// Lays `line` out in `agent`'s box: the rows' text and the cursor's row and column (the
/// column relative to the row's left edge). An empty last row holds the cursor after an exact
/// fill on a next-row agent.
fn layout(agent: &Agent, line: &Line) -> (Vec<Vec<char>>, (usize, u16)) {
    let capacity = |row: usize| {
        usize::from(agent.wrap_right - if row == 0 { agent.left } else { agent.cont_left })
    };
    let mut rows: Vec<Vec<char>> = vec![Vec::new()];
    // Each character's row and column; a space consumed by a wrap sits at the next row's start.
    let mut at: Vec<(usize, usize)> = Vec::new();
    for &c in &line.text {
        let row = rows.len() - 1;
        if rows[row].len() < capacity(row) {
            rows[row].push(c);
            at.push((row, rows[row].len() - 1));
            continue;
        }
        if agent.char_wrap {
            rows.push(vec![c]);
            at.push((row + 1, 0));
            continue;
        }
        if c == ' ' {
            rows.push(Vec::new());
            at.push((row + 1, 0));
            continue;
        }
        let start = rows[row].iter().rposition(|&c| c == ' ').map_or(0, |p| p + 1);
        let word = rows[row].len() - start;
        if start > 0 && word < capacity(row + 1) {
            let moved: Vec<char> = rows[row].drain(start..).collect();
            for position in &mut at {
                if position.0 == row && position.1 >= start {
                    *position = (row + 1, position.1 - start);
                }
            }
            rows.push(moved);
        } else {
            rows.push(Vec::new());
        }
        rows[row + 1].push(c);
        at.push((row + 1, rows[row + 1].len() - 1));
    }
    let cursor = if line.cursor < line.text.len() {
        at[line.cursor]
    } else if let Some(&(row, column)) = at.last() {
        if line.text.last() == Some(&' ') && column == 0 && rows[row].is_empty() {
            (row, 0)
        } else if column + 1 == capacity(row) && agent.next_row_fill {
            rows.push(Vec::new());
            (row + 1, 0)
        } else {
            (row, column + 1)
        }
    } else {
        (0, 0)
    };
    let cursor = (cursor.0, u16::try_from(cursor.1).unwrap());
    (rows, cursor)
}

fn render_agent(agent: &Agent, line: &Line, history: &[String]) -> Screen {
    let (rows, (cursor_row, cursor_column)) = layout(agent, line);
    let count = u16::try_from(rows.len()).unwrap();
    let canvas = if agent.chrome == Chrome::Card { CANVAS } else { 0 };
    let mut screen = Screen::sized(W, H, canvas);
    for (y, entry) in (0..).zip(history.iter().rev().take(3).rev()) {
        screen = screen.text(0, y, &format!("> {entry}"), 0x01_00_00_07, 0);
    }
    // The first content row.
    let top = match (agent.chrome, agent.grows_up) {
        (Chrome::Rules, false) => 8,
        (Chrome::Rules, true) => H - 3 - count,
        (Chrome::Band, _) => H - 4 - count,
        (Chrome::Card, _) => H - 5 - count,
    };
    screen = match agent.chrome {
        Chrome::Rules => {
            let footer = if agent.grows_up { H - 2 } else { top + count + 1 };
            let mut screen = screen.rule(top - 1).rule(top + count);
            screen = screen.text(0, footer, "~/proj  model  ? for shortcuts", GREY, 0);
            if agent.grows_up {
                screen = screen.text(0, footer + 1, "ctx 12%", GREY, 0);
            }
            screen
        }
        Chrome::Band => screen
            .bg(0..W, top - 1..=top + count, BAND)
            .text(2, H - 1, "? for shortcuts  100% context left", GREY, 0),
        Chrome::Card => screen
            .bg(CARD_LEFT..CARD_RIGHT, top - 1..=top + count + 1, CARD)
            .text(CARD_LEFT - 1, top - 1, &"┃".repeat(usize::from(count) + 3), 0x02_50_80_F0, 0)
            .text(CARD_LEFT + 2, top + count + 1, "Build  claude-x", 0, 0)
            .text(CARD_LEFT - 1, top + count + 2, &format!("╹{}", "▀".repeat(40)), 0, 0)
            .text(0, H - 1, "ctrl+p commands", GREY, 0),
    };
    if agent.chrome == Chrome::Card {
        // The bar runs down the card's left edge, one per row.
        for y in top - 1..=top + count + 1 {
            screen.at(CARD_LEFT - 1, y).symbol = "┃".into();
        }
        screen.at(CARD_LEFT - 1, top + count + 2).symbol = "╹".into();
        for x in CARD_LEFT..CARD_RIGHT {
            screen.at(x, top - 1).symbol = " ".into();
        }
    }
    if !agent.prompt.is_empty() {
        let x = if agent.chrome == Chrome::Card { CARD_LEFT } else { 0 };
        screen = screen.text(x, top, agent.prompt, 0, 0);
    }
    if line.text.is_empty() {
        if let Some((hint, fg, modifier)) = agent.placeholder {
            screen = screen.text(agent.left, top, hint, fg, modifier);
        }
    }
    for (y, row) in (top..).zip(&rows) {
        let left = if y == top { agent.left } else { agent.cont_left };
        let text: String = row.iter().collect();
        screen = screen.text(left, y, &text, 0, 0);
    }
    let left = if cursor_row == 0 {
        agent.left
    } else {
        agent.cont_left
    };
    let x = (left + cursor_column).min(W - 1);
    let y = top + u16::try_from(cursor_row).unwrap();
    if agent.software_cursor {
        screen.reverse(x, y).cursor(x, y).hidden()
    } else {
        screen.cursor(x, y)
    }
}

/// One scenario segment: the application on screen and the keys typed at it.
struct Segment {
    app: App,
    keys: Vec<Key>,
    /// What typing here must never show (a password).
    secret: bool,
}

/// Agent typing: a long request wrapping over two to three rows, with typos fixed by
/// Backspace, a word inserted mid-line with Left/Right, and a second message after Enter.
fn agent_session(agent: Agent) -> Vec<Segment> {
    let first = "please refactor teh<<<he parser module so that it hanldes<<<<<dles nested \
brackets correctly, then {{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{very }}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}add \
tests for every error path we found in review last week\n";
    let second = "and run the full suite once it is green so we can ship it tomorrow mornign<<<ing\n";
    vec![Segment {
        app: App::agent(agent),
        keys: keys(&format!("{first}{second}")),
        secret: false,
    }]
}

fn password_session() -> Vec<Segment> {
    let shell = |script: &str| Segment {
        app: App::shell(),
        keys: keys(script),
        secret: false,
    };
    let prompt = |mask, script: &str| Segment {
        app: App::Password { mask, typed: 0 },
        keys: keys(script),
        secret: true,
    };
    vec![
        shell("sudo ls\n"),
        prompt(None, "QZXhunter2\n"),
        shell("sudo ls\n"),
        prompt(None, " QZX\n"),
        shell("sudo ls\n"),
        prompt(Some('*'), "QZXsecret\n"),
        shell("sudo ls\n"),
        prompt(None, "a<QZX\n"),
        shell("echo done\n"),
    ]
}

fn tui_session() -> Vec<Segment> {
    vec![
        Segment {
            app: App::shell(),
            keys: keys("less log.txt\n"),
            secret: false,
        },
        Segment {
            app: App::Pager { top: 0 },
            keys: keys("jjj kkjj q"),
            secret: false,
        },
        Segment {
            app: App::Menu { selected: 0 },
            keys: keys("jjkj\n"),
            secret: false,
        },
        Segment {
            app: App::shell(),
            keys: keys("ls\n"),
            secret: false,
        },
    ]
}

/// The server: the scenario's applications in order, the current one receiving keys.
struct Server {
    apps: VecDeque<App>,
    revision: u64,
}

impl Server {
    fn new(segments: &[Segment]) -> Server {
        Server {
            apps: segments.iter().map(|segment| segment.app.clone()).collect(),
            revision: 1,
        }
    }

    fn key(&mut self, key: Key) {
        if self.apps.front_mut().is_some_and(|app| app.key(key)) && self.apps.len() > 1 {
            self.apps.pop_front();
        }
    }

    fn screen(&self) -> Screen {
        self.apps.front().map_or(Screen::sized(W, H, 0), App::render)
    }
}

#[derive(Debug, Default)]
struct Score {
    modeled: usize,
    predicted: usize,
    wrong_reveals: usize,
    secret_reveals: usize,
    paint_us: Vec<u128>,
}

impl Score {
    fn share(&self) -> f64 {
        self.predicted as f64 / self.modeled.max(1) as f64
    }

    fn percentile(&self, p: usize) -> u128 {
        let mut sorted = self.paint_us.clone();
        sorted.sort_unstable();
        sorted.get((sorted.len().saturating_sub(1)) * p / 100).copied().unwrap_or(0)
    }
}

/// Each cell's symbol and reverse video, and the visible cursor.
type View = (Vec<(String, bool)>, Option<(u16, u16)>);

/// What the user sees: `surface` with `output` painted on it, as (symbol, reverse video) per
/// cell and the visible cursor.
fn composed(surface: &PaneSurfaceFrame, output: &PaintOutput) -> View {
    let mut cells: Vec<(String, bool)> = surface
        .frame
        .cells
        .iter()
        .map(|cell| (cell.symbol.clone(), cell.modifier & REVERSED != 0))
        .collect();
    for painted in &output.cells {
        let index = usize::from(painted.y) * usize::from(W) + usize::from(painted.x);
        let reversed = painted
            .style
            .map_or(cells[index].1, |style| style.modifier & REVERSED != 0);
        cells[index] = (painted.symbol.clone(), reversed);
    }
    let cursor = surface.frame.cursor.as_ref().filter(|cursor| cursor.visible).map(|cursor| {
        output.cursor.unwrap_or((cursor.x, cursor.y))
    });
    (cells, cursor)
}

fn truth(screen: &Screen) -> View {
    let surface = screen.surface(0);
    composed(&surface, &PaintOutput::default())
}

enum Arrival {
    /// The server applies a key.
    Key(Key),
    /// The server renders what it has applied so far.
    Render,
    /// A frame and its ack reach the client.
    Frame(Box<PaneSurfaceFrame>, u64),
}

/// Plays `segments` over a link of `rtt` (half each way) with the server rendering
/// `ECHO_DELAY` after a key arrives, and scores every key. `recorder` records the predictor's
/// inputs as the client facade would.
fn simulate(segments: &[Segment], rtt: Duration, mut recorder: Option<&mut Recorder>) -> Score {
    let endpoint = ClientEndpointId::Local;
    let start = Instant::now();
    let mut predictor = Predictor::new(PredictMode::On);
    let srtt = u64::try_from(rtt.as_millis()).ok();
    predictor.on_link(&endpoint, GEN, srtt, true);
    if let Some(recorder) = recorder.as_deref_mut() {
        recorder.link(&endpoint, GEN, srtt, true, start);
    }
    let mut server = Server::new(segments);
    let mut reference = Server::new(segments);
    let mut client = server.screen().surface(1);
    let mut events: Vec<(Duration, usize, Arrival)> = Vec::new();
    let mut order = 0;
    let mut push = |events: &mut Vec<(Duration, usize, Arrival)>, at: Duration, arrival| {
        order += 1;
        events.push((at, order, arrival));
    };
    let mut typed: Vec<(Duration, Key, bool)> = Vec::new();
    let mut at = Duration::from_millis(500);
    for segment in segments {
        for &key in &segment.keys {
            typed.push((at, key, segment.secret));
            push(&mut events, at + rtt / 2, Arrival::Key(key));
            push(&mut events, at + rtt / 2 + ECHO_DELAY, Arrival::Render);
            at += KEY_GAP;
        }
        // A pause between segments (reading the prompt).
        at += Duration::from_millis(700);
    }
    let mut score = Score::default();
    let mut applied = 0;
    let mut last_render_seq = 0;
    let mut visible = false;
    let mut next_key = 0;
    let mut secret_now = false;
    let paint = |predictor: &mut Predictor,
                     recorder: &mut Option<&mut Recorder>,
                     surface: &PaneSurfaceFrame,
                     now: Instant,
                     score: &mut Score,
                     visible: &mut bool,
                     secret: bool| {
        if let Some(recorder) = recorder.as_deref_mut() {
            recorder.paint(&endpoint, GEN, surface, now);
        }
        let output = predictor.paint(&endpoint, GEN, surface, now);
        if output.judgments.contains(&Judgment::Wrong) && *visible {
            score.wrong_reveals += 1;
        }
        *visible = !output.cells.is_empty() || output.cursor.is_some();
        if secret && *visible {
            score.secret_reveals += 1;
        }
        output
    };
    loop {
        events.sort_by_key(|(at, order, _)| (*at, *order));
        let next_event = events.first().map(|(at, _, _)| *at);
        let next_typed = typed.get(next_key).map(|(at, _, _)| *at);
        match (next_typed, next_event) {
            (None, None) => break,
            (Some(key_at), event_at) if event_at.is_none_or(|event_at| key_at <= event_at) => {
                let (_, key, secret) = typed[next_key];
                next_key += 1;
                secret_now = secret;
                let now = start + key_at;
                let event = key.event();
                if let Some(recorder) = recorder.as_deref_mut() {
                    recorder.input(&endpoint, GEN, "p", std::slice::from_ref(&event), Some(&client), now);
                }
                let clock = Instant::now();
                predictor.tap(&endpoint, GEN, "p", &[event], Some(&client), now);
                let output = paint(
                    &mut predictor,
                    &mut recorder,
                    &client,
                    now,
                    &mut score,
                    &mut visible,
                    secret,
                );
                score.paint_us.push(clock.elapsed().as_micros());
                reference.key(key);
                if key.modeled() && !secret {
                    score.modeled += 1;
                    let (seen, want) = (composed(&client, &output), truth(&reference.screen()));
                    if seen == want {
                        score.predicted += 1;
                    } else if debug(rtt) {
                        let diff = (0..seen.0.len()).find(|&i| seen.0[i] != want.0[i]);
                        eprintln!(
                            "miss {key:?} cells={} cursor {:?} vs {:?} diff {:?}",
                            output.cells.len(),
                            seen.1,
                            want.1,
                            diff.map(|i| (i % usize::from(W), i / usize::from(W), &seen.0[i], &want.0[i]))
                        );
                    }
                }
            }
            _ => {
                let (event_at, _, arrival) = events.remove(0);
                let now = start + event_at;
                match arrival {
                    Arrival::Key(key) => {
                        server.key(key);
                        applied += 1;
                    }
                    Arrival::Render => {
                        if applied > last_render_seq {
                            last_render_seq = applied;
                            server.revision += 1;
                            let frame = server.screen().surface(server.revision);
                            push(&mut events, event_at + rtt / 2, Arrival::Frame(Box::new(frame), applied));
                        }
                    }
                    Arrival::Frame(frame, seq) => {
                        let ack = EchoAck {
                            pane_id: "p".into(),
                            input_seq: seq,
                            surface_revision: frame.surface_revision,
                        };
                        if let Some(recorder) = recorder.as_deref_mut() {
                            recorder.ack(&endpoint, GEN, &ack, now);
                        }
                        predictor.on_echo_ack(&endpoint, GEN, ack);
                        client = *frame;
                        paint(
                            &mut predictor,
                            &mut recorder,
                            &client,
                            now,
                            &mut score,
                            &mut visible,
                            secret_now,
                        );
                    }
                }
            }
        }
    }
    score
}

const RTTS: [u64; 3] = [100, 300, 500];

/// `REPLAY_DEBUG=<rtt ms>`: print each key not predicted at that RTT.
fn debug(rtt: Duration) -> bool {
    std::env::var("REPLAY_DEBUG").is_ok_and(|value| value == rtt.as_millis().to_string())
}

#[test]
fn agent_typing_is_mostly_predicted_and_never_withdrawn() {
    let mut report = String::new();
    for agent in AGENTS {
        for rtt in RTTS {
            let score = simulate(&agent_session(agent), Duration::from_millis(rtt), None);
            report.push_str(&format!(
                "{:>8} {rtt:>3} ms: predicted {:>5.1}% of {}, wrong reveals {}\n",
                agent.name,
                score.share() * 100.0,
                score.modeled,
                score.wrong_reveals
            ));
            assert_eq!(score.wrong_reveals, 0, "{report}");
            if rtt == 300 {
                assert!(score.share() >= 0.85, "{report}");
            }
        }
    }
    eprint!("{report}");
}

#[test]
fn password_prompts_are_never_painted() {
    for rtt in RTTS {
        let score = simulate(&password_session(), Duration::from_millis(rtt), None);
        assert_eq!(score.secret_reveals, 0, "{rtt} ms");
        assert_eq!(score.wrong_reveals, 0, "{rtt} ms");
    }
}

#[test]
fn pagers_and_menus_are_never_withdrawn() {
    for rtt in RTTS {
        let score = simulate(&tui_session(), Duration::from_millis(rtt), None);
        assert_eq!(score.wrong_reveals, 0, "{rtt} ms");
    }
}

#[test]
fn per_key_cost_stays_under_budget() {
    let mut score = Score::default();
    for agent in AGENTS {
        let mut run = simulate(&agent_session(agent), Duration::from_millis(300), None);
        score.paint_us.append(&mut run.paint_us);
    }
    let (median, p95) = (score.percentile(50), score.percentile(95));
    eprintln!("tap + paint per key: median {median} us, p95 {p95} us");
    // Debug builds run several times slower than the shipped binary: the budget holds there.
    assert!(median < 500 && p95 < 2_000, "median {median} us, p95 {p95} us");
}

/// A `Write` the test can read back.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Feeds a trace's events to a fresh predictor, returning each paint's output.
fn replay(events: &[TraceEvent]) -> Vec<PaintOutput> {
    let endpoint = ClientEndpointId::Local;
    let start = Instant::now();
    let at = |t_us: u64| start + Duration::from_micros(t_us);
    let mut predictor = Predictor::new(PredictMode::On);
    let mut surface: Option<PaneSurfaceFrame> = None;
    let mut outputs = Vec::new();
    for event in events {
        match event {
            TraceEvent::Link {
                generation,
                srtt_ms,
                echo,
                ..
            } => predictor.on_link(&endpoint, *generation, *srtt_ms, *echo),
            TraceEvent::Ack {
                generation, ack, ..
            } => predictor.on_echo_ack(&endpoint, *generation, ack.clone()),
            TraceEvent::Hint {
                generation,
                message,
                ..
            } => predictor.on_editor_hint(
                &endpoint,
                *generation,
                &message.pane_id,
                message.surface_revision,
                message.hint.as_deref(),
            ),
            TraceEvent::Frame { frame, .. } => surface = Some(frame.surface()),
            TraceEvent::Input {
                t_us,
                generation,
                pane,
                events,
                surface: present,
                ..
            } => {
                let shown = surface.as_ref().filter(|_| *present);
                predictor.tap(&endpoint, *generation, pane, events, shown, at(*t_us));
            }
            TraceEvent::Paint {
                t_us, generation, ..
            } => {
                if let Some(surface) = surface.as_ref() {
                    outputs.push(predictor.paint(&endpoint, *generation, surface, at(*t_us)));
                }
            }
        }
    }
    outputs
}

#[test]
fn a_recorded_session_replays_to_the_same_paints() {
    let buffer = Shared::default();
    let mut recorder = Recorder::new(Box::new(buffer.clone()));
    let segments = agent_session(AGENTS[1]);
    simulate(&segments, Duration::from_millis(300), Some(&mut recorder));
    let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    let events = read(&text);
    assert!(events.len() > 100);
    // Replaying twice gives the same paints, and they show predictions.
    let first = replay(&events);
    let second = replay(&events);
    assert_eq!(first, second);
    assert!(first.iter().any(|output| !output.cells.is_empty()));
    assert!(first.iter().all(|output| !output.judgments.contains(&Judgment::Wrong)));
}

/// `HERDR_MOSH_PREDICT_REPLAY=<trace.jsonl>`: replays a recorded trace and prints how often it
/// painted, confirmed and withdrew.
#[test]
#[ignore = "needs a recorded trace"]
fn replay_a_recorded_trace() {
    let Some(path) = std::env::var_os("HERDR_MOSH_PREDICT_REPLAY") else {
        return;
    };
    let text = std::fs::read_to_string(path).unwrap();
    let outputs = replay(&read(&text));
    let count = |judgment: Judgment| {
        outputs
            .iter()
            .flat_map(|output| &output.judgments)
            .filter(|&&seen| seen == judgment)
            .count()
    };
    eprintln!(
        "paints {}, with predictions {}, confirmed {}, wrong {}, timeouts {}",
        outputs.len(),
        outputs.iter().filter(|output| !output.cells.is_empty()).count(),
        count(Judgment::Confirmed),
        count(Judgment::Wrong),
        count(Judgment::Timeout)
    );
}
