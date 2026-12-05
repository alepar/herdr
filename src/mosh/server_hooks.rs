//! Server-side fork hooks. Mounted as a child of the client facade
//! (`crate::client::mosh_outage::server_hooks`) because that is the only fork mount the server
//! can name; every upstream call site is one statement tagged `// mosh-fork hook`.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::predict::{EchoAck, ECHO_ACK_KIND, ECHO_SUBSCRIBE_KIND};
use editor_hint::{EditorHintMessage, EDITOR_HINT_KIND};

/// OSC 7502 editor hints: the PTY scanner and the hint table.
#[path = "editor_hint.rs"]
pub(crate) mod editor_hint;
use crate::protocol::{PaneSurfacePane, ServerMessage};
use crate::server::client_transport::{ClientWriter, ServerEvent};
use crate::server::clients::ClientConnection;

/// Client -> server request for a full `PaneSurface` (3b §5).
pub(crate) const SURFACE_RESYNC_KIND: &str = "x-mosh.surface-resync.v1";

/// Server-side echo bookkeeping and resync marking for mosh clients.
///
/// Owns: per (client connection, pane) received-event counts for subscribed clients
/// (created on the first `x-mosh.echo-subscribe.v1`, idempotent on repeats, removed on
/// client disconnect); the deadline-driven `x-mosh.echo-ack.v1` emission on the control
/// lane; the server's handling of fork client `EndpointControl` kinds
/// (`x-mosh.surface-resync.v1`).
/// Does not own: the client transport, the render path, `Client` state, or any wire
/// format other than the fork's own `x-mosh.*` payloads; it never puts an echo-ack in the
/// latest-wins render slot.
/// New server-side fork behaviour goes behind the entry points in this module; upstream
/// call sites stay one statement tagged `// mosh-fork hook` and never touch this state.
///
/// An input is never judged inert while its pane's runtime holds content no committed render
/// shows (`collect_due`'s `live`): on a backpressured link renders commit hundreds of
/// milliseconds apart, and the surface an ack would name predates the echo.
///
/// Known limitation: an input's baseline is the pane's committed revision at the first pass
/// after it arrived (input is counted on the client reader thread). Output of the same pane
/// unrelated to the keystroke can move that revision first; the ack then comes early and the
/// client judges its prediction wrong and clears it (a missed prediction, never a false paint).
/// An echo rendered before that first pass only sends the input down the slower settle path.
#[derive(Debug, Default)]
pub(crate) struct EchoTracker {
    clients: HashMap<u64, ClientEcho>,
}

/// Each subscribed client's sent hint versions, by raw pane id.
static HINTS_SENT: Mutex<Option<HashMap<u64, HashMap<u32, u64>>>> = Mutex::new(None);

/// An input is acked this long after it was received (3.3 / spec §2), and only once the pane it
/// was typed into has been rendered changed (the rendered path) or has stayed unchanged long
/// enough to be judged inert (the settle path).
const ECHO_DELAY: Duration = Duration::from_millis(50);
/// Extra wait before an input that changed nothing in its pane is judged inert (`stty -echo`).
/// Where nothing else is rendering for the client the ack follows at once; where another pane is
/// rendering (a flood) it waits for a render committed after the grace, which read the pane at
/// least `ECHO_DELAY + SETTLE_GRACE` after the input.
const SETTLE_GRACE: Duration = Duration::from_millis(50);
/// Re-check interval while an ack is due but withheld.
const RETRY: Duration = Duration::from_millis(10);
/// Another pane that changed this recently counts as a render flood: the committed surface may
/// trail the pane runtimes (render throttled or backpressured), so an unchanged pane proves nothing.
const FLOW_WINDOW: Duration = Duration::from_millis(500);
/// Pass gaps longer than this make a pane change unattributable in time (the cache is stale).
const PASS_STALE: Duration = Duration::from_millis(300);
/// An input whose pane has output no committed render shows yet is not judged inert for this
/// long: a bound for a render that never commits (it is not expected), not a wait that an
/// inert key ever sees.
const OWED_RENDER_CAP: Duration = Duration::from_secs(5);

static ECHO: Mutex<Option<EchoTracker>> = Mutex::new(None);

fn with_tracker<R>(f: impl FnOnce(&mut EchoTracker) -> R) -> R {
    let mut guard = ECHO.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    f(guard.get_or_insert_with(EchoTracker::default))
}

#[derive(Debug, Default)]
struct ClientEcho {
    /// Every pane typed into while connected, visible or not: its counts must stay monotonic
    /// across tab switches (the client ignores an ack below the last one).
    panes: HashMap<String, PaneEcho>,
    /// Each pane's committed `content_revision` as of the last pass, and when it last moved.
    seen: HashMap<String, PaneSeen>,
    last_pass: Option<Instant>,
    /// A committed surface exists for the client: before one, nothing can be acked and nothing
    /// needs a deadline (committing the first render runs the next pass anyway).
    baseline: bool,
}

#[derive(Debug)]
struct PaneSeen {
    revision: u64,
    moved_at: Option<Instant>,
}

#[derive(Debug, Default)]
struct PaneEcho {
    received: u64,
    acked: u64,
    fifo: VecDeque<Received>,
}

#[derive(Debug)]
struct Received {
    /// Cumulative events received for the pane once this batch arrived.
    count: u64,
    at: Instant,
    /// The pane's committed `content_revision` when an echo pass first saw this entry (a pass
    /// follows the input on the loop thread before any echo can exist). A later, different
    /// revision means a render read the pane after the input was received.
    pane_before: Option<u64>,
    /// Committed client `surface_revision` at the first settle-path pass while other panes render.
    grace_revision: Option<u64>,
}

impl ClientEcho {
    /// Records the committed pane revisions of this pass; panes no longer on the surface are
    /// forgotten (a pane coming back starts unmoved, like a new one).
    fn observe(&mut self, panes: &[PaneSurfacePane], now: Instant) {
        let fresh = self
            .last_pass
            .is_some_and(|last| now.saturating_duration_since(last) <= PASS_STALE);
        self.last_pass = Some(now);
        self.baseline = true;
        self.seen
            .retain(|id, _| panes.iter().any(|pane| &pane.pane_id == id));
        for pane in panes {
            match self.seen.get_mut(&pane.pane_id) {
                Some(seen) if seen.revision != pane.content_revision => {
                    seen.revision = pane.content_revision;
                    seen.moved_at = fresh.then_some(now);
                }
                Some(_) => {}
                None => {
                    self.seen.insert(
                        pane.pane_id.clone(),
                        PaneSeen {
                            revision: pane.content_revision,
                            moved_at: None,
                        },
                    );
                }
            }
        }
    }
}

/// Whether a pane other than `pane_id` changed within `FLOW_WINDOW`.
fn others_flowing(seen: &HashMap<String, PaneSeen>, pane_id: &str, now: Instant) -> bool {
    seen.iter().any(|(id, seen)| {
        id != pane_id
            && seen
                .moved_at
                .is_some_and(|at| now.saturating_duration_since(at) <= FLOW_WINDOW)
    })
}

impl EchoTracker {
    fn subscribe(&mut self, client_id: u64) {
        self.clients.entry(client_id).or_default();
    }

    fn count(&mut self, client_id: u64, pane_id: &str, events: usize, now: Instant) {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        if events == 0 {
            return;
        }
        let pane = client.panes.entry(pane_id.to_owned()).or_default();
        pane.received = pane.received.saturating_add(events as u64);
        pane.fifo.push_back(Received {
            count: pane.received,
            at: now,
            pane_before: None,
            grace_revision: None,
        });
    }

    /// Acks due at `now`, with the writer to send each on. Takes no locks of its own and
    /// sends nothing: the caller sends after releasing the tracker mutex.
    ///
    /// The oldest due input of a pane is acked when (rendered path) the pane's committed
    /// `content_revision` differs from the one seen when the input arrived: a render read the pane
    /// after the input and saw it change, and the committed client revision contains that change.
    /// Later inputs are rebased on that change so it cannot ack them. Otherwise, once
    /// `SETTLE_GRACE` has passed (settle path), the input is judged inert: at once when no other
    /// pane is rendering, else after a render committed past the grace pass. Never while the
    /// pane's `live` content revision (its runtime's) differs from the committed one: that
    /// render is still owed, and the committed surface says nothing about the input yet.
    fn collect_due(
        &mut self,
        clients: &HashMap<u64, ClientConnection>,
        now: Instant,
        live: &dyn Fn(&str) -> Option<u64>,
    ) -> Vec<(ClientWriter, EchoAck)> {
        let mut due = Vec::new();
        for (client_id, echo) in &mut self.clients {
            let Some(client) = clients.get(client_id) else {
                continue;
            };
            let Some(writer) = &client.writer else {
                continue;
            };
            let Some(surface) = client.render_state.last_pane_surface() else {
                continue;
            };
            let revision = surface.surface_revision;
            echo.observe(&surface.panes, now);
            let ClientEcho { panes, seen, .. } = echo;
            for (pane_id, pane) in panes.iter_mut() {
                let current = surface
                    .panes
                    .iter()
                    .find(|candidate| &candidate.pane_id == pane_id)
                    .map(|candidate| candidate.content_revision);
                for entry in &mut pane.fifo {
                    if entry.pane_before.is_none() {
                        entry.pane_before = current;
                    }
                }
                // The pane's runtime is ahead of the committed surface: a render of it is owed,
                // and may carry the echo. The surface trails the runtime while renders are
                // throttled or backpressured, with no render marked pending.
                let owed = current
                    .zip(live(pane_id))
                    .is_some_and(|(committed, live)| committed != live);
                let mut acked_to = None;
                while let Some(front) = pane.fifo.front_mut() {
                    if front.at + ECHO_DELAY > now {
                        break;
                    }
                    let rendered = matches!(
                        (front.pane_before, current),
                        (Some(before), Some(after)) if before != after
                    );
                    let held = owed && now <= front.at + OWED_RENDER_CAP;
                    let settled = !rendered && !held && now >= front.at + ECHO_DELAY + SETTLE_GRACE && {
                        if others_flowing(seen, pane_id, now) {
                            let grace = *front.grace_revision.get_or_insert(revision);
                            revision > grace
                        } else {
                            !client.render_pending && !client.render_state.requires_recompute()
                        }
                    };
                    if !rendered && !settled {
                        break;
                    }
                    acked_to = Some(front.count);
                    pane.fifo.pop_front();
                    if rendered {
                        for entry in &mut pane.fifo {
                            entry.pane_before = current;
                            entry.grace_revision = None;
                        }
                    }
                }
                if let Some(input_seq) = acked_to {
                    pane.acked = input_seq;
                    due.push((
                        writer.clone(),
                        EchoAck {
                            pane_id: pane_id.clone(),
                            input_seq,
                            surface_revision: revision,
                        },
                    ));
                }
            }
        }
        due
    }

    fn deadline(&self, next: Option<Instant>, now: Instant) -> Option<Instant> {
        let mut earliest = next;
        for echo in self.clients.values().filter(|echo| echo.baseline) {
            for pane in echo.panes.values() {
                let Some(front) = pane.fifo.front() else {
                    continue;
                };
                let candidate = if front.at + ECHO_DELAY > now {
                    front.at + ECHO_DELAY
                } else {
                    front.at + ECHO_DELAY + SETTLE_GRACE
                };
                // A past candidate means the ack is withheld; poll instead of spinning.
                let candidate = if candidate <= now { now + RETRY } else { candidate };
                earliest = Some(earliest.map_or(candidate, |current| current.min(candidate)));
            }
        }
        earliest
    }
}

/// Client `EndpointControl` dispatch for fork kinds (client_transport.rs, the generic
/// `EndpointControl` arm). Fork kinds fall through to the upstream handler afterwards, which
/// answers `None` for them, so unknown `x-mosh.*` kinds stay ignored.
pub(crate) fn on_client_endpoint_control(
    client_id: u64,
    kind: &str,
    data: &str,
    events: &tokio::sync::mpsc::Sender<ServerEvent>,
) {
    let _ = data;
    // Unknown x-mosh.* kinds stay ignored.
    if kind == SURFACE_RESYNC_KIND {
        let _ = events.blocking_send(ServerEvent::MoshSurfaceResync { client_id });
    } else if kind == ECHO_SUBSCRIBE_KIND {
        with_tracker(|tracker| tracker.subscribe(client_id));
        with_hints_sent(|sent| {
            if let std::collections::hash_map::Entry::Vacant(entry) = sent.entry(client_id) {
                entry.insert(HashMap::new());
                editor_hint::subscribed();
            }
        });
    }
}

/// Resync (3b §5): the client's next frame is a full `PaneSurface`. Drops the render baseline
/// and any queued render, then requests a repaint. No projection bump, foreground or geometry
/// work; `surface_revision` stays server-owned and is not reset, so the full surface carries a
/// revision above every earlier one. Returns whether a render is needed.
pub(crate) fn surface_resync(client: Option<&mut ClientConnection>) -> bool {
    let Some(client) = client else {
        return false;
    };
    client.render_state.reset_baseline();
    if let Some(writer) = &client.writer {
        writer.discard_pending_render();
    }
    client.request_repaint();
    true
}

/// Pane input received for `pane_id` (anchor: client_transport.rs ~:1196,
/// `ClientShellPaneInput`); `events` is `events.len()`. Counted only for subscribed clients.
pub(crate) fn on_pane_input(client_id: u64, pane_id: &str, events: usize) {
    let now = Instant::now();
    with_tracker(|tracker| tracker.count(client_id, pane_id, events, now));
}

/// Queues the echo-acks due at `now` on each client's control lane (anchor: headless.rs, before
/// step 8). The ack carries the client's last committed `surface_revision`; it waits while a
/// render is deferred or recomputing, and for a settle grace when no render has committed since
/// the input was first observed.
/// Also forwards each pane's changed editor hint to subscribed clients showing that pane.
pub(crate) fn echo_due(
    clients: &HashMap<u64, ClientConnection>,
    app: &crate::app::App,
    now: Instant,
) {
    // A pane's live content revision: what the next render of it will carry.
    let live = |pane_id: &str| {
        let (workspace, pane) = app.parse_pane_id(pane_id)?;
        let runtime = app
            .state
            .runtime_for_pane_in_workspace(&app.terminal_runtimes, workspace, pane)?;
        Some(runtime.content_seq())
    };
    acks_due(clients, now, &live);
    let resolve = |raw: u32| {
        let pane = crate::layout::PaneId::from_raw(raw);
        let (workspace, _) = app.find_pane(pane)?;
        app.public_pane_id(workspace, pane)
    };
    prune_closed(resolve);
    hints_due(clients, &editor_hint::snapshot(), resolve);
}

/// Forgets the hints of panes that no longer exist, so a long-lived server does not keep them.
fn prune_closed(resolve: impl Fn(u32) -> Option<String>) {
    let gone = editor_hint::retain(|raw| resolve(raw).is_some());
    if gone.is_empty() {
        return;
    }
    with_hints_sent(|sent| {
        for versions in sent.values_mut() {
            versions.retain(|raw, _| !gone.contains(raw));
        }
    });
}

fn acks_due(
    clients: &HashMap<u64, ClientConnection>,
    now: Instant,
    live: &dyn Fn(&str) -> Option<u64>,
) {
    let due = with_tracker(|tracker| tracker.collect_due(clients, now, live));
    send_acks(due);
}

fn send_acks(due: Vec<(ClientWriter, EchoAck)>) {
    for (writer, ack) in due {
        send_control(&writer, ECHO_ACK_KIND, ack.encode());
    }
}

fn with_hints_sent<R>(f: impl FnOnce(&mut HashMap<u64, HashMap<u32, u64>>) -> R) -> R {
    let mut guard = HINTS_SENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(guard.get_or_insert_with(HashMap::new))
}

/// Sends each subscribed client the hints (`(raw pane, version, hint)`) that changed since it
/// last got one, for panes its committed surface shows.
fn hints_due(
    clients: &HashMap<u64, ClientConnection>,
    hints: &[(u32, u64, Option<String>)],
    resolve: impl Fn(u32) -> Option<String>,
) {
    if hints.is_empty() {
        return;
    }
    let mut due = Vec::new();
    with_hints_sent(|sent| {
        for (client_id, versions) in sent.iter_mut() {
            let Some(client) = clients.get(client_id) else {
                continue;
            };
            let (Some(writer), Some(surface)) =
                (&client.writer, client.render_state.last_pane_surface())
            else {
                continue;
            };
            for (raw, version, hint) in hints {
                if versions.get(raw) == Some(version) {
                    continue;
                }
                let Some(pane_id) = resolve(*raw) else {
                    continue;
                };
                if !surface.panes.iter().any(|pane| pane.pane_id == pane_id) {
                    continue;
                }
                versions.insert(*raw, *version);
                let message = EditorHintMessage {
                    pane_id,
                    surface_revision: surface.surface_revision,
                    hint: hint.clone(),
                };
                if let Ok(data) = serde_json::to_string(&message) {
                    due.push((writer.clone(), data));
                }
            }
        }
    });
    for (writer, data) in due {
        send_control(&writer, EDITOR_HINT_KIND, data);
    }
}

fn send_control(writer: &ClientWriter, kind: &str, data: String) {
    let message = ServerMessage::EndpointControl {
        kind: kind.into(),
        data,
    };
    let mut framed = Vec::new();
    if crate::protocol::write_message(&mut framed, &message).is_ok() {
        let _ = writer.control.send(framed);
    }
}

/// PTY output of a pane, before the terminal parses it (anchor: pane/terminal.rs, beside the
/// DECSCUSR tracker).
pub(crate) fn observe_pty(pane: u32, bytes: &[u8]) {
    editor_hint::observe_pty(pane, bytes);
}

/// Folds the next echo-ack time into the loop's `next_deadline` (anchor: headless.rs, step 8).
pub(crate) fn echo_deadline(next_deadline: Option<Instant>) -> Option<Instant> {
    let now = Instant::now();
    with_tracker(|tracker| tracker.deadline(next_deadline, now))
}

/// The client is gone (anchor: headless.rs `remove_client`, ~:946). Drops its echo entry.
pub(crate) fn on_client_disconnected(client_id: u64) {
    with_tracker(|tracker| {
        tracker.clients.remove(&client_id);
    });
    with_hints_sent(|sent| {
        if sent.remove(&client_id).is_some() {
            editor_hint::unsubscribed();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        FrameData, PaneSurfaceFrame, PaneSurfacePane, RenderEncoding, ServerMessage, SurfaceRect,
    };
    use crate::server::client_transport::ClientWriter;

    fn surface(projection_revision: u64) -> PaneSurfaceFrame {
        let buffer = ratatui::buffer::Buffer::with_lines(["pane"]);
        PaneSurfaceFrame {
            boot_id: "boot-1".into(),
            projection_revision,
            surface_revision: 0,
            frame: FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, None, &[]),
            panes: Vec::new(),
            splits: Vec::new(),
            popup: None,
            graphics: crate::protocol::SurfaceGraphicsScene::default(),
        }
    }

    fn client() -> ClientConnection {
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            0,
            RenderEncoding::SemanticFrame,
            Some(ClientWriter::test_paused()),
        )
    }

    #[test]
    fn resync_kind_maps_to_server_event() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        on_client_endpoint_control(7, SURFACE_RESYNC_KIND, "", &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(ServerEvent::MoshSurfaceResync { client_id: 7 })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn unknown_fork_kinds_are_ignored() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        on_client_endpoint_control(7, "x-mosh.bogus.v1", "{}", &tx);
        on_client_endpoint_control(7, "x-mosh.echo-subscribe.v1", "{}", &tx);
        on_client_endpoint_control(7, "health.ping", "", &tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn resync_body_forces_a_full_surface() {
        let mut client = client();
        let first = client
            .render_state
            .prepare_pane_surface(surface(1))
            .unwrap();
        client.render_state.commit_sent_frame(first);
        assert!(client.render_state.last_pane_surface().is_some());
        let writer = client.writer.clone().unwrap();
        writer.test_fill_render(vec![1, 2, 3]);

        assert!(surface_resync(Some(&mut client)));

        assert!(client.render_state.last_pane_surface().is_none());
        assert!(
            writer.test_drain().is_empty(),
            "a queued render must be discarded"
        );
        // Identical content would normally be skipped; after a resync it is a full PaneSurface.
        let next = client
            .render_state
            .prepare_pane_surface(surface(1))
            .unwrap();
        assert!(matches!(next.message(), ServerMessage::PaneSurface(_)));
    }

    #[test]
    fn resync_for_a_vanished_client_needs_no_render() {
        assert!(!surface_resync(None));
    }

    #[test]
    fn resync_keeps_surface_revisions_monotonic() {
        let mut client = client();
        let mut last = 0;
        for projection in 1..=3 {
            let prepared = client
                .render_state
                .prepare_pane_surface(surface(projection))
                .unwrap();
            let ServerMessage::PaneSurface(frame) = prepared.message() else {
                panic!("expected a full surface");
            };
            assert!(frame.surface_revision > last);
            last = frame.surface_revision;
            client.render_state.commit_sent_frame(prepared);
        }
        assert!(surface_resync(Some(&mut client)));
        let prepared = client
            .render_state
            .prepare_pane_surface(surface(3))
            .unwrap();
        let ServerMessage::PaneSurface(frame) = prepared.message() else {
            panic!("expected a full surface after resync");
        };
        assert!(frame.surface_revision > last, "{} <= {last}", frame.surface_revision);
    }

    fn commit(client: &mut ClientConnection, projection: u64) -> u64 {
        commit_panes(client, projection, &[])
    }

    /// Commits a surface whose panes carry the given `(pane_id, content_revision)`; `projection`
    /// must differ between commits that are otherwise identical.
    fn commit_panes(client: &mut ClientConnection, projection: u64, panes: &[(&str, u64)]) -> u64 {
        let mut frame = surface(projection);
        frame.panes = panes
            .iter()
            .map(|(id, content_revision)| PaneSurfacePane {
                pane_id: (*id).into(),
                content_revision: *content_revision,
                rect: SurfaceRect { x: 0, y: 0, width: 4, height: 1 },
                inner_rect: SurfaceRect { x: 0, y: 0, width: 4, height: 1 },
                scrollbar_rect: None,
                scroll: None,
                focused: false,
                mouse_reporting: false,
                sgr_pixel_mouse: false,
                alternate_screen_active: false,
                pixel_width: 0,
                pixel_height: 0,
            })
            .collect();
        let prepared = client.render_state.prepare_pane_surface(frame).unwrap();
        let ServerMessage::PaneSurface(frame) = prepared.message() else {
            panic!("expected a full surface");
        };
        let revision = frame.surface_revision;
        client.render_state.commit_sent_frame(prepared);
        revision
    }

    fn acks(client: &ClientConnection) -> Vec<EchoAck> {
        let writer = client.writer.as_ref().unwrap();
        writer
            .test_drain()
            .into_iter()
            .map(|frame| {
                let message: ServerMessage =
                    crate::protocol::read_message(&mut frame.as_slice(), crate::protocol::MAX_FRAME_SIZE)
                        .unwrap();
                let ServerMessage::EndpointControl { kind, data } = message else {
                    panic!("expected an endpoint control frame");
                };
                assert_eq!(kind, ECHO_ACK_KIND);
                EchoAck::decode(&data).unwrap()
            })
            .collect()
    }

    fn hints(client: &ClientConnection) -> Vec<EditorHintMessage> {
        let writer = client.writer.as_ref().unwrap();
        writer
            .test_drain()
            .into_iter()
            .map(|frame| {
                let message: ServerMessage =
                    crate::protocol::read_message(&mut frame.as_slice(), crate::protocol::MAX_FRAME_SIZE)
                        .unwrap();
                let ServerMessage::EndpointControl { kind, data } = message else {
                    panic!("expected an endpoint control frame");
                };
                assert_eq!(kind, EDITOR_HINT_KIND);
                serde_json::from_str(&data).unwrap()
            })
            .collect()
    }

    #[test]
    fn changed_editor_hints_reach_subscribed_clients_showing_the_pane() {
        const HINT: &str = "v=1:seq=1:keys=1:row=0:rows=1:col=1:width=79:lrow=0:ac=0";
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        on_client_endpoint_control(9101, ECHO_SUBSCRIBE_KIND, "", &tx);
        let mut subscribed = client();
        let revision = commit_panes(&mut subscribed, 1, &[("w1:p1", 1)]);
        let mut unsubscribed = client();
        commit_panes(&mut unsubscribed, 1, &[("w1:p1", 1)]);
        let clients = HashMap::from([(9101, subscribed), (9102, unsubscribed)]);
        // Raw pane 7 is w1:p1; raw pane 8 is in no surface.
        let resolve = |raw: u32| (raw == 7).then(|| "w1:p1".to_owned());
        let table = [(7, 1, Some(HINT.to_owned())), (8, 1, Some(HINT.to_owned()))];
        hints_due(&clients, &table, resolve);
        assert_eq!(
            hints(&clients[&9101]),
            vec![EditorHintMessage {
                pane_id: "w1:p1".into(),
                surface_revision: revision,
                hint: Some(HINT.into()),
            }]
        );
        assert!(hints(&clients[&9102]).is_empty());
        // Unchanged: nothing more. Cleared: a null hint.
        hints_due(&clients, &table, resolve);
        assert!(hints(&clients[&9101]).is_empty());
        hints_due(&clients, &[(7, 2, None)], resolve);
        assert_eq!(hints(&clients[&9101])[0].hint, None);
        on_client_disconnected(9101);
        hints_due(&clients, &[(7, 3, Some(HINT.to_owned()))], resolve);
        assert!(hints(&clients[&9101]).is_empty());
    }

    #[test]
    fn closed_panes_are_pruned_from_the_hint_tables() {
        const PANE: u32 = 4_000_001;
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        on_client_endpoint_control(9201, ECHO_SUBSCRIBE_KIND, "", &tx);
        observe_pty(PANE, b"\x1b]7502;v=1:row=0:rows=1:col=0:width=9\x07");
        with_hints_sent(|sent| {
            sent.get_mut(&9201).unwrap().insert(PANE, 1);
        });
        assert!(editor_hint::snapshot().iter().any(|(raw, ..)| *raw == PANE));
        prune_closed(|raw| (raw != PANE).then(String::new));
        assert!(!editor_hint::snapshot().iter().any(|(raw, ..)| *raw == PANE));
        assert!(with_hints_sent(|sent| !sent[&9201].contains_key(&PANE)));
        on_client_disconnected(9201);
    }

    /// Runs a due pass on `tracker` for the one client `id` and sends what it collected.
    fn pass(
        tracker: &mut EchoTracker,
        id: u64,
        client: ClientConnection,
        now: Instant,
    ) -> ClientConnection {
        let mut map = HashMap::from([(id, client)]);
        send_acks(tracker.collect_due(&map, now, &|_| None));
        map.remove(&id).unwrap()
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn unsubscribed_clients_are_not_counted() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.count(1, "p", 3, t0);
        assert!(tracker.clients.is_empty());
        let mut c = client();
        commit(&mut c, 1);
        let c = pass(&mut tracker, 1, c, t0 + ms(500));
        assert!(acks(&c).is_empty());
        assert_eq!(tracker.deadline(None, t0), None);
    }

    #[test]
    fn ack_only_after_50ms() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("p", 1)]);
        tracker.count(1, "p", 2, t0);
        let c = pass(&mut tracker, 1, c, t0 + ms(49));
        assert!(acks(&c).is_empty());
        assert_eq!(tracker.deadline(None, t0 + ms(10)), Some(t0 + ms(50)));
        // The pane renders changed after the first look, so the ack is not held for the grace.
        let mut c = c;
        commit_panes(&mut c, 2, &[("p", 2)]);
        let c = pass(&mut tracker, 1, c, t0 + ms(50));
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].pane_id.as_str(), got[0].input_seq), ("p", 2));
    }

    #[test]
    fn ack_carries_last_committed_revision() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("p", 1)]);
        tracker.count(1, "p", 1, t0);
        let mut c = pass(&mut tracker, 1, c, t0); // first look stamps the pane baseline
        assert!(acks(&c).is_empty());
        let r1 = commit_panes(&mut c, 2, &[("p", 2)]);
        let r2 = commit_panes(&mut c, 3, &[("p", 3)]);
        assert!(r2 > r1);
        let c = pass(&mut tracker, 1, c, t0 + ms(60));
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].surface_revision, r2);
    }

    #[test]
    fn no_baseline_no_ack_until_one_exists() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        tracker.count(1, "p", 1, t0);
        let c = pass(&mut tracker, 1, client(), t0 + ms(500));
        assert!(acks(&c).is_empty());
        let mut c = c;
        let r = commit(&mut c, 1);
        let c = pass(&mut tracker, 1, c, t0 + ms(501));
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].surface_revision, r);
    }

    #[test]
    fn input_before_any_surface_does_not_poll() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        tracker.count(1, "p", 1, t0);
        let c = pass(&mut tracker, 1, client(), t0 + ms(500));
        assert!(acks(&c).is_empty());
        // Nothing can be acked until a surface is committed, and a commit wakes the loop anyway.
        assert_eq!(tracker.deadline(None, t0 + ms(500)), None);
    }

    #[test]
    fn a_pane_gone_from_the_surface_is_forgotten() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("p", 1), ("q", 1)]);
        tracker.count(1, "q", 1, t0);
        let mut c = pass(&mut tracker, 1, c, t0 + ms(100));
        commit_panes(&mut c, 2, &[("p", 1)]);
        let _c = pass(&mut tracker, 1, c, t0 + ms(200));
        let echo = &tracker.clients[&1];
        assert!(!echo.seen.contains_key("q"), "{:?}", echo.seen);
    }

    #[test]
    fn a_tab_switch_keeps_input_seq_monotonic() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("p", 1)]);
        tracker.count(1, "p", 2, t0);
        let mut c = pass(&mut tracker, 1, c, t0 + ms(100));
        assert_eq!(acks(&c).last().map(|a| a.input_seq), Some(2));
        // Another tab, then back: "p" leaves the surface and returns.
        commit_panes(&mut c, 2, &[("q", 1)]);
        let mut c = pass(&mut tracker, 1, c, t0 + ms(200));
        commit_panes(&mut c, 3, &[("p", 1)]);
        tracker.count(1, "p", 1, t0 + ms(300));
        let c = pass(&mut tracker, 1, c, t0 + ms(400));
        assert_eq!(acks(&c).last().map(|a| a.input_seq), Some(3));
    }

    #[test]
    fn input_without_render_is_still_acked() {
        // stty -echo: no render follows the input, so the revision never moves.
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        let r = commit(&mut c, 1);
        tracker.count(1, "p", 1, t0);
        let c = pass(&mut tracker, 1, c, t0 + ms(60));
        assert!(acks(&c).is_empty(), "held for the settle grace");
        assert_eq!(tracker.deadline(None, t0 + ms(60)), Some(t0 + ms(100)));
        let c = pass(&mut tracker, 1, c, t0 + ms(100));
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].input_seq, got[0].surface_revision), (1, r));
        // Nothing left to ack: the entry is consumed.
        assert_eq!(tracker.deadline(None, t0 + ms(100)), None);
    }

    #[test]
    fn remove_client_drops_entry() {
        let id = 9_001;
        on_client_endpoint_control(id, ECHO_SUBSCRIBE_KIND, "", &tokio::sync::mpsc::channel(1).0);
        assert!(with_tracker(|t| t.clients.contains_key(&id)));
        on_client_disconnected(id);
        assert!(!with_tracker(|t| t.clients.contains_key(&id)));
        on_pane_input(id, "p", 1);
        assert!(!with_tracker(|t| t.clients.contains_key(&id)));
    }

    #[test]
    fn second_subscribe_keeps_counts() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        tracker.count(1, "p", 4, t0);
        tracker.subscribe(1);
        let pane = &tracker.clients[&1].panes["p"];
        assert_eq!((pane.received, pane.acked, pane.fifo.len()), (4, 0, 1));
    }

    #[test]
    fn render_pending_at_deadline_withholds_then_acks_new_revision() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        let old = commit_panes(&mut c, 1, &[("p", 1)]);
        tracker.count(1, "p", 1, t0);
        c.render_pending = true;
        let mut c = pass(&mut tracker, 1, c, t0 + ms(80)); // stamps `old`, then withholds
        assert!(acks(&c).is_empty());
        let new = commit_panes(&mut c, 2, &[("p", 2)]);
        assert!(new > old);
        c.render_pending = false;
        let c = pass(&mut tracker, 1, c, t0 + ms(85));
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].surface_revision, new);
    }

    #[test]
    fn render_pending_withholds_the_settle_ack() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        let r = commit_panes(&mut c, 1, &[("p", 1)]);
        tracker.count(1, "p", 1, t0);
        c.render_pending = true;
        let mut c = pass(&mut tracker, 1, c, t0 + ms(120));
        assert!(acks(&c).is_empty(), "a deferred render may still carry the echo");
        c.render_pending = false;
        let c = pass(&mut tracker, 1, c, t0 + ms(125));
        let got = acks(&c);
        assert_eq!((got.len(), got[0].surface_revision), (1, r));
    }

    #[test]
    fn flood_in_other_pane_does_not_ack_before_echo() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("a", 1), ("p", 2)]);
        tracker.count(1, "p", 1, t0);
        let mut c = pass(&mut tracker, 1, c, t0);
        // Every frame moves the client revision, none of them touches pane p.
        for (i, at) in [10u64, 60, 90].into_iter().enumerate() {
            commit_panes(&mut c, 2 + i as u64, &[("a", 3 + i as u64), ("p", 2)]);
            c = pass(&mut tracker, 1, c, t0 + ms(at));
            assert!(acks(&c).is_empty(), "acked at +{at} ms before the echo rendered");
        }
        // Past the grace the pane is still unchanged and renders are flowing: wait for one more.
        commit_panes(&mut c, 9, &[("a", 9), ("p", 2)]);
        c = pass(&mut tracker, 1, c, t0 + ms(100));
        assert!(acks(&c).is_empty(), "the render before the grace pass cannot settle it");
        let after = commit_panes(&mut c, 10, &[("a", 10), ("p", 2)]);
        let c = pass(&mut tracker, 1, c, t0 + ms(110));
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].input_seq, got[0].surface_revision), (1, after));
    }

    #[test]
    fn pane_change_after_input_acks_that_revision() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("a", 1), ("p", 2)]);
        tracker.count(1, "p", 1, t0);
        let mut c = pass(&mut tracker, 1, c, t0);
        let echo = commit_panes(&mut c, 2, &[("a", 3), ("p", 4)]);
        let mut c = pass(&mut tracker, 1, c, t0 + ms(30));
        assert!(acks(&c).is_empty(), "not due before 50 ms");
        commit_panes(&mut c, 3, &[("a", 5), ("p", 4)]);
        let c = pass(&mut tracker, 1, c, t0 + ms(60));
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        // The ack names the committed revision, which contains the change of pane p.
        assert_eq!((got[0].input_seq, got[0].surface_revision > echo), (1, true));
    }

    #[test]
    fn earlier_echo_does_not_ack_later_input() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("p", 2)]);
        tracker.count(1, "p", 1, t0);
        let mut c = pass(&mut tracker, 1, c, t0);
        tracker.count(1, "p", 1, t0 + ms(20));
        c = pass(&mut tracker, 1, c, t0 + ms(20));
        let first = commit_panes(&mut c, 2, &[("p", 4)]);
        c = pass(&mut tracker, 1, c, t0 + ms(60));
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].input_seq, got[0].surface_revision), (1, first));
        // The change belonged to input 1: input 2 (due at +70) waits for its own echo.
        c = pass(&mut tracker, 1, c, t0 + ms(80));
        assert!(acks(&c).is_empty(), "input 2 was acked by input 1's echo");
        let second = commit_panes(&mut c, 3, &[("p", 6)]);
        let c = pass(&mut tracker, 1, c, t0 + ms(85));
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].input_seq, got[0].surface_revision), (2, second));
    }

    #[test]
    fn echoes_in_one_render_are_acked_cumulatively_after_the_grace() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("p", 2)]);
        tracker.count(1, "p", 1, t0);
        let mut c = pass(&mut tracker, 1, c, t0);
        tracker.count(1, "p", 1, t0 + ms(10));
        c = pass(&mut tracker, 1, c, t0 + ms(10));
        let r = commit_panes(&mut c, 2, &[("p", 6)]);
        c = pass(&mut tracker, 1, c, t0 + ms(60));
        assert_eq!(acks(&c).iter().map(|a| a.input_seq).collect::<Vec<_>>(), [1]);
        // Input 2's echo is in that render too, but only the settle path can tell.
        let c = pass(&mut tracker, 1, c, t0 + ms(110));
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].input_seq, got[0].surface_revision), (2, r));
    }

    #[test]
    fn a_stalled_flood_still_counts_as_flowing() {
        // The committed revision stops for longer than the grace (throttled or backpressured
        // render) while pane a is still being flooded: an unchanged pane p proves nothing.
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("a", 1), ("p", 2)]);
        c = pass(&mut tracker, 1, c, t0);
        commit_panes(&mut c, 2, &[("a", 3), ("p", 2)]);
        c = pass(&mut tracker, 1, c, t0 + ms(10));
        tracker.count(1, "p", 1, t0 + ms(20));
        c = pass(&mut tracker, 1, c, t0 + ms(25));
        c = pass(&mut tracker, 1, c, t0 + ms(130));
        assert!(acks(&c).is_empty(), "acked inside a render stall");
        // The flood ends; once no other pane moved for the window the input is judged inert.
        let c = pass(&mut tracker, 1, c, t0 + ms(700));
        assert_eq!(acks(&c).len(), 1);
    }

    /// A pass that also knows each pane's live content revision (`PaneRuntime::content_seq`).
    fn pass_live(
        tracker: &mut EchoTracker,
        client: ClientConnection,
        now: Instant,
        live: &[(&str, u64)],
    ) -> ClientConnection {
        let mut map = HashMap::from([(1, client)]);
        let live = |id: &str| live.iter().find(|(pane, _)| *pane == id).map(|(_, seq)| *seq);
        send_acks(tracker.collect_due(&map, now, &live));
        map.remove(&1).unwrap()
    }

    #[test]
    fn an_echo_not_committed_yet_is_not_acked_as_inert_when_renders_are_far_apart() {
        // A backpressured link: renders commit more than `FLOW_WINDOW` apart, so the flood
        // in pane a no longer counts as flowing, and no render is marked pending. The key's
        // echo is in pane p's runtime (live revision 4), not in the committed surface (2).
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        let stale = commit_panes(&mut c, 1, &[("a", 1), ("p", 2)]);
        tracker.count(1, "p", 1, t0);
        c = pass_live(&mut tracker, c, t0, &[("p", 2)]);
        for at in [100, 300, 600] {
            c = pass_live(&mut tracker, c, t0 + ms(at), &[("p", 4)]);
            assert!(acks(&c).is_empty(), "+{at} ms: acked at revision {stale}, before the echo");
        }
        assert_eq!(tracker.deadline(None, t0 + ms(600)), Some(t0 + ms(600) + RETRY));
        // The render that carries the echo commits: acked with its revision.
        let echo = commit_panes(&mut c, 2, &[("a", 9), ("p", 4)]);
        let c = pass_live(&mut tracker, c, t0 + ms(650), &[("p", 4)]);
        let got = acks(&c);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].input_seq, got[0].surface_revision), (1, echo));
    }

    #[test]
    fn an_echo_not_committed_yet_is_not_acked_by_another_panes_render() {
        // Pane a floods; a render commits past the grace pass without pane p's echo, which
        // reached p's runtime only after that render read it.
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("a", 1), ("p", 2)]);
        c = pass_live(&mut tracker, c, t0, &[("p", 2)]);
        commit_panes(&mut c, 2, &[("a", 3), ("p", 2)]);
        c = pass_live(&mut tracker, c, t0 + ms(10), &[("p", 2)]);
        tracker.count(1, "p", 1, t0 + ms(20));
        c = pass_live(&mut tracker, c, t0 + ms(130), &[("p", 2)]);
        commit_panes(&mut c, 3, &[("a", 5), ("p", 2)]);
        c = pass_live(&mut tracker, c, t0 + ms(140), &[("p", 4)]);
        assert!(acks(&c).is_empty(), "the echo is not in the committed surface");
        let echo = commit_panes(&mut c, 4, &[("a", 7), ("p", 4)]);
        let c = pass_live(&mut tracker, c, t0 + ms(150), &[("p", 4)]);
        assert_eq!(acks(&c).iter().map(|a| a.surface_revision).collect::<Vec<_>>(), [echo]);
    }

    #[test]
    fn an_inert_key_is_acked_at_the_grace_when_the_pane_is_fully_rendered() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        let r = commit_panes(&mut c, 1, &[("p", 2)]);
        tracker.count(1, "p", 1, t0);
        c = pass_live(&mut tracker, c, t0 + ms(60), &[("p", 2)]);
        assert!(acks(&c).is_empty(), "held for the settle grace");
        let c = pass_live(&mut tracker, c, t0 + ms(100), &[("p", 2)]);
        let got = acks(&c);
        assert_eq!((got.len(), got[0].surface_revision), (1, r));
    }

    #[test]
    fn a_render_that_never_comes_does_not_hold_an_ack_for_ever() {
        let mut tracker = EchoTracker::default();
        let t0 = Instant::now();
        tracker.subscribe(1);
        let mut c = client();
        commit_panes(&mut c, 1, &[("p", 2)]);
        tracker.count(1, "p", 1, t0);
        c = pass_live(&mut tracker, c, t0 + OWED_RENDER_CAP, &[("p", 4)]);
        assert!(acks(&c).is_empty());
        let c = pass_live(&mut tracker, c, t0 + OWED_RENDER_CAP + ms(1), &[("p", 4)]);
        assert_eq!(acks(&c).len(), 1);
    }

    #[test]
    fn subscribed_client_typing_gets_acks_with_input_seq_equal_to_events_sent() {
        let id = 9_002;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        on_client_endpoint_control(id, ECHO_SUBSCRIBE_KIND, "", &tx);
        let mut c = client();
        commit_panes(&mut c, 1, &[("pane-1", 1)]);
        let mut clients = HashMap::from([(id, c)]);
        let t0 = Instant::now();
        // First look stamps the baseline pane revision, then the echo render commits.
        acks_due(&clients, t0, &|_| None);
        for batch in [3usize, 1, 2] {
            on_pane_input(id, "pane-1", batch);
        }
        acks_due(&clients, t0, &|_| None);
        commit_panes(clients.get_mut(&id).unwrap(), 2, &[("pane-1", 2)]);
        acks_due(&clients, t0 + Duration::from_secs(1), &|_| None);
        let got = acks(&clients[&id]);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].pane_id.as_str(), got[0].input_seq), ("pane-1", 6));
        on_client_disconnected(id);
    }

    #[test]
    fn unsubscribed_client_receives_no_acks() {
        let id = 9_003;
        let mut c = client();
        commit(&mut c, 1);
        let clients = HashMap::from([(id, c)]);
        on_pane_input(id, "pane-1", 5);
        acks_due(&clients, Instant::now() + Duration::from_secs(1), &|_| None);
        assert!(acks(&clients[&id]).is_empty());
    }
}
