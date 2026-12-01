//! The P2P audio session, driven by [str0m] (a Sans-I/O WebRTC implementation).
//!
//! # Data flow
//!
//! ```text
//!   mic ──cpal──▶ call-audio (Opus encode) ──frames──▶ Session ──SRTP──▶ friend
//!   speakers ◀──cpal── call-audio (Opus decode) ◀──packets── Session ◀──SRTP── friend
//! ```
//!
//! `Session` owns a single UDP socket and a str0m [`Rtc`]. str0m is Sans-I/O:
//! every packet it wants to send is written straight to the socket and every
//! received datagram is handed back in. There is no relay, no proxy and no
//! server in the media path — only STUN discovery (a single binding request)
//! to learn each side's public address for hole-punching.
//!
//! # Call flow (no server)
//!
//! 1. Caller: `Command::CreateOffer` → gathers ICE candidates → `Event::OfferReady(code)`.
//! 2. Caller sends `code` to the friend by any channel (chat app, …).
//! 3. Callee: `Command::AcceptOffer(code)` → `Event::AnswerReady(reply)`.
//! 4. Callee sends `reply` back; caller: `Command::ApplyAnswer(reply)`.
//! 5. ICE hole-punches a direct UDP path on both sides → `Event::Connected`.

pub mod signal;
pub mod stun;

use std::io::ErrorKind;
use std::net::UdpSocket;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rand::RngCore;
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::crypto::from_feature_flags;
use str0m::format::{Codec, PayloadParams};
use str0m::media::{Direction, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event as Str0mEvent, IceConnectionState, Input, Output, Rtc};

use crate::signal::{decode_code, encode_code, SignalError, SignalMessage};

/// One ICE negotiation window. If no direct path is found within this time we
/// report failure instead of hanging forever (typical cause: both peers behind
/// symmetric NAT, which no serverless setup can punch through).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Commands the UI can issue to the session thread.
#[derive(Debug, Clone)]
pub enum Command {
    /// Gather candidates and produce an offer code (`Event::OfferReady`).
    CreateOffer,
    /// Callee side: consume a pasted offer code, produce the reply code.
    AcceptOffer(String),
    /// Caller side: consume the friend's reply code and start ICE.
    ApplyAnswer(String),
    /// Tear the session down.
    HangUp,
}

/// Events the session thread reports to the UI.
#[derive(Debug, Clone)]
pub enum Event {
    /// A call code the local user should send to their friend.
    OfferReady(String),
    /// The reply code the callee should send back to the caller.
    AnswerReady(String),
    /// A direct, encrypted P2P path is established and media can flow.
    Connected,
    /// Permanent failure (e.g. symmetric NAT, bad code).
    Failed(String),
    /// The peer disconnected or the session ended.
    Disconnected,
}

/// Errors surfaced while preparing codes or candidates.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("network: {0}")]
    Net(String),
    #[error("signal code: {0}")]
    Signal(#[from] SignalError),
}

/// Spawn the session thread.
///
/// * `frames`   — Opus packets produced by the local encoder (one per 20 ms).
/// * `packets`  — sink for Opus packets received from the peer (the player consumes it).
/// * `commands` — UI commands.
/// * `events`   — UI events (async channel so the GPUI event pump can await it).
pub fn spawn_session(
    socket: UdpSocket,
    frames: Receiver<Vec<u8>>,
    packets: Sender<Vec<u8>>,
    commands: Receiver<Command>,
    events: async_channel::Sender<Event>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("call-net".into())
        .spawn(move || {
            if let Err(err) = run_session(socket, frames, packets, commands, events) {
                tracing::error!(%err, "session ended with error");
            }
        })
        .expect("spawn call-net thread")
}

/// Mutable state threaded through the event handler.
struct Ctx {
    events: async_channel::Sender<Event>,
    packets: Sender<Vec<u8>>,
    in_mid: Option<Mid>,
    out_mid: Option<Mid>,
    connected: bool,
    /// Negotiated Opus payload parameters, resolved once after the answer.
    cached_params: Option<PayloadParams>,
}

impl Ctx {
    fn emit(&self, event: Event) {
        if let Err(e) = self.events.try_send(event) {
            tracing::warn!("event queue closed: {e}");
        }
    }
}

fn run_session(
    socket: UdpSocket,
    frames: Receiver<Vec<u8>>,
    packets: Sender<Vec<u8>>,
    commands: Receiver<Command>,
    events: async_channel::Sender<Event>,
) -> Result<(), SessionError> {
    // str0m 0.26 needs a TLS crypto provider for DTLS; pick the one compiled in.
    from_feature_flags().install_process_default();

    let local_addr = socket
        .local_addr()
        .map_err(|e| SessionError::Net(format!("cannot inspect socket: {e}")))?;

    let mut rtc = Rtc::builder().build(Instant::now());
    let mut pending: Option<SdpPendingOffer> = None;
    let mut connect_deadline: Option<Instant> = None;
    // Media clock for outgoing RTP timestamps, in microseconds. str0m turns
    // this into RTP timestamps via MediaTime::from_micros (48 kHz audio).
    let session_start = Instant::now();
    let mut media_time_us: u64 = 0;
    let mut last_frame: Option<Instant> = None;

    let mut ctx = Ctx {
        events,
        packets,
        in_mid: None,
        out_mid: None,
        connected: false,
        cached_params: None,
    };

    tracing::info!(%local_addr, "session socket bound");

    let mut buf = vec![0u8; 4000];
    loop {
        if !rtc.is_alive() {
            ctx.emit(Event::Disconnected);
            return Ok(());
        }

        // ---- 1. Commands ---------------------------------------------------
        match commands.try_recv() {
            Ok(Command::CreateOffer) => {
                match create_offer(&mut rtc, &socket) {
                    Ok((offer, new_pending, mid)) => {
                        // Our sendrecv m-line serves both directions.
                        ctx.in_mid = Some(mid);
                        ctx.out_mid = Some(mid);
                        pending = Some(new_pending);
                        match encode_code(&SignalMessage::Offer(offer)) {
                            Ok(code) => ctx.emit(Event::OfferReady(code)),
                            Err(e) => ctx.emit(Event::Failed(format!("code: {e}"))),
                        }
                    }
                    Err(e) => ctx.emit(Event::Failed(format!("offer: {e}"))),
                }
            }
            Ok(Command::AcceptOffer(code)) => match accept_offer(&mut rtc, &socket, &code) {
                Ok(answer) => {
                    match encode_code(&SignalMessage::Answer(answer)) {
                        Ok(reply) => {
                            connect_deadline = Some(Instant::now() + CONNECT_TIMEOUT);
                            ctx.emit(Event::AnswerReady(reply));
                        }
                        Err(e) => ctx.emit(Event::Failed(format!("code: {e}"))),
                    }
                }
                Err(e) => ctx.emit(Event::Failed(format!("offer: {e}"))),
            },
            Ok(Command::ApplyAnswer(code)) => {
                let result = match decode_code(&code) {
                    Ok(SignalMessage::Answer(answer)) => pending
                        .take()
                        .ok_or_else(|| SessionError::Net("no offer is pending".into()))
                        .and_then(|p| {
                            rtc.sdp_api()
                                .accept_answer(p, answer)
                                .map_err(|e| SessionError::Net(format!("bad answer: {e}")))
                        }),
                    Ok(_) => Err(SessionError::Net(
                        "expected a reply code, but the code was something else".into(),
                    )),
                    Err(e) => Err(e.into()),
                };
                match result {
                    Ok(()) => {
                        connect_deadline = Some(Instant::now() + CONNECT_TIMEOUT);
                        tracing::info!("answer applied, waiting for ICE");
                    }
                    Err(e) => ctx.emit(Event::Failed(format!("answer: {e}"))),
                }
            }
            Ok(Command::HangUp) => rtc.disconnect(),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                // UI is gone; hang up gracefully.
                rtc.disconnect();
            }
        }

        // ---- 2. Outgoing audio frames ----------------------------------------
        while let Ok(frame) = frames.try_recv() {
            if let Some(mid) = ctx.out_mid.or(ctx.in_mid) {
                let now = Instant::now();
                // Resync the media clock after gaps (mute, PTT pauses).
                if last_frame.is_none_or(|last| now > last + Duration::from_millis(100)) {
                    media_time_us = now.duration_since(session_start).as_micros() as u64;
                }
                if write_frame(&mut rtc, mid, &mut ctx, media_time_us, &frame) {
                    media_time_us += 20_000; // one 20 ms tick
                    last_frame = Some(now);
                }
            }
        }

        // ---- 3. Poll str0m output until it reports a timeout -------------------
        let mut deadline = Instant::now() + Duration::from_millis(50);
        loop {
            match rtc.poll_output() {
                Ok(Output::Transmit(t)) => {
                    let _ = socket.send_to(&t.contents, t.destination);
                }
                Ok(Output::Timeout(t)) => {
                    deadline = t;
                    break;
                }
                Ok(Output::Event(event)) => {
                    handle_event(event, &mut rtc, &mut ctx);
                    if !rtc.is_alive() {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(err = %e, "poll_output failed");
                    rtc.disconnect();
                    break;
                }
            }
        }

        // ---- 4. Read the socket -------------------------------------------------
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        socket
            .set_read_timeout(Some(wait.min(Duration::from_millis(50))))
            .ok();
        match socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                // Parse/prep the datagram; str0m demultiplexes STUN/DTLS/RTP.
                let Ok(receive) = Receive::new(Protocol::Udp, source, local_addr, &buf[..n])
                else {
                    continue;
                };
                let input = Input::Receive(Instant::now(), receive);
                if rtc.accepts(&input) {
                    if let Err(e) = rtc.handle_input(input) {
                        tracing::warn!(err = %e, "handle_input failed");
                    }
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => tracing::warn!(err = %e, "socket read failed"),
        }

        // ---- 5. Drive time forward ----------------------------------------------
        let _ = rtc.handle_input(Input::Timeout(Instant::now()));

        // ---- 6. Give up if ICE never connects ------------------------------------
        if !ctx.connected && connect_deadline.is_some_and(|d| Instant::now() > d) {
            ctx.emit(Event::Failed(
                "could not reach the other side within 30 s. If you are both behind strict \
                 /symmetric NATs, a direct connection is impossible without a TURN relay \
                 (which this app intentionally does not include). Try a different network \
                 (e.g. a phone hotspot) for one side."
                    .into(),
            ));
            rtc.disconnect();
            connect_deadline = None;
        }
    }
}

/// Build an offer: add one sendrecv audio m-line, gather ICE candidates
/// (host + server-reflexive) so the SDP is complete (non-trickle), then apply.
/// Returns the offer SDP, the pending change awaiting the answer, and the mid.
fn create_offer(
    rtc: &mut Rtc,
    socket: &UdpSocket,
) -> Result<(SdpOffer, SdpPendingOffer, Mid), SessionError> {
    add_candidates(rtc, socket)?;
    let mut change = rtc.sdp_api();
    let stream_id = format!("{:08x}", rand::rng().next_u32());
    let mid = change.add_media(MediaKind::Audio, Direction::SendRecv, Some(stream_id), None, None);
    let (offer, pending) = change
        .apply()
        .ok_or_else(|| SessionError::Net("no SDP change to apply".into()))?;
    Ok((offer, pending, mid))
}

/// Callee path: parse the pasted offer, gather candidates, produce an answer.
/// The shared m-line's mid is learned later via `Event::MediaAdded`.
fn accept_offer(rtc: &mut Rtc, socket: &UdpSocket, code: &str) -> Result<SdpAnswer, SessionError> {
    let SignalMessage::Offer(offer) = decode_code(code)? else {
        return Err(SessionError::Net(
            "that looks like a reply code, not a call code".into(),
        ));
    };
    add_candidates(rtc, socket)?;
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| SessionError::Net(format!("bad offer: {e}")))?;
    Ok(answer)
}

/// Host candidates for every IPv4 interface + one server-reflexive candidate.
/// All are added *before* `apply()`/`accept_offer()` so they end up inside the
/// exchanged SDP — this is what makes single-shot, copy-paste signaling work.
fn add_candidates(rtc: &mut Rtc, socket: &UdpSocket) -> Result<(), SessionError> {
    let local = socket
        .local_addr()
        .map_err(|e| SessionError::Net(format!("no local address: {e}")))?;
    let port = local.port();

    let mut added = 0usize;
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for iface in interfaces {
            if let std::net::IpAddr::V4(ip) = iface.ip() {
                if ip.is_loopback() || ip.is_unspecified() {
                    continue;
                }
                let addr = std::net::SocketAddr::new(ip.into(), port);
                if let Ok(candidate) = Candidate::host(addr, "udp") {
                    if rtc.add_local_candidate(candidate).is_some() {
                        added += 1;
                    }
                }
            }
        }
    }

    // Server-reflexive candidate: how this socket appears from the internet.
    if let Some(public) = stun::discover_public_mapping(socket) {
        if let Ok(candidate) = Candidate::server_reflexive(public, local, "udp") {
            if rtc.add_local_candidate(candidate).is_some() {
                added += 1;
            }
        }
    }

    if added == 0 {
        return Err(SessionError::Net("no usable network interfaces".into()));
    }
    tracing::info!(added, "gathered ICE candidates");
    Ok(())
}

fn handle_event(event: Str0mEvent, rtc: &mut Rtc, ctx: &mut Ctx) {
    match event {
        Str0mEvent::MediaAdded(e) => {
            // The shared audio m-line is ready; usable in both directions.
            ctx.in_mid = Some(e.mid);
            ctx.out_mid = Some(e.mid);
        }
        Str0mEvent::MediaData(data) => {
            // Opus frame from the peer → jitter/player.
            let _ = ctx.packets.send(data.data.to_vec());
        }
        Str0mEvent::Connected => {
            ctx.connected = true;
            ctx.emit(Event::Connected);
        }
        Str0mEvent::IceConnectionStateChange(state) => {
            tracing::info!(?state, "ICE state");
            if state == IceConnectionState::Disconnected {
                rtc.disconnect();
            }
        }
        Str0mEvent::Closed => rtc.disconnect(),
        _ => {}
    }
}

/// Write one encoded Opus frame onto the negotiated m-line.
///
/// str0m paces transmission itself; the media clock is one 20 ms tick per
/// frame, which str0m converts to RTP timestamps. The codec parameter is
/// resolved once (after the answer arrives) and cached in `ctx`.
fn write_frame(
    rtc: &mut Rtc,
    mid: Mid,
    ctx: &mut Ctx,
    media_time_us: u64,
    frame: &[u8],
) -> bool {
    let Some(writer) = rtc.writer(mid) else {
        return false; // negotiation not finished yet
    };

    // Resolve (and cache) the Opus payload parameters for this m-line.
    if ctx.cached_params.is_none() {
        let found = writer
            .payload_params()
            .find(|p| p.spec().codec == Codec::Opus)
            .or_else(|| writer.payload_params().next())
            .copied();
        let Some(param) = found else {
            return false;
        };
        ctx.cached_params = Some(param);
    }

    let Some(param) = ctx.cached_params else {
        return false;
    };
    let Some(pt) = writer.match_params(param) else {
        return false;
    };
    match writer.write(
        pt,
        Instant::now(),
        MediaTime::from_micros(media_time_us),
        frame.to_vec(),
    ) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(err = %e, "failed to write media");
            false
        }
    }
}
