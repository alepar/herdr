//! The keeper's QUIC acceptor: admission tokens and the lazily started UDP endpoint.
//!
//! Owns: `QuicTokens` (mint, 60 s unbound expiry, binding to a session), the dual-stack UDP
//! bind, the acceptor runtime and the pre-authentication of each connection: on the runtime,
//! without a thread, it takes the first bidi stream, reads the HELLO and gates it on
//! `QuicTokens::check`, answering a refusal itself. Only a connection whose token admits it
//! reaches the keeper, as a `QuicArrival::Admitted`.
//! Every pre-WELCOME wait of a connection (handshake, first stream, HELLO, refusal linger)
//! spends one deadline fixed when the endpoint accepts it. At most `MAX_PREAUTH` connections
//! are in pre-authentication at once; a new one evicts the oldest.
//! Hides: quinn and rustls. Must not: admit legs or touch the session table.
//! Lifecycle: started by the first bootstrap query and kept until the keeper exits; a failed
//! start is not cached, so the next query retries. Bound tokens are never removed: they stay
//! valid for their session's whole life, so QUIC redials within grace need no ssh round trip,
//! and released when the session ends.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::UdpSocket;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;

use crate::remote::attach::mosh::quic::{
    self, QuicRuntime, ServerIdentity, KEEPER_IDLE_TIMEOUT, QUIC_SILENCE_WINDOW,
};
use crate::remote::attach::mosh::quic_bootstrap::{Fingerprint, QuicBootstrap, QuicToken};
use crate::remote::attach::mosh::session::{
    self, EndReason, End, Hello, SessionMsg, Token, MAX_CONTROL_PAYLOAD, PRE_WELCOME_BOUND,
};

use super::keeper_leg::KeeperLeg;
use super::render_lane::{LaneQueue, LaneTrace, RenderLane};

/// An unbound token older than this is refused.
const UNBOUND_TTL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TokenVerdict {
    Admit,
    Refuse,
}

/// Admission tokens, sans-IO: time is an input.
#[derive(Default)]
pub(super) struct QuicTokens {
    unbound: HashMap<QuicToken, Instant>,
    bound: HashMap<QuicToken, Token>,
    by_session: HashMap<Token, QuicToken>,
}

impl QuicTokens {
    pub fn mint(&mut self, now: Instant) -> io::Result<QuicToken> {
        self.expire(now);
        let token = QuicToken::generate()?;
        self.unbound.insert(token, now);
        Ok(token)
    }

    /// `presented` is `HELLO.quic_token`, `session` is `HELLO.token`. An unbound token binds
    /// to the first session that presents it; a bound token admits only that session, and
    /// that session admits only that token.
    pub fn check(&mut self, presented: Option<&str>, session: Token, now: Instant) -> TokenVerdict {
        self.expire(now);
        let Some(token) = presented.and_then(|text| QuicToken::from_str(text).ok()) else {
            return TokenVerdict::Refuse;
        };
        if let Some(owner) = self.bound.get(&token) {
            return if *owner == session {
                TokenVerdict::Admit
            } else {
                TokenVerdict::Refuse
            };
        }
        if !self.unbound.contains_key(&token) || self.by_session.contains_key(&session) {
            return TokenVerdict::Refuse;
        }
        self.unbound.remove(&token);
        self.bound.insert(token, session);
        self.by_session.insert(session, token);
        TokenVerdict::Admit
    }

    /// The session ended: its token admits nothing any more.
    pub fn release(&mut self, session: Token) {
        if let Some(token) = self.by_session.remove(&session) {
            self.bound.remove(&token);
        }
    }

    fn expire(&mut self, now: Instant) {
        self.unbound
            .retain(|_, minted| now.saturating_duration_since(*minted) < UNBOUND_TTL);
    }

    #[cfg(test)]
    fn insert_unbound(&mut self, token: QuicToken, at: Instant) {
        self.unbound.insert(token, at);
    }
}

/// A QUIC connection whose HELLO passed the token gate, with its first bidi stream (positioned
/// right after the HELLO).
pub(super) struct QuicConn {
    pub handle: Handle,
    pub conn: quinn::Connection,
    pub send: quinn::SendStream,
    pub recv: quinn::RecvStream,
    pub hello: Hello,
}

/// What pre-authentication hands the keeper.
pub(super) enum QuicArrival {
    Admitted(QuicConn),
    /// The HELLO of `session` presented a token the gate refused; the acceptor answered it.
    Refused { session: Token },
}

/// Most connections in pre-authentication (handshake, first stream, HELLO) at once. A new
/// connection over the cap evicts the oldest: a flood has to out-pace a real client's round
/// trip or two of pre-authentication, not merely hold connections open for the deadline.
const MAX_PREAUTH: usize = 128;

/// How long a refused QUIC peer gets to read its END before the connection closes.
const END_LINGER: Duration = Duration::from_secs(2);

/// The keeper leg for an admitted QUIC connection: it carries the render-lane queue (with its
/// sender task already running on `handle`), and shutting it down closes the connection and
/// the lane. Unix legs have no lane (`KeeperLeg::unix`).
pub(super) fn keeper_leg(
    handle: &Handle,
    conn: quinn::Connection,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    trace: Option<LaneTrace>,
) -> KeeperLeg {
    let lane = LaneQueue::with_trace(trace);
    RenderLane::spawn(handle, conn.clone(), lane.clone());
    let closing = lane.clone();
    KeeperLeg {
        reader,
        writer,
        shutdown: Arc::new(move || {
            closing.close();
            conn.close(0u32.into(), b"leg");
        }),
        render_lane: Some(lane),
        silence_timeout: Some(QUIC_SILENCE_WINDOW),
    }
}

/// Called on the acceptor's runtime for each pre-authenticated connection; it must not block.
pub(super) type OnConn = Arc<dyn Fn(QuicArrival) + Send + Sync>;

struct Running {
    /// Keeps the runtime (and so the accept task and the endpoint) alive.
    _rt: Arc<QuicRuntime>,
    port: u16,
    fingerprint: Fingerprint,
    tokens: Arc<Mutex<QuicTokens>>,
}

pub(super) struct QuicAcceptor {
    state: Mutex<Option<Arc<Running>>>,
    /// How long an unauthenticated connection may take to reach its HELLO verdict.
    pre_welcome_bound: Duration,
    max_preauth: usize,
}

impl Default for QuicAcceptor {
    fn default() -> QuicAcceptor {
        QuicAcceptor {
            state: Mutex::new(None),
            pre_welcome_bound: PRE_WELCOME_BOUND,
            max_preauth: MAX_PREAUTH,
        }
    }
}

impl QuicAcceptor {
    #[cfg(test)]
    pub fn with_pre_welcome_bound(pre_welcome_bound: Duration) -> QuicAcceptor {
        QuicAcceptor {
            pre_welcome_bound,
            ..QuicAcceptor::default()
        }
    }

    #[cfg(test)]
    pub fn with_max_preauth(max_preauth: usize) -> QuicAcceptor {
        QuicAcceptor {
            max_preauth,
            ..QuicAcceptor::default()
        }
    }

    /// Forgets the QUIC token bound to `session` (a no-op before the endpoint started).
    pub fn release(&self, session: Token) {
        let running = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(running) = running {
            running
                .tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .release(session);
        }
    }

    /// The bootstrap reply for one query: starts the endpoint on first use and mints a fresh
    /// token. `None` when the endpoint cannot start (logged, not cached).
    pub fn query(&self, on_conn: OnConn, now: Instant) -> Option<QuicBootstrap> {
        let running = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.is_none() {
                match start(on_conn, self.pre_welcome_bound, self.max_preauth) {
                    Ok(running) => *state = Some(Arc::new(running)),
                    Err(err) => {
                        tracing::warn!(%err, "keeper QUIC acceptor failed to start");
                        return None;
                    }
                }
            }
            Arc::clone(state.as_ref()?)
        };
        let token = running
            .tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mint(now)
            .map_err(|err| tracing::warn!(%err, "keeper QUIC token mint failed"))
            .ok()?;
        Some(QuicBootstrap {
            port: running.port,
            fingerprint: running.fingerprint,
            token,
        })
    }
}

fn start(on_conn: OnConn, bound: Duration, max_preauth: usize) -> io::Result<Running> {
    let socket = bind_dual_stack().or_else(|_| UdpSocket::bind("0.0.0.0:0"))?;
    socket.set_nonblocking(true)?;
    let port = socket.local_addr()?.port();
    let identity = ServerIdentity::generate()?;
    let config = quic::server_config(&identity, KEEPER_IDLE_TIMEOUT)?;
    let rt = QuicRuntime::new("mosh-quic-acceptor")?;
    let endpoint = quic::server_endpoint(&rt, config, socket)?;
    let tokens = Arc::new(Mutex::new(QuicTokens::default()));
    let handle = rt.handle();
    let accept_tokens = Arc::clone(&tokens);
    handle.spawn({
        let handle = handle.clone();
        async move {
            let preauth = Arc::new(Mutex::new(PreAuth::default()));
            while let Some(incoming) = endpoint.accept().await {
                // The pre-WELCOME clock starts here and never restarts: a peer that stalls its
                // handshake, its first stream or its HELLO spends the same budget.
                let deadline = Instant::now() + bound;
                let slot = PreAuth::enter(&preauth, max_preauth);
                // One task per connection: a peer stalling its handshake blocks nobody else.
                let task = tokio::spawn(preauthenticate(
                    incoming,
                    deadline,
                    handle.clone(),
                    Arc::clone(&accept_tokens),
                    Arc::clone(&on_conn),
                    slot.clone(),
                ));
                slot.set_abort(task.abort_handle());
            }
        }
    });
    Ok(Running {
        _rt: rt,
        port,
        fingerprint: identity.fingerprint,
        tokens,
    })
}

/// The connections in pre-authentication, oldest first.
#[derive(Default)]
struct PreAuth {
    next_id: u64,
    live: std::collections::VecDeque<PreAuthEntry>,
}

struct PreAuthEntry {
    id: u64,
    abort: Option<tokio::task::AbortHandle>,
    conn: Option<quinn::Connection>,
}

/// One connection's place in `PreAuth`. The task gives it up with `leave` once admitted,
/// refused or ended; an aborted (evicted) task's place was already removed by the eviction.
#[derive(Clone)]
struct PreAuthSlot {
    preauth: Arc<Mutex<PreAuth>>,
    id: u64,
}

impl PreAuth {
    /// Takes a place for a new connection, evicting the oldest ones while `cap` are taken.
    fn enter(preauth: &Arc<Mutex<PreAuth>>, cap: usize) -> PreAuthSlot {
        let mut state = preauth.lock().unwrap_or_else(|e| e.into_inner());
        while state.live.len() >= cap.max(1) {
            let Some(oldest) = state.live.pop_front() else { break };
            if let Some(abort) = oldest.abort {
                abort.abort();
            }
            if let Some(conn) = oldest.conn {
                conn.close(0u32.into(), b"busy");
            }
        }
        let id = state.next_id;
        state.next_id += 1;
        state.live.push_back(PreAuthEntry {
            id,
            abort: None,
            conn: None,
        });
        PreAuthSlot {
            preauth: Arc::clone(preauth),
            id,
        }
    }
}

impl PreAuthSlot {
    fn with_entry(&self, f: impl FnOnce(&mut PreAuthEntry)) {
        let mut state = self.preauth.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.live.iter_mut().find(|entry| entry.id == self.id) {
            f(entry);
        }
    }

    fn set_abort(&self, abort: tokio::task::AbortHandle) {
        self.with_entry(|entry| entry.abort = Some(abort));
    }

    fn set_conn(&self, conn: &quinn::Connection) {
        self.with_entry(|entry| entry.conn = Some(conn.clone()));
    }

    /// The connection is past pre-authentication.
    fn leave(&self) {
        let mut state = self.preauth.lock().unwrap_or_else(|e| e.into_inner());
        state.live.retain(|entry| entry.id != self.id);
    }
}

/// Handshake, first stream, HELLO and token gate, all within `deadline`. A refused token is
/// answered with END quic-token here; an admitted connection goes to `on_conn`.
async fn preauthenticate(
    incoming: quinn::Incoming,
    deadline: Instant,
    handle: Handle,
    tokens: Arc<Mutex<QuicTokens>>,
    on_conn: OnConn,
    slot: PreAuthSlot,
) {
    let at = tokio::time::Instant::from_std(deadline);
    let outcome = async {
        let Ok(Ok(conn)) = tokio::time::timeout_at(at, incoming).await else {
            return;
        };
        slot.set_conn(&conn);
        let Ok(Ok((mut send, mut recv))) = tokio::time::timeout_at(at, conn.accept_bi()).await
        else {
            conn.close(0u32.into(), b"no stream");
            return;
        };
        let hello = match tokio::time::timeout_at(at, read_hello(&mut recv)).await {
            Ok(Ok(Some(hello))) => hello,
            Ok(Ok(None)) => {
                conn.close(0u32.into(), b"not a HELLO");
                return;
            }
            _ => {
                conn.close(0u32.into(), b"pre-welcome");
                return;
            }
        };
        let verdict = tokens.lock().unwrap_or_else(|e| e.into_inner()).check(
            hello.quic_token.as_deref(),
            hello.token,
            Instant::now(),
        );
        if verdict == TokenVerdict::Refuse {
            on_conn(QuicArrival::Refused {
                session: hello.token,
            });
            let end = SessionMsg::End(End {
                reason: EndReason::QuicToken,
            })
            .encode();
            // Closing at once would discard the END; give the peer a moment to read it and
            // close. The linger, the write included (a peer can hold its window shut), also
            // spends the pre-WELCOME deadline.
            let linger = at.min(tokio::time::Instant::now() + END_LINGER);
            if let Ok(Ok(())) = tokio::time::timeout_at(linger, send.write_all(&end)).await {
                let _ = send.finish();
                let _ = tokio::time::timeout_at(linger, conn.closed()).await;
            }
            conn.close(0u32.into(), EndReason::QuicToken.name().as_bytes());
            return;
        }
        slot.leave();
        on_conn(QuicArrival::Admitted(QuicConn {
            handle,
            conn,
            send,
            recv,
            hello,
        }));
    };
    outcome.await;
    slot.leave();
}

/// Reads one HELLO frame (type byte, u32-LE length, payload) and nothing after it. `None`:
/// the first byte is not a HELLO's.
async fn read_hello(recv: &mut quinn::RecvStream) -> io::Result<Option<Hello>> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
    let mut header = [0u8; 5];
    recv.read_exact(&mut header[..1])
        .await
        .map_err(io::Error::other)?;
    if header[0] != session::HELLO_TYPE {
        return Ok(None);
    }
    recv.read_exact(&mut header[1..])
        .await
        .map_err(io::Error::other)?;
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_CONTROL_PAYLOAD {
        return Err(bad("HELLO too long"));
    }
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload)
        .await
        .map_err(io::Error::other)?;
    let mut decoder = session::Decoder::default();
    decoder.push(&header);
    decoder.push(&payload);
    match decoder.next() {
        Ok(Some(SessionMsg::Hello(hello))) => Ok(Some(hello)),
        _ => Err(bad("first message is not a HELLO")),
    }
}

/// `[::]:0` with IPV6_V6ONLY off, so one socket serves IPv4 and IPv6 clients.
fn bind_dual_stack() -> io::Result<UdpSocket> {
    // macOS has no SOCK_CLOEXEC; the flag is set with fcntl there instead.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let kind = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let kind = libc::SOCK_DGRAM;
    // SAFETY: socket(2) takes no pointers; the result is checked before use.
    let fd = unsafe { libc::socket(libc::AF_INET6, kind, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor nothing else owns; `OwnedFd` closes it on any error below.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    // SAFETY: fcntl on a descriptor this function owns, with no pointer arguments.
    if unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let off: libc::c_int = 0;
    // SAFETY: the pointer and length describe `off`, which outlives the call.
    let rc = unsafe {
        libc::setsockopt(
            owned.as_raw_fd(),
            libc::IPPROTO_IPV6,
            libc::IPV6_V6ONLY,
            std::ptr::from_ref(&off).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: an all-zero sockaddr_in6 is `[::]` port 0; only the family needs setting.
    let mut addr: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
    addr.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    // SAFETY: the pointer and length describe `addr`, which outlives the call.
    let rc = unsafe {
        libc::bind(
            owned.as_raw_fd(),
            std::ptr::from_ref(&addr).cast(),
            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(UdpSocket::from(owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(n: u8) -> Token {
        format!("{n:032x}").parse().unwrap()
    }

    #[test]
    fn unknown_token_refused() {
        let mut tokens = QuicTokens::default();
        let stranger = QuicToken([7; 32]).to_string();
        assert_eq!(
            tokens.check(Some(&stranger), session(1), Instant::now()),
            TokenVerdict::Refuse
        );
    }

    #[test]
    fn a_released_session_leaves_no_binding() {
        let mut tokens = QuicTokens::default();
        let now = Instant::now();
        let token = tokens.mint(now).unwrap();
        let text = token.to_string();
        assert_eq!(tokens.check(Some(&text), session(1), now), TokenVerdict::Admit);
        tokens.release(session(1));
        assert!(tokens.bound.is_empty() && tokens.by_session.is_empty());
        assert_eq!(tokens.check(Some(&text), session(1), now), TokenVerdict::Refuse);
    }

    #[test]
    fn unbound_young_token_binds() {
        let mut tokens = QuicTokens::default();
        let now = Instant::now();
        let token = tokens.mint(now).unwrap();
        let text = token.to_string();
        let later = now + Duration::from_secs(59);
        assert_eq!(tokens.check(Some(&text), session(1), later), TokenVerdict::Admit);
        // Bound now: the unbound table no longer holds it.
        assert!(tokens.unbound.is_empty());
        assert_eq!(tokens.bound.get(&token), Some(&session(1)));
    }

    #[test]
    fn unbound_token_expires_after_60s() {
        let mut tokens = QuicTokens::default();
        let now = Instant::now();
        let token = QuicToken([1; 32]);
        tokens.insert_unbound(token, now);
        let text = token.to_string();
        assert_eq!(
            tokens.check(Some(&text), session(1), now + Duration::from_secs(60)),
            TokenVerdict::Refuse
        );
        // Expiry is permanent: a clock that does not move backwards cannot revive it.
        assert!(tokens.unbound.is_empty());
    }

    #[test]
    fn bound_token_with_other_session_refused() {
        let mut tokens = QuicTokens::default();
        let now = Instant::now();
        let text = tokens.mint(now).unwrap().to_string();
        assert_eq!(tokens.check(Some(&text), session(1), now), TokenVerdict::Admit);
        assert_eq!(tokens.check(Some(&text), session(2), now), TokenVerdict::Refuse);
    }

    #[test]
    fn bound_session_with_other_token_refused() {
        let mut tokens = QuicTokens::default();
        let now = Instant::now();
        let first = tokens.mint(now).unwrap().to_string();
        let second = tokens.mint(now).unwrap().to_string();
        assert_eq!(tokens.check(Some(&first), session(1), now), TokenVerdict::Admit);
        assert_eq!(tokens.check(Some(&second), session(1), now), TokenVerdict::Refuse);
        // The refused token stays unbound and usable by another session.
        assert_eq!(tokens.check(Some(&second), session(2), now), TokenVerdict::Admit);
    }

    #[test]
    fn bound_token_admits_again() {
        let mut tokens = QuicTokens::default();
        let now = Instant::now();
        let text = tokens.mint(now).unwrap().to_string();
        assert_eq!(tokens.check(Some(&text), session(1), now), TokenVerdict::Admit);
        // Far past the unbound TTL: a redial within grace still admits.
        let hours = now + Duration::from_secs(3600);
        assert_eq!(tokens.check(Some(&text), session(1), hours), TokenVerdict::Admit);
    }

    #[test]
    fn absent_or_garbage_token_refused() {
        let mut tokens = QuicTokens::default();
        let now = Instant::now();
        tokens.mint(now).unwrap();
        assert_eq!(tokens.check(None, session(1), now), TokenVerdict::Refuse);
        assert_eq!(tokens.check(Some("not hex"), session(1), now), TokenVerdict::Refuse);
        assert_eq!(tokens.check(Some(""), session(1), now), TokenVerdict::Refuse);
    }

    #[test]
    fn quic_legs_carry_a_lane_and_shutdown_closes_it() {
        use crate::remote::attach::mosh::link_frames::FrameClass;
        use super::super::render_lane::{loopback, Offer};

        let pair = loopback::pair();
        let leg = keeper_leg(
            &pair.rt.handle(),
            pair.server.clone(),
            Box::new(io::empty()),
            Box::new(io::sink()),
            None,
        );
        assert_eq!(leg.silence_timeout, Some(QUIC_SILENCE_WINDOW));
        let lane = leg.render_lane.clone().expect("QUIC legs carry a lane");
        assert_eq!(lane.offer(FrameClass::Chained, vec![1]), Offer::Accepted);
        (leg.shutdown)();
        assert_eq!(lane.offer(FrameClass::Chained, vec![2]), Offer::Rejected);
        assert!(pair.server.close_reason().is_some());
        assert!(KeeperLeg::unix(
            std::os::unix::net::UnixStream::pair().unwrap().0
        )
        .unwrap()
        .render_lane
        .is_none());
    }
}
