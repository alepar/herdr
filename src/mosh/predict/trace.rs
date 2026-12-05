//! Opt-in record of everything the predictor is fed, for offline replay.
//!
//! `HERDR_MOSH_PREDICT_TRACE=<dir>` writes `<dir>/trace-<pid>.jsonl`: link, ack and hint updates,
//! input events, and the surface frames tapped and painted against (a window of rows around
//! the cursor, run-length encoded). Off by default. The trace holds everything typed,
//! passwords included where a prompt does not echo, and what the screen showed: treat it like
//! shell history.
//!
//! Owns: `TraceEvent` (the line format), `Recorder`, `read`.
//! Does not own: replaying (the tests drive `Predictor` from parsed events).

use std::io::Write;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::EchoAck;
use crate::client::mosh_outage::server_hooks::editor_hint::EditorHintMessage;
use crate::client::endpoint::ClientEndpointId;
#[cfg(test)]
use crate::protocol::{CellData, FrameData, SurfaceGraphicsScene};
use crate::protocol::{ClientPaneInputEvent, CursorState, PaneSurfaceFrame, PaneSurfacePane};

pub(crate) const TRACE_ENV: &str = "HERDR_MOSH_PREDICT_TRACE";
/// Rows kept above and below the cursor: the detector scans this far for a box edge.
const WINDOW: u16 = 16;

/// One line of a trace. `t_us` counts from the recorder's first event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum TraceEvent {
    Link {
        t_us: u64,
        endpoint: String,
        generation: u64,
        srtt_ms: Option<u64>,
        echo: bool,
    },
    Ack {
        t_us: u64,
        endpoint: String,
        generation: u64,
        ack: EchoAck,
    },
    /// An editor hint (OSC 7502) from the server.
    Hint {
        t_us: u64,
        endpoint: String,
        generation: u64,
        message: EditorHintMessage,
    },
    /// The surface the next `input` or `paint` sees, when it changed.
    Frame { t_us: u64, frame: TraceFrame },
    Input {
        t_us: u64,
        endpoint: String,
        generation: u64,
        pane: String,
        events: Vec<ClientPaneInputEvent>,
        /// Whether a surface was available (the last `frame`).
        surface: bool,
    },
    Paint {
        t_us: u64,
        endpoint: String,
        generation: u64,
    },
}

/// A cell run: `count` cells of one symbol and style.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Run(pub u16, pub String, pub u32, pub u32, pub u16);

/// A surface frame reduced to the rows near its cursor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TraceFrame {
    pub boot_id: String,
    pub projection_revision: u64,
    pub surface_revision: u64,
    pub width: u16,
    pub height: u16,
    pub cursor: Option<CursorState>,
    pub panes: Vec<PaneSurfacePane>,
    /// The first recorded row; rows outside the window replay blank.
    pub first_row: u16,
    pub rows: Vec<Vec<Run>>,
}

impl TraceFrame {
    pub fn capture(surface: &PaneSurfaceFrame) -> TraceFrame {
        let frame = &surface.frame;
        let center = frame.cursor.as_ref().map_or(0, |cursor| cursor.y);
        let first_row = center.saturating_sub(WINDOW);
        let last_row = center.saturating_add(WINDOW).min(frame.height.saturating_sub(1));
        let width = usize::from(frame.width);
        let rows = (first_row..=last_row)
            .map(|y| {
                let start = usize::from(y) * width;
                let cells = frame.cells.get(start..start + width).unwrap_or_default();
                let mut runs: Vec<Run> = Vec::new();
                for cell in cells {
                    match runs.last_mut() {
                        Some(Run(count, symbol, fg, bg, modifier))
                            if *symbol == cell.symbol
                                && (*fg, *bg, *modifier) == (cell.fg, cell.bg, cell.modifier) =>
                        {
                            *count += 1;
                        }
                        _ => runs.push(Run(
                            1,
                            cell.symbol.clone(),
                            cell.fg,
                            cell.bg,
                            cell.modifier,
                        )),
                    }
                }
                runs
            })
            .collect();
        TraceFrame {
            boot_id: surface.boot_id.clone(),
            projection_revision: surface.projection_revision,
            surface_revision: surface.surface_revision,
            width: frame.width,
            height: frame.height,
            cursor: frame.cursor.clone(),
            panes: surface.panes.clone(),
            first_row,
            rows: if frame.height == 0 { Vec::new() } else { rows },
        }
    }

    #[cfg(test)]
    pub fn surface(&self) -> PaneSurfaceFrame {
        let blank = CellData {
            symbol: " ".into(),
            fg: 0,
            bg: 0,
            modifier: 0,
            skip: false,
            hyperlink: None,
        };
        let width = usize::from(self.width);
        let mut cells = vec![blank; width * usize::from(self.height)];
        for (y, runs) in (usize::from(self.first_row)..).zip(&self.rows) {
            let mut x = 0;
            for Run(count, symbol, fg, bg, modifier) in runs {
                for _ in 0..*count {
                    if let Some(cell) = cells.get_mut(y * width + x) {
                        cell.symbol.clone_from(symbol);
                        (cell.fg, cell.bg, cell.modifier) = (*fg, *bg, *modifier);
                    }
                    x += 1;
                }
            }
        }
        PaneSurfaceFrame {
            boot_id: self.boot_id.clone(),
            projection_revision: self.projection_revision,
            surface_revision: self.surface_revision,
            frame: FrameData {
                cells,
                width: self.width,
                height: self.height,
                cursor: self.cursor.clone(),
                hyperlinks: Vec::new(),
                graphics: Vec::new(),
            },
            panes: self.panes.clone(),
            splits: Vec::new(),
            popup: None,
            graphics: SurfaceGraphicsScene::default(),
        }
    }
}

/// Writes trace lines. Write errors are ignored: tracing never disturbs the session.
pub(crate) struct Recorder {
    out: Box<dyn Write + Send>,
    start: Option<Instant>,
    last_frame: Option<(String, u64, u64)>,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder").finish_non_exhaustive()
    }
}

impl Recorder {
    pub fn new(out: Box<dyn Write + Send>) -> Recorder {
        Recorder {
            out,
            start: None,
            last_frame: None,
        }
    }

    /// The recorder `HERDR_MOSH_PREDICT_TRACE` asks for, if any.
    pub fn from_env() -> Option<Recorder> {
        let dir = std::path::PathBuf::from(std::env::var_os(TRACE_ENV)?);
        std::fs::create_dir_all(&dir).ok()?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("trace-{}.jsonl", std::process::id())))
            .ok()?;
        Some(Recorder::new(Box::new(std::io::LineWriter::new(file))))
    }

    fn t_us(&mut self, now: Instant) -> u64 {
        let start = *self.start.get_or_insert(now);
        u64::try_from(now.saturating_duration_since(start).as_micros()).unwrap_or(u64::MAX)
    }

    fn write(&mut self, event: &TraceEvent) {
        if let Ok(line) = serde_json::to_string(event) {
            let _ = writeln!(self.out, "{line}");
        }
    }

    pub fn link(
        &mut self,
        endpoint: &ClientEndpointId,
        generation: u64,
        srtt_ms: Option<u64>,
        echo: bool,
        now: Instant,
    ) {
        let event = TraceEvent::Link {
            t_us: self.t_us(now),
            endpoint: endpoint.storage_key(),
            generation,
            srtt_ms,
            echo,
        };
        self.write(&event);
    }

    pub fn ack(&mut self, endpoint: &ClientEndpointId, generation: u64, ack: &EchoAck, now: Instant) {
        let event = TraceEvent::Ack {
            t_us: self.t_us(now),
            endpoint: endpoint.storage_key(),
            generation,
            ack: ack.clone(),
        };
        self.write(&event);
    }

    pub fn hint(
        &mut self,
        endpoint: &ClientEndpointId,
        generation: u64,
        message: &EditorHintMessage,
        now: Instant,
    ) {
        let event = TraceEvent::Hint {
            t_us: self.t_us(now),
            endpoint: endpoint.storage_key(),
            generation,
            message: message.clone(),
        };
        self.write(&event);
    }

    /// Records `surface` unless it is the last one recorded.
    fn frame(&mut self, surface: &PaneSurfaceFrame, now: Instant) {
        let key = (
            surface.boot_id.clone(),
            surface.projection_revision,
            surface.surface_revision,
        );
        if self.last_frame.as_ref() == Some(&key) {
            return;
        }
        self.last_frame = Some(key);
        let event = TraceEvent::Frame {
            t_us: self.t_us(now),
            frame: TraceFrame::capture(surface),
        };
        self.write(&event);
    }

    pub fn input(
        &mut self,
        endpoint: &ClientEndpointId,
        generation: u64,
        pane: &str,
        events: &[ClientPaneInputEvent],
        surface: Option<&PaneSurfaceFrame>,
        now: Instant,
    ) {
        if let Some(surface) = surface {
            self.frame(surface, now);
        }
        let event = TraceEvent::Input {
            t_us: self.t_us(now),
            endpoint: endpoint.storage_key(),
            generation,
            pane: pane.to_owned(),
            events: events.to_vec(),
            surface: surface.is_some(),
        };
        self.write(&event);
    }

    pub fn paint(
        &mut self,
        endpoint: &ClientEndpointId,
        generation: u64,
        surface: &PaneSurfaceFrame,
        now: Instant,
    ) {
        self.frame(surface, now);
        let event = TraceEvent::Paint {
            t_us: self.t_us(now),
            endpoint: endpoint.storage_key(),
            generation,
        };
        self.write(&event);
    }
}

/// The events of a trace, skipping lines that do not parse.
#[cfg(test)]
pub(crate) fn read(text: &str) -> Vec<TraceEvent> {
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}
