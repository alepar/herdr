//! Server side of OSC 7502 editor hints (`pi-editor-hints` v1): a streaming scanner over each
//! pane's PTY output that keeps the pane's latest hint, and the per-client forwarding state.
//!
//! Owns: `HintScanner` (per-pane parse state and current hint), the process-wide hint table
//! keyed by raw pane id, and `x-mosh.editor-hint.v1` payloads.
//! Does not own: the terminal (bytes still go to it unchanged), or interpreting a hint (the
//! client's `predict/hint.rs` does).
//!
//! A hint stays current until the application replaces it, ends a synchronized-output frame
//! without one (a dialog took the editor's place), or switches screens.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Server -> client: a pane's current editor hint, or `null` once it has none.
pub(crate) const EDITOR_HINT_KIND: &str = "x-mosh.editor-hint.v1";
/// Longest OSC payload kept; longer ones are dropped (the spec caps `pre`/`post` at 2 KiB).
const MAX_OSC: usize = 8 * 1024;
const MAX_CSI: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct EditorHintMessage {
    pub pane_id: String,
    /// The client's committed surface revision when the hint was sent.
    pub surface_revision: u64,
    /// The OSC payload after `7502;`, or `None` when the pane has no current hint.
    pub hint: Option<String>,
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Ground,
    Esc,
    Osc(Vec<u8>),
    OscEsc(Vec<u8>),
    Csi(Vec<u8>),
}

/// One pane's scan state and current hint.
#[derive(Debug, Default)]
pub(crate) struct HintScanner {
    state: State,
    /// Inside a synchronized-output frame, and whether it carried a hint so far.
    in_sync: bool,
    hinted: bool,
    pub hint: Option<String>,
    /// Bumped on every change of `hint`.
    pub version: u64,
}

impl HintScanner {
    pub fn observe(&mut self, bytes: &[u8]) {
        if matches!(self.state, State::Ground) && !bytes.contains(&0x1b) {
            return;
        }
        for &byte in bytes {
            self.state = match std::mem::take(&mut self.state) {
                State::Ground if byte == 0x1b => State::Esc,
                State::Ground => State::Ground,
                State::Esc => match byte {
                    b']' => State::Osc(Vec::new()),
                    b'[' => State::Csi(Vec::new()),
                    0x1b => State::Esc,
                    _ => State::Ground,
                },
                State::Osc(mut payload) => match byte {
                    0x07 => {
                        self.osc(&payload);
                        State::Ground
                    }
                    0x1b => State::OscEsc(payload),
                    _ if payload.len() >= MAX_OSC => State::Ground,
                    _ => {
                        payload.push(byte);
                        State::Osc(payload)
                    }
                },
                State::OscEsc(payload) => {
                    if byte == b'\\' {
                        self.osc(&payload);
                    }
                    State::Ground
                }
                State::Csi(mut params) => match byte {
                    0x30..=0x3f if params.len() < MAX_CSI => {
                        params.push(byte);
                        State::Csi(params)
                    }
                    0x40..=0x7e => {
                        self.csi(&params, byte);
                        State::Ground
                    }
                    0x20..=0x2f => State::Csi(params),
                    _ => State::Ground,
                },
            };
        }
    }

    fn osc(&mut self, payload: &[u8]) {
        let Some(hint) = payload.strip_prefix(b"7502;") else {
            return;
        };
        let Ok(hint) = std::str::from_utf8(hint) else {
            return;
        };
        self.hinted = true;
        self.set(Some(hint.to_owned()));
    }

    fn csi(&mut self, params: &[u8], final_byte: u8) {
        match (params, final_byte) {
            (b"?2026", b'h') => {
                self.in_sync = true;
                self.hinted = false;
            }
            (b"?2026", b'l') => {
                // A whole frame drawn without a hint: the editor lost focus.
                if self.in_sync && !self.hinted {
                    self.set(None);
                }
                self.in_sync = false;
            }
            (b"?1049" | b"?47" | b"?1047", b'h' | b'l') => self.set(None),
            _ => {}
        }
    }

    fn set(&mut self, hint: Option<String>) {
        if self.hint != hint {
            self.hint = hint;
            self.version += 1;
        }
    }
}

/// Every pane's scanner, by raw pane id. Empty while no client is subscribed.
static SCANNERS: Mutex<Option<HashMap<u32, HintScanner>>> = Mutex::new(None);
/// Echo-subscribed clients. While zero, PTY output is not scanned at all.
static SUBSCRIBERS: AtomicUsize = AtomicUsize::new(0);

fn scanners<R>(f: impl FnOnce(&mut HashMap<u32, HintScanner>) -> R) -> R {
    let mut guard = SCANNERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(guard.get_or_insert_with(HashMap::new))
}

/// A client subscribed (once per client).
pub(crate) fn subscribed() {
    SUBSCRIBERS.fetch_add(1, Ordering::Relaxed);
}

/// A subscribed client is gone. The last one drops every scanner: an application re-emits its
/// hint on its next render.
pub(crate) fn unsubscribed() {
    if SUBSCRIBERS.fetch_sub(1, Ordering::Relaxed) == 1 {
        scanners(HashMap::clear);
    }
}

/// Drops the scanners of panes `keep` rejects (closed panes); returns their raw ids.
pub(crate) fn retain(keep: impl Fn(u32) -> bool) -> Vec<u32> {
    scanners(|scanners| {
        let gone: Vec<u32> = scanners.keys().copied().filter(|raw| !keep(*raw)).collect();
        for raw in &gone {
            scanners.remove(raw);
        }
        gone
    })
}

/// PTY output of pane `pane` (before the terminal parses it). Runs on every PTY read: with no
/// subscriber it costs one relaxed load.
pub(crate) fn observe_pty(pane: u32, bytes: &[u8]) {
    if SUBSCRIBERS.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut guard = SCANNERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let scanners = guard.get_or_insert_with(HashMap::new);
    // Panes that never emitted an escape need no entry.
    if !scanners.contains_key(&pane) && !bytes.contains(&0x1b) {
        return;
    }
    scanners.entry(pane).or_default().observe(bytes);
}

/// Each pane's current hint and its version.
pub(crate) fn snapshot() -> Vec<(u32, u64, Option<String>)> {
    let guard = SCANNERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.as_ref().map_or_else(Vec::new, |scanners| {
        scanners
            .iter()
            .filter(|(_, scanner)| scanner.version > 0)
            .map(|(pane, scanner)| (*pane, scanner.version, scanner.hint.clone()))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HINT: &str = "v=1:seq=4:keys=4:row=0:rows=1:col=4:width=79:lrow=0:ac=0:pre=aGk=:post=";

    fn scan(chunks: &[&[u8]]) -> HintScanner {
        let mut scanner = HintScanner::default();
        for chunk in chunks {
            scanner.observe(chunk);
        }
        scanner
    }

    #[test]
    fn a_hint_terminated_by_st_or_bel_is_kept() {
        let st = format!("\x1b[?2026hdraw\x1b]7502;{HINT}\x1b\\\x1b[1;5H\x1b[?2026l");
        assert_eq!(scan(&[st.as_bytes()]).hint.as_deref(), Some(HINT));
        let bel = format!("\x1b]7502;{HINT}\x07");
        assert_eq!(scan(&[bel.as_bytes()]).hint.as_deref(), Some(HINT));
    }

    #[test]
    fn a_hint_split_across_chunks_is_kept() {
        let bytes = format!("x\x1b]7502;{HINT}\x1b\\y");
        let (a, b) = bytes.as_bytes().split_at(12);
        let (b, c) = b.split_at(b.len() - 2);
        let scanner = scan(&[a, b, c]);
        assert_eq!(scanner.hint.as_deref(), Some(HINT));
        assert_eq!(scanner.version, 1);
    }

    #[test]
    fn a_synchronized_frame_without_a_hint_clears_it() {
        let hinted = format!("\x1b[?2026h\x1b]7502;{HINT}\x07\x1b[?2026l");
        let mut scanner = scan(&[hinted.as_bytes()]);
        scanner.observe(b"\x1b[?2026hdialog\x1b[?2026l");
        assert_eq!(scanner.hint, None);
        assert_eq!(scanner.version, 2);
    }

    #[test]
    fn leaving_the_alternate_screen_clears_it() {
        let hinted = format!("\x1b]7502;{HINT}\x07");
        let mut scanner = scan(&[hinted.as_bytes()]);
        scanner.observe(b"\x1b[?1049l$ ");
        assert_eq!(scanner.hint, None);
    }

    #[test]
    fn other_oscs_and_an_unchanged_hint_change_nothing() {
        let bytes = format!("\x1b]0;title\x07\x1b]7502;{HINT}\x07\x1b]7502;{HINT}\x07");
        let scanner = scan(&[bytes.as_bytes()]);
        assert_eq!(scanner.version, 1);
        assert_eq!(scan(&[b"\x1b]0;title\x07plain"]).version, 0);
    }

    #[test]
    fn an_oversized_osc_is_dropped() {
        let mut bytes = b"\x1b]7502;".to_vec();
        bytes.extend(std::iter::repeat_n(b'a', MAX_OSC + 10));
        bytes.push(0x07);
        assert_eq!(scan(&[&bytes]).hint, None);
    }
}
