//! Chromecast audio output using one ordered Cast V2 worker/session.
//!
//! Chromecast devices are discovered via `_googlecast._tcp.local.` and are
//! controlled with `rust_cast`. Its `Rc`-backed message manager and channel
//! graph remain deliberately non-`Send`, so the transport is constructed,
//! retained, used, and dropped entirely on one dedicated OS thread. Every
//! load/control/poll enters that worker's FIFO command stream.

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::{error, info};

use super::cast_http_server::CastHttpServer;
use super::output::{AudioOutput, OutputType};
use super::{PlayerEvent, PlayerEventGeneration, PlayerState};
use crate::architecture::{MediaRepresentation, MediaStreamKind, ResolvedHttpRequest};
use crate::local::resolver::ResolvedLocalMedia;

const HEARTBEAT_INTERVAL_SECS: u64 = 5;
const POSITION_POLL_INTERVAL_SECS: u64 = 1;
const CLEANUP_RETRY_INTERVAL_SECS: u64 = 1;
const MAX_CLEANUP_ATTEMPTS: u8 = 3;
const WORKER_TICK_MS: u64 = 100;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(8);
/// Cast V2 carries small protobuf control messages, never media payloads.
///
/// Keep a deliberately generous 1 MiB ceiling while rejecting a peer's
/// advertised length before `rust_cast` can allocate from it. The upstream
/// manager otherwise accepts the complete unsigned 32-bit range.
const MAX_CAST_FRAME_BYTES: u32 = 1024 * 1024;
/// Bound the Cast worker's pending command ingress.
///
/// A slow but responsive receiver can otherwise retain unbounded seek/volume
/// intent queued by the UI faster than the device drains it. The worker keeps
/// its own serialized command stream; this ceiling bounds only what the
/// nonblocking submission path may retain. Mirrors the MPD worker ingress
/// ceiling in `mpd_output.rs`.
const MAX_PENDING_WORKER_COMMANDS: usize = 64;

/// Slots of the ingress ceiling kept open for the newest seek and volume.
///
/// Ordinary (non-transient) commands stop at the reservation line
/// `capacity - reserved`, so a flood of pause/play/toggle intent can never
/// fill the deque far enough to refuse a final seek or volume. Transient
/// controls may still use the full deque — at capacity their same-kind
/// supersession rules apply. Channels smaller than twice this value reserve
/// proportionally less so at least half the deque remains available to
/// ordinary commands.
const MAX_RESERVED_FINAL_INTENT_SLOTS: usize = 2;

fn reserved_final_intent_slots(capacity: usize) -> usize {
    (capacity / 2).min(MAX_RESERVED_FINAL_INTENT_SLOTS)
}

const CAST_SENDER_ID: &str = "sender-0";
const CAST_RECEIVER_ID: &str = "receiver-0";

/// Playback state shared by the worker and the public output.
#[derive(Clone, Copy)]
struct CastPlayback {
    state: PlayerState,
    /// Last polled position of the current media.
    position_ms: Option<u64>,
}

impl CastPlayback {
    const fn stopped() -> Self {
        Self {
            state: PlayerState::Stopped,
            position_ms: None,
        }
    }
}

/// Chromecast audio output — streams to a Cast V2 device.
pub struct ChromecastOutput {
    #[allow(dead_code, reason = "read only through AudioOutput::name")]
    display_name: String,
    /// Receiver's control endpoint address. Recorded here (not only inside
    /// the connector captured by the worker) so `ensure_cast_server` can
    /// pass it to `CastHttpServer::start_for_target` and have the listener
    /// bind on the interface the kernel routes to this specific device —
    /// not on the interface blind first-match enumeration would surface.
    device_address: SocketAddr,
    event_tx: async_channel::Sender<PlayerEvent>,
    event_generation: AtomicU64,
    volume: f64,
    current_state: Arc<Mutex<CastPlayback>>,
    cast_server: Arc<Mutex<Option<CastHttpServer>>>,
    /// The user's fixed port for the LAN media server, if they set one.
    http_port: Option<std::num::NonZeroU16>,
    rt_handle: Option<tokio::runtime::Handle>,
    intent_epoch: Arc<AtomicU64>,
    worker_tx: WorkerCommandSender,
}

#[derive(Clone, Copy)]
struct CommandOwner {
    epoch: u64,
    event_generation: PlayerEventGeneration,
}

struct WorkerCommand {
    owner: CommandOwner,
    kind: CommandKind,
}

/// The concrete media descriptor sent in a LOAD request.
///
/// It is decided exactly once, at load-enqueue time, from the most
/// authoritative source available for that load kind — the validated
/// `MediaRepresentation` for typed backend-resolved requests, the URL or
/// ticket extension for legacy direct-radio and local-file loads — and the
/// transport sends it verbatim instead of re-guessing from the URI at send
/// time. Extensionless protected media therefore reaches the receiver labeled
/// with its real container instead of a default guess.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CastLoadMedia {
    content_type: &'static str,
    live: bool,
}

/// Receiver default applied only on the explicit unknown path. The Cast
/// Default Media Receiver assumes `audio/mpeg` for untyped media, so this is
/// the documented least-wrong fallback — never a substitution for a known
/// container.
const RECEIVER_FALLBACK_CONTENT_TYPE: &str = "audio/mpeg";

impl CastLoadMedia {
    /// Authoritative descriptor from a validated representation. An explicit
    /// unknown container falls back at this single named site.
    fn from_representation(representation: MediaRepresentation) -> Self {
        Self {
            content_type: representation
                .content_type()
                .unwrap_or(RECEIVER_FALLBACK_CONTENT_TYPE),
            live: matches!(representation.stream(), MediaStreamKind::Live),
        }
    }

    /// Legacy URL-derived descriptor for direct radio URIs and local files,
    /// where the URL extension is the only authority available.
    fn from_uri(uri: &str) -> Self {
        Self {
            content_type: guess_content_type(uri),
            live: is_live_uri(uri),
        }
    }
}

// Deliberately not Debug: Load contains credential-bearing media URLs.
enum CommandKind {
    Load {
        uri: String,
        media: CastLoadMedia,
        volume: f64,
    },
    RejectLoad {
        failure: CastFailure,
    },
    Play,
    Pause,
    Toggle,
    Stop,
    Seek(u64),
    Volume(f64),
    Shutdown,
    #[cfg(test)]
    PollNow,
    #[cfg(test)]
    Fence(mpsc::Sender<()>),
    #[cfg(test)]
    Hold {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    },
}

impl CommandKind {
    /// Transient controls carry an absolute target, so an obsolete queued
    /// instance is superseded by the newest one and can be coalesced away
    /// under saturation without changing the final intent.
    fn is_transient_control(&self) -> bool {
        matches!(self, Self::Seek(_) | Self::Volume(_))
    }

    /// Stop and Shutdown must always be admitted, even while a slow receiver
    /// holds the worker busy: without a reserved path a full ingress could
    /// otherwise refuse the very commands that terminate playback or the
    /// worker itself.
    fn is_reserved_admission(&self) -> bool {
        matches!(self, Self::Stop | Self::Shutdown)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerEnqueueOutcome {
    Enqueued,
    Superseded,
    Saturated,
    Disconnected,
}

struct PendingWorkerCommands {
    commands: VecDeque<WorkerCommand>,
    newest_epoch: Option<u64>,
    capacity: usize,
    receiver_alive: bool,
}

struct WorkerCommandSender {
    pending: Arc<Mutex<PendingWorkerCommands>>,
    wake_tx: mpsc::SyncSender<()>,
}

struct WorkerCommandReceiver {
    pending: Arc<Mutex<PendingWorkerCommands>>,
    wake_rx: mpsc::Receiver<()>,
}

fn worker_command_channel(capacity: usize) -> (WorkerCommandSender, WorkerCommandReceiver) {
    assert!(capacity > 0, "worker command capacity must be positive");
    let pending = Arc::new(Mutex::new(PendingWorkerCommands {
        commands: VecDeque::with_capacity(capacity),
        newest_epoch: None,
        capacity,
        receiver_alive: true,
    }));
    let (wake_tx, wake_rx) = mpsc::sync_channel(1);
    (
        WorkerCommandSender {
            pending: Arc::clone(&pending),
            wake_tx,
        },
        WorkerCommandReceiver { pending, wake_rx },
    )
}

impl WorkerCommandSender {
    /// Submit a command without ever blocking the caller.
    ///
    /// Admission is finite and explicit:
    /// - a newer intent epoch atomically purges the obsolete backlog;
    /// - below capacity the deque stays an exact FIFO;
    /// - ordinary commands stop at the reservation line
    ///   `capacity - reserved_final_intent_slots(capacity)`, so a flood of
    ///   pause/play/toggle intent can never push the deque far enough to
    ///   refuse a final seek or volume;
    /// - transient controls may use the full deque; at capacity, adjacent
    ///   transient seek/volume runs collapse to their newest instance, and a
    ///   queued transient is evicted only when a later same-kind instance
    ///   supersedes it without crossing a lifecycle barrier — so the latest
    ///   seek and the latest volume are never silently lost;
    /// - a command that cannot be admitted without discarding final intent is
    ///   reported `Saturated` rather than reported `Enqueued` and dropped.
    ///
    /// Stop and Shutdown use reserved admission: they evict queued intent if
    /// necessary so termination never waits on the receiver.
    fn enqueue(&self, command: WorkerCommand) -> WorkerEnqueueOutcome {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !pending.receiver_alive {
            return WorkerEnqueueOutcome::Disconnected;
        }

        match pending.newest_epoch {
            Some(newest_epoch) if command.owner.epoch < newest_epoch => {
                return WorkerEnqueueOutcome::Superseded;
            }
            Some(newest_epoch) if command.owner.epoch > newest_epoch => {
                pending.commands.clear();
                pending.newest_epoch = Some(command.owner.epoch);
            }
            None => pending.newest_epoch = Some(command.owner.epoch),
            Some(_) => {}
        }

        // Compaction is only safe under pressure: below capacity the deque must
        // stay an exact FIFO so no queued intent is reordered.
        if pending.commands.len() >= pending.capacity {
            compact_saturated_controls(&mut pending.commands);
        }

        if command.kind.is_reserved_admission() {
            while pending.commands.len() >= pending.capacity {
                let evicted = pending
                    .commands
                    .iter()
                    .position(|queued| !queued.kind.is_reserved_admission())
                    .unwrap_or(0);
                let _ = pending.commands.remove(evicted);
            }
            pending.commands.push_back(command);
        } else if command.kind.is_transient_control() {
            // Seek and volume are absolute-target controls, so a duplicate of
            // the same kind queued ahead of them is obsolete intent: the
            // incoming instance wins when it releases a slot. Evicting the
            // only final seek or volume — or letting the incoming command
            // evict itself — would silently lose intent while still reporting
            // success, so that case reports `Saturated` instead.
            let admitted = if pending.commands.len() < pending.capacity {
                pending.commands.push_back(command);
                true
            } else {
                pending.commands.push_back(command);
                if let Some(superseded) = superseded_transient_index(&pending.commands) {
                    let _ = pending.commands.remove(superseded);
                    true
                } else {
                    let _ = pending.commands.pop_back();
                    false
                }
            };
            if !admitted {
                return WorkerEnqueueOutcome::Saturated;
            }
        } else if pending.commands.len()
            < pending.capacity - reserved_final_intent_slots(pending.capacity)
        {
            // Ordinary commands stop at the reservation line so the newest
            // seek and volume always have somewhere to land even while a
            // non-transient flood saturates the rest of the deque.
            pending.commands.push_back(command);
        } else if let Some(superseded) = superseded_transient_index(&pending.commands) {
            let _ = pending.commands.remove(superseded);
            pending.commands.push_back(command);
        } else {
            return WorkerEnqueueOutcome::Saturated;
        }
        debug_assert!(pending.commands.len() <= pending.capacity);
        // Publish the nonblocking wake while insertion still owns the deque
        // lock, so an accepted command cannot race a worker that consumes the
        // final Shutdown and exits between insertion and wake publication.
        let outcome = match self.wake_tx.try_send(()) {
            Ok(()) | Err(mpsc::TrySendError::Full(())) => WorkerEnqueueOutcome::Enqueued,
            Err(mpsc::TrySendError::Disconnected(())) => {
                pending.receiver_alive = false;
                pending.commands.clear();
                WorkerEnqueueOutcome::Disconnected
            }
        };
        drop(pending);
        outcome
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .commands
            .len()
    }
}

impl WorkerCommandReceiver {
    fn pop_pending(&self) -> Option<WorkerCommand> {
        self.pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .commands
            .pop_front()
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<WorkerCommand, mpsc::RecvTimeoutError> {
        // A capacity-one wake can remain after the deque has been drained.
        // Keep one absolute timeout so a stale token cannot postpone the
        // worker's periodic status poll.
        let deadline = Instant::now()
            .checked_add(timeout)
            .expect("worker receive deadline representable");
        loop {
            if let Some(command) = self.pop_pending() {
                return Ok(command);
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(mpsc::RecvTimeoutError::Timeout);
            }
            match self
                .wake_rx
                .recv_timeout(deadline.saturating_duration_since(now))
            {
                Ok(()) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(mpsc::RecvTimeoutError::Timeout);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(command) = self.pop_pending() {
                        return Ok(command);
                    }
                    return Err(mpsc::RecvTimeoutError::Disconnected);
                }
            }
        }
    }
}

impl Drop for WorkerCommandReceiver {
    fn drop(&mut self) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        pending.receiver_alive = false;
        pending.commands.clear();
    }
}

/// Collapse only adjacent transient runs, so a coalesced seek or volume can
/// never jump across a lifecycle barrier such as Load, Stop, or Shutdown.
/// Adjacent same-kind controls carry an absolute target, so keeping the last
/// one preserves the exact final intent while releasing queue capacity.
fn compact_saturated_controls(commands: &mut VecDeque<WorkerCommand>) {
    let mut input = std::mem::take(commands);
    let mut compacted = VecDeque::with_capacity(input.len());
    while let Some(command) = input.pop_front() {
        match command.kind {
            CommandKind::Seek(_) => {
                let mut latest = command;
                while input
                    .front()
                    .is_some_and(|next| matches!(next.kind, CommandKind::Seek(_)))
                {
                    latest = input.pop_front().expect("front seek exists");
                }
                compacted.push_back(latest);
            }
            CommandKind::Volume(_) => {
                let mut latest = command;
                while input
                    .front()
                    .is_some_and(|next| matches!(next.kind, CommandKind::Volume(_)))
                {
                    latest = input.pop_front().expect("front volume exists");
                }
                compacted.push_back(latest);
            }
            _ => compacted.push_back(command),
        }
    }
    *commands = compacted;
}

/// A lifecycle barrier establishes a new media/session context, so a seek or
/// volume queued before it cannot be superseded by an instance queued after.
/// `Play`/`Pause`/`Toggle` do not move media, so they are not barriers for the
/// absolute targets carried by transient controls.
fn is_transient_barrier(kind: &CommandKind) -> bool {
    matches!(
        kind,
        CommandKind::Load { .. }
            | CommandKind::RejectLoad { .. }
            | CommandKind::Stop
            | CommandKind::Shutdown
    )
}

/// Two transient controls of the same kind carry absolute targets, so the
/// later one fully supersedes the earlier one.
fn same_transient_kind(earlier: &CommandKind, later: &CommandKind) -> bool {
    matches!(
        (earlier, later),
        (CommandKind::Seek(_), CommandKind::Seek(_))
            | (CommandKind::Volume(_), CommandKind::Volume(_))
    )
}

/// Index of the oldest queued transient control that a later same-kind
/// instance supersedes without crossing a lifecycle barrier. Removing it
/// preserves the exact final seek/volume intent while releasing one slot, so
/// saturation never has to discard the only final value of a control kind.
fn superseded_transient_index(commands: &VecDeque<WorkerCommand>) -> Option<usize> {
    commands.iter().enumerate().find_map(|(index, command)| {
        if !command.kind.is_transient_control() {
            return None;
        }
        let superseded = commands
            .iter()
            .skip(index + 1)
            .take_while(|later| !is_transient_barrier(&later.kind))
            .any(|later| same_transient_kind(&command.kind, &later.kind));
        superseded.then_some(index)
    })
}

/// Structured-log label for the command a saturation refusal discarded.
///
/// Only current-epoch controls (play/pause/toggle/seek/volume) can be refused,
/// because loads, stops, and shutdown take a fresh epoch or reserved admission
/// and are therefore always admitted; the catch-all still covers every
/// remaining variant so the label can never go stale.
fn saturation_control(kind: &CommandKind) -> &'static str {
    match kind {
        CommandKind::Volume(_) => "volume change",
        CommandKind::Seek(_) => "seek",
        CommandKind::Play | CommandKind::Pause | CommandKind::Toggle => "playback control",
        _ => "command",
    }
}

#[derive(Clone, Copy)]
struct WorkerTiming {
    heartbeat: Duration,
    poll: Duration,
    cleanup_retry: Duration,
    tick: Duration,
}

impl WorkerTiming {
    fn production() -> Self {
        Self {
            heartbeat: Duration::from_secs(HEARTBEAT_INTERVAL_SECS),
            poll: Duration::from_secs(POSITION_POLL_INTERVAL_SECS),
            cleanup_retry: Duration::from_secs(CLEANUP_RETRY_INTERVAL_SECS),
            tick: Duration::from_millis(WORKER_TICK_MS),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CastFailure {
    operation: &'static str,
    connection_usable: bool,
}

impl CastFailure {
    const fn new(operation: &'static str) -> Self {
        Self {
            operation,
            connection_usable: false,
        }
    }

    const fn synchronized(operation: &'static str) -> Self {
        Self {
            operation,
            connection_usable: true,
        }
    }
}

fn opaque_cast_failure<E>(operation: &'static str, _error: E) -> CastFailure {
    CastFailure::new(operation)
}

fn rust_cast_failure(operation: &'static str, error: rust_cast::errors::Error) -> CastFailure {
    match error {
        // rust_cast reports request-correlated Cast protocol rejections (for
        // example LOAD_FAILED, LOAD_CANCELLED, INVALID_REQUEST, and invalid
        // player state) as Internal. Those responses consume a complete Cast
        // frame, so the stream remains synchronized and remote cleanup is
        // still safe. Namespace errors are likewise rejected before I/O.
        rust_cast::errors::Error::Internal(_) | rust_cast::errors::Error::Namespace(_) => {
            CastFailure::synchronized(operation)
        }
        // Any transport, framing, decoding, or deadline error may leave a
        // partial request or response on the stream. Fail closed instead of
        // issuing cleanup commands on an indeterminate protocol state.
        rust_cast::errors::Error::Io(_)
        | rust_cast::errors::Error::Protobuf(_)
        | rust_cast::errors::Error::Serialization(_)
        | rust_cast::errors::Error::Parsing(_)
        | rust_cast::errors::Error::Dns(_)
        | rust_cast::errors::Error::Tls(_)
        | rust_cast::errors::Error::Timeout(_) => CastFailure::new(operation),
    }
}

type CastResult<T> = Result<T, CastFailure>;

#[derive(Clone)]
struct AppSession {
    transport_id: String,
    session_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalReason {
    Finished,
    Stopped,
    Error,
}

#[derive(Debug, Clone, Copy)]
struct CastStatusSnapshot {
    media_session_id: Option<i32>,
    state: Option<PlayerState>,
    position_ms: Option<u64>,
    duration_ms: u64,
    terminal: Option<TerminalReason>,
}

impl CastStatusSnapshot {
    #[cfg(test)]
    const fn loaded(media_session_id: i32) -> Self {
        Self {
            media_session_id: Some(media_session_id),
            state: Some(PlayerState::Playing),
            position_ms: Some(0),
            duration_ms: 0,
            terminal: None,
        }
    }
}

/// Factory moved into the worker. Its transport may remain non-`Send` because
/// it is created and destroyed inside that same worker thread.
trait CastConnector: Send + 'static {
    type Transport: CastTransport + 'static;

    fn connect(&mut self) -> CastResult<Self::Transport>;
}

trait CastTransport {
    fn connect_receiver(&mut self) -> CastResult<()>;
    fn set_volume(&mut self, level: f64) -> CastResult<()>;
    fn launch_receiver(&mut self) -> CastResult<AppSession>;
    fn connect_app(&mut self, app: &AppSession) -> CastResult<()>;
    fn disconnect_app(&mut self, app: &AppSession) -> CastResult<()>;
    fn stop_app(&mut self, app: &AppSession) -> CastResult<()>;
    fn load(
        &mut self,
        app: &AppSession,
        uri: &str,
        media: CastLoadMedia,
    ) -> CastResult<CastStatusSnapshot>;
    fn play(&mut self, app: &AppSession, media_session_id: i32) -> CastResult<()>;
    fn pause(&mut self, app: &AppSession, media_session_id: i32) -> CastResult<()>;
    fn seek(&mut self, app: &AppSession, media_session_id: i32, position_ms: u64)
        -> CastResult<()>;
    fn stop(&mut self, app: &AppSession, media_session_id: i32) -> CastResult<()>;
    fn heartbeat(&mut self) -> CastResult<()>;
    fn status(&mut self, app: &AppSession, media_session_id: i32)
        -> CastResult<CastStatusSnapshot>;
}

struct RustCastConnector {
    address: SocketAddr,
    timeouts: CastIoTimeouts,
}

type CastTlsStream = rustls::StreamOwned<rustls::ClientConnection, DeadlineTcpStream>;
type CastIo = BoundedCastStream<CastTlsStream>;

struct RustCastTransport {
    manager: Rc<rust_cast::message_manager::MessageManager<CastIo>>,
    buffered_only: Rc<Cell<bool>>,
    connection: rust_cast::channels::connection::ConnectionChannel<'static, CastIo>,
    heartbeat: rust_cast::channels::heartbeat::HeartbeatChannel<'static, CastIo>,
    media: rust_cast::channels::media::MediaChannel<'static, CastIo>,
    receiver: rust_cast::channels::receiver::ReceiverChannel<'static, CastIo>,
    deadline: Rc<DeadlineState>,
    operation_timeout: Duration,
}

#[derive(Clone, Copy)]
struct CastIoTimeouts {
    connect: Duration,
    operation: Duration,
    idle: Duration,
}

impl CastIoTimeouts {
    const fn production() -> Self {
        Self {
            connect: CONNECT_TIMEOUT,
            operation: OPERATION_TIMEOUT,
            idle: IO_IDLE_TIMEOUT,
        }
    }
}

struct DeadlineState {
    end: Cell<Option<Instant>>,
    idle: Duration,
}

impl DeadlineState {
    fn new(idle: Duration) -> Self {
        Self {
            end: Cell::new(None),
            idle,
        }
    }

    fn arm(self: &Rc<Self>, duration: Duration) -> DeadlineGuard {
        let end = Instant::now()
            .checked_add(duration)
            .unwrap_or_else(Instant::now);
        self.end.set(Some(end));
        DeadlineGuard {
            state: Rc::clone(self),
        }
    }

    fn io_timeout(&self) -> io::Result<Duration> {
        let Some(end) = self.end.get() else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Chromecast I/O attempted without a deadline",
            ));
        };
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Chromecast operation deadline elapsed",
            ));
        }
        Ok(remaining.min(self.idle))
    }
}

struct DeadlineGuard {
    state: Rc<DeadlineState>,
}

impl Drop for DeadlineGuard {
    fn drop(&mut self) {
        self.state.end.set(None);
    }
}

struct DeadlineTcpStream {
    stream: TcpStream,
    deadline: Rc<DeadlineState>,
}

impl Read for DeadlineTcpStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let timeout = self.deadline.io_timeout()?;
        self.stream.set_read_timeout(Some(timeout))?;
        self.stream.read(buffer)
    }
}

impl Write for DeadlineTcpStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let timeout = self.deadline.io_timeout()?;
        self.stream.set_write_timeout(Some(timeout))?;
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        let timeout = self.deadline.io_timeout()?;
        self.stream.set_write_timeout(Some(timeout))?;
        self.stream.flush()
    }
}

/// Plaintext Cast framing guard installed immediately above the TLS stream.
///
/// `rust_cast 0.21` reads a four-byte big-endian frame length and immediately
/// calls `Vec::with_capacity(length)`. This adapter withholds that header until
/// all four bytes have been received and the advertised length is within
/// [`MAX_CAST_FRAME_BYTES`]. Accepted headers and payload bytes are then
/// delivered unchanged. Tracking the remaining payload also makes a truncated
/// frame an I/O error instead of allowing its bytes to be parsed as a complete
/// message or the next frame header.
struct BoundedCastStream<S> {
    inner: S,
    header: [u8; 4],
    header_filled: usize,
    header_delivered: usize,
    payload_remaining: Option<u32>,
    poisoned: bool,
    /// While set, a read at a frame boundary fails with `WouldBlock` without
    /// touching the stream, so draining rust_cast's buffer never starts
    /// reading a new frame.
    buffered_only: Rc<Cell<bool>>,
}

impl<S> BoundedCastStream<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            header: [0; 4],
            header_filled: 0,
            header_delivered: 0,
            payload_remaining: None,
            poisoned: false,
            buffered_only: Rc::new(Cell::new(false)),
        }
    }

    fn buffered_only(&self) -> Rc<Cell<bool>> {
        Rc::clone(&self.buffered_only)
    }

    fn reset_for_header(&mut self) {
        self.header = [0; 4];
        self.header_filled = 0;
        self.header_delivered = 0;
        self.payload_remaining = None;
    }

    fn framing_error(message: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, message)
    }
}

impl<S: Read> Read for BoundedCastStream<S> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.poisoned {
            return Err(Self::framing_error("Cast frame stream is desynchronized"));
        }

        loop {
            if let Some(remaining) = self.payload_remaining {
                if self.header_delivered < self.header.len() {
                    let available = &self.header[self.header_delivered..];
                    let copied = available.len().min(output.len());
                    output[..copied].copy_from_slice(&available[..copied]);
                    self.header_delivered += copied;
                    return Ok(copied);
                }

                if remaining == 0 {
                    self.reset_for_header();
                    continue;
                }

                let allowed = usize::try_from(remaining)
                    .unwrap_or(usize::MAX)
                    .min(output.len());
                let read_count = self.inner.read(&mut output[..allowed])?;
                if read_count == 0 {
                    self.poisoned = true;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Cast frame ended before its advertised length",
                    ));
                }
                let Ok(read) = u32::try_from(read_count) else {
                    self.poisoned = true;
                    return Err(Self::framing_error(
                        "Cast frame reader exceeded the validated payload bound",
                    ));
                };
                let Some(remaining) = remaining.checked_sub(read) else {
                    self.poisoned = true;
                    return Err(Self::framing_error(
                        "Cast frame reader exceeded the advertised payload length",
                    ));
                };
                self.payload_remaining = Some(remaining);
                return Ok(read_count);
            }

            if self.header_filled == 0 && self.buffered_only.get() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "no buffered Cast frame",
                ));
            }
            while self.header_filled < self.header.len() {
                let read = self.inner.read(&mut self.header[self.header_filled..])?;
                if read == 0 {
                    if self.header_filled == 0 {
                        return Ok(0);
                    }
                    self.poisoned = true;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Cast frame ended inside its length header",
                    ));
                }
                self.header_filled += read;
            }

            let advertised = u32::from_be_bytes(self.header);
            if advertised > MAX_CAST_FRAME_BYTES {
                self.poisoned = true;
                return Err(Self::framing_error(
                    "Cast frame exceeds the inbound control-message limit",
                ));
            }
            self.header_delivered = 0;
            self.payload_remaining = Some(advertised);
        }
    }
}

impl<S: Write> Write for BoundedCastStream<S> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.inner.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    fn write_vectored(&mut self, buffers: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.inner.write_vectored(buffers)
    }
}

impl CastConnector for RustCastConnector {
    type Transport = RustCastTransport;

    fn connect(&mut self) -> CastResult<Self::Transport> {
        // Cast devices use self-signed certificates with no verifiable host.
        // This is inherent to Cast V2 and leaves the control channel exposed
        // to endpoint impersonation on a hostile LAN (tracked in P1.6).
        let stream = TcpStream::connect_timeout(&self.address, self.timeouts.connect)
            .map_err(|error| opaque_cast_failure("TCP connection", error))?;
        let _ = stream.set_nodelay(true);

        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|error| opaque_cast_failure("TLS configuration", error))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(rust_cast::NoCertificateVerification {}))
        .with_no_client_auth();
        let server_name = rustls::pki_types::ServerName::IpAddress(self.address.ip().into());
        let connection = rustls::ClientConnection::new(Arc::new(config), server_name)
            .map_err(|error| opaque_cast_failure("TLS connection", error))?;

        // rust_cast's high-level CastDevice constructor hides its TcpStream,
        // but its public channel layer accepts any Read + Write transport.
        // Compose those channels over our deadline-enforcing stream so one
        // worker-owned, deliberately non-Send session retains absolute I/O
        // deadlines for every protocol operation.
        let deadline = Rc::new(DeadlineState::new(self.timeouts.idle));
        let stream = rustls::StreamOwned::new(
            connection,
            DeadlineTcpStream {
                stream,
                deadline: Rc::clone(&deadline),
            },
        );
        // Guard the decrypted Cast framing, not the encrypted TCP records, so
        // the peer's advertised protobuf length is rejected before rust_cast
        // sees the header and allocates its receive buffer.
        let stream = BoundedCastStream::new(stream);
        let buffered_only = stream.buffered_only();
        let manager = Rc::new(rust_cast::message_manager::MessageManager::new(stream));
        let connection = rust_cast::channels::connection::ConnectionChannel::new(
            CAST_SENDER_ID,
            Rc::clone(&manager),
        );
        let heartbeat = rust_cast::channels::heartbeat::HeartbeatChannel::new(
            CAST_SENDER_ID,
            CAST_RECEIVER_ID,
            Rc::clone(&manager),
        );
        let media =
            rust_cast::channels::media::MediaChannel::new(CAST_SENDER_ID, Rc::clone(&manager));
        let receiver = rust_cast::channels::receiver::ReceiverChannel::new(
            CAST_SENDER_ID,
            CAST_RECEIVER_ID,
            Rc::clone(&manager),
        );
        Ok(RustCastTransport {
            manager,
            buffered_only,
            connection,
            heartbeat,
            media,
            receiver,
            deadline,
            operation_timeout: self.timeouts.operation,
        })
    }
}

impl RustCastTransport {
    fn with_deadline<T>(
        &self,
        operation: &'static str,
        call: impl FnOnce(&Self) -> Result<T, rust_cast::errors::Error>,
    ) -> CastResult<T> {
        let _guard = self.deadline.arm(self.operation_timeout);
        let result = call(self).map_err(|error| rust_cast_failure(operation, error));
        // A stream an unusable failure may have left mid-frame is never
        // read again.
        if result
            .as_ref()
            .is_err_and(|failure| !failure.connection_usable)
        {
            return result;
        }
        drain_unread_frames(&self.manager, &self.heartbeat, &self.buffered_only)
            .map_err(|error| rust_cast_failure(operation, error))?;
        result
    }
}

/// Discard the frames rust_cast buffered while waiting for a reply (PONGs and
/// receiver broadcasts nothing reads) so its buffer cannot grow for the life
/// of a session, answering receiver PINGs. Never reads from the stream.
fn drain_unread_frames<S>(
    manager: &rust_cast::message_manager::MessageManager<S>,
    heartbeat: &rust_cast::channels::heartbeat::HeartbeatChannel<'_, S>,
    buffered_only: &Cell<bool>,
) -> Result<(), rust_cast::errors::Error>
where
    S: Read + Write,
{
    use rust_cast::channels::heartbeat::HeartbeatResponse;

    buffered_only.set(true);
    let mut result = Ok(());
    while let Ok(message) = manager.receive() {
        if heartbeat.can_handle(&message)
            && matches!(heartbeat.parse(&message), Ok(HeartbeatResponse::Ping))
        {
            result = heartbeat.pong();
            if result.is_err() {
                break;
            }
        }
    }
    buffered_only.set(false);
    result
}

impl CastTransport for RustCastTransport {
    fn connect_receiver(&mut self) -> CastResult<()> {
        self.with_deadline("receiver channel connection", |transport| {
            transport.connection.connect(CAST_RECEIVER_ID)
        })
    }

    fn set_volume(&mut self, level: f64) -> CastResult<()> {
        self.with_deadline("volume update", |transport| {
            transport
                .receiver
                .set_volume(level.clamp(0.0, 1.0) as f32)
                .map(|_| ())
        })
    }

    fn launch_receiver(&mut self) -> CastResult<AppSession> {
        use rust_cast::channels::receiver::CastDeviceApp;

        self.with_deadline("receiver launch", |transport| {
            transport
                .receiver
                .launch_app(&CastDeviceApp::DefaultMediaReceiver)
                .map(|app| AppSession {
                    transport_id: app.transport_id,
                    session_id: app.session_id,
                })
        })
    }

    fn connect_app(&mut self, app: &AppSession) -> CastResult<()> {
        self.with_deadline("application channel connection", |transport| {
            transport.connection.connect(app.transport_id.clone())
        })
    }

    fn disconnect_app(&mut self, app: &AppSession) -> CastResult<()> {
        self.with_deadline("application channel disconnection", |transport| {
            transport.connection.disconnect(app.transport_id.clone())
        })
    }

    fn stop_app(&mut self, app: &AppSession) -> CastResult<()> {
        self.with_deadline("receiver application stop", |transport| {
            transport.receiver.stop_app(app.session_id.clone())
        })
    }

    fn load(
        &mut self,
        app: &AppSession,
        uri: &str,
        media: CastLoadMedia,
    ) -> CastResult<CastStatusSnapshot> {
        use rust_cast::channels::media::{Media, StreamType};

        let request = Media {
            content_id: uri.to_string(),
            content_type: media.content_type.to_string(),
            stream_type: if media.live {
                StreamType::Live
            } else {
                StreamType::Buffered
            },
            duration: None,
            metadata: None,
        };
        self.with_deadline("media load", |transport| {
            transport
                .media
                .load(app.transport_id.clone(), app.session_id.clone(), &request)
                .map(snapshot_from_status)
        })
    }

    fn play(&mut self, app: &AppSession, media_session_id: i32) -> CastResult<()> {
        self.with_deadline("play command", |transport| {
            transport
                .media
                .play(app.transport_id.clone(), media_session_id)
                .map(|_| ())
        })
    }

    fn pause(&mut self, app: &AppSession, media_session_id: i32) -> CastResult<()> {
        self.with_deadline("pause command", |transport| {
            transport
                .media
                .pause(app.transport_id.clone(), media_session_id)
                .map(|_| ())
        })
    }

    fn seek(
        &mut self,
        app: &AppSession,
        media_session_id: i32,
        position_ms: u64,
    ) -> CastResult<()> {
        let seconds = (position_ms as f64 / 1000.0).min(f32::MAX as f64) as f32;
        self.with_deadline("seek command", |transport| {
            transport
                .media
                .seek(
                    app.transport_id.clone(),
                    media_session_id,
                    Some(seconds),
                    None,
                )
                .map(|_| ())
        })
    }

    fn stop(&mut self, app: &AppSession, media_session_id: i32) -> CastResult<()> {
        self.with_deadline("stop command", |transport| {
            transport
                .media
                .stop(app.transport_id.clone(), media_session_id)
                .map(|_| ())
        })
    }

    fn heartbeat(&mut self) -> CastResult<()> {
        self.with_deadline("heartbeat", |transport| transport.heartbeat.ping())
    }

    fn status(
        &mut self,
        app: &AppSession,
        media_session_id: i32,
    ) -> CastResult<CastStatusSnapshot> {
        self.with_deadline("status poll", |transport| {
            transport
                .media
                .get_status(app.transport_id.clone(), Some(media_session_id))
                .map(snapshot_from_status)
        })
    }
}

fn snapshot_from_status(status: rust_cast::channels::media::Status) -> CastStatusSnapshot {
    use rust_cast::channels::media::{IdleReason, PlayerState as CastPlayerState};

    let Some(entry) = status.entries.first() else {
        return CastStatusSnapshot {
            media_session_id: None,
            state: None,
            position_ms: None,
            duration_ms: 0,
            terminal: Some(TerminalReason::Stopped),
        };
    };

    let state = match entry.player_state {
        CastPlayerState::Playing => Some(PlayerState::Playing),
        CastPlayerState::Paused => Some(PlayerState::Paused),
        CastPlayerState::Buffering => Some(PlayerState::Buffering),
        // An IDLE entry without an idle reason is emitted while a receiver is
        // starting or loading. Treat it as Buffering so a delayed receiver
        // cannot leave Tributary reporting an earlier Playing state.
        CastPlayerState::Idle => Some(PlayerState::Buffering),
    };
    let terminal = match entry.idle_reason {
        Some(IdleReason::Finished) => Some(TerminalReason::Finished),
        Some(IdleReason::Cancelled | IdleReason::Interrupted) => Some(TerminalReason::Stopped),
        Some(IdleReason::Error) => Some(TerminalReason::Error),
        None => None,
    };

    CastStatusSnapshot {
        media_session_id: Some(entry.media_session_id),
        state,
        position_ms: entry.current_time.map(seconds_to_millis),
        duration_ms: entry
            .media
            .as_ref()
            .and_then(|media| media.duration)
            .map(seconds_to_millis)
            .unwrap_or(0),
        terminal,
    }
}

fn seconds_to_millis(seconds: f32) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    (f64::from(seconds) * 1000.0).min(u64::MAX as f64) as u64
}

struct WorkerSession<T> {
    transport: T,
    app: AppSession,
    app_connected: bool,
    media_session_id: Option<i32>,
    owner: CommandOwner,
    state: PlayerState,
    retired: bool,
    last_cleanup_attempt: Option<Instant>,
    cleanup_attempts: u8,
    last_heartbeat: Instant,
    last_poll: Instant,
    /// The transport failed mid-protocol. It is never used again; the app
    /// and media session are kept so the next Stop or shutdown can
    /// reconnect and run the normal cleanup.
    stranded: bool,
}

impl<T> WorkerSession<T> {
    /// Whether the next load can send LOAD on this session's receiver app
    /// instead of relaunching it.
    const fn is_reusable(&self) -> bool {
        self.app_connected && !self.retired
    }
}

#[derive(Debug, Clone, Copy)]
enum CleanupOutcome {
    Completed,
    Stale,
    Failed(CastFailure),
}

fn spawn_cast_worker<C>(
    connector: C,
    intent_epoch: Arc<AtomicU64>,
    current_state: Arc<Mutex<CastPlayback>>,
    event_tx: async_channel::Sender<PlayerEvent>,
    timing: WorkerTiming,
    initial_volume: f64,
) -> WorkerCommandSender
where
    C: CastConnector,
{
    let (worker_tx, worker_rx) = worker_command_channel(MAX_PENDING_WORKER_COMMANDS);
    let spawn = std::thread::Builder::new()
        .name("chromecast-worker".to_string())
        .spawn(move || {
            run_cast_worker(
                connector,
                worker_rx,
                intent_epoch,
                current_state,
                event_tx,
                timing,
                initial_volume,
            );
        });
    if let Err(spawn_error) = spawn {
        error!(error = %spawn_error, "Failed to spawn Chromecast worker");
    }
    worker_tx
}

fn run_cast_worker<C>(
    mut connector: C,
    worker_rx: WorkerCommandReceiver,
    intent_epoch: Arc<AtomicU64>,
    current_state: Arc<Mutex<CastPlayback>>,
    event_tx: async_channel::Sender<PlayerEvent>,
    timing: WorkerTiming,
    initial_volume: f64,
) where
    C: CastConnector,
{
    let mut active: Option<WorkerSession<C::Transport>> = None;
    // The slider level last sent to the receiver (initially the output's
    // starting level). Loads carry the slider level but send it only when
    // it differs, so a volume set on the receiver itself is kept.
    let mut applied_volume = initial_volume;

    loop {
        let wait = match active.as_ref() {
            Some(session) if session.retired => session
                .last_cleanup_attempt
                .map_or(Duration::ZERO, |last_attempt| {
                    timing.cleanup_retry.saturating_sub(last_attempt.elapsed())
                }),
            Some(session) if session.media_session_id.is_some() && !session.stranded => timing.tick,
            _ => Duration::from_hours(1),
        };
        match worker_rx.recv_timeout(wait) {
            Ok(command) => {
                let poll_after_command = match command.kind {
                    CommandKind::Load { uri, media, volume } => {
                        handle_load(
                            &mut connector,
                            &mut active,
                            command.owner,
                            uri,
                            media,
                            volume,
                            &mut applied_volume,
                            &intent_epoch,
                            &current_state,
                            &event_tx,
                        );
                        true
                    }
                    CommandKind::RejectLoad { failure } => {
                        match cleanup_session(&mut active, command.owner, &intent_epoch) {
                            CleanupOutcome::Completed => fail_cast(
                                command.owner,
                                failure,
                                &intent_epoch,
                                &current_state,
                                &event_tx,
                            ),
                            CleanupOutcome::Failed(cleanup_failure) => {
                                let reported = if active.is_some() {
                                    cleanup_failure
                                } else {
                                    error!(
                                        operation = cleanup_failure.operation,
                                        "Previous Chromecast cleanup stage failed after receiver stop"
                                    );
                                    failure
                                };
                                fail_cast(
                                    command.owner,
                                    reported,
                                    &intent_epoch,
                                    &current_state,
                                    &event_tx,
                                );
                            }
                            CleanupOutcome::Stale => {}
                        }
                        true
                    }
                    CommandKind::Stop => {
                        let cleanup = match reconnect_stranded(&mut connector, &mut active) {
                            Ok(()) => cleanup_session(&mut active, command.owner, &intent_epoch),
                            // The stranded session is kept so another Stop
                            // (or shutdown) can retry once the receiver is
                            // reachable.
                            Err(failure) => CleanupOutcome::Failed(failure),
                        };
                        match cleanup {
                            CleanupOutcome::Completed => {
                                set_state_and_emit(
                                    command.owner,
                                    PlayerState::Stopped,
                                    &intent_epoch,
                                    &current_state,
                                    &event_tx,
                                );
                            }
                            CleanupOutcome::Failed(failure) => fail_cast(
                                command.owner,
                                failure,
                                &intent_epoch,
                                &current_state,
                                &event_tx,
                            ),
                            CleanupOutcome::Stale => {}
                        }
                        true
                    }
                    CommandKind::Shutdown => {
                        let _ = reconnect_stranded(&mut connector, &mut active);
                        cleanup_unconditionally(&mut active);
                        break;
                    }
                    #[cfg(test)]
                    CommandKind::PollNow => {
                        poll_active(
                            &mut active,
                            true,
                            &intent_epoch,
                            &current_state,
                            &event_tx,
                            timing,
                        );
                        false
                    }
                    #[cfg(test)]
                    CommandKind::Fence(done) => {
                        let _ = done.send(());
                        false
                    }
                    #[cfg(test)]
                    CommandKind::Hold { entered, release } => {
                        let _ = entered.send(());
                        let _ = release.recv_timeout(Duration::from_secs(2));
                        false
                    }
                    kind => {
                        handle_control(
                            &mut active,
                            command.owner,
                            kind,
                            &mut applied_volume,
                            &intent_epoch,
                            &current_state,
                            &event_tx,
                        );
                        true
                    }
                };
                if active.as_ref().is_some_and(|session| session.retired) {
                    retry_retired_cleanup(&mut active, &intent_epoch, timing);
                } else if poll_after_command {
                    poll_active(
                        &mut active,
                        false,
                        &intent_epoch,
                        &current_state,
                        &event_tx,
                        timing,
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if active.as_ref().is_some_and(|session| session.retired) {
                    retry_retired_cleanup(&mut active, &intent_epoch, timing);
                } else {
                    poll_active(
                        &mut active,
                        false,
                        &intent_epoch,
                        &current_state,
                        &event_tx,
                        timing,
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = reconnect_stranded(&mut connector, &mut active);
                cleanup_unconditionally(&mut active);
                break;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_load<C>(
    connector: &mut C,
    active: &mut Option<WorkerSession<C::Transport>>,
    owner: CommandOwner,
    uri: String,
    media: CastLoadMedia,
    volume: f64,
    applied_volume: &mut f64,
    intent_epoch: &AtomicU64,
    current_state: &Mutex<CastPlayback>,
    event_tx: &async_channel::Sender<PlayerEvent>,
) where
    C: CastConnector,
{
    let reusing = active.as_ref().is_some_and(WorkerSession::is_reusable);
    if reusing {
        if !set_state_and_emit(
            owner,
            PlayerState::Buffering,
            intent_epoch,
            current_state,
            event_tx,
        ) {
            return;
        }
        match reload_on_running_app(
            active,
            owner,
            &uri,
            media,
            volume,
            applied_volume,
            intent_epoch,
        ) {
            Reload::Sent(loaded) => {
                finish_load(active, owner, loaded, intent_epoch, current_state, event_tx);
                return;
            }
            Reload::Superseded => return,
            Reload::Relaunch => info!("Chromecast: receiver app unreachable; relaunching"),
        }
    }

    match cleanup_session(active, owner, intent_epoch) {
        CleanupOutcome::Completed => {}
        CleanupOutcome::Failed(failure) => {
            if active.is_some() {
                fail_cast(owner, failure, intent_epoch, current_state, event_tx);
                return;
            }
            error!(
                operation = failure.operation,
                "Previous Chromecast cleanup stage failed after receiver stop"
            );
        }
        CleanupOutcome::Stale => return,
    }
    if !reusing
        && !set_state_and_emit(
            owner,
            PlayerState::Buffering,
            intent_epoch,
            current_state,
            event_tx,
        )
    {
        return;
    }

    if !is_current(owner, intent_epoch) {
        return;
    }
    let transport = connector.connect();
    if !is_current(owner, intent_epoch) {
        return;
    }
    let mut transport = match transport {
        Ok(transport) => transport,
        Err(failure) => {
            fail_cast(owner, failure, intent_epoch, current_state, event_tx);
            return;
        }
    };

    if !is_current(owner, intent_epoch) {
        return;
    }
    let result = transport.connect_receiver();
    if !finish_stage(result, owner, intent_epoch, current_state, event_tx) {
        return;
    }

    if !is_current(owner, intent_epoch) {
        return;
    }
    let result = sync_volume(&mut transport, volume, applied_volume);
    if !finish_stage(result, owner, intent_epoch, current_state, event_tx) {
        return;
    }

    if !is_current(owner, intent_epoch) {
        return;
    }
    let app = transport.launch_receiver();
    let app = match app {
        Ok(app) => app,
        Err(failure) => {
            if is_current(owner, intent_epoch) {
                fail_cast(owner, failure, intent_epoch, current_state, event_tx);
            }
            return;
        }
    };

    // Record ownership before checking whether launch was superseded. A
    // successful launch creates a receiver app even if its caller became
    // stale while waiting, and the next queued intent must be able to stop it.
    *active = Some(WorkerSession {
        transport,
        app,
        app_connected: false,
        media_session_id: None,
        owner,
        state: PlayerState::Buffering,
        retired: false,
        last_cleanup_attempt: None,
        cleanup_attempts: 0,
        last_heartbeat: Instant::now(),
        last_poll: Instant::now(),
        stranded: false,
    });

    if !is_current(owner, intent_epoch) {
        return;
    }
    let result = {
        let session = active.as_mut().expect("launched session recorded");
        session.transport.connect_app(&session.app)
    };
    if result.is_ok() {
        active
            .as_mut()
            .expect("launched session recorded")
            .app_connected = true;
    }
    if discard_poisoned_session_if_stale(active, &result, owner, intent_epoch) {
        return;
    }
    if let Err(failure) = result {
        cleanup_then_fail(
            active,
            owner,
            failure,
            intent_epoch,
            current_state,
            event_tx,
        );
        return;
    }

    info!(
        content_type = media.content_type,
        "Chromecast: loading media"
    );
    if !is_current(owner, intent_epoch) {
        return;
    }
    let loaded = {
        let session = active.as_mut().expect("connected session recorded");
        session.transport.load(&session.app, &uri, media)
    };
    finish_load(active, owner, loaded, intent_epoch, current_state, event_tx);
}

/// How a load on an already running receiver app ended.
enum Reload {
    /// LOAD was sent; its result is handled exactly like a fresh launch's.
    Sent(CastResult<CastStatusSnapshot>),
    Superseded,
    /// The connection proved unusable and the session was dropped.
    Relaunch,
}

/// Replace the media on the session's running receiver app instead of
/// relaunching it: apply a moved slider, stop the current media (so no late
/// status for it can be taken as the new LOAD's reply), then LOAD on the same
/// app. A refused volume or stop is not fatal; an unusable connection falls
/// back to a relaunch.
fn reload_on_running_app<T>(
    active: &mut Option<WorkerSession<T>>,
    owner: CommandOwner,
    uri: &str,
    media: CastLoadMedia,
    volume: f64,
    applied_volume: &mut f64,
    intent_epoch: &AtomicU64,
) -> Reload
where
    T: CastTransport,
{
    let session = active.as_mut().expect("reusable session checked");
    session.owner = owner;
    session.state = PlayerState::Buffering;
    let result = sync_volume(&mut session.transport, volume, applied_volume);
    if let Some(outcome) = reuse_step_outcome(active, &result, owner, intent_epoch) {
        return outcome;
    }

    if let Some(media_session_id) = active.as_ref().and_then(|session| session.media_session_id) {
        let session = active.as_mut().expect("reusable session checked");
        let result = session.transport.stop(&session.app, media_session_id);
        if result.is_ok() {
            session.media_session_id = None;
        }
        if let Some(outcome) = reuse_step_outcome(active, &result, owner, intent_epoch) {
            return outcome;
        }
    }

    info!(
        content_type = media.content_type,
        "Chromecast: loading media on the running receiver app"
    );
    let loaded = {
        let session = active.as_mut().expect("reusable session checked");
        session.transport.load(&session.app, uri, media)
    };
    if is_current(owner, intent_epoch)
        && loaded
            .as_ref()
            .is_err_and(|failure| !failure.connection_usable)
    {
        active.take();
        return Reload::Relaunch;
    }
    Reload::Sent(loaded)
}

/// End a reuse attempt when it was superseded or its connection proved
/// unusable; a synchronized refusal lets the attempt continue.
fn reuse_step_outcome<T, U>(
    active: &mut Option<WorkerSession<T>>,
    result: &CastResult<U>,
    owner: CommandOwner,
    intent_epoch: &AtomicU64,
) -> Option<Reload> {
    if discard_poisoned_session_if_stale(active, result, owner, intent_epoch) {
        return Some(Reload::Superseded);
    }
    if result
        .as_ref()
        .is_err_and(|failure| !failure.connection_usable)
    {
        active.take();
        return Some(Reload::Relaunch);
    }
    None
}

/// Send the slider level only when it differs from the level last applied,
/// so a volume set on the receiver itself survives track changes.
fn sync_volume<T>(transport: &mut T, volume: f64, applied_volume: &mut f64) -> CastResult<()>
where
    T: CastTransport,
{
    if (volume - *applied_volume).abs() < f64::EPSILON {
        return Ok(());
    }
    transport.set_volume(volume)?;
    *applied_volume = volume;
    Ok(())
}

/// Record and apply the result of a LOAD sent on the session in `active`.
fn finish_load<T>(
    active: &mut Option<WorkerSession<T>>,
    owner: CommandOwner,
    loaded: CastResult<CastStatusSnapshot>,
    intent_epoch: &AtomicU64,
    current_state: &Mutex<CastPlayback>,
    event_tx: &async_channel::Sender<PlayerEvent>,
) where
    T: CastTransport,
{
    if let Ok(status) = loaded.as_ref() {
        if let Some(media_session_id) = status.media_session_id {
            active
                .as_mut()
                .expect("connected session recorded")
                .media_session_id = Some(media_session_id);
        }
    }
    if discard_poisoned_session_if_stale(active, &loaded, owner, intent_epoch) {
        return;
    }
    let loaded = match loaded {
        Ok(loaded) => loaded,
        Err(failure) => {
            cleanup_then_fail(
                active,
                owner,
                failure,
                intent_epoch,
                current_state,
                event_tx,
            );
            return;
        }
    };
    if loaded.media_session_id.is_none() {
        cleanup_then_fail(
            active,
            owner,
            CastFailure::synchronized("media session creation"),
            intent_epoch,
            current_state,
            event_tx,
        );
        return;
    }

    let initial_state = loaded.state.unwrap_or(PlayerState::Buffering);
    active.as_mut().expect("loaded session recorded").state = initial_state;

    match loaded.terminal {
        Some(TerminalReason::Finished) => {
            // Keep the receiver app for the next track.
            if let Some(session) = active.as_mut() {
                session.media_session_id = None;
            }
            if set_state_and_emit(
                owner,
                PlayerState::Stopped,
                intent_epoch,
                current_state,
                event_tx,
            ) {
                emit_if_current(
                    owner,
                    PlayerEvent::ended(owner.event_generation),
                    intent_epoch,
                    event_tx,
                );
            }
            return;
        }
        Some(TerminalReason::Stopped) => {
            if let Some(session) = active.as_mut() {
                session.media_session_id = None;
            }
            cleanup_then_fail(
                active,
                owner,
                CastFailure::synchronized("media startup"),
                intent_epoch,
                current_state,
                event_tx,
            );
            return;
        }
        Some(TerminalReason::Error) => {
            cleanup_then_fail(
                active,
                owner,
                CastFailure::synchronized("media startup"),
                intent_epoch,
                current_state,
                event_tx,
            );
            return;
        }
        None => {}
    }

    if initial_state != PlayerState::Buffering {
        let _ = set_state_and_emit(owner, initial_state, intent_epoch, current_state, event_tx);
    }
    if let Some(position_ms) = loaded.position_ms {
        publish_position(
            owner,
            position_ms,
            loaded.duration_ms,
            intent_epoch,
            current_state,
            event_tx,
        );
    }
}

fn finish_stage<T>(
    result: CastResult<T>,
    owner: CommandOwner,
    intent_epoch: &AtomicU64,
    current_state: &Mutex<CastPlayback>,
    event_tx: &async_channel::Sender<PlayerEvent>,
) -> bool {
    if !is_current(owner, intent_epoch) {
        return false;
    }
    match result {
        Ok(_) => true,
        Err(failure) => {
            fail_cast(owner, failure, intent_epoch, current_state, event_tx);
            false
        }
    }
}

fn cleanup_then_fail<T>(
    active: &mut Option<WorkerSession<T>>,
    owner: CommandOwner,
    failure: CastFailure,
    intent_epoch: &AtomicU64,
    current_state: &Mutex<CastPlayback>,
    event_tx: &async_channel::Sender<PlayerEvent>,
) where
    T: CastTransport,
{
    if failure.connection_usable {
        if let Some(session) = active.as_mut() {
            session.retired = true;
        }
        let _ = cleanup_session(active, owner, intent_epoch);
    } else {
        // A timeout, partial frame, TLS error, or malformed response can leave
        // unread bytes or a half-written request on the Cast stream. Never
        // issue cleanup on that desynchronized stream; strand the session so
        // a later Stop or shutdown reconnects and stops the receiver app.
        strand_session(active);
    }
    if is_current(owner, intent_epoch) {
        fail_cast(owner, failure, intent_epoch, current_state, event_tx);
    }
}

/// Stop using a session whose transport became unusable while keeping its
/// app and media session (see [`WorkerSession::stranded`]).
fn strand_session<T>(active: &mut Option<WorkerSession<T>>) {
    if let Some(session) = active.as_mut() {
        session.stranded = true;
        // The virtual connection to the app died with the transport.
        session.app_connected = false;
    }
}

/// Give a stranded session a fresh transport connected to its receiver app
/// so the normal cleanup can run on it. On failure the session stays
/// stranded.
fn reconnect_stranded<C>(
    connector: &mut C,
    active: &mut Option<WorkerSession<C::Transport>>,
) -> CastResult<()>
where
    C: CastConnector,
{
    let Some(session) = active.as_mut().filter(|session| session.stranded) else {
        return Ok(());
    };
    let mut transport = connector.connect()?;
    transport.connect_receiver()?;
    transport.connect_app(&session.app)?;
    session.transport = transport;
    session.app_connected = true;
    session.stranded = false;
    Ok(())
}

/// Return whether an in-flight operation was superseded, stranding a session
/// that the completed operation proved can no longer be used safely.
///
/// A newer intent may arrive while blocking Cast I/O is still within its
/// deadline. Reusing a stream that then reports a transport/protocol failure
/// would make the newer intent spend another full operation budget attempting
/// cleanup on a desynchronized connection.
fn discard_poisoned_session_if_stale<T, U>(
    active: &mut Option<WorkerSession<T>>,
    result: &CastResult<U>,
    owner: CommandOwner,
    intent_epoch: &AtomicU64,
) -> bool {
    if is_current(owner, intent_epoch) {
        return false;
    }
    if result
        .as_ref()
        .is_err_and(|failure| !failure.connection_usable)
    {
        strand_session(active);
    }
    true
}

fn handle_control<T>(
    active: &mut Option<WorkerSession<T>>,
    owner: CommandOwner,
    kind: CommandKind,
    applied_volume: &mut f64,
    intent_epoch: &AtomicU64,
    current_state: &Mutex<CastPlayback>,
    event_tx: &async_channel::Sender<PlayerEvent>,
) where
    T: CastTransport,
{
    if !is_current(owner, intent_epoch) {
        return;
    }
    let Some(session) = active.as_mut() else {
        return;
    };
    if session.owner.epoch != owner.epoch {
        return;
    }
    if session.retired || session.stranded {
        return;
    }
    let Some(media_session_id) = session.media_session_id else {
        return;
    };

    let (result, new_state) = match kind {
        CommandKind::Play => (
            session.transport.play(&session.app, media_session_id),
            Some(PlayerState::Playing),
        ),
        CommandKind::Pause => (
            session.transport.pause(&session.app, media_session_id),
            Some(PlayerState::Paused),
        ),
        CommandKind::Toggle => {
            if matches!(session.state, PlayerState::Playing | PlayerState::Buffering) {
                (
                    session.transport.pause(&session.app, media_session_id),
                    Some(PlayerState::Paused),
                )
            } else {
                (
                    session.transport.play(&session.app, media_session_id),
                    Some(PlayerState::Playing),
                )
            }
        }
        CommandKind::Seek(position_ms) => (
            session
                .transport
                .seek(&session.app, media_session_id, position_ms),
            None,
        ),
        CommandKind::Volume(level) => (session.transport.set_volume(level), None),
        _ => return,
    };

    if discard_poisoned_session_if_stale(active, &result, owner, intent_epoch) {
        return;
    }
    if let Err(failure) = result {
        cleanup_then_fail(
            active,
            owner,
            failure,
            intent_epoch,
            current_state,
            event_tx,
        );
        return;
    }

    if let CommandKind::Volume(level) = kind {
        *applied_volume = level;
    }
    if let Some(new_state) = new_state {
        if let Some(session) = active.as_mut() {
            session.state = new_state;
        }
        let _ = set_state_and_emit(owner, new_state, intent_epoch, current_state, event_tx);
    }
}

fn poll_active<T>(
    active: &mut Option<WorkerSession<T>>,
    force: bool,
    intent_epoch: &AtomicU64,
    current_state: &Mutex<CastPlayback>,
    event_tx: &async_channel::Sender<PlayerEvent>,
    timing: WorkerTiming,
) where
    T: CastTransport,
{
    let Some(session) = active.as_ref() else {
        return;
    };
    let owner = session.owner;
    if session.retired || session.stranded {
        return;
    }
    let Some(media_session_id) = session.media_session_id else {
        return;
    };
    if !is_current(owner, intent_epoch) {
        return;
    }

    let heartbeat_due = force || session.last_heartbeat.elapsed() >= timing.heartbeat;
    if heartbeat_due {
        let result = active
            .as_mut()
            .expect("active session checked")
            .transport
            .heartbeat();
        if discard_poisoned_session_if_stale(active, &result, owner, intent_epoch) {
            return;
        }
        if let Err(failure) = result {
            cleanup_then_fail(
                active,
                owner,
                failure,
                intent_epoch,
                current_state,
                event_tx,
            );
            return;
        }
        if let Some(session) = active.as_mut() {
            session.last_heartbeat = Instant::now();
        }
    }

    let Some(session) = active.as_ref() else {
        return;
    };
    if !force && session.last_poll.elapsed() < timing.poll {
        return;
    }
    if !is_current(owner, intent_epoch) {
        return;
    }
    let status = {
        let session = active.as_mut().expect("active session checked");
        session.transport.status(&session.app, media_session_id)
    };
    if discard_poisoned_session_if_stale(active, &status, owner, intent_epoch) {
        return;
    }
    let status = match status {
        Ok(status) => status,
        Err(failure) => {
            cleanup_then_fail(
                active,
                owner,
                failure,
                intent_epoch,
                current_state,
                event_tx,
            );
            return;
        }
    };
    if let Some(session) = active.as_mut() {
        session.last_poll = Instant::now();
        if let Some(media_session_id) = status.media_session_id {
            session.media_session_id = Some(media_session_id);
        }
    }

    match status.terminal {
        Some(TerminalReason::Finished) => {
            // Keep the receiver app for the next track; Stop (at the end of
            // the queue) or an output switch stops it.
            if let Some(session) = active.as_mut() {
                session.media_session_id = None;
            }
            if set_state_and_emit(
                owner,
                PlayerState::Stopped,
                intent_epoch,
                current_state,
                event_tx,
            ) {
                emit_if_current(
                    owner,
                    PlayerEvent::ended(owner.event_generation),
                    intent_epoch,
                    event_tx,
                );
            }
            return;
        }
        Some(TerminalReason::Stopped) => {
            if let Some(session) = active.as_mut() {
                session.media_session_id = None;
            }
            if let CleanupOutcome::Failed(failure) = cleanup_session(active, owner, intent_epoch) {
                error!(operation = failure.operation, "Chromecast cleanup failed");
            }
            let _ = set_state_and_emit(
                owner,
                PlayerState::Stopped,
                intent_epoch,
                current_state,
                event_tx,
            );
            return;
        }
        Some(TerminalReason::Error) => {
            cleanup_then_fail(
                active,
                owner,
                CastFailure::synchronized("remote playback"),
                intent_epoch,
                current_state,
                event_tx,
            );
            return;
        }
        None => {}
    }

    if let Some(position_ms) = status.position_ms {
        publish_position(
            owner,
            position_ms,
            status.duration_ms,
            intent_epoch,
            current_state,
            event_tx,
        );
    }
    if let Some(state) = status.state {
        let changed = active
            .as_ref()
            .is_some_and(|session| session.state != state);
        if changed {
            if let Some(session) = active.as_mut() {
                session.state = state;
            }
            let _ = set_state_and_emit(owner, state, intent_epoch, current_state, event_tx);
        }
    }
}

fn cleanup_session<T>(
    active: &mut Option<WorkerSession<T>>,
    owner: CommandOwner,
    intent_epoch: &AtomicU64,
) -> CleanupOutcome
where
    T: CastTransport,
{
    if !is_current(owner, intent_epoch) {
        return CleanupOutcome::Stale;
    }
    let Some(mut session) = active.take() else {
        return CleanupOutcome::Completed;
    };
    if session.stranded {
        // Its transport is unusable. Stop and shutdown reconnect it first;
        // a load replaces it anyway.
        return CleanupOutcome::Completed;
    }
    session.retired = true;
    let mut first_failure = None;

    if !is_current(owner, intent_epoch) {
        *active = Some(session);
        return CleanupOutcome::Stale;
    }
    if let Some(media_session_id) = session.media_session_id {
        match session.transport.stop(&session.app, media_session_id) {
            Ok(()) => session.media_session_id = None,
            Err(failure) if failure.connection_usable => first_failure = Some(failure),
            Err(failure) => return CleanupOutcome::Failed(failure),
        }
        if !is_current(owner, intent_epoch) {
            *active = Some(session);
            return CleanupOutcome::Stale;
        }
    }

    if session.app_connected {
        match session.transport.disconnect_app(&session.app) {
            Ok(()) => session.app_connected = false,
            Err(failure) if failure.connection_usable => {
                first_failure.get_or_insert(failure);
            }
            Err(failure) => return CleanupOutcome::Failed(failure),
        }
        if !is_current(owner, intent_epoch) {
            *active = Some(session);
            return CleanupOutcome::Stale;
        }
    }

    let app_stop = session.transport.stop_app(&session.app);
    if let Err(failure) = app_stop {
        first_failure.get_or_insert(failure);
        if failure.connection_usable {
            session.last_cleanup_attempt = Some(Instant::now());
            session.cleanup_attempts = session.cleanup_attempts.saturating_add(1);
            if session.cleanup_attempts < MAX_CLEANUP_ATTEMPTS {
                *active = Some(session);
            } else {
                error!(
                    attempts = MAX_CLEANUP_ATTEMPTS,
                    "Abandoning unreachable Chromecast receiver application"
                );
            }
        }
    }
    if !is_current(owner, intent_epoch) {
        return CleanupOutcome::Stale;
    }

    match first_failure {
        Some(failure) => CleanupOutcome::Failed(failure),
        None => CleanupOutcome::Completed,
    }
}

fn retry_retired_cleanup<T>(
    active: &mut Option<WorkerSession<T>>,
    intent_epoch: &AtomicU64,
    timing: WorkerTiming,
) where
    T: CastTransport,
{
    let Some(session) = active.as_ref() else {
        return;
    };
    if !session.retired {
        return;
    }
    if session
        .last_cleanup_attempt
        .is_some_and(|last_attempt| last_attempt.elapsed() < timing.cleanup_retry)
    {
        return;
    }
    let owner = CommandOwner {
        epoch: intent_epoch.load(Ordering::SeqCst),
        event_generation: session.owner.event_generation,
    };
    let _ = cleanup_session(active, owner, intent_epoch);
}

fn cleanup_unconditionally<T>(active: &mut Option<WorkerSession<T>>)
where
    T: CastTransport,
{
    if let Some(mut session) = active.take().filter(|session| !session.stranded) {
        if let Some(media_session_id) = session.media_session_id {
            if session
                .transport
                .stop(&session.app, media_session_id)
                .is_err_and(|failure| !failure.connection_usable)
            {
                return;
            }
        }
        if session.app_connected
            && session
                .transport
                .disconnect_app(&session.app)
                .is_err_and(|failure| !failure.connection_usable)
        {
            return;
        }
        let _ = session.transport.stop_app(&session.app);
    }
}

fn fail_cast(
    owner: CommandOwner,
    failure: CastFailure,
    intent_epoch: &AtomicU64,
    current_state: &Mutex<CastPlayback>,
    event_tx: &async_channel::Sender<PlayerEvent>,
) {
    fail_message(
        owner,
        cast_failure_message(failure),
        intent_epoch,
        current_state,
        event_tx,
    );
}

fn cast_failure_message(failure: CastFailure) -> String {
    format!("Chromecast {} failed", failure.operation)
}

fn fail_message(
    owner: CommandOwner,
    message: String,
    intent_epoch: &AtomicU64,
    current_state: &Mutex<CastPlayback>,
    event_tx: &async_channel::Sender<PlayerEvent>,
) {
    if !is_current(owner, intent_epoch) {
        return;
    }
    error!(operation = %message, "Chromecast operation failed");
    if set_state_and_emit(
        owner,
        PlayerState::Stopped,
        intent_epoch,
        current_state,
        event_tx,
    ) {
        emit_if_current(
            owner,
            PlayerEvent::error(owner.event_generation, message),
            intent_epoch,
            event_tx,
        );
    }
}

fn set_state_and_emit(
    owner: CommandOwner,
    state: PlayerState,
    intent_epoch: &AtomicU64,
    current_state: &Mutex<CastPlayback>,
    event_tx: &async_channel::Sender<PlayerEvent>,
) -> bool {
    if !is_current(owner, intent_epoch) {
        return false;
    }
    {
        let mut current = current_state.lock().unwrap_or_else(|p| p.into_inner());
        if !is_current(owner, intent_epoch) {
            return false;
        }
        current.state = state;
        if matches!(state, PlayerState::Stopped | PlayerState::Buffering) {
            current.position_ms = None;
        }
        if !is_current(owner, intent_epoch) {
            *current = CastPlayback::stopped();
            return false;
        }
    }
    emit_if_current(
        owner,
        PlayerEvent::state(owner.event_generation, state),
        intent_epoch,
        event_tx,
    );
    true
}

/// Cache the polled position for `position_ms()` and report it to the UI.
fn publish_position(
    owner: CommandOwner,
    position_ms: u64,
    duration_ms: u64,
    intent_epoch: &AtomicU64,
    current_state: &Mutex<CastPlayback>,
    event_tx: &async_channel::Sender<PlayerEvent>,
) {
    {
        let mut current = current_state.lock().unwrap_or_else(|p| p.into_inner());
        if !is_current(owner, intent_epoch) {
            return;
        }
        current.position_ms = Some(position_ms);
    }
    emit_if_current(
        owner,
        PlayerEvent::position(owner.event_generation, position_ms, duration_ms),
        intent_epoch,
        event_tx,
    );
}

fn emit_if_current(
    owner: CommandOwner,
    event: PlayerEvent,
    intent_epoch: &AtomicU64,
    event_tx: &async_channel::Sender<PlayerEvent>,
) {
    if is_current(owner, intent_epoch) {
        let _ = event_tx.try_send(event);
    }
}

fn is_current(owner: CommandOwner, intent_epoch: &AtomicU64) -> bool {
    intent_epoch.load(Ordering::SeqCst) == owner.epoch
}

/// How a track URI must be handed to a Cast device.
///
/// Deliberately not `Debug`: `Proxied` holds a credential-bearing URL, and the
/// entire purpose of this type is that the URL never gets printed or sent to a
/// receiver.
#[derive(Clone, PartialEq, Eq)]
enum CastMedia {
    /// A local file. The receiver cannot read `file://`, so serve it over the
    /// LAN HTTP server.
    LocalFile(std::path::PathBuf),
    /// A URI that claims to be a local file but is not a usable path. It must
    /// be rejected, never forwarded — a malformed `file://` URI is not something
    /// to hand a receiver.
    InvalidLocalUri,
    /// A remote stream carrying a credential. Tributary fetches it and hands
    /// the receiver an opaque ticket instead.
    Proxied(Box<url::Url>),
    /// Anything else — internet radio, plain unauthenticated HTTP. There is no
    /// secret to protect, and relaying a live radio stream through this process
    /// would buy nothing.
    Direct(String),
}

/// Decide how a URI reaches the receiver.
///
/// This is the security boundary. A Subsonic, Jellyfin, or Plex stream URL
/// carries the user's token in its query string — and under Subsonic's
/// plaintext auth mode it carries `p=enc:<hex>`, the user's actual *password*,
/// which unlike a token cannot be revoked. Passing such a URL to a Cast device
/// publishes that credential to hardware Tributary does not control, over a LAN
/// it does not control, where it also lands in the device's media session.
fn classify_cast_uri(uri: &str) -> CastMedia {
    // The *declared* scheme is decided before parsing, because parsing can
    // fail. A malformed `file://` URI must still be rejected as a bad local
    // path — falling through to "pass it to the device" would forward a URI we
    // could not even parse.
    //
    // Compared case-insensitively: URL schemes are case-insensitive, and while
    // `Url::parse` normalizes them, this check runs *before* parsing and has to
    // catch `FILE://[bad` too.
    let declares_local_file = uri
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"));

    let Ok(parsed) = url::Url::parse(uri) else {
        return if declares_local_file {
            CastMedia::InvalidLocalUri
        } else {
            // Nothing we can read a credential out of; pass it through as before.
            CastMedia::Direct(uri.to_string())
        };
    };

    if declares_local_file || parsed.scheme() == "file" {
        return match parsed.to_file_path() {
            Ok(path) => CastMedia::LocalFile(path),
            Err(()) => CastMedia::InvalidLocalUri,
        };
    }

    if matches!(parsed.scheme(), "http" | "https")
        && crate::http_security::url_carries_credentials(&parsed)
    {
        return CastMedia::Proxied(Box::new(parsed));
    }

    CastMedia::Direct(uri.to_string())
}

impl ChromecastOutput {
    pub fn new(
        display_name: &str,
        address: SocketAddr,
        event_tx: async_channel::Sender<PlayerEvent>,
        initial_volume: f64,
    ) -> Self {
        info!(%address, name = %display_name, "Chromecast output configured");
        let current_state = Arc::new(Mutex::new(CastPlayback::stopped()));
        let intent_epoch = Arc::new(AtomicU64::new(0));
        let initial_volume = initial_volume.clamp(0.0, 1.0);
        let worker_tx = spawn_cast_worker(
            RustCastConnector {
                address,
                timeouts: CastIoTimeouts::production(),
            },
            Arc::clone(&intent_epoch),
            Arc::clone(&current_state),
            event_tx.clone(),
            WorkerTiming::production(),
            initial_volume,
        );

        Self {
            display_name: display_name.to_string(),
            device_address: address,
            event_tx,
            event_generation: AtomicU64::new(0),
            volume: initial_volume,
            current_state,
            cast_server: Arc::new(Mutex::new(None)),
            http_port: None,
            rt_handle: tokio::runtime::Handle::try_current().ok(),
            intent_epoch,
            worker_tx,
        }
    }

    #[must_use]
    pub fn with_runtime(mut self, handle: tokio::runtime::Handle) -> Self {
        self.rt_handle = Some(handle);
        self
    }

    /// Prefer `port` for the LAN media server that receivers fetch local
    /// files and proxied streams from. `None` keeps an OS-assigned port.
    #[must_use]
    pub const fn with_http_port(mut self, port: Option<std::num::NonZeroU16>) -> Self {
        self.http_port = port;
        self
    }

    fn event_generation(&self) -> PlayerEventGeneration {
        PlayerEventGeneration::from_raw(self.event_generation.load(Ordering::SeqCst))
    }

    fn next_owner(&self) -> CommandOwner {
        let owner = CommandOwner {
            epoch: self.intent_epoch.fetch_add(1, Ordering::SeqCst) + 1,
            event_generation: self.event_generation(),
        };
        // The previous media's position must not answer for the new intent
        // (Previous would restart the wrong track). Cleared after the epoch
        // advance so the worker cannot re-publish the retired position.
        if let Ok(mut current) = self.current_state.lock() {
            current.position_ms = None;
        }
        owner
    }

    fn current_owner(&self) -> CommandOwner {
        CommandOwner {
            epoch: self.intent_epoch.load(Ordering::SeqCst),
            event_generation: self.event_generation(),
        }
    }

    fn enqueue(&self, owner: CommandOwner, kind: CommandKind) -> WorkerEnqueueOutcome {
        // Named before the command is moved into the ingress, so a saturation
        // refusal can describe the discarded control without allocating on
        // the admitted hot path.
        let control = saturation_control(&kind);
        match self.worker_tx.enqueue(WorkerCommand { owner, kind }) {
            WorkerEnqueueOutcome::Enqueued => WorkerEnqueueOutcome::Enqueued,
            WorkerEnqueueOutcome::Superseded => WorkerEnqueueOutcome::Superseded,
            WorkerEnqueueOutcome::Saturated => {
                // Log the refusal truthfully, but keep it off the
                // `PlayerEvent::Error` channel: the UI treats that event as a
                // terminal playback failure — it retires external playback,
                // stops resolved loads, and resets the play controls — so an
                // overload report there would tear down stable playback
                // precisely when the receiver is merely slow. Truthfulness is
                // preserved where it matters: the reserved final-intent slots
                // keep the newest seek and volume admissible under floods, and
                // a residual refusal is refused rather than published — the
                // cached volume keeps describing what the device holds.
                error!(
                    operation = "worker ingress",
                    control,
                    "Chromecast worker command ingress is saturated; {control} was dropped and did not reach the device"
                );
                WorkerEnqueueOutcome::Saturated
            }
            WorkerEnqueueOutcome::Disconnected => {
                if is_current(owner, &self.intent_epoch) {
                    let _ = set_state_and_emit(
                        owner,
                        PlayerState::Stopped,
                        &self.intent_epoch,
                        &self.current_state,
                        &self.event_tx,
                    );
                    emit_if_current(
                        owner,
                        PlayerEvent::error(owner.event_generation, "Chromecast worker unavailable"),
                        &self.intent_epoch,
                        &self.event_tx,
                    );
                }
                WorkerEnqueueOutcome::Disconnected
            }
        }
    }

    /// Resolve a track URI into something it is safe to hand to a Cast device.
    ///
    /// Three cases:
    ///
    /// - `file://` — the receiver cannot read local files, so serve it over the
    ///   LAN HTTP server.
    /// - A credential-bearing `http(s)://` URL — a Subsonic, Jellyfin, or Plex
    ///   stream URL carries the user's token in its query string, and with
    ///   Subsonic's plaintext mode it carries the user's *password*. Handing
    ///   that to the device would publish the credential to hardware we do not
    ///   control. Proxy it instead, so the device only ever sees an opaque
    ///   ticket.
    /// - Anything else (internet radio, plain unauthenticated HTTP) — pass
    ///   through untouched. There is no secret to protect, and relaying a live
    ///   radio stream through this process would buy nothing.
    fn resolve_uri(&self, uri: &str) -> CastResult<String> {
        // Any new load retires every route owned by the previous load, whatever
        // the new track turns out to be. Revoking only inside a registration
        // method would leave credential or retained-file authority alive when
        // playback moves to another media kind.
        self.revoke_proxy_tickets();

        match classify_cast_uri(uri) {
            CastMedia::LocalFile(path) => self.resolve_local_file(&path),
            CastMedia::InvalidLocalUri => Err(CastFailure::new("local media URI validation")),
            CastMedia::Proxied(url) => {
                let server = self.ensure_cast_server()?;
                let server = server
                    .as_ref()
                    .ok_or_else(|| CastFailure::new("media proxy startup"))?;
                Ok(server.register_upstream(&url))
            }
            CastMedia::Direct(uri) => Ok(uri),
        }
    }

    /// Put a typed authenticated request behind the LAN proxy unconditionally.
    /// No endpoint string from this path is ever eligible for a direct Cast
    /// device load.
    fn resolve_request(&self, request: ResolvedHttpRequest) -> CastResult<String> {
        self.revoke_proxy_tickets();
        if !request.is_active() {
            return Err(CastFailure::new("media source availability"));
        }
        let server = self.ensure_cast_server()?;
        let server = server
            .as_ref()
            .ok_or_else(|| CastFailure::new("media proxy startup"))?;
        server
            .register_resolved(request)
            .ok_or_else(|| CastFailure::new("media source availability"))
    }

    fn resolve_local_authority(&self, media: ResolvedLocalMedia) -> CastResult<String> {
        self.revoke_proxy_tickets();
        let server = self.ensure_cast_server()?;
        let server = server
            .as_ref()
            .ok_or_else(|| CastFailure::new("local media server startup"))?;
        Ok(server.register_local(media))
    }

    fn resolve_local_file(&self, file_path: &std::path::Path) -> CastResult<String> {
        let file_path = file_path.to_path_buf();
        // A regular file, not merely something that exists: `file://` parses to
        // the filesystem root, and serving a directory to a receiver is never
        // what the user meant.
        if !file_path.is_file() {
            return Err(CastFailure::new("local media lookup"));
        }
        let file_path = file_path
            .canonicalize()
            .map_err(|error| opaque_cast_failure("local media canonicalization", error))?;

        let server = self.ensure_cast_server()?;
        let server = server
            .as_ref()
            .ok_or_else(|| CastFailure::new("local media server startup"))?;
        Ok(server.register_file(&file_path))
    }

    /// Revoke every route the current output load is holding.
    ///
    /// Best-effort: a poisoned lock or an unstarted server means there is
    /// nothing to revoke.
    fn revoke_proxy_tickets(&self) {
        if let Ok(guard) = self.cast_server.lock() {
            if let Some(server) = guard.as_ref() {
                server.revoke_playback_routes();
            }
        }
    }

    /// Start the LAN media server if it is not already running.
    fn ensure_cast_server(&self) -> CastResult<std::sync::MutexGuard<'_, Option<CastHttpServer>>> {
        let mut server_guard = self
            .cast_server
            .lock()
            .map_err(|error| opaque_cast_failure("media server state", error))?;

        if server_guard.is_none() {
            let runtime = self
                .rt_handle
                .as_ref()
                .ok_or_else(|| CastFailure::new("media server startup"))?;
            let server = runtime
                .block_on(CastHttpServer::start_for_target(
                    self.device_address,
                    self.http_port,
                ))
                .map_err(|error| opaque_cast_failure("media server startup", error))?;
            info!(
                bind = %server.addr(),
                target = %self.device_address,
                "Cast HTTP server started"
            );
            *server_guard = Some(server);
        }

        Ok(server_guard)
    }
}

impl AudioOutput for ChromecastOutput {
    fn name(&self) -> &str {
        &self.display_name
    }

    fn output_type(&self) -> OutputType {
        OutputType::Chromecast
    }

    fn supports_volume(&self) -> bool {
        true
    }

    fn load_uri(&self, uri: &str) -> bool {
        let owner = self.next_owner();
        let kind = match self.resolve_uri(uri) {
            Ok(uri) => CommandKind::Load {
                media: CastLoadMedia::from_uri(&uri),
                uri,
                volume: self.volume,
            },
            Err(failure) => CommandKind::RejectLoad { failure },
        };
        let _ = self.enqueue(owner, kind);
        true
    }

    fn load_resolved(&self, request: ResolvedHttpRequest) -> bool {
        let owner = self.next_owner();
        // The validated representation from media resolution is the authority
        // for what this request returns; the ticket URL is never sniffed for a
        // content type here.
        let media = CastLoadMedia::from_representation(request.representation());
        let kind = match self.resolve_request(request) {
            Ok(uri) => CommandKind::Load {
                media,
                uri,
                volume: self.volume,
            },
            Err(failure) => CommandKind::RejectLoad { failure },
        };
        let _ = self.enqueue(owner, kind);
        true
    }

    fn load_local(&self, media: ResolvedLocalMedia) -> bool {
        let owner = self.next_owner();
        let kind = match self.resolve_local_authority(media) {
            Ok(uri) => CommandKind::Load {
                media: CastLoadMedia::from_uri(&uri),
                uri,
                volume: self.volume,
            },
            Err(failure) => CommandKind::RejectLoad { failure },
        };
        let _ = self.enqueue(owner, kind);
        true
    }

    fn set_event_generation(&self, generation: PlayerEventGeneration) {
        self.event_generation
            .store(generation.as_raw(), Ordering::SeqCst);
    }

    fn play(&self) {
        let _ = self.enqueue(self.current_owner(), CommandKind::Play);
    }

    fn pause(&self) {
        let _ = self.enqueue(self.current_owner(), CommandKind::Pause);
    }

    fn stop(&self) {
        // Kill credential and retained-file routes as soon as playback is
        // meant to end. They are not revoked on pause or seek: a Cast device
        // re-fetches with a `Range` header when it seeks, so the current route
        // has to outlive those controls.
        self.revoke_proxy_tickets();
        let _ = self.enqueue(self.next_owner(), CommandKind::Stop);
    }

    fn toggle_play_pause(&self) {
        let _ = self.enqueue(self.current_owner(), CommandKind::Toggle);
    }

    fn seek_to(&self, position_ms: u64) {
        let _ = self.enqueue(self.current_owner(), CommandKind::Seek(position_ms));
    }

    fn set_volume(&mut self, level: f64) {
        let clamped = level.clamp(0.0, 1.0);
        // The cached value is published only when the ingress actually
        // retained the command: a refused level must never be reported by
        // `volume()` as if the receiver accepted it. The reserved final-intent
        // slots keep volume changes admissible even while a flood of pause or
        // play commands saturates the ordinary admission line, so refusals
        // are rare and flood-bound; a residual refusal leaves the cache
        // describing the level the device actually holds.
        if matches!(
            self.enqueue(self.current_owner(), CommandKind::Volume(clamped)),
            WorkerEnqueueOutcome::Enqueued
        ) {
            self.volume = clamped;
        }
    }

    fn volume(&self) -> f64 {
        self.volume
    }

    fn state(&self) -> PlayerState {
        self.current_state
            .lock()
            .map(|current| current.state)
            .unwrap_or(PlayerState::Stopped)
    }

    fn position_ms(&self) -> Option<u64> {
        self.current_state
            .lock()
            .map(|current| current.position_ms)
            .unwrap_or(None)
    }
}

impl Drop for ChromecastOutput {
    fn drop(&mut self) {
        let owner = self.next_owner();
        let _ = self.worker_tx.enqueue(WorkerCommand {
            owner,
            kind: CommandKind::Shutdown,
        });
    }
}

fn is_live_uri(uri: &str) -> bool {
    uri.contains("/radio/")
        || uri_path_extension(uri).is_some_and(|extension| {
            extension.eq_ignore_ascii_case("m3u8") || extension.eq_ignore_ascii_case("pls")
        })
}

fn uri_path_extension(uri: &str) -> Option<&str> {
    let path = uri.split('?').next().unwrap_or(uri);
    std::path::Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
}

fn guess_content_type(uri: &str) -> &'static str {
    let extension = uri_path_extension(uri).unwrap_or("");
    if extension.eq_ignore_ascii_case("mp3") {
        "audio/mpeg"
    } else if extension.eq_ignore_ascii_case("flac") {
        "audio/flac"
    } else if extension.eq_ignore_ascii_case("ogg") || extension.eq_ignore_ascii_case("oga") {
        "audio/ogg"
    } else if extension.eq_ignore_ascii_case("opus") {
        "audio/opus"
    } else if extension.eq_ignore_ascii_case("wav") {
        "audio/wav"
    } else if extension.eq_ignore_ascii_case("aac") || extension.eq_ignore_ascii_case("m4a") {
        "audio/mp4"
    } else if extension.eq_ignore_ascii_case("aiff") || extension.eq_ignore_ascii_case("aif") {
        "audio/aiff"
    } else if extension.eq_ignore_ascii_case("m3u8") {
        "application/x-mpegURL"
    } else if extension.eq_ignore_ascii_case("pls") {
        "audio/x-scpls"
    } else {
        "audio/mpeg"
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use rust_cast::message_manager::{CastMessage, CastMessagePayload, MessageManager};

    use crate::architecture::media::MediaContainer;

    use super::*;

    const TEST_CAST_NAMESPACE: &str = "urn:x-cast:tributary.test";

    /// Bound for a wait that must succeed. It elapses only when the test is
    /// already failing, so it is generous: a loaded machine must not turn a
    /// slow worker thread into a false failure.
    const EXPECTED_WITHIN: Duration = Duration::from_secs(30);

    /// Default descriptor for worker tests that do not assert media metadata:
    /// a plain buffered MP3-shaped URL load.
    fn test_load_media() -> CastLoadMedia {
        CastLoadMedia::from_uri("https://music.test/a.mp3")
    }

    struct ObservedCastIo {
        input: std::io::Cursor<Vec<u8>>,
        max_read: usize,
        forbid_read_at: Option<usize>,
        forbidden_read: Arc<AtomicBool>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl ObservedCastIo {
        fn reader(input: Vec<u8>, max_read: usize) -> Self {
            Self {
                input: std::io::Cursor::new(input),
                max_read: max_read.max(1),
                forbid_read_at: None,
                forbidden_read: Arc::new(AtomicBool::new(false)),
                written: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn oversized_peer(
            input: Vec<u8>,
            forbidden_read: Arc<AtomicBool>,
            written: Arc<Mutex<Vec<u8>>>,
        ) -> Self {
            Self {
                input: std::io::Cursor::new(input),
                max_read: usize::MAX,
                forbid_read_at: Some(4),
                forbidden_read,
                written,
            }
        }

        fn writer(written: Arc<Mutex<Vec<u8>>>) -> Self {
            Self {
                input: std::io::Cursor::new(Vec::new()),
                max_read: usize::MAX,
                forbid_read_at: None,
                forbidden_read: Arc::new(AtomicBool::new(false)),
                written,
            }
        }
    }

    impl Read for ObservedCastIo {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let position = usize::try_from(self.input.position()).unwrap_or(usize::MAX);
            if self
                .forbid_read_at
                .is_some_and(|forbidden| position >= forbidden)
            {
                self.forbidden_read.store(true, Ordering::SeqCst);
                return Err(io::Error::other(
                    "test peer payload was read after a rejected Cast header",
                ));
            }

            let before_forbidden = self
                .forbid_read_at
                .map_or(usize::MAX, |forbidden| forbidden.saturating_sub(position));
            let allowed = output.len().min(self.max_read).min(before_forbidden);
            self.input.read(&mut output[..allowed])
        }
    }

    impl Write for ObservedCastIo {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.written
                .lock()
                .expect("test Cast write lock")
                .extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn encode_cast_frame(payload: CastMessagePayload) -> Vec<u8> {
        encode_namespaced_frame(TEST_CAST_NAMESPACE, payload)
    }

    fn encode_namespaced_frame(namespace: &str, payload: CastMessagePayload) -> Vec<u8> {
        let written = Arc::new(Mutex::new(Vec::new()));
        let stream = BoundedCastStream::new(ObservedCastIo::writer(Arc::clone(&written)));
        MessageManager::new(stream)
            .send(CastMessage {
                namespace: namespace.to_string(),
                source: CAST_RECEIVER_ID.to_string(),
                destination: CAST_SENDER_ID.to_string(),
                payload,
            })
            .expect("encode test Cast frame through the real message manager");

        let frame = written.lock().expect("test Cast write lock").clone();
        assert!(frame.len() >= 4);
        assert_eq!(
            usize::try_from(u32::from_be_bytes(frame[..4].try_into().unwrap())).unwrap(),
            frame.len() - 4
        );
        frame
    }

    fn binary_frame_with_serialized_length(target: usize) -> (Vec<u8>, usize) {
        let mut payload_len = target;
        for _ in 0..8 {
            let frame = encode_cast_frame(CastMessagePayload::Binary(vec![0x5a; payload_len]));
            let serialized_len = frame.len() - 4;
            match serialized_len.cmp(&target) {
                std::cmp::Ordering::Equal => return (frame, payload_len),
                std::cmp::Ordering::Greater => {
                    payload_len = payload_len
                        .checked_sub(serialized_len - target)
                        .expect("test Cast envelope must fit below the frame limit");
                }
                std::cmp::Ordering::Less => payload_len += target - serialized_len,
            }
        }
        panic!("could not construct an exact-boundary Cast frame");
    }

    #[test]
    fn oversized_peer_frame_is_rejected_before_payload_read_or_allocation() {
        let forbidden_read = Arc::new(AtomicBool::new(false));
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut input = (MAX_CAST_FRAME_BYTES + 1).to_be_bytes().to_vec();
        input.push(0x5a);
        let stream = BoundedCastStream::new(ObservedCastIo::oversized_peer(
            input,
            Arc::clone(&forbidden_read),
            written,
        ));

        let error = MessageManager::new(stream)
            .receive()
            .expect_err("oversized Cast header must fail before rust_cast allocates");

        assert!(matches!(
            error,
            rust_cast::errors::Error::Io(error) if error.kind() == io::ErrorKind::InvalidData
        ));
        assert!(!forbidden_read.load(Ordering::SeqCst));
    }

    #[test]
    fn exact_maximum_cast_frame_is_accepted_by_the_real_message_manager() {
        let target = usize::try_from(MAX_CAST_FRAME_BYTES).unwrap();
        let (frame, payload_len) = binary_frame_with_serialized_length(target);
        let stream = BoundedCastStream::new(ObservedCastIo::reader(frame, 8192));

        let message = MessageManager::new(stream)
            .receive()
            .expect("the exact Cast frame limit remains usable");

        assert!(matches!(
            message.payload,
            CastMessagePayload::Binary(payload) if payload.len() == payload_len
        ));
    }

    #[test]
    fn truncated_cast_headers_and_payloads_fail_closed() {
        let header_stream = BoundedCastStream::new(ObservedCastIo::reader(vec![0, 0, 0], 1));
        let header_error = MessageManager::new(header_stream)
            .receive()
            .expect_err("partial Cast frame header must fail");
        assert!(matches!(
            header_error,
            rust_cast::errors::Error::Io(error)
                if error.kind() == io::ErrorKind::UnexpectedEof
        ));

        let mut payload_frame = encode_cast_frame(CastMessagePayload::String("truncated".into()));
        payload_frame.pop();
        let payload_stream = BoundedCastStream::new(ObservedCastIo::reader(payload_frame, 2));
        let payload_error = MessageManager::new(payload_stream)
            .receive()
            .expect_err("partial Cast frame payload must fail");
        assert!(matches!(
            payload_error,
            rust_cast::errors::Error::Io(error)
                if error.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn draining_answers_receiver_pings_and_empties_the_buffer_without_reading() {
        let text = |payload: &str| CastMessagePayload::String(payload.to_string());
        let input = [
            encode_namespaced_frame(
                "urn:x-cast:com.google.cast.tp.heartbeat",
                text(r#"{"type":"PING"}"#),
            ),
            encode_cast_frame(text("broadcast")),
            encode_cast_frame(text("reply")),
            encode_cast_frame(text("later")),
        ]
        .concat();
        let written = Arc::new(Mutex::new(Vec::new()));
        let io = ObservedCastIo {
            input: std::io::Cursor::new(input),
            max_read: usize::MAX,
            forbid_read_at: None,
            forbidden_read: Arc::new(AtomicBool::new(false)),
            written: Arc::clone(&written),
        };
        let stream = BoundedCastStream::new(io);
        let buffered_only = stream.buffered_only();
        let manager = Rc::new(MessageManager::new(stream));
        let heartbeat = rust_cast::channels::heartbeat::HeartbeatChannel::new(
            CAST_SENDER_ID,
            CAST_RECEIVER_ID,
            Rc::clone(&manager),
        );

        // Waiting for "reply" buffers the PING and the broadcast.
        manager
            .receive_find_map(|message| Ok((message.payload == text("reply")).then_some(())))
            .expect("reply frame");
        drain_unread_frames(&manager, &heartbeat, &buffered_only).expect("drain");

        let written = written.lock().expect("test Cast write lock").clone();
        assert!(
            String::from_utf8_lossy(&written).contains("PONG"),
            "the receiver PING is answered"
        );
        assert_eq!(
            manager.receive().expect("next frame").payload,
            text("later"),
            "the buffer is empty and the unread frame is still on the stream"
        );
    }

    #[test]
    fn consecutive_cast_frames_reset_framing_and_preserve_writes() {
        let first = encode_cast_frame(CastMessagePayload::String("first".into()));
        let second = encode_cast_frame(CastMessagePayload::String("second".into()));
        let mut input = first;
        input.extend_from_slice(&second);
        let stream = BoundedCastStream::new(ObservedCastIo::reader(input, 1));
        let manager = MessageManager::new(stream);

        assert!(matches!(
            manager.receive().expect("receive first Cast frame").payload,
            CastMessagePayload::String(payload) if payload == "first"
        ));
        assert!(matches!(
            manager.receive().expect("receive second Cast frame").payload,
            CastMessagePayload::String(payload) if payload == "second"
        ));
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Point {
        Connect,
        ReceiverConnect,
        Volume,
        Launch,
        AppConnect,
        AppDisconnect,
        AppStop,
        Load,
        Play,
        Pause,
        Seek,
        Stop,
        Heartbeat,
        Status,
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Action {
        Point(Point),
        Seek(u64),
        Stop(i32),
        Volume(f64),
    }

    struct Gate {
        point: Point,
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    struct FakeShared {
        actions: Mutex<Vec<Action>>,
        gate: Mutex<Option<Gate>>,
        fail_at: Mutex<Option<Point>>,
        poison_at: Mutex<Option<Point>>,
        fail_once_at: Mutex<Option<Point>>,
        notification: Mutex<Option<(Point, mpsc::Sender<()>)>>,
        load_statuses: Mutex<VecDeque<CastStatusSnapshot>>,
        statuses: Mutex<VecDeque<CastStatusSnapshot>>,
        loads: Mutex<Vec<OutboundLoad>>,
    }

    /// What the transport was actually asked to send in a LOAD request.
    #[derive(Clone, PartialEq, Eq)]
    struct OutboundLoad {
        uri: String,
        media: CastLoadMedia,
    }

    impl FakeShared {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                actions: Mutex::new(Vec::new()),
                gate: Mutex::new(None),
                fail_at: Mutex::new(None),
                poison_at: Mutex::new(None),
                fail_once_at: Mutex::new(None),
                notification: Mutex::new(None),
                load_statuses: Mutex::new(VecDeque::new()),
                statuses: Mutex::new(VecDeque::new()),
                loads: Mutex::new(Vec::new()),
            })
        }

        fn loads(&self) -> Vec<OutboundLoad> {
            self.loads.lock().expect("loads lock").clone()
        }

        fn install_gate(self: &Arc<Self>, point: Point) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            *self.gate.lock().expect("gate lock") = Some(Gate {
                point,
                entered: entered_tx,
                release: release_rx,
            });
            (entered_rx, release_tx)
        }

        fn record(&self, point: Point, action: Action) -> CastResult<()> {
            self.actions.lock().expect("actions lock").push(action);
            if let Some((notify_point, sender)) = self
                .notification
                .lock()
                .expect("notification lock")
                .as_ref()
            {
                if *notify_point == point {
                    let _ = sender.send(());
                }
            }
            let gate = {
                let mut gate = self.gate.lock().expect("gate lock");
                if gate.as_ref().is_some_and(|gate| gate.point == point) {
                    gate.take()
                } else {
                    None
                }
            };
            if let Some(gate) = gate {
                gate.entered
                    .send(())
                    .map_err(|_| CastFailure::new("test gate entry"))?;
                gate.release
                    .recv_timeout(EXPECTED_WITHIN)
                    .map_err(|_| CastFailure::new("test gate release"))?;
            }
            if self.poison_at.lock().expect("poison lock").as_ref() == Some(&point) {
                return Err(CastFailure::new(point.operation()));
            }
            if self.fail_at.lock().expect("failure lock").as_ref() == Some(&point) {
                return Err(CastFailure::synchronized(point.operation()));
            }
            let fail_once = {
                let mut fail_once_at = self.fail_once_at.lock().expect("one-shot failure lock");
                if fail_once_at.as_ref() == Some(&point) {
                    *fail_once_at = None;
                    true
                } else {
                    false
                }
            };
            if fail_once {
                return Err(CastFailure::synchronized(point.operation()));
            }
            Ok(())
        }

        fn notify_on(&self, point: Point) -> mpsc::Receiver<()> {
            let (sender, receiver) = mpsc::channel();
            *self.notification.lock().expect("notification lock") = Some((point, sender));
            receiver
        }

        fn actions(&self) -> Vec<Action> {
            self.actions.lock().expect("actions lock").clone()
        }

        fn clear_actions(&self) {
            self.actions.lock().expect("actions lock").clear();
        }
    }

    impl Point {
        const fn operation(self) -> &'static str {
            match self {
                Self::Connect => "test connect",
                Self::ReceiverConnect => "test receiver connection",
                Self::Volume => "test volume",
                Self::Launch => "test launch",
                Self::AppConnect => "test app connection",
                Self::AppDisconnect => "test app disconnection",
                Self::AppStop => "test app stop",
                Self::Load => "test load",
                Self::Play => "test play",
                Self::Pause => "test pause",
                Self::Seek => "test seek",
                Self::Stop => "test stop",
                Self::Heartbeat => "test heartbeat",
                Self::Status => "test status",
            }
        }
    }

    struct FakeConnector {
        shared: Arc<FakeShared>,
    }

    struct FakeTransport {
        shared: Arc<FakeShared>,
    }

    impl CastConnector for FakeConnector {
        type Transport = FakeTransport;

        fn connect(&mut self) -> CastResult<Self::Transport> {
            self.shared
                .record(Point::Connect, Action::Point(Point::Connect))?;
            Ok(FakeTransport {
                shared: Arc::clone(&self.shared),
            })
        }
    }

    impl CastTransport for FakeTransport {
        fn connect_receiver(&mut self) -> CastResult<()> {
            self.shared.record(
                Point::ReceiverConnect,
                Action::Point(Point::ReceiverConnect),
            )
        }

        fn set_volume(&mut self, level: f64) -> CastResult<()> {
            self.shared.record(Point::Volume, Action::Volume(level))
        }

        fn launch_receiver(&mut self) -> CastResult<AppSession> {
            self.shared
                .record(Point::Launch, Action::Point(Point::Launch))?;
            Ok(AppSession {
                transport_id: "transport".to_string(),
                session_id: "app-session".to_string(),
            })
        }

        fn connect_app(&mut self, _app: &AppSession) -> CastResult<()> {
            self.shared
                .record(Point::AppConnect, Action::Point(Point::AppConnect))
        }

        fn disconnect_app(&mut self, _app: &AppSession) -> CastResult<()> {
            self.shared
                .record(Point::AppDisconnect, Action::Point(Point::AppDisconnect))
        }

        fn stop_app(&mut self, _app: &AppSession) -> CastResult<()> {
            self.shared
                .record(Point::AppStop, Action::Point(Point::AppStop))
        }

        fn load(
            &mut self,
            _app: &AppSession,
            uri: &str,
            media: CastLoadMedia,
        ) -> CastResult<CastStatusSnapshot> {
            self.shared
                .loads
                .lock()
                .expect("loads lock")
                .push(OutboundLoad {
                    uri: uri.to_string(),
                    media,
                });
            self.shared
                .record(Point::Load, Action::Point(Point::Load))?;
            Ok(self
                .shared
                .load_statuses
                .lock()
                .expect("load statuses lock")
                .pop_front()
                .unwrap_or_else(|| CastStatusSnapshot::loaded(42)))
        }

        fn play(&mut self, _app: &AppSession, _media_session_id: i32) -> CastResult<()> {
            self.shared.record(Point::Play, Action::Point(Point::Play))
        }

        fn pause(&mut self, _app: &AppSession, _media_session_id: i32) -> CastResult<()> {
            self.shared
                .record(Point::Pause, Action::Point(Point::Pause))
        }

        fn seek(
            &mut self,
            _app: &AppSession,
            _media_session_id: i32,
            position_ms: u64,
        ) -> CastResult<()> {
            self.shared.record(Point::Seek, Action::Seek(position_ms))
        }

        fn stop(&mut self, _app: &AppSession, media_session_id: i32) -> CastResult<()> {
            self.shared
                .record(Point::Stop, Action::Stop(media_session_id))
        }

        fn heartbeat(&mut self) -> CastResult<()> {
            self.shared
                .record(Point::Heartbeat, Action::Point(Point::Heartbeat))
        }

        fn status(
            &mut self,
            _app: &AppSession,
            _media_session_id: i32,
        ) -> CastResult<CastStatusSnapshot> {
            self.shared
                .record(Point::Status, Action::Point(Point::Status))?;
            Ok(self
                .shared
                .statuses
                .lock()
                .expect("statuses lock")
                .pop_front()
                .unwrap_or_else(|| CastStatusSnapshot::loaded(42)))
        }
    }

    /// The worker's starting volume in harness tests; loads carrying this
    /// slider level send no volume.
    const HARNESS_INITIAL_VOLUME: f64 = 0.5;

    struct Harness {
        tx: WorkerCommandSender,
        epoch: Arc<AtomicU64>,
        events: async_channel::Receiver<PlayerEvent>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl Harness {
        fn new(shared: Arc<FakeShared>) -> Self {
            Self::new_with_timing(
                shared,
                WorkerTiming {
                    heartbeat: Duration::from_hours(1),
                    poll: Duration::from_hours(1),
                    cleanup_retry: Duration::from_millis(10),
                    tick: Duration::from_millis(10),
                },
            )
        }

        fn new_with_timing(shared: Arc<FakeShared>, timing: WorkerTiming) -> Self {
            Self::new_with_connector(FakeConnector { shared }, timing)
        }

        fn new_with_connector<C>(connector: C, timing: WorkerTiming) -> Self
        where
            C: CastConnector,
        {
            let (tx, rx) = worker_command_channel(MAX_PENDING_WORKER_COMMANDS);
            let epoch = Arc::new(AtomicU64::new(0));
            let (event_tx, events) = async_channel::unbounded();
            let epoch_for_worker = Arc::clone(&epoch);
            let worker = std::thread::spawn(move || {
                run_cast_worker(
                    connector,
                    rx,
                    epoch_for_worker,
                    Arc::new(Mutex::new(CastPlayback::stopped())),
                    event_tx,
                    timing,
                    HARNESS_INITIAL_VOLUME,
                );
            });
            Self {
                tx,
                epoch,
                events,
                worker: Some(worker),
            }
        }

        fn next_owner(&self, generation: u64) -> CommandOwner {
            CommandOwner {
                epoch: self.epoch.fetch_add(1, Ordering::SeqCst) + 1,
                event_generation: PlayerEventGeneration::from_raw(generation),
            }
        }

        fn send(&self, owner: CommandOwner, kind: CommandKind) {
            assert_eq!(
                self.tx.enqueue(WorkerCommand { owner, kind }),
                WorkerEnqueueOutcome::Enqueued,
                "worker command accepted"
            );
        }

        fn fence(&self, owner: CommandOwner) {
            let (done_tx, done_rx) = mpsc::channel();
            self.send(owner, CommandKind::Fence(done_tx));
            done_rx
                .recv_timeout(EXPECTED_WITHIN)
                .expect("worker reached fence");
        }

        fn events(&self) -> Vec<PlayerEvent> {
            let mut events = Vec::new();
            while let Ok(event) = self.events.try_recv() {
                events.push(event);
            }
            events
        }

        fn shutdown(mut self) {
            let owner = self.next_owner(999);
            self.send(owner, CommandKind::Shutdown);
            self.worker
                .take()
                .expect("worker handle")
                .join()
                .expect("worker stopped");
        }
    }

    struct SilentCastServer {
        address: SocketAddr,
        accepted: mpsc::Receiver<()>,
        release: mpsc::Sender<()>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl SilentCastServer {
        fn start(expected_connections: usize) -> Self {
            let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .expect("bind silent Cast server");
            let address = listener.local_addr().expect("silent Cast address");
            let (accepted_tx, accepted) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut streams = Vec::with_capacity(expected_connections);
                for _ in 0..expected_connections {
                    let (stream, _) = listener.accept().expect("accept Cast client");
                    streams.push(stream);
                    accepted_tx.send(()).expect("report accepted Cast client");
                }
                assert_eq!(streams.len(), expected_connections);
                let _ = release_rx.recv_timeout(EXPECTED_WITHIN);
            });
            Self {
                address,
                accepted,
                release,
                worker: Some(worker),
            }
        }

        fn wait_for_connection(&self) {
            self.accepted
                .recv_timeout(EXPECTED_WITHIN)
                .expect("silent Cast connection accepted");
        }

        fn finish(mut self) {
            let _ = self.release.send(());
            self.worker
                .take()
                .expect("silent server worker")
                .join()
                .expect("silent server stopped");
        }
    }

    fn short_io_connector(address: SocketAddr) -> RustCastConnector {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        RustCastConnector {
            address,
            timeouts: CastIoTimeouts {
                connect: Duration::from_millis(250),
                operation: Duration::from_millis(75),
                idle: Duration::from_millis(50),
            },
        }
    }

    fn quiet_worker_timing() -> WorkerTiming {
        WorkerTiming {
            heartbeat: Duration::from_hours(1),
            poll: Duration::from_hours(1),
            cleanup_retry: Duration::from_millis(10),
            tick: Duration::from_millis(10),
        }
    }

    #[test]
    fn trickled_bytes_cannot_extend_the_absolute_io_deadline() {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("bind trickle server");
        let address = listener.local_addr().expect("trickle server address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept trickle client");
            for byte in 0_u8..32 {
                if stream.write_all(&[byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        });
        let state = Rc::new(DeadlineState::new(Duration::from_secs(1)));
        let mut stream = DeadlineTcpStream {
            stream: TcpStream::connect(address).expect("connect trickle client"),
            deadline: Rc::clone(&state),
        };
        let started = Instant::now();
        let _guard = state.arm(Duration::from_millis(75));
        let mut bytes = [0_u8; 32];
        assert!(stream.read_exact(&mut bytes).is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(stream);
        server.join().expect("trickle server stopped");
    }

    #[test]
    fn silent_receiver_cannot_pin_stop() {
        let server = SilentCastServer::start(1);
        let harness =
            Harness::new_with_connector(short_io_connector(server.address), quiet_worker_timing());
        let load = harness.next_owner(1);
        harness.send(
            load,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        server.wait_for_connection();

        let stop = harness.next_owner(2);
        harness.send(stop, CommandKind::Stop);
        harness.fence(stop);
        assert!(harness.events().iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Stopped }
                if *generation == PlayerEventGeneration::from_raw(2)
        )));

        harness.shutdown();
        server.finish();
    }

    #[test]
    fn silent_receiver_cannot_pin_replacement_load() {
        let server = SilentCastServer::start(2);
        let harness =
            Harness::new_with_connector(short_io_connector(server.address), quiet_worker_timing());
        let first = harness.next_owner(1);
        harness.send(
            first,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        server.wait_for_connection();

        let replacement = harness.next_owner(2);
        harness.send(
            replacement,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/b".to_string(),
                volume: 0.5,
            },
        );
        server.wait_for_connection();
        harness.fence(replacement);
        assert!(harness.events().iter().any(|event| matches!(
            event,
            PlayerEvent::Error { generation, .. }
                if *generation == PlayerEventGeneration::from_raw(2)
        )));

        harness.shutdown();
        server.finish();
    }

    #[test]
    fn silent_receiver_cannot_pin_shutdown() {
        let server = SilentCastServer::start(1);
        let mut harness =
            Harness::new_with_connector(short_io_connector(server.address), quiet_worker_timing());
        let load = harness.next_owner(1);
        harness.send(
            load,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        server.wait_for_connection();

        let shutdown = harness.next_owner(2);
        harness.send(shutdown, CommandKind::Shutdown);
        let started = Instant::now();
        while !harness
            .worker
            .as_ref()
            .expect("worker handle")
            .is_finished()
            && started.elapsed() < Duration::from_secs(1)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(harness
            .worker
            .as_ref()
            .expect("worker handle")
            .is_finished());
        harness
            .worker
            .take()
            .expect("worker handle")
            .join()
            .expect("worker stopped");
        server.finish();
    }

    #[test]
    fn delayed_load_is_superseded_before_any_later_side_effect() {
        let shared = FakeShared::new();
        let (entered, release) = shared.install_gate(Point::Connect);
        let harness = Harness::new(Arc::clone(&shared));
        let first = harness.next_owner(1);
        harness.send(
            first,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a?api_key=secret".to_string(),
                volume: 0.5,
            },
        );
        entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("first connect entered");
        let second = harness.next_owner(2);
        harness.send(
            second,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/b".to_string(),
                volume: 0.5,
            },
        );
        release.send(()).expect("release first connect");
        harness.fence(second);

        let actions = shared.actions();
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, Action::Point(Point::Connect)))
                .count(),
            2
        );
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, Action::Point(Point::Load)))
                .count(),
            1
        );
        let events = harness.events();
        assert!(!events.iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Playing }
                if *generation == PlayerEventGeneration::from_raw(1)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Playing }
                if *generation == PlayerEventGeneration::from_raw(2)
        )));
        harness.shutdown();
    }

    #[test]
    fn stop_waiting_behind_load_uses_the_returned_media_id() {
        let shared = FakeShared::new();
        let (entered, release) = shared.install_gate(Point::Load);
        let harness = Harness::new(Arc::clone(&shared));
        let load = harness.next_owner(1);
        harness.send(
            load,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        entered.recv_timeout(EXPECTED_WITHIN).expect("load entered");
        let stop = harness.next_owner(2);
        harness.send(stop, CommandKind::Stop);
        release.send(()).expect("release load");
        harness.fence(stop);

        assert!(shared.actions().contains(&Action::Stop(42)));
        let events = harness.events();
        assert!(!events.iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Playing }
                if *generation == PlayerEventGeneration::from_raw(1)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Stopped }
                if *generation == PlayerEventGeneration::from_raw(2)
        )));
        harness.shutdown();
    }

    #[test]
    fn superseded_app_connect_cleans_the_partial_receiver() {
        let shared = FakeShared::new();
        let (entered, release) = shared.install_gate(Point::AppConnect);
        let harness = Harness::new(Arc::clone(&shared));
        let load = harness.next_owner(1);
        harness.send(
            load,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("app connection entered");
        let stop = harness.next_owner(2);
        harness.send(stop, CommandKind::Stop);
        release.send(()).expect("release app connection");
        harness.fence(stop);

        let actions = shared.actions();
        assert!(!actions.contains(&Action::Point(Point::Load)));
        assert!(actions.ends_with(&[
            Action::Point(Point::AppDisconnect),
            Action::Point(Point::AppStop),
        ]));
        let events = harness.events();
        assert!(!events.iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Playing }
                | PlayerEvent::Error { generation, .. }
                if *generation == PlayerEventGeneration::from_raw(1)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Stopped }
                if *generation == PlayerEventGeneration::from_raw(2)
        )));
        harness.shutdown();
    }

    #[test]
    fn superseded_delayed_stop_retains_cleanup_for_the_new_load() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let first = harness.next_owner(1);
        harness.send(
            first,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(first);
        shared.clear_actions();
        let _ = harness.events();

        let (entered, release) = shared.install_gate(Point::Stop);
        let stop = harness.next_owner(2);
        harness.send(stop, CommandKind::Stop);
        entered.recv_timeout(EXPECTED_WITHIN).expect("stop entered");
        let next = harness.next_owner(3);
        harness.send(
            next,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/b".to_string(),
                volume: 0.5,
            },
        );
        release.send(()).expect("release stop");
        harness.fence(next);

        let actions = shared.actions();
        let app_stop = actions
            .iter()
            .position(|action| *action == Action::Point(Point::AppStop))
            .expect("old app stopped");
        let new_load = actions
            .iter()
            .rposition(|action| *action == Action::Point(Point::Load))
            .expect("new media loaded");
        assert!(app_stop < new_load);
        let events = harness.events();
        assert!(!events.iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Stopped }
                if *generation == PlayerEventGeneration::from_raw(2)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Playing }
                if *generation == PlayerEventGeneration::from_raw(3)
        )));
        harness.shutdown();
    }

    #[test]
    fn controls_remain_fifo_behind_a_delayed_command() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        shared.clear_actions();
        let _ = harness.events();

        let (entered, release) = shared.install_gate(Point::Pause);
        harness.send(owner, CommandKind::Pause);
        entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("pause entered");
        harness.send(owner, CommandKind::Seek(7_000));
        harness.send(owner, CommandKind::Volume(0.25));
        harness.send(owner, CommandKind::Play);
        release.send(()).expect("release pause");
        harness.fence(owner);

        assert_eq!(
            shared.actions(),
            vec![
                Action::Point(Point::Pause),
                Action::Seek(7_000),
                Action::Volume(0.25),
                Action::Point(Point::Play),
            ]
        );
        harness.shutdown();
    }

    #[test]
    fn current_failure_is_buffering_then_stopped_then_url_free_error() {
        let shared = FakeShared::new();
        *shared.fail_at.lock().expect("failure lock") = Some(Point::Launch);
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a?api_key=secret-token".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        let events = harness.events();

        assert!(matches!(
            events.as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Buffering,
                    ..
                },
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));
        let rendered = events
            .iter()
            .find_map(|event| match event {
                PlayerEvent::Error { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .expect("error event");
        assert!(!rendered.contains("api_key"));
        assert!(!rendered.contains("secret-token"));
        harness.shutdown();
    }

    #[test]
    fn control_failure_cleans_remote_media_before_error() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        shared.clear_actions();
        let _ = harness.events();
        *shared.fail_at.lock().expect("failure lock") = Some(Point::Pause);

        harness.send(owner, CommandKind::Pause);
        harness.fence(owner);

        assert_eq!(
            shared.actions(),
            vec![
                Action::Point(Point::Pause),
                Action::Stop(42),
                Action::Point(Point::AppDisconnect),
                Action::Point(Point::AppStop),
            ]
        );
        assert!(matches!(
            harness.events().as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));
        harness.shutdown();
    }

    #[test]
    fn semantic_load_failure_disconnects_and_stops_the_receiver_app() {
        let shared = FakeShared::new();
        *shared.fail_at.lock().expect("failure lock") = Some(Point::Load);
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);

        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);

        assert!(shared.actions().ends_with(&[
            Action::Point(Point::Load),
            Action::Point(Point::AppDisconnect),
            Action::Point(Point::AppStop),
        ]));
        assert!(matches!(
            harness.events().as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Buffering,
                    ..
                },
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));
        harness.shutdown();
    }

    #[test]
    fn poisoned_control_failure_drops_the_session_without_protocol_cleanup() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        shared.clear_actions();
        let _ = harness.events();
        *shared.poison_at.lock().expect("poison lock") = Some(Point::Pause);

        harness.send(owner, CommandKind::Pause);
        harness.fence(owner);

        assert_eq!(shared.actions(), vec![Action::Point(Point::Pause)]);
        assert!(matches!(
            harness.events().as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));
        harness.shutdown();
    }

    #[test]
    fn superseded_poisoned_control_stops_through_a_fresh_connection() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let first = harness.next_owner(1);
        harness.send(
            first,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(first);
        shared.clear_actions();
        let _ = harness.events();
        *shared.poison_at.lock().expect("poison lock") = Some(Point::Pause);
        let (entered, release) = shared.install_gate(Point::Pause);

        harness.send(first, CommandKind::Pause);
        entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("pause entered");
        let stop = harness.next_owner(2);
        harness.send(stop, CommandKind::Stop);
        release.send(()).expect("release pause");
        harness.fence(stop);

        // The poisoned stream is never reused: Stop reconnects to the
        // receiver app and runs the normal cleanup on the new connection.
        assert_eq!(
            shared.actions(),
            vec![
                Action::Point(Point::Pause),
                Action::Point(Point::Connect),
                Action::Point(Point::ReceiverConnect),
                Action::Point(Point::AppConnect),
                Action::Stop(42),
                Action::Point(Point::AppDisconnect),
                Action::Point(Point::AppStop),
            ]
        );
        assert!(!harness.events().iter().any(|event| matches!(
            event,
            PlayerEvent::Error { generation, .. }
                if *generation == PlayerEventGeneration::from_raw(1)
        )));
        harness.shutdown();
    }

    /// Load one media session, then fail its next status poll with an
    /// I/O-level error so the session is stranded. Returns the load owner.
    fn strand_after_stalled_poll(harness: &Harness, shared: &FakeShared) -> CommandOwner {
        let load = harness.next_owner(1);
        harness.send(
            load,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(load);
        *shared.poison_at.lock().expect("poison lock") = Some(Point::Status);
        harness.send(load, CommandKind::PollNow);
        harness.fence(load);
        *shared.poison_at.lock().expect("poison lock") = None;
        shared.clear_actions();
        let _ = harness.events();
        load
    }

    fn fresh_connection_cleanup() -> Vec<Action> {
        vec![
            Action::Point(Point::Connect),
            Action::Point(Point::ReceiverConnect),
            Action::Point(Point::AppConnect),
            Action::Stop(42),
            Action::Point(Point::AppDisconnect),
            Action::Point(Point::AppStop),
        ]
    }

    #[test]
    fn stop_after_a_stalled_poll_reconnects_and_stops_the_receiver_app() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let load = strand_after_stalled_poll(&harness, &shared);

        // The stranded transport is never used again.
        harness.send(load, CommandKind::Pause);
        harness.send(load, CommandKind::PollNow);
        harness.fence(load);
        assert!(shared.actions().is_empty());

        let stop = harness.next_owner(1);
        harness.send(stop, CommandKind::Stop);
        harness.fence(stop);
        assert_eq!(shared.actions(), fresh_connection_cleanup());
        assert!(matches!(
            harness.events().as_slice(),
            [PlayerEvent::StateChanged {
                state: PlayerState::Stopped,
                ..
            }]
        ));
        harness.shutdown();
    }

    #[test]
    fn shutdown_after_a_stalled_poll_reconnects_and_stops_the_receiver_app() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        strand_after_stalled_poll(&harness, &shared);

        harness.shutdown();

        assert_eq!(shared.actions(), fresh_connection_cleanup());
    }

    #[test]
    fn explicit_stop_failure_is_reported_after_best_effort_cleanup() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        shared.clear_actions();
        let _ = harness.events();
        *shared.fail_at.lock().expect("failure lock") = Some(Point::Stop);

        let stop = harness.next_owner(2);
        harness.send(stop, CommandKind::Stop);
        harness.fence(stop);

        assert_eq!(
            shared.actions(),
            vec![
                Action::Stop(42),
                Action::Point(Point::AppDisconnect),
                Action::Point(Point::AppStop),
            ]
        );
        assert!(matches!(
            harness.events().as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));
        harness.shutdown();
    }

    #[test]
    fn failed_app_stop_retries_without_post_error_playback_events() {
        let shared = FakeShared::new();
        let harness = Harness::new_with_timing(
            Arc::clone(&shared),
            WorkerTiming {
                heartbeat: Duration::from_hours(1),
                poll: Duration::from_hours(1),
                cleanup_retry: Duration::ZERO,
                tick: Duration::from_hours(1),
            },
        );
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        shared.clear_actions();
        let _ = harness.events();

        let app_stops = shared.notify_on(Point::AppStop);
        let (app_stop_entered, app_stop_release) = shared.install_gate(Point::AppStop);
        *shared.fail_once_at.lock().expect("one-shot failure lock") = Some(Point::AppStop);
        let stop = harness.next_owner(2);
        harness.send(stop, CommandKind::Stop);
        app_stop_entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("first app stop entered");
        app_stops
            .recv_timeout(EXPECTED_WITHIN)
            .expect("first app stop attempted");

        let (hold_entered_tx, hold_entered_rx) = mpsc::channel();
        let (hold_release_tx, hold_release_rx) = mpsc::channel();
        harness.send(
            stop,
            CommandKind::Hold {
                entered: hold_entered_tx,
                release: hold_release_rx,
            },
        );
        app_stop_release.send(()).expect("release first app stop");
        hold_entered_rx
            .recv_timeout(EXPECTED_WITHIN)
            .expect("queued command entered");
        app_stops
            .try_recv()
            .expect("cleanup retried before queued command");
        hold_release_tx.send(()).expect("release queued command");
        harness.fence(stop);

        assert_eq!(
            shared.actions(),
            vec![
                Action::Stop(42),
                Action::Point(Point::AppDisconnect),
                Action::Point(Point::AppStop),
                Action::Point(Point::AppStop),
            ]
        );
        assert!(matches!(
            harness.events().as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));
        harness.shutdown();
    }

    #[test]
    fn permanent_app_stop_failure_does_not_block_a_replacement_load_forever() {
        let shared = FakeShared::new();
        let harness = Harness::new_with_timing(
            Arc::clone(&shared),
            WorkerTiming {
                heartbeat: Duration::from_hours(1),
                poll: Duration::from_hours(1),
                cleanup_retry: Duration::ZERO,
                tick: Duration::from_hours(1),
            },
        );
        let first = harness.next_owner(1);
        harness.send(
            first,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(first);
        shared.clear_actions();
        let _ = harness.events();

        let app_stops = shared.notify_on(Point::AppStop);
        *shared.fail_at.lock().expect("failure lock") = Some(Point::AppStop);
        let stop = harness.next_owner(2);
        harness.send(stop, CommandKind::Stop);
        for _ in 0..MAX_CLEANUP_ATTEMPTS {
            app_stops
                .recv_timeout(EXPECTED_WITHIN)
                .expect("bounded app stop attempt");
        }
        harness.fence(stop);
        assert_eq!(
            shared
                .actions()
                .iter()
                .filter(|action| **action == Action::Point(Point::AppStop))
                .count(),
            usize::from(MAX_CLEANUP_ATTEMPTS)
        );
        let stop_events = harness.events();
        assert!(matches!(
            stop_events.as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));

        let replacement = harness.next_owner(3);
        harness.send(
            replacement,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/b".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(replacement);
        assert!(harness.events().iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Playing }
                if *generation == PlayerEventGeneration::from_raw(3)
        )));
        harness.shutdown();
    }

    #[test]
    fn heartbeat_failure_cleans_remote_media_before_error() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        shared.clear_actions();
        let _ = harness.events();
        *shared.fail_at.lock().expect("failure lock") = Some(Point::Heartbeat);

        harness.send(owner, CommandKind::PollNow);
        harness.fence(owner);

        assert_eq!(
            shared.actions(),
            vec![
                Action::Point(Point::Heartbeat),
                Action::Stop(42),
                Action::Point(Point::AppDisconnect),
                Action::Point(Point::AppStop),
            ]
        );
        assert!(matches!(
            harness.events().as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));
        harness.shutdown();
    }

    #[test]
    fn status_failure_cleans_remote_media_before_error() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        shared.clear_actions();
        let _ = harness.events();
        *shared.fail_at.lock().expect("failure lock") = Some(Point::Status);

        harness.send(owner, CommandKind::PollNow);
        harness.fence(owner);

        assert_eq!(
            shared.actions(),
            vec![
                Action::Point(Point::Heartbeat),
                Action::Point(Point::Status),
                Action::Stop(42),
                Action::Point(Point::AppDisconnect),
                Action::Point(Point::AppStop),
            ]
        );
        assert!(matches!(
            harness.events().as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));
        harness.shutdown();
    }

    #[test]
    fn terminal_error_status_cleans_remote_media_before_error() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        shared.clear_actions();
        let _ = harness.events();
        shared
            .statuses
            .lock()
            .expect("statuses lock")
            .push_back(CastStatusSnapshot {
                terminal: Some(TerminalReason::Error),
                ..CastStatusSnapshot::loaded(42)
            });

        harness.send(owner, CommandKind::PollNow);
        harness.fence(owner);

        assert_eq!(
            shared.actions(),
            vec![
                Action::Point(Point::Heartbeat),
                Action::Point(Point::Status),
                Action::Stop(42),
                Action::Point(Point::AppDisconnect),
                Action::Point(Point::AppStop),
            ]
        );
        assert!(matches!(
            harness.events().as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));
        harness.shutdown();
    }

    #[test]
    fn initial_buffering_result_does_not_publish_playing() {
        let shared = FakeShared::new();
        shared
            .load_statuses
            .lock()
            .expect("load statuses lock")
            .push_back(CastStatusSnapshot {
                media_session_id: Some(42),
                state: Some(PlayerState::Buffering),
                position_ms: Some(250),
                duration_ms: 1_000,
                terminal: None,
            });
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);

        let events = harness.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    PlayerEvent::StateChanged {
                        state: PlayerState::Buffering,
                        ..
                    }
                ))
                .count(),
            1
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged {
                state: PlayerState::Playing,
                ..
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            PlayerEvent::PositionChanged {
                position_ms: 250,
                duration_ms: 1_000,
                ..
            }
        )));
        harness.shutdown();
    }

    #[test]
    fn terminal_error_load_result_cleans_remote_media() {
        let shared = FakeShared::new();
        shared
            .load_statuses
            .lock()
            .expect("load statuses lock")
            .push_back(CastStatusSnapshot {
                terminal: Some(TerminalReason::Error),
                ..CastStatusSnapshot::loaded(42)
            });
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);

        assert!(shared
            .actions()
            .windows(2)
            .any(|pair| { pair == [Action::Point(Point::Load), Action::Stop(42)] }));
        assert!(matches!(
            harness.events().as_slice(),
            [
                PlayerEvent::StateChanged {
                    state: PlayerState::Buffering,
                    ..
                },
                PlayerEvent::StateChanged {
                    state: PlayerState::Stopped,
                    ..
                },
                PlayerEvent::Error { .. }
            ]
        ));
        harness.shutdown();
    }

    #[test]
    fn queued_commands_do_not_starve_due_status_polls() {
        let shared = FakeShared::new();
        let (entered, release) = shared.install_gate(Point::Load);
        let harness = Harness::new_with_timing(
            Arc::clone(&shared),
            WorkerTiming {
                heartbeat: Duration::from_hours(1),
                poll: Duration::ZERO,
                cleanup_retry: Duration::from_millis(10),
                tick: Duration::from_hours(1),
            },
        );
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        entered.recv_timeout(EXPECTED_WITHIN).expect("load entered");
        harness.send(owner, CommandKind::Pause);
        harness.send(owner, CommandKind::Seek(7_000));
        release.send(()).expect("release load");
        harness.fence(owner);

        let actions = shared.actions();
        let pause = actions
            .iter()
            .position(|action| *action == Action::Point(Point::Pause))
            .expect("pause action");
        let seek = actions
            .iter()
            .position(|action| *action == Action::Seek(7_000))
            .expect("seek action");
        assert!(actions[pause + 1..seek].contains(&Action::Point(Point::Status)));
        harness.shutdown();
    }

    #[test]
    fn raw_cast_error_context_is_discarded() {
        let failure = opaque_cast_failure(
            "media load",
            "request failed for https://music.test/cast/token-secret?api_key=query-secret",
        );
        let message = cast_failure_message(failure);
        assert_eq!(message, "Chromecast media load failed");
        assert!(!message.contains("token-secret"));
        assert!(!message.contains("query-secret"));
    }

    #[test]
    fn rust_cast_error_classification_preserves_only_synchronized_failures() {
        let semantic = rust_cast_failure(
            "media load",
            rust_cast::errors::Error::Internal("Failed to load media.".to_string()),
        );
        let timeout = rust_cast_failure(
            "media load",
            rust_cast::errors::Error::Timeout("response deadline elapsed".to_string()),
        );
        let io = rust_cast_failure(
            "media load",
            rust_cast::errors::Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "partial Cast frame",
            )),
        );

        assert!(semantic.connection_usable);
        assert!(!timeout.connection_usable);
        assert!(!io.connection_usable);
    }

    #[test]
    fn invalid_local_uri_error_is_secret_free() {
        let (event_tx, events) = async_channel::unbounded();
        let output = ChromecastOutput::new(
            "Living Room",
            "127.0.0.1:8009".parse().unwrap(),
            event_tx,
            1.0,
        );
        output.load_uri("file://[cast-secret-token");
        let owner = output.current_owner();
        let (done_tx, done_rx) = mpsc::channel();
        assert_eq!(
            output.enqueue(owner, CommandKind::Fence(done_tx)),
            WorkerEnqueueOutcome::Enqueued
        );
        done_rx
            .recv_timeout(EXPECTED_WITHIN)
            .expect("worker reached fence");

        let rendered = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                PlayerEvent::Error { message, .. } => Some(message),
                _ => None,
            })
            .expect("error event");
        assert_eq!(rendered, "Chromecast local media URI validation failed");
        assert!(!rendered.contains("cast-secret-token"));
        assert!(!rendered.contains("file://"));
    }

    #[test]
    fn typed_request_resolution_cannot_fall_through_to_a_direct_cast_load() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        let (event_tx, _events) = async_channel::unbounded();
        let output = ChromecastOutput::new(
            "Living Room",
            "127.0.0.1:8009".parse().unwrap(),
            event_tx,
            1.0,
        );
        *output.cast_server.lock().expect("cast server lock") = Some(
            runtime
                .block_on(CastHttpServer::start_on(std::net::SocketAddr::from((
                    std::net::Ipv4Addr::LOCALHOST,
                    0,
                ))))
                .expect("loopback cast server"),
        );
        let explicit_file = tempfile::NamedTempFile::new().expect("legacy explicit file");
        {
            let guard = output.cast_server.lock().expect("cast server lock");
            let server = guard.as_ref().expect("cast server");
            let _ = server.register_file(explicit_file.path());
            assert_eq!(server.registered_route_count(), 1);
        }
        let endpoint = url::Url::parse("https://music.test/clean/track.flac?track=42")
            .expect("clean endpoint");
        let request = ResolvedHttpRequest::new(endpoint.clone()).expect("resolved request");

        let ticket = output.resolve_request(request).expect("proxied request");
        assert_ne!(ticket, endpoint.as_str());
        assert!(ticket.starts_with("http://127.0.0.1:"));
        assert!(!ticket.contains("music.test"));
        assert!(!ticket.contains("track=42"));
        {
            let guard = output.cast_server.lock().expect("cast server lock");
            assert_eq!(
                guard
                    .as_ref()
                    .expect("cast server")
                    .registered_route_count(),
                2,
                "a protected replacement must retain the legacy explicit-file route"
            );
        }

        output.revoke_proxy_tickets();
        let guard = output.cast_server.lock().expect("cast server lock");
        assert_eq!(
            guard
                .as_ref()
                .expect("cast server")
                .registered_route_count(),
            1,
            "output cleanup must revoke only the protected playback route"
        );
    }

    #[test]
    fn stale_finished_poll_cannot_end_a_newer_load() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let first = harness.next_owner(1);
        harness.send(
            first,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(first);
        let _ = harness.events();
        shared
            .statuses
            .lock()
            .expect("statuses lock")
            .push_back(CastStatusSnapshot {
                terminal: Some(TerminalReason::Finished),
                ..CastStatusSnapshot::loaded(42)
            });
        let (entered, release) = shared.install_gate(Point::Status);
        harness.send(first, CommandKind::PollNow);
        entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("status entered");
        let second = harness.next_owner(2);
        harness.send(
            second,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/b".to_string(),
                volume: 0.5,
            },
        );
        release.send(()).expect("release status");
        harness.fence(second);

        let events = harness.events();
        assert!(!events.iter().any(|event| matches!(
            event,
            PlayerEvent::TrackEnded { generation }
                if *generation == PlayerEventGeneration::from_raw(1)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Playing }
                if *generation == PlayerEventGeneration::from_raw(2)
        )));
        harness.shutdown();
    }

    #[test]
    fn finished_status_emits_track_ended_exactly_once() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        let _ = harness.events();
        shared
            .statuses
            .lock()
            .expect("statuses lock")
            .push_back(CastStatusSnapshot {
                terminal: Some(TerminalReason::Finished),
                ..CastStatusSnapshot::loaded(42)
            });
        harness.send(owner, CommandKind::PollNow);
        harness.send(owner, CommandKind::PollNow);
        harness.fence(owner);
        let events = harness.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, PlayerEvent::TrackEnded { .. }))
                .count(),
            1
        );
        harness.shutdown();
    }

    fn load_and_fence(harness: &Harness, generation: u64, uri: &str, volume: f64) -> CommandOwner {
        let owner = harness.next_owner(generation);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: uri.to_string(),
                volume,
            },
        );
        harness.fence(owner);
        owner
    }

    fn app_stop_cleanup(media_session_id: i32) -> Vec<Action> {
        vec![
            Action::Stop(media_session_id),
            Action::Point(Point::AppDisconnect),
            Action::Point(Point::AppStop),
        ]
    }

    #[test]
    fn consecutive_loads_reuse_the_running_receiver_app() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        load_and_fence(&harness, 1, "https://music.test/a", HARNESS_INITIAL_VOLUME);
        assert_eq!(
            shared.actions(),
            vec![
                Action::Point(Point::Connect),
                Action::Point(Point::ReceiverConnect),
                Action::Point(Point::Launch),
                Action::Point(Point::AppConnect),
                Action::Point(Point::Load),
            ],
            "the first load launches the app and sends no volume"
        );
        shared.clear_actions();
        let _ = harness.events();
        shared
            .load_statuses
            .lock()
            .expect("load statuses lock")
            .push_back(CastStatusSnapshot::loaded(43));

        load_and_fence(&harness, 2, "https://music.test/b", HARNESS_INITIAL_VOLUME);
        assert_eq!(
            shared.actions(),
            vec![Action::Stop(42), Action::Point(Point::Load)],
            "the next load stops the old media and loads on the same app"
        );
        assert!(harness.events().iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged { generation, state: PlayerState::Playing }
                if *generation == PlayerEventGeneration::from_raw(2)
        )));

        shared.clear_actions();
        let stop = harness.next_owner(2);
        harness.send(stop, CommandKind::Stop);
        harness.fence(stop);
        assert_eq!(shared.actions(), app_stop_cleanup(43));
        harness.shutdown();
    }

    #[test]
    fn finished_media_keeps_the_receiver_app_for_the_next_load() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let first = load_and_fence(&harness, 1, "https://music.test/a", HARNESS_INITIAL_VOLUME);
        shared.clear_actions();
        shared
            .statuses
            .lock()
            .expect("statuses lock")
            .push_back(CastStatusSnapshot {
                terminal: Some(TerminalReason::Finished),
                ..CastStatusSnapshot::loaded(42)
            });
        harness.send(first, CommandKind::PollNow);
        harness.fence(first);
        assert_eq!(
            shared.actions(),
            vec![
                Action::Point(Point::Heartbeat),
                Action::Point(Point::Status)
            ],
            "natural completion does not stop the receiver app"
        );
        assert!(harness
            .events()
            .iter()
            .any(|event| matches!(event, PlayerEvent::TrackEnded { .. })));

        shared.clear_actions();
        shared
            .load_statuses
            .lock()
            .expect("load statuses lock")
            .push_back(CastStatusSnapshot::loaded(43));
        load_and_fence(&harness, 2, "https://music.test/b", HARNESS_INITIAL_VOLUME);
        assert_eq!(shared.actions(), vec![Action::Point(Point::Load)]);

        // The end of the queue stops the output, which stops the app.
        shared.clear_actions();
        let stop = harness.next_owner(2);
        harness.send(stop, CommandKind::Stop);
        harness.fence(stop);
        assert_eq!(shared.actions(), app_stop_cleanup(43));
        harness.shutdown();
    }

    #[test]
    fn unreachable_receiver_app_is_relaunched_by_the_next_load() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        load_and_fence(&harness, 1, "https://music.test/a", HARNESS_INITIAL_VOLUME);
        shared.clear_actions();
        let _ = harness.events();
        *shared.poison_at.lock().expect("poison lock") = Some(Point::Stop);

        load_and_fence(&harness, 2, "https://music.test/b", HARNESS_INITIAL_VOLUME);

        assert_eq!(
            shared.actions(),
            vec![
                Action::Stop(42),
                Action::Point(Point::Connect),
                Action::Point(Point::ReceiverConnect),
                Action::Point(Point::Launch),
                Action::Point(Point::AppConnect),
                Action::Point(Point::Load),
            ]
        );
        let events = harness.events();
        assert!(!events
            .iter()
            .any(|event| matches!(event, PlayerEvent::Error { .. })));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    PlayerEvent::StateChanged {
                        state: PlayerState::Buffering,
                        ..
                    }
                ))
                .count(),
            1,
            "the fallback does not announce Buffering twice"
        );
        harness.shutdown();
    }

    #[test]
    fn loads_send_volume_only_after_the_slider_moves() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let volumes = |shared: &FakeShared| {
            shared
                .actions()
                .into_iter()
                .filter_map(|action| match action {
                    Action::Volume(level) => Some(level),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        load_and_fence(&harness, 1, "https://music.test/a", HARNESS_INITIAL_VOLUME);
        let second = load_and_fence(&harness, 2, "https://music.test/b", HARNESS_INITIAL_VOLUME);
        assert!(
            volumes(&shared).is_empty(),
            "an unmoved slider never overrides the receiver's own volume"
        );

        harness.send(second, CommandKind::Volume(0.25));
        harness.fence(second);
        load_and_fence(&harness, 3, "https://music.test/c", 0.25);
        assert_eq!(volumes(&shared), vec![0.25], "a slider move is sent once");

        // A slider move that never reached the receiver (for example, dropped
        // while nothing was playing) is applied by the next load.
        load_and_fence(&harness, 4, "https://music.test/d", 0.75);
        assert_eq!(volumes(&shared), vec![0.25, 0.75]);
        harness.shutdown();
    }

    #[test]
    fn position_ms_reports_the_last_polled_position_until_the_next_intent() {
        let shared = FakeShared::new();
        shared
            .load_statuses
            .lock()
            .expect("load statuses lock")
            .push_back(CastStatusSnapshot {
                position_ms: Some(5_000),
                ..CastStatusSnapshot::loaded(42)
            });
        let (event_tx, _events) = async_channel::unbounded();
        let output = ChromecastOutput::new_with_fake_transport(&shared, event_tx, 0.5);
        assert_eq!(output.position_ms(), None);

        assert!(output.load_uri("https://radio.test/stream.mp3"));
        assert!(wait_for(|| output.position_ms() == Some(5_000)));

        output.stop();
        assert_eq!(output.position_ms(), None);
    }

    #[test]
    fn shutdown_cleans_active_media_without_emitting_events() {
        let shared = FakeShared::new();
        let mut harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        let _ = harness.events();
        shared.clear_actions();
        let shutdown = harness.next_owner(2);
        harness.send(shutdown, CommandKind::Shutdown);
        harness
            .worker
            .take()
            .expect("worker handle")
            .join()
            .expect("worker stopped");

        assert_eq!(
            shared.actions(),
            vec![
                Action::Stop(42),
                Action::Point(Point::AppDisconnect),
                Action::Point(Point::AppStop),
            ]
        );
        assert!(harness.events().is_empty());
    }

    #[test]
    fn test_chromecast_output_name_type_volume_and_initial_state() {
        let (tx, _rx) = async_channel::unbounded();
        let mut output =
            ChromecastOutput::new("Living Room", "127.0.0.1:8009".parse().unwrap(), tx, 1.0);
        assert_eq!(output.name(), "Living Room");
        assert_eq!(output.output_type(), OutputType::Chromecast);
        assert!(output.supports_volume());
        assert_eq!(output.state(), PlayerState::Stopped);
        assert!(output.position_ms().is_none());
        output.set_volume(1.5);
        assert!((output.volume() - 1.0).abs() < f64::EPSILON);
        output.set_volume(-0.5);
        assert!(output.volume().abs() < f64::EPSILON);
    }

    #[test]
    fn resolved_representation_drives_the_outbound_load_descriptor() {
        let cases = [
            (MediaContainer::Mp3, "audio/mpeg"),
            (MediaContainer::Flac, "audio/flac"),
            (MediaContainer::Ogg, "audio/ogg"),
            (MediaContainer::Aac, "audio/aac"),
        ];
        for (generation, (container, expected_type)) in cases.iter().enumerate() {
            let shared = FakeShared::new();
            let harness = Harness::new(Arc::clone(&shared));
            let owner = harness.next_owner(generation as u64 + 1);
            // Extensionless URL: only the descriptor can label this stream.
            let uri = format!("https://music.test/stream/{generation}");
            let load_recorded = shared.notify_on(Point::Load);
            harness.send(
                owner,
                CommandKind::Load {
                    media: CastLoadMedia::from_representation(MediaRepresentation::buffered(
                        *container,
                    )),
                    uri: uri.clone(),
                    volume: 0.5,
                },
            );
            load_recorded
                .recv_timeout(EXPECTED_WITHIN)
                .expect("worker recorded the outbound load");

            let loads = shared.loads();
            assert_eq!(loads.len(), 1);
            assert_eq!(loads[0].uri, uri);
            assert_eq!(loads[0].media.content_type, *expected_type);
            assert!(!loads[0].media.live);
            harness.shutdown();
        }
    }

    #[test]
    fn load_descriptor_wins_over_uri_sniffing_when_they_disagree() {
        // Transcode targets are built at the resolution site: the descriptor
        // states what the server was asked to return, even when the URL looks
        // like a different container.
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let load_recorded = shared.notify_on(Point::Load);
        harness.send(
            harness.next_owner(1),
            CommandKind::Load {
                media: CastLoadMedia::from_representation(MediaRepresentation::buffered(
                    MediaContainer::Flac,
                )),
                uri: "https://music.test/transcode/track.mp3".to_string(),
                volume: 0.5,
            },
        );
        load_recorded
            .recv_timeout(EXPECTED_WITHIN)
            .expect("worker recorded the outbound load");

        let loads = shared.loads();
        assert_eq!(loads.len(), 1);
        assert_eq!(loads[0].media.content_type, "audio/flac");
        assert!(!loads[0].media.live);
        harness.shutdown();
    }

    #[test]
    fn unknown_container_loads_fall_back_to_the_receiver_default() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));

        let load_recorded = shared.notify_on(Point::Load);
        harness.send(
            harness.next_owner(1),
            CommandKind::Load {
                media: CastLoadMedia::from_representation(MediaRepresentation::buffered_unknown()),
                uri: "https://music.test/stream/unknown".to_string(),
                volume: 0.5,
            },
        );
        load_recorded
            .recv_timeout(EXPECTED_WITHIN)
            .expect("worker recorded the first outbound load");
        harness.send(
            harness.next_owner(2),
            CommandKind::Load {
                media: CastLoadMedia::from_representation(MediaRepresentation::live_unknown()),
                uri: "http://radio.example/live".to_string(),
                volume: 0.5,
            },
        );
        load_recorded
            .recv_timeout(EXPECTED_WITHIN)
            .expect("worker recorded the second outbound load");

        let loads = shared.loads();
        assert_eq!(loads.len(), 2);
        assert_eq!(loads[0].media.content_type, RECEIVER_FALLBACK_CONTENT_TYPE);
        assert!(!loads[0].media.live);
        assert_eq!(loads[1].media.content_type, RECEIVER_FALLBACK_CONTENT_TYPE);
        assert!(loads[1].media.live);
        harness.shutdown();
    }

    #[test]
    fn test_guess_content_type() {
        assert_eq!(
            guess_content_type("http://example.com/song.mp3"),
            "audio/mpeg"
        );
        assert_eq!(
            guess_content_type("http://example.com/song.flac"),
            "audio/flac"
        );
        assert_eq!(
            guess_content_type("http://example.com/song.ogg"),
            "audio/ogg"
        );
        assert_eq!(
            guess_content_type("http://example.com/song.opus"),
            "audio/opus"
        );
        assert_eq!(
            guess_content_type("http://example.com/song.wav"),
            "audio/wav"
        );
        assert_eq!(
            guess_content_type("http://example.com/song.m4a"),
            "audio/mp4"
        );
        assert_eq!(
            guess_content_type("http://example.com/stream.m3u8"),
            "application/x-mpegURL"
        );
        assert_eq!(
            guess_content_type("http://example.com/song.flac?token=abc"),
            "audio/flac"
        );
        assert_eq!(
            guess_content_type("http://example.com/stream"),
            "audio/mpeg"
        );
    }

    #[test]
    fn idle_status_without_reason_maps_to_buffering() {
        use rust_cast::channels::media::{PlayerState as CastPlayerState, Status, StatusEntry};

        let snapshot = snapshot_from_status(Status {
            request_id: 1,
            entries: vec![StatusEntry {
                media_session_id: 42,
                media: None,
                playback_rate: 0.0,
                player_state: CastPlayerState::Idle,
                current_item_id: None,
                loading_item_id: None,
                preloaded_item_id: None,
                idle_reason: None,
                extended_status: None,
                current_time: None,
                supported_media_commands: 0,
            }],
        });

        assert_eq!(snapshot.state, Some(PlayerState::Buffering));
        assert_eq!(snapshot.terminal, None);
    }

    // ── P1.6: credentials must never reach a Cast device ──────────────

    fn classify(uri: &str) -> CastMedia {
        classify_cast_uri(uri)
    }

    /// The bug this exists for. Every one of these URLs used to be handed to
    /// the Chromecast verbatim, credential and all.
    #[test]
    fn a_credential_bearing_stream_is_always_proxied() {
        let leaks = [
            // Plex: the account-wide token.
            "https://plex.test/library/parts/1/a.flac?X-Plex-Token=plex-secret",
            // Jellyfin: the access token.
            "https://jellyfin.test/Audio/1/stream?api_key=jellyfin-secret",
            // Subsonic token auth: token + salt.
            "https://sub.test/rest/stream.view?u=me&t=tok-secret&s=salt&c=Tributary&id=1",
            // Subsonic PLAINTEXT auth: this is the user's password, hex-encoded
            // and trivially reversible. It cannot be revoked.
            "https://sub.test/rest/stream.view?u=me&p=enc%3A70617373&c=Tributary&id=1",
            // DAAP session id.
            "http://daap.test:3689/databases/1/items/2.mp3?session-id=daap-secret",
            // Credentials in user-info rather than the query.
            "https://me:hunter2@music.test/stream.flac",
        ];

        for uri in leaks {
            match classify(uri) {
                CastMedia::Proxied(_) => {}
                CastMedia::Direct(passed_through) => panic!(
                    "credential-bearing URL was handed straight to the device: {passed_through}"
                ),
                CastMedia::LocalFile(_) | CastMedia::InvalidLocalUri => {
                    panic!("remote URL misclassified as local: {uri}")
                }
            }
        }
    }

    /// The receiver must see an opaque ticket, never the secret.
    #[test]
    fn a_proxied_stream_never_exposes_the_secret_to_the_receiver() {
        let uri = "https://sub.test/rest/stream.view?u=me&p=enc%3A70617373&c=Tributary&id=1";
        let CastMedia::Proxied(upstream) = classify(uri) else {
            panic!("must be proxied");
        };

        // The upstream URL is what *Tributary* fetches, in-process. What the
        // device is given is a ticket minted by the LAN server, which contains
        // only a random UUID — asserted here by construction: the ticket is
        // built from the server address and a fresh v4 UUID, never from `uri`.
        assert!(upstream.as_str().contains("enc%3A70617373"));

        // And the classification itself must not be Direct, which is the only
        // path that would ever return `uri` to a caller.
        assert!(!matches!(classify(uri), CastMedia::Direct(_)));
    }

    /// Internet radio has no secret, and relaying a live stream through this
    /// process would buy nothing. It must still pass straight through.
    #[test]
    fn an_unauthenticated_stream_is_not_relayed() {
        for uri in [
            "http://radio.test/stream.mp3",
            "https://radio.test/listen?bitrate=128&format=mp3",
            // An ordinary `s`/`p` pair on a non-Subsonic service is not a
            // credential and must not trigger the proxy.
            "https://radio.test/search?s=jazz&p=2",
        ] {
            // `CastMedia` has no `Debug` on purpose — a credential must not be
            // printable — so match rather than `assert_eq!`.
            match classify(uri) {
                CastMedia::Direct(passed_through) => assert_eq!(passed_through, uri),
                _ => panic!("{uri} should be passed through untouched"),
            }
        }
    }

    #[test]
    fn a_local_file_is_still_served_from_disk() {
        // Built from a real absolute path: `Url::from_file_path` rejects a bare
        // POSIX path on Windows, which needs a drive letter.
        let path = std::env::temp_dir().join("song.flac");
        let uri = url::Url::from_file_path(&path)
            .expect("file URL")
            .to_string();
        assert!(matches!(classify(&uri), CastMedia::LocalFile(_)));
    }

    /// A `file://` URI that does not parse must be rejected, not forwarded.
    /// Classifying on the parse result alone dropped it into the pass-through
    /// arm, which handed the device a URI we could not even read — caught by
    /// `invalid_local_uri_error_is_secret_free`.
    ///
    /// The scheme comparison is case-insensitive, so `FILE://` cannot sneak
    /// past it into the pass-through arm either.
    #[test]
    fn an_unparseable_local_uri_is_rejected_rather_than_forwarded() {
        for uri in [
            "file://[not-a-url",
            "file://[cast-secret-token",
            "FILE://[not-a-url",
        ] {
            assert!(
                matches!(classify(uri), CastMedia::InvalidLocalUri),
                "{uri} must be rejected, not passed to the device"
            );
        }
    }

    fn queue_test_owner(epoch: u64) -> CommandOwner {
        CommandOwner {
            epoch,
            event_generation: PlayerEventGeneration::from_raw(epoch),
        }
    }

    /// Poll `cond` on a quiet loop until it holds or the timeout expires.
    /// Production code paths here run on their own worker thread, so the
    /// test thread can only observe their progress by polling shared state.
    fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + EXPECTED_WITHIN;
        loop {
            if cond() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    impl ChromecastOutput {
        /// A production `ChromecastOutput` whose worker runs against the fake
        /// Cast transport, so public control methods are exercised end to end
        /// — queue admission, worker delivery, and recorded receiver actions —
        /// instead of asserting on the private ingress outcome alone.
        fn new_with_fake_transport(
            shared: &Arc<FakeShared>,
            event_tx: async_channel::Sender<PlayerEvent>,
            initial_volume: f64,
        ) -> Self {
            let current_state = Arc::new(Mutex::new(CastPlayback::stopped()));
            let intent_epoch = Arc::new(AtomicU64::new(0));
            let initial_volume = initial_volume.clamp(0.0, 1.0);
            let worker_tx = spawn_cast_worker(
                FakeConnector {
                    shared: Arc::clone(shared),
                },
                Arc::clone(&intent_epoch),
                Arc::clone(&current_state),
                event_tx.clone(),
                WorkerTiming {
                    heartbeat: Duration::from_hours(1),
                    poll: Duration::from_hours(1),
                    cleanup_retry: Duration::from_millis(10),
                    tick: Duration::from_millis(10),
                },
                initial_volume,
            );
            Self {
                display_name: "Test Receiver".to_string(),
                device_address: "127.0.0.1:8009".parse().expect("test address"),
                event_tx,
                event_generation: AtomicU64::new(0),
                volume: initial_volume,
                current_state,
                cast_server: Arc::new(Mutex::new(None)),
                http_port: None,
                rt_handle: None,
                intent_epoch,
                worker_tx,
            }
        }
    }

    /// Production-output proof of the reserved final-intent slots: with the
    /// worker held inside the fake Cast transport and the ordinary admission
    /// line saturated by a flood of nontransient pauses, the public
    /// `set_volume` and `seek_to` calls must still be admitted into the
    /// reserved final-intent space, delivered to the receiver, and truthfully
    /// cached — while the flood overflow is refused without emitting the
    /// UI-terminal overload event and without disturbing the reported
    /// playback state. A later replacement volume, seek, and stop must still
    /// settle.
    #[test]
    fn held_transport_saturation_admits_final_seek_and_volume_intent_and_still_settles() {
        let shared = FakeShared::new();
        let (event_tx, events) = async_channel::unbounded();
        let mut output = ChromecastOutput::new_with_fake_transport(&shared, event_tx, 0.25);

        // Establish a live media session so the held command is a real
        // receiver operation rather than a session-less no-op.
        output.load_uri("https://music.test/track.flac");
        assert!(
            wait_for(|| shared
                .actions()
                .iter()
                .any(|action| matches!(action, Action::Point(Point::Load)))),
            "worker completed the load"
        );
        assert!(
            wait_for(|| output.state() == PlayerState::Playing),
            "load settled into Playing"
        );
        let state_before_saturation = output.state();

        // Hold the worker inside the fake transport's pause handling.
        let (entered, release) = shared.install_gate(Point::Pause);
        output.pause();
        entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("worker entered the held pause");

        // Flood the ordinary admission line exactly: capacity minus the two
        // reserved final-intent slots.
        for _ in 0..MAX_PENDING_WORKER_COMMANDS
            - reserved_final_intent_slots(MAX_PENDING_WORKER_COMMANDS)
        {
            output.pause();
        }
        // Flood overflow: truthfully refused, logged, and never published on
        // the event stream.
        output.pause();

        // Final seek and volume under saturation: admitted into the reserved
        // space and truthfully cached even though the ordinary line is full.
        output.set_volume(0.75);
        assert!(
            (output.volume() - 0.75).abs() < f64::EPSILON,
            "admitted final volume must be published as cached state"
        );
        output.seek_to(4_321);

        // A residual flood command is still refused after the final intent
        // landed: no supersable pair, ordinary line saturated.
        output.pause();

        // Refusals stay off the player event stream: the UI treats an Error
        // event as a terminal playback failure — it retires external
        // playback and stops resolved loads — so an overload report there
        // would tear down stable playback precisely when the receiver is
        // merely slow.
        let saturation_errors: Vec<String> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                PlayerEvent::Error { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert!(
            saturation_errors.is_empty(),
            "saturation must not emit UI-terminal overload events: {saturation_errors:?}"
        );
        assert_eq!(
            output.state(),
            state_before_saturation,
            "overload must not disturb the reported playback state"
        );

        // Final receiver behavior: the held pause plus every admitted queued
        // pause are delivered in order, then the retained final volume and
        // seek. The flood overflow never reaches the receiver.
        release.send(()).expect("release the held pause");
        let admitted_pauses = MAX_PENDING_WORKER_COMMANDS + 1
            - reserved_final_intent_slots(MAX_PENDING_WORKER_COMMANDS);
        assert!(
            wait_for(|| {
                let actions = shared.actions();
                actions
                    .iter()
                    .filter(|action| matches!(action, Action::Point(Point::Pause)))
                    .count()
                    >= admitted_pauses
                    && actions.iter().any(|action| {
                        matches!(action, Action::Volume(level) if (*level - 0.75).abs() < f64::EPSILON)
                    })
                    && actions
                        .iter()
                        .any(|action| matches!(action, Action::Seek(4_321)))
            }),
            "receiver received every admitted pause and the retained final volume and seek"
        );
        for action in shared.actions() {
            if let Action::Volume(level) = action {
                assert!(
                    (level - 0.25).abs() < f64::EPSILON
                        || (level - 0.75).abs() < f64::EPSILON
                        || (level - 0.9).abs() < f64::EPSILON,
                    "an unexpected volume reached the receiver: {level}"
                );
            }
        }

        // Replacement settlement: after saturation a new volume and seek are
        // admitted, delivered, and truthfully cached.
        output.set_volume(0.9);
        assert!(
            (output.volume() - 0.9).abs() < f64::EPSILON,
            "post-overload volume must be admitted and cached"
        );
        output.seek_to(7_777);
        assert!(
            wait_for(|| {
                let actions = shared.actions();
                actions
                    .iter()
                    .any(|action| matches!(action, Action::Volume(level) if (*level - 0.9).abs() < f64::EPSILON))
                    && actions
                        .iter()
                        .any(|action| matches!(action, Action::Seek(7_777)))
            }),
            "receiver received the replacement volume and seek"
        );

        // Stop retains reserved admission and settles after saturation.
        output.stop();
        assert!(
            wait_for(|| shared
                .actions()
                .iter()
                .any(|action| matches!(action, Action::Stop(_)))),
            "stop settled after saturation"
        );
    }

    /// The residual-refusal case at the reservation boundary: with the
    /// ordinary admission line saturated and the reserved final-intent space
    /// occupied by a seek and a volume, an incoming toggle has no supersable
    /// intent and is truthfully refused. The refusal must stay off the
    /// UI-terminal event stream, must not disturb the reported playback
    /// state, and must never reach the receiver — while the admitted final
    /// volume is delivered, so the cached level and the level the device
    /// actually holds stay identical.
    #[test]
    fn held_transport_residual_refusal_is_truthful_and_final_volume_matches_reality() {
        let shared = FakeShared::new();
        let (event_tx, events) = async_channel::unbounded();
        let mut output = ChromecastOutput::new_with_fake_transport(&shared, event_tx, 0.25);

        output.load_uri("https://music.test/track.flac");
        assert!(
            wait_for(|| shared
                .actions()
                .iter()
                .any(|action| matches!(action, Action::Point(Point::Load)))),
            "worker completed the load"
        );
        assert!(
            wait_for(|| output.state() == PlayerState::Playing),
            "load settled into Playing"
        );
        let stable_state = output.state();

        let (entered, release) = shared.install_gate(Point::Pause);
        output.pause();
        entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("worker entered the held pause");

        // Fill the ordinary admission line exactly, then occupy the reserved
        // final-intent space with the newest seek and volume. The volume is
        // admitted, so the cache publishes it — and the receiver will really
        // hold that level.
        for _ in 0..MAX_PENDING_WORKER_COMMANDS
            - reserved_final_intent_slots(MAX_PENDING_WORKER_COMMANDS)
        {
            output.pause();
        }
        output.seek_to(1_000);
        output.set_volume(0.75);
        assert!(
            (output.volume() - 0.75).abs() < f64::EPSILON,
            "admitted final volume must be published as cached state"
        );

        // The deque is full with no supersable intent, so a toggle is
        // truthfully refused: the reported state keeps describing the
        // playback the device is actually performing.
        output.toggle_play_pause();
        assert_eq!(
            output.state(),
            stable_state,
            "refusal must not disturb the reported playback state"
        );

        // Refusals stay off the player event stream (see the retained-intent
        // test: an Error event is terminal in the UI).
        let saturation_errors: Vec<String> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                PlayerEvent::Error { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert!(
            saturation_errors.is_empty(),
            "saturation must not emit UI-terminal overload events: {saturation_errors:?}"
        );

        // The admitted final intent reaches the receiver: the cached level
        // and the delivered level are the same. The refused toggle never
        // surfaces as a playback-control point beyond the held and queued
        // pauses.
        release.send(()).expect("release the held pause");
        assert!(
            wait_for(|| {
                output.worker_tx.pending_len() == 0
                    && shared
                        .actions()
                        .iter()
                        .any(|action| matches!(action, Action::Seek(1_000)))
                    && shared.actions().iter().any(|action| {
                        matches!(
                            action,
                            Action::Volume(level) if (*level - 0.75).abs() < f64::EPSILON
                        )
                    })
            }),
            "receiver received the admitted final seek and volume"
        );
        let pause_points = shared
            .actions()
            .iter()
            .filter(|action| matches!(action, Action::Point(Point::Pause)))
            .count();
        let play_points = shared
            .actions()
            .iter()
            .filter(|action| matches!(action, Action::Point(Point::Play)))
            .count();
        assert_eq!(
            pause_points,
            MAX_PENDING_WORKER_COMMANDS + 1
                - reserved_final_intent_slots(MAX_PENDING_WORKER_COMMANDS),
            "the held pause and the admitted flood must reach the receiver"
        );
        assert_eq!(
            play_points, 0,
            "the refused toggle must not reach the receiver"
        );

        // A later volume under a quiet ingress is admitted, delivered, and
        // truthfully cached.
        output.set_volume(0.9);
        assert!(
            (output.volume() - 0.9).abs() < f64::EPSILON,
            "post-overload volume must be admitted and cached"
        );
        assert!(
            wait_for(|| {
                shared
                .actions()
                .iter()
                .any(|action| matches!(action, Action::Volume(level) if (*level - 0.9).abs() < f64::EPSILON))
            }),
            "receiver received the replacement volume"
        );
    }

    #[test]
    fn worker_ingress_preserves_exact_fifo_below_capacity() {
        let (tx, rx) = worker_command_channel(8);
        let owner = queue_test_owner(1);
        for kind in [
            CommandKind::Seek(1_000),
            CommandKind::Seek(2_000),
            CommandKind::Volume(0.25),
            CommandKind::Pause,
        ] {
            assert_eq!(
                tx.enqueue(WorkerCommand { owner, kind }),
                WorkerEnqueueOutcome::Enqueued
            );
        }
        assert_eq!(tx.pending_len(), 4);

        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN).expect("first seek").kind,
            CommandKind::Seek(1_000)
        ));
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN).expect("second seek").kind,
            CommandKind::Seek(2_000)
        ));
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN).expect("volume").kind,
            CommandKind::Volume(0.25)
        ));
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN).expect("pause").kind,
            CommandKind::Pause
        ));
    }

    #[test]
    fn saturated_worker_ingress_coalesces_transient_runs_without_crossing_barriers() {
        let (tx, rx) = worker_command_channel(6);
        let owner = queue_test_owner(1);
        for kind in [
            CommandKind::Pause,
            CommandKind::Play,
            CommandKind::Seek(1_000),
            CommandKind::Seek(2_000),
            CommandKind::Volume(0.10),
            CommandKind::Volume(0.90),
        ] {
            assert_eq!(
                tx.enqueue(WorkerCommand { owner, kind }),
                WorkerEnqueueOutcome::Enqueued
            );
        }
        assert_eq!(tx.pending_len(), 6);

        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Seek(3_000),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        assert!(tx.pending_len() <= 6);

        // Only the newest member of each adjacent run survives; the barrier
        // controls keep their position and a trailing seek is retained. The
        // two non-transient commands fit the ordinary admission line, so the
        // fill reaches full capacity and the trailing seek forces the
        // adjacent runs to coalesce.
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN)
                .expect("pause barrier")
                .kind,
            CommandKind::Pause
        ));
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN).expect("play barrier").kind,
            CommandKind::Play
        ));
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN)
                .expect("coalesced seek run")
                .kind,
            CommandKind::Seek(2_000)
        ));
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN)
                .expect("coalesced volume run")
                .kind,
            CommandKind::Volume(0.90)
        ));
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN)
                .expect("newest trailing seek")
                .kind,
            CommandKind::Seek(3_000)
        ));
    }

    #[test]
    fn saturated_worker_ingress_evicts_oldest_transient_for_latest_intent() {
        let (tx, rx) = worker_command_channel(4);
        let owner = queue_test_owner(1);
        for kind in [
            CommandKind::Pause,
            CommandKind::Seek(1_000),
            CommandKind::Volume(0.10),
            CommandKind::Seek(2_000),
        ] {
            assert_eq!(
                tx.enqueue(WorkerCommand { owner, kind }),
                WorkerEnqueueOutcome::Enqueued
            );
        }
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Seek(3_000),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        assert_eq!(tx.pending_len(), 4);

        // The interleaved kinds leave no adjacent same-kind run for
        // compaction to relieve, so the incoming seek can only be admitted by
        // superseding the older same-kind instance ahead of it.
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN)
                .expect("pause retained")
                .kind,
            CommandKind::Pause
        ));
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN)
                .expect("volume retained")
                .kind,
            CommandKind::Volume(0.10)
        ));
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN)
                .expect("superseded seek run keeps its newest member")
                .kind,
            CommandKind::Seek(2_000)
        ));
        assert!(matches!(
            rx.recv_timeout(EXPECTED_WITHIN)
                .expect("latest seek retained")
                .kind,
            CommandKind::Seek(3_000)
        ));
    }

    #[test]
    fn saturated_ingress_refuses_non_transient_yet_reserves_stop_and_shutdown() {
        let (tx, _rx) = worker_command_channel(3);
        let owner = queue_test_owner(1);
        // The ordinary admission line is capacity minus the reserved
        // final-intent slots: with capacity 3, two non-transient commands
        // fill it.
        for kind in [CommandKind::Pause, CommandKind::Toggle] {
            assert_eq!(
                tx.enqueue(WorkerCommand { owner, kind }),
                WorkerEnqueueOutcome::Enqueued
            );
        }

        // At the saturated ordinary line a non-transient command with no
        // supersable intent is reported explicitly rather than silently
        // discarded.
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Play,
            }),
            WorkerEnqueueOutcome::Saturated
        );
        // The line stays saturated for further non-transient commands.
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Toggle,
            }),
            WorkerEnqueueOutcome::Saturated
        );

        // Reserved lifecycle controls share the epoch with the backlog, so
        // only reserved admission can make room for them.
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Stop,
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        assert!(tx.pending_len() <= 3);
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Shutdown,
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        assert!(tx.pending_len() <= 3);
    }

    /// Refinement reproduction: the saturated path previously evicted the
    /// oldest transient without proving that a later same-kind intent
    /// superseded it. A lone final Volume could be silently dropped for an
    /// unrelated Seek, and an incoming Volume could evict itself while still
    /// reporting `Enqueued`.
    #[test]
    fn saturated_ingress_keeps_sole_final_intent_and_reports_overload() {
        let owner = queue_test_owner(1);
        let capacity = MAX_PENDING_WORKER_COMMANDS;

        // Trace 1: a lone Volume behind a full run of non-transient Pause
        // commands must survive an incoming Seek, which is admitted into the
        // reserved final-intent space; only a control with no supersable
        // intent is truthfully refused.
        let (tx, rx) = worker_command_channel(capacity);
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Volume(0.25),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        for _ in 0..capacity - 3 {
            assert_eq!(
                tx.enqueue(WorkerCommand {
                    owner,
                    kind: CommandKind::Pause,
                }),
                WorkerEnqueueOutcome::Enqueued
            );
        }
        // The ordinary admission line is now exactly full.
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Pause,
            }),
            WorkerEnqueueOutcome::Saturated
        );
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Seek(9_000),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        // A saturated line with no supersable intent is reported explicitly
        // rather than silently discarded.
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Toggle,
            }),
            WorkerEnqueueOutcome::Saturated
        );
        assert_eq!(tx.pending_len(), capacity - 1);

        let mut retained_volume = 0;
        let mut retained_seek = 0;
        while let Some(command) = rx.pop_pending() {
            match command.kind {
                CommandKind::Volume(_) => retained_volume += 1,
                CommandKind::Seek(_) => retained_seek += 1,
                _ => {}
            }
        }
        assert_eq!(retained_volume, 1, "the only final volume intent was lost");
        assert_eq!(retained_seek, 1, "the reserved final seek intent was lost");

        // Trace 2: an incoming Volume with the ordinary line saturated still
        // lands in the reserved final-intent space, while flood overflow is
        // refused instead of evicting itself and reporting `Enqueued`.
        let (tx, rx) = worker_command_channel(capacity);
        for _ in 0..capacity - 2 {
            assert_eq!(
                tx.enqueue(WorkerCommand {
                    owner,
                    kind: CommandKind::Pause,
                }),
                WorkerEnqueueOutcome::Enqueued
            );
        }
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Pause,
            }),
            WorkerEnqueueOutcome::Saturated
        );
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Volume(0.75),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        assert_eq!(tx.pending_len(), capacity - 1);
        let mut retained_volume = 0;
        while let Some(command) = rx.pop_pending() {
            match command.kind {
                CommandKind::Volume(_) => retained_volume += 1,
                CommandKind::Pause => {}
                _ => panic!("unexpected kind retained"),
            }
        }
        assert_eq!(retained_volume, 1);
    }

    /// Mixed seek/volume saturation: an incoming control releases a slot by
    /// superseding the oldest supersable transient, so the retained queue
    /// stays bounded and settles at the latest seek AND the latest volume.
    /// Neither the incoming command nor the sole final value of either kind
    /// may be discarded.
    #[test]
    fn saturated_ingress_preserves_latest_seek_and_volume_together() {
        let (tx, rx) = worker_command_channel(4);
        let owner = queue_test_owner(1);
        for kind in [
            CommandKind::Volume(0.25),
            CommandKind::Pause,
            CommandKind::Seek(1_000),
        ] {
            assert_eq!(
                tx.enqueue(WorkerCommand { owner, kind }),
                WorkerEnqueueOutcome::Enqueued
            );
        }
        // Ordinary commands stop once the deque holds capacity minus the
        // reserved final-intent slots: the queued transients already push the
        // deque past the ordinary line, so Play is refused truthfully.
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Play,
            }),
            WorkerEnqueueOutcome::Saturated
        );

        // The incoming volume lands in the reserved final-intent space, and
        // the incoming seek is admitted by superseding the oldest supersable
        // transient — the obsolete volume ahead of it — so no control is
        // discarded while claiming success.
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Volume(0.90),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Seek(2_000),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        assert_eq!(tx.pending_len(), 4);

        let mut drained = Vec::new();
        while let Some(command) = rx.pop_pending() {
            drained.push(command.kind);
        }
        let volumes: Vec<f64> = drained
            .iter()
            .filter_map(|kind| match kind {
                CommandKind::Volume(level) => Some(*level),
                _ => None,
            })
            .collect();
        let seeks: Vec<u64> = drained
            .iter()
            .filter_map(|kind| match kind {
                CommandKind::Seek(position) => Some(*position),
                _ => None,
            })
            .collect();
        assert_eq!(volumes, vec![0.90], "latest volume intent was lost");
        assert_eq!(
            seeks,
            vec![1_000, 2_000],
            "retained seek run must settle at the latest position"
        );
    }

    /// End-to-end saturation on the real Cast worker held inside the fake
    /// transport. While the ordinary admission line is saturated by a
    /// non-transient flood, the newest seek and volume intents are admitted
    /// into the reserved final-intent slots and delivered, while controls
    /// with no safe superseding intent are reported `Saturated` instead of
    /// being reported `Enqueued` and dropped. The receiver must settle on the
    /// latest seek and volume intent.
    #[test]
    fn slow_receiver_keeps_final_seek_and_volume_intent_under_saturation() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        shared.clear_actions();
        let _ = harness.events();

        // Hold the worker on its first seek so the rest of the ingress backs up.
        let (entered, release) = shared.install_gate(Point::Seek);
        assert_eq!(
            harness.tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Seek(0),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("fake Cast transport held the first seek");

        // Fill the ordinary admission line exactly with non-transient Pause
        // commands: capacity minus the two reserved final-intent slots. The
        // held seek does not occupy a queue slot — the worker is already
        // processing it.
        for _ in 0..MAX_PENDING_WORKER_COMMANDS
            - reserved_final_intent_slots(MAX_PENDING_WORKER_COMMANDS)
        {
            assert_eq!(
                harness.tx.enqueue(WorkerCommand {
                    owner,
                    kind: CommandKind::Pause,
                }),
                WorkerEnqueueOutcome::Enqueued
            );
        }
        assert_eq!(
            harness.tx.pending_len(),
            MAX_PENDING_WORKER_COMMANDS - reserved_final_intent_slots(MAX_PENDING_WORKER_COMMANDS),
            "the retained Cast control ingress must stay bounded"
        );

        // Flood overflow with no supersable intent is refused truthfully.
        assert_eq!(
            harness.tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Pause,
            }),
            WorkerEnqueueOutcome::Saturated
        );

        // The newest volume and seek are admitted into the reserved
        // final-intent space even while the ordinary line is saturated.
        assert_eq!(
            harness.tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Volume(0.90),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        assert_eq!(
            harness.tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Seek(9_000),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        // A non-transient control with no safe superseding intent is refused
        // truthfully rather than reporting a false `Enqueued`.
        assert_eq!(
            harness.tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Toggle,
            }),
            WorkerEnqueueOutcome::Saturated
        );
        assert!(
            harness.tx.pending_len() <= MAX_PENDING_WORKER_COMMANDS,
            "retained Cast control ingress exceeded its bound"
        );

        release.send(()).expect("release held seek");
        // Let the unbounded flood drain before fencing: a fence enqueued while
        // the queue is still full would itself be legitimately refused.
        let drain_deadline = Instant::now() + EXPECTED_WITHIN;
        while harness.tx.pending_len() > 0 && Instant::now() < drain_deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(harness.tx.pending_len(), 0, "held ingress did not drain");
        harness.fence(owner);

        let actions = shared.actions();
        let volumes: Vec<f64> = actions
            .iter()
            .filter_map(|action| match action {
                Action::Volume(level) => Some(*level),
                _ => None,
            })
            .collect();
        assert_eq!(
            volumes,
            vec![0.90],
            "the worker must settle at the latest volume intent"
        );
        let seeks: Vec<u64> = actions
            .iter()
            .filter_map(|action| match action {
                Action::Seek(position) => Some(*position),
                _ => None,
            })
            .collect();
        assert_eq!(
            seeks,
            vec![0, 9_000],
            "the worker must settle at the latest seek intent"
        );
        harness.shutdown();
    }

    #[test]
    fn newer_epoch_purges_backlog_and_late_old_work_cannot_reenter() {
        let (tx, rx) = worker_command_channel(4);
        let old = queue_test_owner(1);
        for kind in [
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/old".to_string(),
                volume: 0.5,
            },
            CommandKind::Seek(1_000),
            CommandKind::Seek(2_000),
        ] {
            assert_eq!(
                tx.enqueue(WorkerCommand { owner: old, kind }),
                WorkerEnqueueOutcome::Enqueued
            );
        }

        let replacement = queue_test_owner(2);
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner: replacement,
                kind: CommandKind::Stop,
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        assert_eq!(tx.pending_len(), 1);
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner: old,
                kind: CommandKind::Toggle,
            }),
            WorkerEnqueueOutcome::Superseded
        );
        assert_eq!(tx.pending_len(), 1);

        let command = rx.recv_timeout(EXPECTED_WITHIN).expect("replacement stop");
        assert_eq!(command.owner.epoch, replacement.epoch);
        assert!(matches!(command.kind, CommandKind::Stop));
    }

    #[test]
    fn worker_ingress_reports_a_dropped_receiver_without_buffering() {
        let (tx, rx) = worker_command_channel(4);
        drop(rx);
        assert_eq!(
            tx.enqueue(WorkerCommand {
                owner: queue_test_owner(1),
                kind: CommandKind::Pause,
            }),
            WorkerEnqueueOutcome::Disconnected
        );
        assert_eq!(tx.pending_len(), 0);
    }

    /// End-to-end bound on the real Cast worker: hold a command in the fake
    /// Cast transport so seek/volume intent accumulates, flood far past
    /// capacity, and confirm the retained backlog stays within the ceiling
    /// while the newest intent and the reserved stop/replacement/shutdown
    /// paths still settle.
    #[test]
    fn slow_receiver_bounds_flooded_control_queue_and_still_settles() {
        let shared = FakeShared::new();
        let harness = Harness::new(Arc::clone(&shared));
        let owner = harness.next_owner(1);
        harness.send(
            owner,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/a".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(owner);
        shared.clear_actions();
        let _ = harness.events();

        // Phase 1: block the worker inside the fake transport on the first
        // seek, flood seeks behind it, and prove the newest intent survives
        // inside the bound.
        let (entered, release) = shared.install_gate(Point::Seek);
        assert_eq!(
            harness.tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Seek(0),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("fake Cast transport held the first seek");
        for position in 1..500_u64 {
            assert_eq!(
                harness.tx.enqueue(WorkerCommand {
                    owner,
                    kind: CommandKind::Seek(position),
                }),
                WorkerEnqueueOutcome::Enqueued
            );
        }
        assert!(
            harness.tx.pending_len() <= MAX_PENDING_WORKER_COMMANDS,
            "retained Cast control ingress exceeded its bound"
        );

        release.send(()).expect("release held seek");
        harness.fence(owner);
        let seeks: Vec<u64> = shared
            .actions()
            .iter()
            .filter_map(|action| match action {
                Action::Seek(position) => Some(*position),
                _ => None,
            })
            .collect();
        assert!(
            seeks.len() <= MAX_PENDING_WORKER_COMMANDS + 1,
            "the worker applied more than the retention bound plus the in-flight command"
        );
        assert_eq!(seeks.last().copied(), Some(499));

        // Phase 2: a held receiver cannot pin Stop — a newer epoch purges the
        // obsolete backlog immediately and the stop still settles.
        shared.clear_actions();
        let (entered, release) = shared.install_gate(Point::Volume);
        assert_eq!(
            harness.tx.enqueue(WorkerCommand {
                owner,
                kind: CommandKind::Volume(0.5),
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        entered
            .recv_timeout(EXPECTED_WITHIN)
            .expect("fake Cast transport held the first volume");
        for _ in 0..500_u64 {
            assert_eq!(
                harness.tx.enqueue(WorkerCommand {
                    owner,
                    kind: CommandKind::Volume(0.6),
                }),
                WorkerEnqueueOutcome::Enqueued
            );
        }
        let stop = harness.next_owner(2);
        assert_eq!(
            harness.tx.enqueue(WorkerCommand {
                owner: stop,
                kind: CommandKind::Stop,
            }),
            WorkerEnqueueOutcome::Enqueued
        );
        assert_eq!(
            harness.tx.pending_len(),
            1,
            "replacement epoch must purge the obsolete backlog"
        );
        release.send(()).expect("release held volume");
        harness.fence(stop);
        assert!(harness.events().iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged {
                generation,
                state: PlayerState::Stopped
            } if *generation == PlayerEventGeneration::from_raw(2)
        )));

        // Phase 3: a replacement load still settles after the flood.
        let replacement = harness.next_owner(3);
        harness.send(
            replacement,
            CommandKind::Load {
                media: test_load_media(),
                uri: "https://music.test/b".to_string(),
                volume: 0.5,
            },
        );
        harness.fence(replacement);
        assert!(harness.events().iter().any(|event| matches!(
            event,
            PlayerEvent::StateChanged {
                generation,
                state: PlayerState::Playing
            } if *generation == PlayerEventGeneration::from_raw(3)
        )));

        // Phase 4: shutdown drains and joins even with intent still queued.
        for _ in 0..500_u64 {
            let _ = harness.tx.enqueue(WorkerCommand {
                owner: replacement,
                kind: CommandKind::Seek(0),
            });
        }
        harness.shutdown();
    }
}
