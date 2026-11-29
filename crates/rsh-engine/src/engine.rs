//! `WheelEngine` — the 200 Hz engine task (B1 / SW-R3.1).
//!
//! One `tokio` task owns the [`ProcessingPipeline`], the
//! [`SequenceTracker`], the [`Watchdog`], the [`PingTracker`] and the
//! [`EngineMetrics`], and ticks every 5 ms on a
//! [`tokio::time::interval`] (missed ticks are skipped, never caught
//! up in a burst). Each tick it:
//!
//! 1. drains status packets (see below) and ping replies;
//! 2. sends a ping request every second, if a [`PingSender`] is
//!    configured, and drops ping rounds older than 500 ms;
//! 3. reconnects the source every 2 s after a drop, if a
//!    [`SourceFactory`] is configured;
//! 4. drains the source, processing **every** queued frame in
//!    arrival order (H-1 multi-frame drain, bounded to
//!    `MAX_FRAMES_PER_TICK` frames per tick — frames past the cap
//!    stay queued for the next tick, never dropped);
//! 5. runs the sequence check (duplicates dropped silently, gaps
//!    counted), ticks the watchdog, runs the pipeline, and sends the
//!    output — or [`OutputState::neutral()`] when the watchdog
//!    reports stale data.
//!
//! The loop never dies: a failing sink, a dropped source, a duplicate
//! or out-of-order frame, or a stale watchdog all degrade to counted
//! events plus neutral output while the loop keeps ticking.
//!
//! # Status packets and ping replies — channels, not methods
//!
//! [`WheelEngine::run`] takes ownership of the engine, so a caller
//! cannot drive a `&mut self` method while the loop runs. Status
//! packets and ping replies therefore arrive on bounded `mpsc`
//! channels handed out before `run`: [`WheelEngine::status_sender`]
//! and [`WheelEngine::ping_reply_sender`]. The engine drains both
//! channels once per tick. A status packet updates the sequence
//! tracker's board counters (`seqGap`/`txFail`) and the metrics.
//! (v2.0.19: the old `btnsEx` merge is gone - buttons 32-63 were
//! deleted with the buttons/encoders cleanup.) A ping reply is fed to the
//! [`PingTracker`] and its measurement recorded in the metrics.
//!
//! # Stopping
//!
//! [`WheelEngine::stop`] (or [`StopHandle::stop`], obtained from
//! [`WheelEngine::stop_handle`] before `run` consumes the engine)
//! sets a `watch` flag. `run` notices it on the next tick at the
//! latest — even when the source is stuck forever, because the source
//! is only ever polled with a zero timeout and never awaited — and
//! returns an [`EngineReport`] with the final counters and metrics.
//! As a last act it makes a best-effort neutral send, so the output
//! is left parked, not frozen on the last live state.

use std::error::Error;
use std::fmt::{Display, Formatter};
use std::future::Future;
use std::time::{Duration, Instant};

use rsh_protocol::ping::PingFrame;
use rsh_protocol::stream::{StatusPacket, StreamFrame};
use tokio::sync::{mpsc, watch};
use tokio::time::{MissedTickBehavior, interval, timeout};

use crate::metrics::EngineMetrics;
use crate::ping_client::PingTracker;
use crate::pipeline::{DT_S, OutputState, PipelinePlan, ProcessingPipeline};
use crate::sequence::{SeqDecision, SequenceTracker};
use crate::watchdog::Watchdog;

/// Tick period: 5 ms = 200 Hz (SW-R3.1).
pub const TICK_INTERVAL: Duration = Duration::from_millis(5);
/// Parked tick period (DS-31): 100 ms = 10 Hz, while no source is
/// live. The engine still drains plan/status/ping, sends the 1 s
/// ping, and retries a reconnect on schedule — it just stops waking
/// 200×/s to do nothing. Restored to 5 ms the moment a source is
/// live again.
pub const PARKED_TICK_INTERVAL: Duration = Duration::from_millis(100);
/// How long the engine tolerates frame silence before it parks the
/// 200 Hz tick (R2-39 / DS-31): 2 s without a frame is not a live
/// stream, even when the source object still exists — a board that
/// stopped streaming used to keep the engine ticking 200 Hz idle
/// forever (a parked tick still drains the source, so a resumed
/// stream is picked up within one parked tick).
pub const FRAME_SILENCE_PARK_AFTER: Duration = Duration::from_secs(2);
/// Reconnect cadence after the source drops: try again every 2 s.
pub const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);
/// Ping cadence: one NTP-style ping request per second.
pub const PING_INTERVAL: Duration = Duration::from_secs(1);
/// Expected stream-frame spacing in µs (250 Hz, v2.0.22 C2 — was
/// 5 ms / 200 Hz), the baseline for the inter-arrival jitter
/// metric. At 250 Hz the board timestamps are 4000 µs apart: with
/// the old 5000 µs baseline a perfectly steady stream read a false
/// ~1000 µs jitter floor.
pub const EXPECTED_FRAME_INTERVAL_US: u32 = 4_000;

/// Windows timer-resolution guard: the 200 Hz loop ticks on a
/// `tokio::time::interval(5 ms)`, but Windows timers (and
/// `std::thread::sleep`) only resolve to the OS timer period —
/// ~15.6 ms by default — so the loop would tick at ~64 Hz instead
/// of 200 Hz (release dry run #6: idle rate measured 73 Hz on the
/// Windows runner and the `loop_hz > 150` assertion failed, while
/// the same test passes on Linux). While the engine runs, request
/// 1 ms resolution with `timeBeginPeriod(1)` (winmm — the standard
/// mechanism games and media apps use) and release it on drop with
/// the matching `timeEndPeriod(1)`. No-op off Windows.
#[cfg(windows)]
struct TimerResolutionGuard;
#[cfg(windows)]
impl TimerResolutionGuard {
    fn acquire() -> Self {
        // SAFETY: `timeBeginPeriod(1)` is a plain winmm call with a
        // valid period (1 ms is the minimum); the result only reports
        // failure, the call itself cannot fault. The matching
        // `timeEndPeriod(1)` runs in `Drop` below.
        let _ = unsafe { windows::Win32::Media::timeBeginPeriod(1) };
        Self
    }
}
#[cfg(windows)]
impl Drop for TimerResolutionGuard {
    fn drop(&mut self) {
        // SAFETY: paired with the `timeBeginPeriod(1)` in `acquire`.
        let _ = unsafe { windows::Win32::Media::timeEndPeriod(1) };
    }
}
#[cfg(not(windows))]
struct TimerResolutionGuard;
#[cfg(not(windows))]
impl TimerResolutionGuard {
    fn acquire() -> Self {
        Self
    }
}

/// Signed inter-arrival delta (µs) between two board timestamps
/// (`u32` µs, wraps every ~71.6 min).
///
/// A reordered arrival lands *behind* the previous timestamp, so
/// the wrapping `u32` delta is huge (near 2³²) although the real
/// jump is small and negative. Splitting at half the `u32` range
/// tells the two apart: a legitimate forward jump can never reach
/// it (the watchdog fires after 250 ms of silence), while a
/// reordered jump sits just below 2³². Reading the raw wrapping
/// delta as an unsigned gap recorded a near-2³² µs jitter
/// sample in `chaos-net`; the signed reading
/// keeps it at the true ~15 000 µs.
#[must_use]
pub fn signed_timestamp_delta_us(new: u32, old: u32) -> i64 {
    let delta = new.wrapping_sub(old);
    if delta > u32::MAX / 2 {
        // Backward jump of (2³² − delta) µs.
        -i64::from(u32::MAX - delta + 1)
    } else {
        i64::from(delta)
    }
}

/// Inter-arrival jitter (µs) for one timestamp step: the distance
/// of the signed delta from the expected 4 ms spacing (250 Hz,
/// v2.0.22 C2). Never overflows: the signed delta keeps reordered
/// arrivals small.
#[must_use]
pub fn inter_arrival_jitter_us(new: u32, old: u32) -> u64 {
    let delta = signed_timestamp_delta_us(new, old);
    delta.abs_diff(i64::from(EXPECTED_FRAME_INTERVAL_US))
}
/// Capacity of the status-packet channel (bounded; unbounded never).
const STATUS_CHANNEL_CAPACITY: usize = 16;
/// Capacity of the ping-reply channel (bounded; unbounded never).
const PING_REPLY_CHANNEL_CAPACITY: usize = 8;
/// Max stream frames drained (and processed) in one 5 ms tick (H-1:
/// multi-frame drain).
///
/// The nominal load is 1 frame/tick. A delayed tick can find 2+
/// frames queued; draining them all instead of keeping only the
/// latest is what removes the ~3.5% coalesced loss. The cap bounds
/// the worst-case tick work: 32 frames clear 160 ms of backlog per
/// tick, and frames past the cap stay queued for the next tick —
/// deferred, never dropped — so the cap cannot reintroduce
/// coalescing, it only bounds drain latency.
const MAX_FRAMES_PER_TICK: usize = 32;
/// Newest frames kept per tick (F8, v2.0.21): when a burst arrives
/// (Wi-Fi stall + catch-up, or double-send), the pipeline only ever
/// outputs the LAST processed frame — processing 30 stale frames to
/// reach the same output is wasted work. The drain keeps the newest
/// 4 and drops the older ones as stale (counted in
/// `stale_dropped`); the sequence gap the next accepted frame
/// records is the honest PC-side loss for them. 4 (not 1) so a
/// press/release edge pair straddling the trim boundary is not
/// silently swallowed.
const KEEP_NEWEST_FRAMES: usize = 4;
/// Maximum age of a `btnsEx` value without a status-packet refresh
/// (HID P2-3): the extended packet arrives at ~1 Hz, so 2 s without
/// one means the source is gone — the value must age out instead of
/// holding a stale press forever.
/// Max status packets drained per tick (L-1: 2× the 16-slot channel
/// capacity — a racing producer cannot make one tick drain
/// unboundedly).
const MAX_STATUS_PER_TICK: usize = 2 * STATUS_CHANNEL_CAPACITY;
/// Max ping replies drained per tick (L-1: 2× the 8-slot channel
/// capacity).
const MAX_PING_REPLIES_PER_TICK: usize = 2 * PING_REPLY_CHANNEL_CAPACITY;

/// What woke the run loop (F5 event-driven output, v2.0.21) —
/// see [`WheelEngine::wait_wake`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Wake {
    /// The 5 ms tick (or the parked sleep) fired.
    Tick,
    /// A frame arrived at the source (already stored in
    /// `pending_frame` for the next drain).
    Frame,
    /// The source dropped (`next_frame` returned [`None`]).
    SourceDropped,
    /// Stop was requested.
    Stop,
}

/// Source of decoded stream frames for the engine.
///
/// Implementations are polled once per tick with a zero timeout and
/// the poll future may be dropped while pending, so `next_frame`
/// must be cancellation-safe (a channel `recv` is; a future that
/// loses data when dropped is not).
pub trait PacketSource: Send {
    /// Await the next frame. Returning [`None`] means the source
    /// dropped or closed; the engine then retries a reconnect (when a
    /// [`SourceFactory`] is configured) or parks until stopped.
    ///
    /// Written as an `impl Future` return rather than `async fn`:
    /// the `Send` bound on the future is what keeps the engine
    /// `Send` (and therefore spawnable), and `async fn` in a trait
    /// cannot carry that bound.
    fn next_frame(&mut self) -> impl std::future::Future<Output = Option<StreamFrame>> + Send;

    /// Non-blocking drain of one queued status packet, if the source
    /// carries one (H1 condition 12: the status pump). The default
    /// returns [`None`] — sources without a status channel (the
    /// channel-backed test source) simply have no status to pump. UDP
    /// and serial transports override this with their status channel;
    /// the forwarder drains it after every stream frame so board loss
    /// counters and `btnsEx` reach the engine.
    fn try_next_status(&mut self) -> Option<StatusPacket> {
        None
    }
}

/// Builds a fresh [`PacketSource`] after the previous one dropped.
///
/// The engine calls this at most once per [`RECONNECT_INTERVAL`]
/// while it has no source. The call runs on a blocking thread
/// (L7: [`tokio::task::spawn_blocking`]), so it may open a serial
/// port or do discovery without blocking the 200 Hz tick — but it
/// must still be cancellation-safe in the sense that a panic in the
/// factory loses the factory and parks the engine.
pub trait SourceFactory: Send {
    /// The source type this factory builds. It must be the same type
    /// the engine was constructed with: [`PacketSource`] uses an
    /// `async fn`, which is not `dyn`-compatible on stable Rust, so
    /// the engine is generic over the source type and the factory
    /// names it here instead of boxing it.
    type Source: PacketSource;

    /// Build a fresh source. Returns [`None`] when no source is
    /// available yet; the engine retries after
    /// [`RECONNECT_INTERVAL`].
    fn create_source(&mut self) -> Option<Self::Source>;
}

/// Sink for processed output states (an output backend in Phases G,
/// a recording mock in tests).
///
/// `send` is synchronous: output calls have a sub-100 µs budget
/// (SW-R3.1) and must never block the 200 Hz loop.
pub trait OutputSink: Send {
    /// Send one output state to the backend.
    ///
    /// # Errors
    ///
    /// Returns [`SinkError`] when the backend refuses the state. The
    /// engine counts the error, falls back to neutral, and keeps
    /// ticking — a sink error never kills the loop.
    fn send(&mut self, state: &OutputState) -> Result<(), SinkError>;

    /// Send one output state with the engine's live per-tick metrics
    /// (H1 condition 11: the per-tick metrics outlet). The default
    /// implementation ignores the metrics and delegates to
    /// [`send`](Self::send), so existing sinks keep working; a sink
    /// that feeds snapshots overrides this to report real jitter /
    /// latency / loss p99s instead of "unmeasured".
    ///
    /// # Errors
    ///
    /// Same as [`send`](Self::send).
    fn send_with_metrics(
        &mut self,
        state: &OutputState,
        _metrics: &EngineMetrics,
    ) -> Result<(), SinkError> {
        self.send(state)
    }
}

/// Sends ping request frames toward the board.
///
/// Best-effort and non-blocking by contract: implementations must
/// never block the 200 Hz loop (a `try_send` on a bounded channel is
/// the intended shape). A ping that never leaves is indistinguishable
/// from a lost reply — the 500 ms timeout covers both, and there is
/// no retry.
pub trait PingSender: Send {
    /// Send one ping request frame toward the board.
    fn send_ping(&mut self, frame: PingFrame);
}

/// [`PingSender`] over a replaceable channel slot (v2.0.22 C5).
///
/// The engine is built once and lives for the app's lifetime, but
/// the forwarder — which owns the ping-request receiver — is torn
/// down and rebuilt on every Connect/Disconnect. The supervisor
/// installs a fresh request sender into the shared slot on each
/// Connect (and clears it on Disconnect); this sender forwards the
/// engine's 1 Hz requests into whatever slot is live. A missing
/// slot (disconnected) or a full one (forwarder behind) drops the
/// request silently: the engine re-issues every second, and a
/// dropped request is indistinguishable from a lost reply — the
/// 500 ms ping timeout covers both, with no retry.
pub struct SharedPingSender {
    slot: std::sync::Arc<std::sync::Mutex<Option<mpsc::Sender<PingFrame>>>>,
}

impl SharedPingSender {
    /// Build a sender over `slot` (shared with the supervisor,
    /// which installs a fresh request sender on each Connect and
    /// clears it on Disconnect).
    #[must_use]
    pub fn new(slot: std::sync::Arc<std::sync::Mutex<Option<mpsc::Sender<PingFrame>>>>) -> Self {
        Self { slot }
    }
}

impl PingSender for SharedPingSender {
    fn send_ping(&mut self, frame: PingFrame) {
        let Ok(slot) = self.slot.lock() else {
            return;
        };
        if let Some(tx) = slot.as_ref() {
            let _ = tx.try_send(frame);
        }
    }
}

/// Failure from an [`OutputSink`]: the backend refused a state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SinkError {
    /// Short static description of the failure.
    pub message: &'static str,
}

impl SinkError {
    /// Build an error with a static message.
    #[must_use]
    pub const fn new(message: &'static str) -> Self {
        Self { message }
    }
}

impl Display for SinkError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "output sink error: {}", self.message)
    }
}

impl Error for SinkError {}

/// Loop-survival counters, exposed in the [`EngineReport`] that
/// [`WheelEngine::run`] returns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EngineCounters {
    /// Frames accepted by the sequence tracker and run through the
    /// pipeline.
    pub frames_processed: u64,
    /// Frames dropped as duplicates by the sequence tracker
    /// (retransmissions — dropped silently, never processed).
    pub frames_dropped_duplicate: u64,
    /// Failed [`OutputSink::send`] calls. Each failed send counts,
    /// including a failed neutral fallback send.
    pub sink_errors: u64,
    /// Reconnect attempts: one per [`SourceFactory::create_source`]
    /// call after the source dropped.
    pub source_reconnects: u64,
}

/// What [`WheelEngine::run`] returns when the loop stops: the final
/// counters, metrics, and sequence/ping tallies.
#[derive(Clone, Copy, Debug)]
pub struct EngineReport {
    /// Loop-survival counters.
    pub counters: EngineCounters,
    /// Final metrics snapshot (jitter / output-latency / E2E p99s,
    /// loss window, `seqGap`/`txFail` pass-through).
    pub metrics: EngineMetrics,
    /// Packets accepted by the sequence tracker.
    pub sequence_accepted: u64,
    /// Sequences skipped (sum of all gap counts).
    pub sequence_gaps: u64,
    /// Duplicate packets seen by the sequence tracker.
    pub sequence_duplicates: u64,
    /// Times the tracker rebaselined after a board reboot signature.
    pub sequence_rebaselines: u64,
    /// Ping rounds dropped by the 500 ms timeout.
    pub ping_timeouts: u64,
    /// E2E delay (µs) of the most recent accepted ping reply,
    /// [`None`] while unmeasured.
    pub ping_last_delay_us: Option<u64>,
}

/// Cloneable handle for stopping a running engine.
///
/// Obtained from [`WheelEngine::stop_handle`] before `run` consumes
/// the engine; [`WheelEngine::stop`] signals the same flag.
#[derive(Clone, Debug)]
pub struct StopHandle {
    /// Sender side of the stop `watch` channel.
    tx: watch::Sender<bool>,
}

impl StopHandle {
    /// Signal the engine to stop. `run` returns within one tick
    /// (well inside the ~5 s bound), even with a stuck source.
    pub fn stop(&self) {
        let _ = self.tx.send(true);
    }

    /// Whether a stop has been requested.
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        *self.tx.borrow()
    }
}

/// The 200 Hz engine task.
///
/// Owns the pipeline, the sequence tracker, the watchdog, the ping
/// tracker and the metrics. Headless: no transport or output crate
/// is involved — the source, sink, factory and ping sender are all
/// injected traits, so the engine is testable with mocks.
///
/// Generic over the source type `S` because [`PacketSource`] has an
/// `async fn` and is therefore not `dyn`-compatible on stable Rust;
/// the sink, factory and ping sender are boxed traits (their methods
/// are synchronous and `dyn`-compatible).
pub struct WheelEngine<S: PacketSource> {
    /// Per-module processing pipeline.
    pipeline: ProcessingPipeline,
    /// Current frame source, [`None`] while parked after a drop.
    source: Option<S>,
    /// Factory for reconnects after a drop, [`None`] when the engine
    /// parks instead of reconnecting.
    factory: Option<Box<dyn SourceFactory<Source = S> + Send>>,
    /// Output backend.
    sink: Box<dyn OutputSink + Send>,
    /// Ping request sender, [`None`] when ping is disabled.
    ping_sender: Option<Box<dyn PingSender + Send>>,
    /// Reboot-safe sequence tracking.
    sequence: SequenceTracker,
    /// 250 ms stale watchdog.
    watchdog: Watchdog,
    /// NTP-style ping tracker.
    ping: PingTracker,
    /// Metrics (jitter / latency p99s, loss, status counters).
    metrics: EngineMetrics,
    /// Loop-survival counters.
    counters: EngineCounters,
    /// Last output sent (repeated on ticks with no new frame while
    /// the watchdog still reports fresh data).
    last_output: OutputState,
    /// `timestamp_us` of the last processed frame, for the
    /// inter-arrival jitter metric.
    last_frame_ts: Option<u32>,
    /// `uptime_ms` of the last status packet seen, for detecting a
    /// board uptime reset (L8 reboot evidence).
    last_status_uptime_ms: Option<u32>,
    /// A status packet since the last frame showed the board uptime
    /// jumping backwards (reboot evidence, L8); consumed by the next
    /// [`Self::handle_frame`].
    status_uptime_reset: bool,
    /// Monotonic clock origin for ping `t0` timestamps.
    started_at: Instant,
    /// Next instant a ping request is due (first ping immediately).
    next_ping_at: Instant,
    /// Next instant a reconnect may be attempted, [`None`] while a
    /// source is live or no retry is scheduled.
    next_reconnect_at: Option<Instant>,
    /// Receiver for status packets (see [`Self::status_sender`]).
    status_rx: mpsc::Receiver<StatusPacket>,
    /// Sender half of the status channel, cloned out to callers.
    status_tx: mpsc::Sender<StatusPacket>,
    /// Receiver for ping replies (see [`Self::ping_reply_sender`]).
    ping_rx: mpsc::Receiver<PingFrame>,
    /// Sender half of the ping-reply channel, cloned out to callers.
    ping_tx: mpsc::Sender<PingFrame>,
    /// Sender side of the stop `watch` channel.
    stop_tx: watch::Sender<bool>,
    /// Receiver side of the stop `watch` channel.
    stop_rx: watch::Receiver<bool>,
    /// Reused per-tick drain buffer (PERF P2-1): `drain_source`
    /// fills this instead of allocating a fresh `Vec` per tick.
    /// Each frame carries its engine-receipt instant (F4): the
    /// arrival-gap and age-at-output measurements are stamped at
    /// receipt, not at tick time.
    tick_frames: Vec<(StreamFrame, Instant)>,
    /// Frame that woke the run loop (F5): `wait_wake` stores the
    /// frame `next_frame` delivered here instead of dropping it,
    /// and `drain_source` yields it first.
    pending_frame: Option<(StreamFrame, Instant)>,
    /// Receipt instant of the last ACCEPTED frame (F4): the
    /// arrival-gap series and the age-at-output measurement are
    /// anchored here — duplicates never move it (a duplicate
    /// retransmission's arrival would corrupt both series).
    last_accepted_arrival: Option<Instant>,
    /// Receiver for live pipeline plans (L4 pipeline push), [`None`]
    /// when no plan sender is attached. A `watch` channel carries
    /// only the latest plan, so a slider drag that sends ten plans
    /// between ticks applies exactly the newest one — no queue, no
    /// backlog, no stale plan.
    plan_rx: Option<watch::Receiver<PipelinePlan>>,
}

impl<S: PacketSource + 'static> WheelEngine<S> {
    /// Build an engine from a pipeline, a frame source and an output
    /// sink. Ping is disabled and there is no reconnect factory until
    /// [`Self::with_ping_sender`] / [`Self::with_source_factory`]
    /// add them.
    #[must_use]
    pub fn new(pipeline: ProcessingPipeline, source: S, sink: Box<dyn OutputSink + Send>) -> Self {
        let (status_tx, status_rx) = mpsc::channel(STATUS_CHANNEL_CAPACITY);
        let (ping_tx, ping_rx) = mpsc::channel(PING_REPLY_CHANNEL_CAPACITY);
        let (stop_tx, stop_rx) = watch::channel(false);
        let now = Instant::now();
        Self {
            pipeline,
            source: Some(source),
            factory: None,
            sink,
            ping_sender: None,
            sequence: SequenceTracker::new(),
            watchdog: Watchdog::new(),
            ping: PingTracker::new(),
            metrics: EngineMetrics::new(),
            counters: EngineCounters::default(),
            last_output: OutputState::neutral(),
            last_frame_ts: None,
            last_status_uptime_ms: None,
            status_uptime_reset: false,
            started_at: now,
            next_ping_at: now,
            next_reconnect_at: None,
            status_rx,
            status_tx,
            ping_rx,
            ping_tx,
            stop_tx,
            stop_rx,
            plan_rx: None,
            tick_frames: Vec::new(),
            pending_frame: None,
            last_accepted_arrival: None,
        }
    }

    /// Attach a live-plan receiver (L4 pipeline push): the newest
    /// plan on the channel is applied at the start of the next tick
    /// via `set_plan_live` (no filter/ramp reset), so tuning sliders
    /// take effect live without stepping the output.
    #[must_use]
    pub fn with_plan_receiver(mut self, rx: watch::Receiver<PipelinePlan>) -> Self {
        self.plan_rx = Some(rx);
        self
    }

    /// Add a factory for reconnects after the source drops (at most
    /// one attempt per [`RECONNECT_INTERVAL`]). Without a factory the
    /// engine parks after a drop: it keeps ticking and sending
    /// neutral until stopped.
    #[must_use]
    pub fn with_source_factory(
        mut self,
        factory: Box<dyn SourceFactory<Source = S> + Send>,
    ) -> Self {
        self.factory = Some(factory);
        self
    }

    /// Add a sender for the 1 Hz ping requests. Without one, no ping
    /// rounds are started and E2E latency stays unmeasured.
    #[must_use]
    pub fn with_ping_sender(mut self, sender: Box<dyn PingSender + Send>) -> Self {
        self.ping_sender = Some(sender);
        self
    }

    /// Sender for board status packets. The caller (transport, Phase
    /// C) sends decoded [`StatusPacket`]s here; the engine drains
    /// them once per tick and updates the board loss counters, the
    /// metrics, and the `btnsEx` merge value.
    #[must_use]
    pub fn status_sender(&self) -> mpsc::Sender<StatusPacket> {
        self.status_tx.clone()
    }

    /// Sender for ping reply frames. The caller (transport, Phase C)
    /// sends decoded [`PingFrame`] replies here; the engine drains
    /// them once per tick and feeds them to the [`PingTracker`].
    #[must_use]
    pub fn ping_reply_sender(&self) -> mpsc::Sender<PingFrame> {
        self.ping_tx.clone()
    }

    /// Cloneable stop handle for use after `run` consumes the engine
    /// (e.g. from the task that spawned it).
    #[must_use]
    pub fn stop_handle(&self) -> StopHandle {
        StopHandle {
            tx: self.stop_tx.clone(),
        }
    }

    /// Signal the engine to stop. `run` returns within one tick —
    /// well inside the ~5 s bound — even when the source is stuck.
    /// Only usable before `run` consumes the engine; after that, use
    /// the [`StopHandle`] from [`Self::stop_handle`].
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }

    /// Run the 200 Hz loop until stopped, then return the final
    /// [`EngineReport`]. Never panics on bad input and never dies on
    /// a source/sink error: errors are counted, output goes neutral,
    /// and the loop keeps ticking. While no source is live — or the
    /// source has gone silent for 2 s (R2-39) — the loop parks at
    /// 10 Hz (DS-31); the stop watch still wakes it at once, so
    /// `stop()` is never delayed by the parked sleep.
    pub async fn run(mut self) -> EngineReport {
        // Windows timer resolution (see `TimerResolutionGuard`):
        // without it the 5 ms interval ticks at ~64 Hz there.
        // R2-39: the guard is scoped to live-source periods only —
        // it is acquired when frames are fresh and released when the
        // engine parks, so an idle engine stops raising the system
        // timer resolution (a global power/CPU cost).
        let mut timer_guard: Option<TimerResolutionGuard> = None;
        let mut ticker = interval(TICK_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        if !*self.stop_rx.borrow() {
            loop {
                // R2-39: park on frame silence, not source presence
                // — a board that stopped streaming is parked just
                // like a missing one (a parked tick still drains the
                // source, so a resumed stream is picked up within
                // one parked tick).
                let live = self.source_effectively_live(Instant::now());
                if live {
                    if timer_guard.is_none() {
                        timer_guard = Some(TimerResolutionGuard::acquire());
                    }
                    // F5 (v2.0.21): the loop wakes on frame arrival
                    // as well as on the tick — the output no longer
                    // waits up to 5 ms for the next tick boundary.
                    match self.wait_wake(ticker.tick()).await {
                        Wake::Tick | Wake::Frame | Wake::SourceDropped => {
                            self.on_tick().await;
                        }
                        Wake::Stop => break,
                    }
                } else {
                    timer_guard = None;
                    // DS-31: parked — one sleep instead of a 200 Hz
                    // interval. The delay never runs past a due
                    // reconnect (see `parked_tick_delay`). A frame
                    // arriving mid-park still wakes the loop (F5),
                    // so a resumed stream is picked up at once.
                    let delay = self.parked_tick_delay(Instant::now());
                    match self.wait_wake(tokio::time::sleep(delay)).await {
                        Wake::Tick | Wake::Frame | Wake::SourceDropped => {
                            self.on_tick().await;
                        }
                        Wake::Stop => break,
                    }
                }
            }
        }
        self.finish()
    }

    /// Wait for the next wake event (F5 event-driven output): the
    /// tick future, a frame arriving at the source, or stop.
    ///
    /// The source is taken out of `self` for the wait (the frame
    /// future borrows it, and `on_tick` needs `&mut self` — the two
    /// cannot coexist in one `select!`), then restored — except
    /// when `next_frame` returned [`None`], which means the source
    /// dropped: it stays out and a reconnect is scheduled instead.
    /// A frame the wait delivers is stored in `pending_frame`
    /// (never dropped: `next_frame` already consumed it from the
    /// source) with its receipt instant, and `drain_source` yields
    /// it first. `next_frame` must be cancellation-safe (the tick
    /// arm drops the frame future when it wins) — the trait
    /// already requires that for the zero-timeout drain polls.
    async fn wait_wake(&mut self, tick: impl Future) -> Wake {
        let Some(mut source) = self.source.take() else {
            // No source: tick or stop only (a parked engine with a
            // factory still needs its tick for the reconnect).
            let stop = tokio::select! {
                _ = tick => false,
                result = self.stop_rx.changed() => {
                    Self::stop_fired(&result, &self.stop_rx)
                }
            };
            return if stop { Wake::Stop } else { Wake::Tick };
        };
        let wake = tokio::select! {
            _ = tick => Wake::Tick,
            frame = source.next_frame() => match frame {
                Some(frame) => {
                    self.pending_frame = Some((frame, Instant::now()));
                    Wake::Frame
                }
                None => Wake::SourceDropped,
            },
            result = self.stop_rx.changed() => {
                if Self::stop_fired(&result, &self.stop_rx) {
                    Wake::Stop
                } else {
                    Wake::Tick
                }
            }
        };
        match wake {
            Wake::SourceDropped => {
                // The source is gone (not restored): schedule the
                // reconnect the drain would have scheduled on a
                // `None` poll.
                self.next_reconnect_at = Some(Instant::now() + RECONNECT_INTERVAL);
            }
            _ => {
                self.source = Some(source);
            }
        }
        wake
    }

    /// Whether a live source is attached right now (DS-31): the
    /// 200 Hz tick only pays off while frames can arrive.
    fn source_live(&self) -> bool {
        self.source.is_some()
    }

    /// Whether frames arrived recently enough to justify the 200 Hz
    /// tick (R2-39): the watchdog's last-frame clock, with a 2 s
    /// silence bound. Before any frame ever arrives this is false,
    /// so a board-less engine parks immediately instead of ticking
    /// 200 Hz idle forever.
    fn frames_fresh(&self, now: Instant) -> bool {
        self.watchdog
            .last_tick()
            .is_some_and(|last| now.saturating_duration_since(last) < FRAME_SILENCE_PARK_AFTER)
    }

    /// Whether the engine has a live source with fresh frames
    /// (R2-39): the run loop ticks 200 Hz only then; otherwise it
    /// parks at 10 Hz. Parked ticks still drain the source, so a
    /// resumed stream is picked up within one parked tick.
    fn source_effectively_live(&self, now: Instant) -> bool {
        self.source_live() && self.frames_fresh(now)
    }

    /// How long the run loop may sleep before the next tick (DS-31):
    /// 5 ms while a source is live; 100 ms while parked — but never
    /// past a due reconnect, so a factory retry fires on schedule.
    /// With no factory there is no reconnect to wait for, so the
    /// full 100 ms applies even once the (factory-less) retry time
    /// has passed.
    fn parked_tick_delay(&self, now: Instant) -> Duration {
        // R2-39: parked means 100 ms — whether the source is gone
        // or merely silent (a live source never parks; see
        // `source_effectively_live`). The old `source_live()` early
        // return would have handed a silent-but-present source the
        // 5 ms interval and defeated the park.
        let Some(due) = self.next_reconnect_at.filter(|_| self.factory.is_some()) else {
            return PARKED_TICK_INTERVAL;
        };
        due.saturating_duration_since(now).min(PARKED_TICK_INTERVAL)
    }

    /// Interprets a `stop_rx.changed()` outcome (DS-31): `true`
    /// means the run loop must exit — the flag was set, or the
    /// sender was dropped. A change that leaves the flag clear does
    /// not stop the loop.
    fn stop_fired(
        result: &Result<(), tokio::sync::watch::error::RecvError>,
        stop_rx: &watch::Receiver<bool>,
    ) -> bool {
        match result {
            Ok(()) => *stop_rx.borrow(),
            Err(_) => true,
        }
    }

    /// One 5 ms tick: status/ping drains, ping send, reconnect, drain
    /// every queued frame, process them in arrival order, and send
    /// the output (neutral when the watchdog reports stale data).
    /// Only one output is sent per tick — the state of the last
    /// processed frame — so the output rate stays 200 Hz even when
    /// a delayed tick drains several frames.
    async fn on_tick(&mut self) {
        let now = Instant::now();
        self.drain_plan();
        self.drain_status();
        self.drain_ping_replies(now);
        self.maybe_send_ping(now);
        self.maybe_reconnect(now).await;
        let n_frames = self.drain_source().await;
        let had_frame = n_frames > 0;
        let started = Instant::now();
        let mut out = if self.watchdog.is_stale(now) {
            OutputState::neutral()
        } else {
            self.last_output
        };
        // The frames are cloned out of the reused buffer one at a
        // time (`StreamFrame` is inline data — the clone is a
        // memcpy, no heap allocation) so `handle_frame` can take
        // `&mut self` while the buffer stays owned by the engine.
        // `handle_frame` returns the frame's receipt instant when
        // it accepted the frame — the age-at-output measurement
        // anchors on the LAST accepted frame this tick.
        let mut last_accepted: Option<Instant> = None;
        for i in 0..n_frames {
            let (frame, arrived) = self.tick_frames[i].clone();
            let (next, accepted) = self.handle_frame(&frame, now, arrived);
            if accepted.is_some() {
                last_accepted = accepted;
            }
            out = next;
        }
        let out = if self.watchdog.is_stale(now) {
            OutputState::neutral()
        } else {
            out
        };
        if self.send_output(&out) {
            // F4: the output send happened — count it. The latency
            // and age measurements only apply when a frame was
            // accepted this tick: a duplicate-only tick carries the
            // previous output, not a fresh frame.
            self.metrics.record_output_sent();
            if had_frame {
                self.metrics
                    .record_output_latency(duration_us(started.elapsed()));
                if let Some(arrived) = last_accepted {
                    self.metrics.record_age_at_output(duration_us(
                        Instant::now().saturating_duration_since(arrived),
                    ));
                }
            }
        }
    }

    /// Drain a pending live plan, if any (L4 pipeline push): the
    /// `watch` channel holds only the latest plan, so this applies
    /// exactly one swap per tick, before any frame is processed —
    /// never mid-frame. A dropped sender is ignored (the last plan
    /// stays active); a closed channel never stops the tick.
    fn drain_plan(&mut self) {
        let Some(rx) = self.plan_rx.as_mut() else {
            return;
        };
        if rx.has_changed().unwrap_or(false) {
            let plan = *rx.borrow_and_update();
            self.pipeline.set_plan_live(plan);
        }
    }

    /// Drain all queued status packets: board loss counters, metrics
    /// pass-through, and the `btnsEx` merge value. Also watches the
    /// board uptime: a backward jump of more than 1 s is a reboot
    /// (uptime only ever increases, apart from the ~49-day `u32`
    /// wrap, which is a jump of ~2³² ms — far past the threshold too),
    /// and arms the rebaseline evidence for the next frame (L8).
    fn drain_status(&mut self) {
        let mut drained = 0;
        while drained < MAX_STATUS_PER_TICK {
            let Ok(status) = self.status_rx.try_recv() else {
                break;
            };
            drained += 1;
            if let Some(last) = self.last_status_uptime_ms
                && last.wrapping_sub(status.uptime_ms) > 1_000
            {
                self.status_uptime_reset = true;
            }
            self.last_status_uptime_ms = Some(status.uptime_ms);
            self.sequence.ingest_status(&status);
            // v2.0.22: the board cycle values + the PC-side gap count
            // ride with the loss counters — `maxCycleUs` is the
            // board-rate headroom evidence, and `gaps()` (PC-observed)
            // against `board_seq_gap`/`board_tx_fail` is the loss
            // split (air/PC vs board).
            self.metrics.update_status_counters(
                self.sequence.board_seq_gap(),
                self.sequence.board_tx_fail(),
                self.sequence.max_cycle_us(),
                self.sequence.board_overruns(),
                self.sequence.governor(),
                self.sequence.gaps(),
            );
            // v2.0.19: `status.btns_ex` (buttons 32-63) is ignored -
            // the buttons/encoders cleanup deleted every reader of it.
            let _ = status.btns_ex;
        }
    }

    /// Drain all queued ping replies into the tracker; accepted
    /// measurements feed the E2E metric. Late or stale replies are
    /// ignored by the tracker and never measured.
    fn drain_ping_replies(&mut self, now: Instant) {
        let now_us = monotonic_us(self.started_at, now);
        let mut drained = 0;
        while drained < MAX_PING_REPLIES_PER_TICK {
            let Ok(frame) = self.ping_rx.try_recv() else {
                break;
            };
            drained += 1;
            if let Some(measurement) = self.ping.on_reply(frame, now_us) {
                self.metrics.record_ping_measurement(&measurement);
            }
        }
    }

    /// Drop a ping round older than 500 ms (no retry) and, on the 1 s
    /// cadence, start a new round through the [`PingSender`].
    fn maybe_send_ping(&mut self, now: Instant) {
        let now_us = monotonic_us(self.started_at, now);
        let _ = self.ping.check_timeout(now_us);
        let Some(sender) = self.ping_sender.as_mut() else {
            return;
        };
        if now < self.next_ping_at {
            return;
        }
        self.next_ping_at = now + PING_INTERVAL;
        let request = self.ping.next_request(now_us);
        sender.send_ping(request);
    }

    /// If the source is gone and a reconnect is due, ask the factory
    /// for a fresh source. With no factory the engine stays parked:
    /// it keeps ticking and sending neutral until stopped.
    ///
    /// L7: the factory call runs on a blocking thread
    /// ([`tokio::task::spawn_blocking`]) — `create_source` may open a
    /// serial port or do discovery, which must never block the 200 Hz
    /// tick. The factory is taken out of the engine for the call and
    /// restored afterwards; if the blocking task panics the factory is
    /// lost and the engine parks (a retry is still scheduled, but with
    /// no factory it stays parked — a panicking factory must not wedge
    /// the loop into a spawn storm).
    async fn maybe_reconnect(&mut self, now: Instant) {
        if self.source.is_some() {
            return;
        }
        let Some(due) = self.next_reconnect_at else {
            return;
        };
        if now < due {
            return;
        }
        let Some(mut factory) = self.factory.take() else {
            return;
        };
        self.counters.source_reconnects += 1;
        let spawned = tokio::task::spawn_blocking(move || {
            let source = factory.create_source();
            (factory, source)
        })
        .await;
        match spawned {
            Ok((factory, Some(source))) => {
                self.factory = Some(factory);
                self.source = Some(source);
                self.next_reconnect_at = None;
            }
            Ok((factory, None)) => {
                self.factory = Some(factory);
                self.next_reconnect_at = Some(now + RECONNECT_INTERVAL);
            }
            Err(_) => {
                self.next_reconnect_at = Some(now + RECONNECT_INTERVAL);
            }
        }
    }

    /// Drain the source, returning every frame queued right now, in
    /// arrival order, up to `MAX_FRAMES_PER_TICK` (H-1 multi-frame
    /// drain). Polls are zero-timeout, so a stuck source can never
    /// block the tick; a `None` marks the source dropped and schedules
    /// a reconnect. Frames already collected are still returned when
    /// the source drops mid-drain, and frames past the cap stay
    /// queued for the next tick — deferred, never dropped.
    /// Drain the source into the engine's reused tick buffer
    /// (PERF P2-1, polish round): the old code heap-allocated a
    /// `Vec` on every 5 ms tick for the common 1-frame case. The
    /// buffer lives on the engine and is cleared per tick, so the
    /// tick path allocates 0 B. Returns the number of frames
    /// drained; frames are read from [`Self::tick_frames`]. Each
    /// frame is stamped with its engine-receipt instant (F4) as it
    /// is polled — the arrival-gap series measures receipt spacing,
    /// not tick spacing. The frame that woke the engine (F5,
    /// `pending_frame`) is drained first. Frames past the cap stay
    /// queued for the next tick — deferred, never dropped.
    async fn drain_source(&mut self) -> usize {
        self.tick_frames.clear();
        // F5: the frame that woke the engine is drained first.
        if let Some((frame, arrived)) = self.pending_frame.take() {
            self.tick_frames.push((frame, arrived));
        }
        let mut dropped = false;
        while self.tick_frames.len() < MAX_FRAMES_PER_TICK {
            let polled = {
                let Some(source) = self.source.as_mut() else {
                    break;
                };
                timeout(Duration::ZERO, source.next_frame()).await
            };
            match polled {
                Ok(Some(frame)) => self.tick_frames.push((frame, Instant::now())),
                Ok(None) => {
                    dropped = true;
                    break;
                }
                // Nothing ready right now: the tick moves on.
                Err(_) => break,
            }
        }
        if dropped {
            self.source = None;
            self.next_reconnect_at = Some(Instant::now() + RECONNECT_INTERVAL);
        }
        // F4: the burst size is the pre-trim count (how many frames
        // one tick found waiting). F8: keep only the newest
        // `KEEP_NEWEST_FRAMES` — the older ones are stale (counted);
        // the sequence gap the next accepted frame records is the
        // honest PC-side loss for them.
        self.metrics
            .record_burst(u32::try_from(self.tick_frames.len()).unwrap_or(u32::MAX));
        if self.tick_frames.len() > KEEP_NEWEST_FRAMES {
            let stale = self.tick_frames.len() - KEEP_NEWEST_FRAMES;
            self.tick_frames.drain(..stale);
            self.metrics
                .record_stale_dropped(u64::try_from(stale).unwrap_or(u64::MAX));
        }
        self.tick_frames.len()
    }

    /// Handle one drained frame: watchdog tick, jitter sample, the
    /// sequence decision, and the pipeline. Duplicates are dropped
    /// silently (the current output is repeated); gaps are counted
    /// in the metrics loss window and processing continues.
    ///
    /// `arrived` is the frame's engine-receipt instant (F4, stamped
    /// by `drain_source`). Returns the output state plus the receipt
    /// instant when the frame was ACCEPTED — [`None`] for a
    /// duplicate, so the caller can anchor the age-at-output
    /// measurement on the last accepted frame, never on a duplicate.
    ///
    /// L1: jitter is sampled only for accepted frames — a duplicate
    /// retransmission's timestamp is stale by definition and must not
    /// pollute the jitter p99. A gap is recorded as one batch
    /// ([`EngineMetrics::record_gap`]), not a per-packet loop.
    /// L8: a large backward sequence jump rebaselines only with
    /// reboot evidence — a stale watchdog (no frame for ≥ 250 ms) or
    /// a status-packet uptime reset since the last frame.
    fn handle_frame(
        &mut self,
        frame: &StreamFrame,
        now: Instant,
        arrived: Instant,
    ) -> (OutputState, Option<Instant>) {
        // Reboot evidence is read before the watchdog tick: a frame
        // arriving after ≥ 250 ms of silence is evidence the board
        // may have restarted.
        let reboot_evidence = self.watchdog.is_stale(now) || self.status_uptime_reset;
        self.status_uptime_reset = false;
        // Any frame arrival proves the link is alive, even a
        // duplicate retransmission.
        self.watchdog.tick(now);
        let decision = self
            .sequence
            .check_with_evidence(frame.seq, reboot_evidence);
        if decision == SeqDecision::Duplicate {
            self.counters.frames_dropped_duplicate += 1;
            // F4: a duplicate is stale by definition — counted in
            // `stale_dropped`, not in the loss window (it arrived;
            // it just carries nothing new).
            self.metrics.record_stale_dropped(1);
            return (self.last_output, None);
        }
        // F4: PC-side arrival gap (engine receipt spacing, accepted
        // frames only) + the received count. The gap anchors on the
        // last ACCEPTED arrival: a duplicate retransmission's
        // arrival would corrupt the series.
        // v2.0.22 C1(b): the same spacing is the ramps' wall-clock
        // dt — measured here, before the anchor moves, so the
        // pipeline advances ramps by real elapsed time instead of
        // the fixed 5 ms tick (late frames stretched ramps ~60%).
        // The first frame has no spacing yet and takes the nominal
        // tick; the pipeline clamps the value to 1–20 ms (a stall
        // gap never completes a ramp in one step).
        let ramp_dt_s = match self.last_accepted_arrival {
            Some(prev) => arrived.saturating_duration_since(prev).as_secs_f32(),
            None => DT_S,
        };
        if let Some(prev) = self.last_accepted_arrival {
            self.metrics
                .record_arrival_gap(duration_us(arrived.saturating_duration_since(prev)));
        }
        self.last_accepted_arrival = Some(arrived);
        self.metrics.record_frame_received();
        if let Some(prev_ts) = self.last_frame_ts {
            self.metrics
                .record_inter_arrival_jitter(inter_arrival_jitter_us(frame.timestamp_us, prev_ts));
        }
        self.last_frame_ts = Some(frame.timestamp_us);
        let skipped = match decision {
            SeqDecision::Gap(skipped) => {
                self.metrics.record_gap(skipped);
                skipped
            }
            SeqDecision::Accept => {
                self.metrics.record_packet(true);
                0
            }
            SeqDecision::Duplicate => unreachable!("duplicates returned above"),
        };
        let out = self.pipeline.process_with_gap_dt(frame, skipped, ramp_dt_s);
        self.counters.frames_processed += 1;
        self.last_output = out;
        (out, Some(arrived))
    }

    /// Send one output state. On failure the error is counted and a
    /// neutral state is attempted instead (unless the state already
    /// is neutral). Returns `true` when at least one send succeeded.
    fn send_output(&mut self, state: &OutputState) -> bool {
        if self.sink.send_with_metrics(state, &self.metrics).is_ok() {
            return true;
        }
        self.counters.sink_errors += 1;
        if *state == OutputState::neutral() {
            return false;
        }
        if self
            .sink
            .send_with_metrics(&OutputState::neutral(), &self.metrics)
            .is_ok()
        {
            true
        } else {
            self.counters.sink_errors += 1;
            false
        }
    }

    /// Best-effort final neutral send, then the report. The final
    /// send is not counted in `sink_errors`: the loop is over, and a
    /// failing backend at shutdown must not rewrite the run's
    /// counters.
    fn finish(&mut self) -> EngineReport {
        let _ = self.sink.send(&OutputState::neutral());
        self.report()
    }

    /// Snapshot the final counters, metrics, and tallies.
    fn report(&self) -> EngineReport {
        EngineReport {
            counters: self.counters,
            metrics: self.metrics,
            sequence_accepted: self.sequence.accepted(),
            sequence_gaps: self.sequence.gaps(),
            sequence_duplicates: self.sequence.duplicates(),
            sequence_rebaselines: self.sequence.rebaselines(),
            ping_timeouts: self.ping.timeouts(),
            ping_last_delay_us: self.ping.last_delay_us(),
        }
    }
}

/// Microseconds from `start` to `now`, saturating at `u64::MAX` on
/// overflow (an `Instant` pair can never realistically overflow, but
/// the metric must never panic).
fn monotonic_us(start: Instant, now: Instant) -> u64 {
    duration_us(now.saturating_duration_since(start))
}

/// Microseconds in a [`Duration`], saturating at `u64::MAX`.
fn duration_us(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    };

    use rsh_protocol::ping::PingFrame;
    use rsh_protocol::stream::StatusPacket;
    use rsh_protocol::{StreamFlags, StreamFrame};
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;
    use tokio::time::{Duration, sleep, timeout};

    use super::*;
    use crate::pipeline::PipelinePlan;

    /// Channel-backed source: `next_frame` awaits the channel and
    /// returns [`None`] once every sender is dropped.
    struct ChannelSource {
        /// Frame channel.
        rx: mpsc::Receiver<StreamFrame>,
    }

    impl ChannelSource {
        /// Wrap a receiver.
        fn new(rx: mpsc::Receiver<StreamFrame>) -> Self {
            Self { rx }
        }
    }

    impl PacketSource for ChannelSource {
        fn next_frame(&mut self) -> impl std::future::Future<Output = Option<StreamFrame>> + Send {
            self.rx.recv()
        }
    }

    /// A source that never yields a frame (a stuck transport).
    struct StuckSource;

    impl PacketSource for StuckSource {
        fn next_frame(&mut self) -> impl std::future::Future<Output = Option<StreamFrame>> + Send {
            std::future::pending()
        }
    }

    /// Sink recording every state it is offered — including attempts
    /// that fail — so tests can observe neutral fallbacks.
    struct RecordingSink {
        /// Recorded states, in send order.
        states: Arc<Mutex<Vec<OutputState>>>,
        /// When true, every `send` fails.
        fail: bool,
    }

    impl RecordingSink {
        /// Build a failing or succeeding sink plus its shared record.
        fn new(fail: bool) -> (Self, Arc<Mutex<Vec<OutputState>>>) {
            let states = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    states: Arc::clone(&states),
                    fail,
                },
                states,
            )
        }
    }

    impl OutputSink for RecordingSink {
        fn send(&mut self, state: &OutputState) -> Result<(), SinkError> {
            {
                let mut guard = self.states.lock().expect("sink states lock");
                guard.push(*state);
            }
            if self.fail {
                Err(SinkError::new("mock sink failure"))
            } else {
                Ok(())
            }
        }
    }

    /// Ping sender recording every request it is offered.
    struct RecordingPingSender {
        /// Recorded requests, in send order.
        sent: Arc<Mutex<Vec<PingFrame>>>,
    }

    impl RecordingPingSender {
        /// Build the sender plus its shared record.
        fn new() -> (Self, Arc<Mutex<Vec<PingFrame>>>) {
            let sent = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    sent: Arc::clone(&sent),
                },
                sent,
            )
        }
    }

    impl PingSender for RecordingPingSender {
        fn send_ping(&mut self, frame: PingFrame) {
            let mut guard = self.sent.lock().expect("ping sent lock");
            guard.push(frame);
        }
    }

    /// Factory handing out a fresh channel source per call and keeping
    /// the senders, so the test can feed frames to the reconnected
    /// source.
    struct ChannelFactory {
        /// Reconnect attempts so far.
        attempts: Arc<AtomicU64>,
        /// Senders for the sources handed out, in creation order.
        senders: Arc<Mutex<Vec<mpsc::Sender<StreamFrame>>>>,
    }

    impl ChannelFactory {
        /// Build the factory.
        fn new() -> Self {
            Self {
                attempts: Arc::new(AtomicU64::new(0)),
                senders: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// Shared reconnect-attempt counter.
        fn attempts(&self) -> Arc<AtomicU64> {
            Arc::clone(&self.attempts)
        }

        /// Shared record of the senders handed out, in creation order.
        fn senders(&self) -> Arc<Mutex<Vec<mpsc::Sender<StreamFrame>>>> {
            Arc::clone(&self.senders)
        }
    }

    impl SourceFactory for ChannelFactory {
        type Source = ChannelSource;

        fn create_source(&mut self) -> Option<Self::Source> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel(32);
            self.senders.lock().expect("factory senders lock").push(tx);
            Some(ChannelSource::new(rx))
        }
    }

    /// A frame with steering on slot 0 (3300 mV = full right) and the
    /// given sequence and board timestamp.
    fn frame(seq: u16, timestamp_us: u32, steer_mv: u16) -> StreamFrame {
        StreamFrame::new(
            seq,
            timestamp_us,
            StreamFlags::default(),
            &[(0, steer_mv)],
            &[],
            0,
        )
    }

    /// A status packet carrying only the loss counters the engine consumes.
    fn status(seq_gap: u16, tx_fail: u16) -> StatusPacket {
        StatusPacket {
            seq: 0,
            uptime_ms: 0,
            rssi: 0,
            battery_pct: 255,
            supply_mv: 0,
            heap: 0,
            overruns: 0,
            max_cycle_us: 0,
            governor: 0,
            reset_reason: 1,
            cfg_crc: 0,
            cfg_ver: 0,
            seq_gap,
            tx_fail,
            btns_ex: None,
        }
    }

    /// Snapshot of the states a [`RecordingSink`] has been offered.
    fn recorded(states: &Mutex<Vec<OutputState>>) -> Vec<OutputState> {
        states.lock().expect("read recorded states").clone()
    }

    /// Running engine plus the handles the test drives it with.
    struct Harness {
        /// The spawned `run` task.
        join: JoinHandle<EngineReport>,
        /// Stop handle for the running engine.
        stop: StopHandle,
        /// States the sink was offered, in send order.
        states: Arc<Mutex<Vec<OutputState>>>,
        /// Feed frames to the engine's source through this.
        tx: mpsc::Sender<StreamFrame>,
        /// Feed status packets to the engine through this.
        status_tx: mpsc::Sender<StatusPacket>,
    }

    /// Build an engine on a channel source and spawn it.
    fn start(fail_sink: bool) -> Harness {
        let (tx, rx) = mpsc::channel(32);
        let (sink, states) = RecordingSink::new(fail_sink);
        let engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        );
        let status_tx = engine.status_sender();
        let stop = engine.stop_handle();
        let join = tokio::spawn(engine.run());
        Harness {
            join,
            stop,
            states,
            tx,
            status_tx,
        }
    }

    /// Stop the engine and await its report (fails the test if `run`
    /// does not return within 5 s).
    async fn stop_and_report(harness: &mut Harness) -> EngineReport {
        harness.stop.stop();
        timeout(Duration::from_secs(5), &mut harness.join)
            .await
            .expect("run() returns within 5 s of stop()")
            .expect("engine task joins cleanly")
    }

    #[test]
    fn engine_is_send() {
        /// Compile-time assertion: the engine must be spawnable.
        fn assert_send<T: Send>() {}
        assert_send::<WheelEngine<ChannelSource>>();
    }

    #[tokio::test]
    async fn happy_path_processes_frames_and_sends_output() {
        let mut harness = start(false);
        for (seq, ts) in [(0, 0), (1, 4_000), (2, 8_000)] {
            harness
                .tx
                .send(frame(seq, ts, 3300))
                .await
                .expect("source channel open");
            sleep(Duration::from_millis(50)).await;
        }
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_processed, 3);
        assert_eq!(report.counters.frames_dropped_duplicate, 0);
        assert_eq!(report.counters.sink_errors, 0);
        // Board timestamps 4000 µs apart (250 Hz, v2.0.22 C2):
        // jitter samples are exactly 0 — the old 5000 µs baseline
        // read a false ~1000 µs floor here.
        assert_eq!(report.metrics.jitter_p99(), Some(0));
        assert!(report.metrics.output_latency_p99().is_some());
        let states = recorded(&harness.states);
        assert!(states.iter().any(|s| s.steering > 0.9), "{states:?}");
    }

    #[tokio::test]
    async fn plan_receiver_applies_latest_plan_before_next_tick() {
        // L4 pipeline push: a plan sent on the watch channel takes
        // effect on the next tick, before the frame is processed —
        // and only the latest plan applies when several are sent
        // between ticks.
        use tokio::sync::watch;
        let (tx, rx) = mpsc::channel(32);
        let (sink, states) = RecordingSink::new(false);
        let (plan_tx, plan_rx) = watch::channel(PipelinePlan::default());
        let mut engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        )
        .with_plan_receiver(plan_rx);
        // Steering at 2550 mV maps to +0.5; the default deadzone
        // (0.02) leaves ~0.49.
        tx.send(frame(0, 0, 2550)).await.expect("source open");
        engine.on_tick().await;
        let first = recorded(&states).into_iter().last().expect("one output");
        assert!(first.steering > 0.4, "default plan passes: {first:?}");
        // Two rapid pushes: only the latest (deadzone 0.5) may apply.
        let mut mid = PipelinePlan::default();
        mid.steering.deadzone = 0.1;
        plan_tx.send(mid).expect("plan channel open");
        let mut latest = PipelinePlan::default();
        latest.steering.deadzone = 0.5;
        plan_tx.send(latest).expect("plan channel open");
        tx.send(frame(1, 5_000, 2550)).await.expect("source open");
        engine.on_tick().await;
        // The new plan zeroes the raw value, but the smoothing filter
        // decays from its previous state instead of jumping — drive
        // a dozen more ticks at the same input so it settles near 0.
        for (seq, ts) in (2..=13_u16).map(|s| (s, u32::from(s) * 5_000)) {
            tx.send(frame(seq, ts, 2550)).await.expect("source open");
            engine.on_tick().await;
        }
        let second = recorded(&states).into_iter().last().expect("outputs");
        assert!(
            second.steering.abs() < 0.05,
            "latest plan (deadzone 0.5) swallows +0.5: {second:?}"
        );
    }

    #[tokio::test]
    async fn multi_frame_drain_processes_every_queued_frame() {
        // H-1 regression: three frames queued before a single tick
        // must ALL be processed — the old latest-wins drain kept only
        // the last one and the other two counted as coalesced gaps.
        // Driving `on_tick` directly (no ticker) makes the queueing
        // deterministic: all three frames are waiting when the tick runs.
        let (tx, rx) = mpsc::channel(32);
        let (sink, states) = RecordingSink::new(false);
        let mut engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        );
        for (seq, ts) in [(0, 0), (1, 5_000), (2, 10_000)] {
            tx.send(frame(seq, ts, 3300))
                .await
                .expect("source channel open");
        }
        engine.on_tick().await;
        let report = engine.report();
        assert_eq!(report.counters.frames_processed, 3);
        assert_eq!(report.sequence_gaps, 0);
        assert_eq!(report.counters.frames_dropped_duplicate, 0);
        // One output per tick, from the LAST frame (steering full right).
        let states = recorded(&states);
        assert_eq!(states.len(), 1, "one send per tick: {states:?}");
        assert!(states[0].steering > 0.9, "{states:?}");
    }

    #[tokio::test]
    async fn drain_source_is_bounded_and_defers_the_rest() {
        // H-1 bound: one tick drains at most MAX_FRAMES_PER_TICK
        // frames from the source; the rest stay queued for the next
        // tick — deferred, never dropped. F8 (v2.0.21): of the
        // drained frames only the newest KEEP_NEWEST_FRAMES are
        // kept — the older ones are stale (counted in
        // `stale_dropped`) — so the drain returns 4 even though 32
        // were pulled, and the 8 still queued drain next.
        let (tx, rx) = mpsc::channel(64);
        let (sink, _states) = RecordingSink::new(false);
        let mut engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        );
        let cap_u16 = u16::try_from(MAX_FRAMES_PER_TICK).expect("cap fits u16");
        for seq in 0..(cap_u16 + 8) {
            tx.send(frame(seq, u32::from(seq) * 5_000, 3300))
                .await
                .expect("source channel open");
        }
        let first = engine.drain_source().await;
        assert_eq!(first, KEEP_NEWEST_FRAMES);
        assert_eq!(
            engine.tick_frames.first().map(|f| f.0.seq),
            Some(cap_u16 - u16::try_from(KEEP_NEWEST_FRAMES).expect("keep fits u16"))
        );
        assert_eq!(
            engine.tick_frames.last().map(|f| f.0.seq),
            Some(cap_u16 - 1)
        );
        assert_eq!(
            engine.metrics.stale_dropped,
            u64::try_from(MAX_FRAMES_PER_TICK - KEEP_NEWEST_FRAMES).expect("fits u64")
        );
        let rest = engine.drain_source().await;
        assert_eq!(rest, KEEP_NEWEST_FRAMES);
        assert_eq!(
            engine.tick_frames.first().map(|f| f.0.seq),
            Some(cap_u16 + 4)
        );
        assert_eq!(
            engine.tick_frames.last().map(|f| f.0.seq),
            Some(cap_u16 + 7)
        );
        assert_eq!(
            engine.metrics.stale_dropped,
            u64::try_from(MAX_FRAMES_PER_TICK - KEEP_NEWEST_FRAMES + 4).expect("fits u64")
        );
    }

    #[test]
    fn signed_timestamp_delta_handles_reorder_and_wrap() {
        assert_eq!(signed_timestamp_delta_us(4_000, 0), 4_000);
        assert_eq!(inter_arrival_jitter_us(4_000, 0), 0);
        // Reordered arrival: 4000 µs behind the previous timestamp.
        assert_eq!(signed_timestamp_delta_us(4_000, 8_000), -4_000);
        assert_eq!(inter_arrival_jitter_us(4_000, 8_000), 8_000);
        // One missed tick: 8 000 µs spacing is 4 000 µs of jitter.
        assert_eq!(inter_arrival_jitter_us(12_000, 4_000), 4_000);
        // u32 timestamp wrap: 4_294_967_290 -> 10 is +16, not ~2³².
        assert_eq!(signed_timestamp_delta_us(10, 4_294_967_290), 16);
        assert_eq!(inter_arrival_jitter_us(10, 4_294_967_290), 3_984);
    }

    #[tokio::test]
    async fn reordered_frame_does_not_overflow_jitter_p99() {
        // Regression (chaos-net): a reordered
        // arrival lands behind the previous board timestamp, and
        // the old unsigned reading of the wrapping delta recorded
        // a ~4_294_957_295 µs jitter sample. The signed reading
        // must keep it at the true value.
        let mut harness = start(false);
        for (seq, ts) in [(0, 0), (1, 4_000), (2, 8_000)] {
            harness
                .tx
                .send(frame(seq, ts, 3300))
                .await
                .expect("source channel open");
            sleep(Duration::from_millis(50)).await;
        }
        // Retransmission of seq 1, timestamp 4000 — 4000 µs behind
        // the previous frame. L1: jitter is recorded only for
        // accepted frames, so this duplicate yields NO sample.
        harness
            .tx
            .send(frame(1, 4_000, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(50)).await;
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_dropped_duplicate, 1);
        // Samples: 0, 0 — the duplicate contributed nothing.
        // Nearest-rank p99 is 0, never ~2³² and never 8_000.
        assert_eq!(report.metrics.jitter_p99(), Some(0));
    }

    #[tokio::test]
    async fn gap_records_loss_batch_and_duplicate_skips_jitter() {
        // L1: seq 0 then seq 5 (4 skipped) records 4 lost + 1
        // received in one batch (loss 4/6); the duplicate of seq 5
        // with a reordered timestamp adds no jitter sample.
        let mut harness = start(false);
        harness
            .tx
            .send(frame(0, 0, 3300))
            .await
            .expect("send seq 0");
        sleep(Duration::from_millis(50)).await;
        harness
            .tx
            .send(frame(5, 25_000, 3300))
            .await
            .expect("send seq 5");
        sleep(Duration::from_millis(50)).await;
        harness
            .tx
            .send(frame(5, 20_000, 3300))
            .await
            .expect("send duplicate seq 5");
        sleep(Duration::from_millis(50)).await;
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_processed, 2);
        assert_eq!(report.counters.frames_dropped_duplicate, 1);
        assert_eq!(report.sequence_gaps, 4);
        assert!((report.metrics.loss_fraction() - 4.0 / 6.0).abs() < f64::EPSILON);
        // Jitter samples: only the accepted seq-5 frame, |25000-0-4000|.
        assert_eq!(report.metrics.jitter_p99(), Some(21_000));
    }

    #[tokio::test]
    async fn large_backward_jump_after_silence_rebaselines() {
        // L8: seq 1000, 1001, then silence > 250 ms (stale watchdog),
        // then seq 0 — the board rebooted, so seq 0 accepts and
        // rebaselines instead of counting as a duplicate.
        let mut harness = start(false);
        harness
            .tx
            .send(frame(1000, 0, 3300))
            .await
            .expect("send seq 1000");
        sleep(Duration::from_millis(50)).await;
        harness
            .tx
            .send(frame(1001, 5_000, 3300))
            .await
            .expect("send seq 1001");
        sleep(Duration::from_millis(50)).await;
        sleep(Duration::from_millis(300)).await; // watchdog goes stale
        harness
            .tx
            .send(frame(0, 10_000, 3300))
            .await
            .expect("send seq 0 after reboot");
        sleep(Duration::from_millis(50)).await;
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_processed, 3);
        assert_eq!(report.counters.frames_dropped_duplicate, 0);
        assert_eq!(report.sequence_rebaselines, 1);
    }

    #[tokio::test]
    async fn large_backward_jump_without_silence_is_duplicate() {
        // L8 without evidence: seq 0 right after seq 1001 (no
        // silence, no uptime reset) is a duplicate, not a reboot.
        let mut harness = start(false);
        harness
            .tx
            .send(frame(1000, 0, 3300))
            .await
            .expect("send seq 1000");
        sleep(Duration::from_millis(50)).await;
        harness
            .tx
            .send(frame(1001, 5_000, 3300))
            .await
            .expect("send seq 1001");
        sleep(Duration::from_millis(50)).await;
        harness
            .tx
            .send(frame(0, 10_000, 3300))
            .await
            .expect("send seq 0");
        sleep(Duration::from_millis(50)).await;
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_processed, 2);
        assert_eq!(report.counters.frames_dropped_duplicate, 1);
        assert_eq!(report.sequence_rebaselines, 0);
    }

    /// Sink recording the per-tick metrics the engine offers (H1
    /// condition 11: the per-tick metrics outlet). Records the
    /// jitter p99 seen on each tick.
    struct MetricsRecordingSink {
        /// Jitter p99 observed per tick (`None` = unmeasured yet).
        seen_jitter_p99: Arc<Mutex<Vec<Option<u64>>>>,
    }

    impl OutputSink for MetricsRecordingSink {
        fn send(&mut self, _state: &OutputState) -> Result<(), SinkError> {
            Ok(())
        }

        fn send_with_metrics(
            &mut self,
            _state: &OutputState,
            metrics: &EngineMetrics,
        ) -> Result<(), SinkError> {
            self.seen_jitter_p99
                .lock()
                .expect("metrics record lock")
                .push(metrics.jitter_p99());
            Ok(())
        }
    }

    #[tokio::test]
    async fn per_tick_metrics_outlet_reaches_the_sink() {
        let (tx, rx) = mpsc::channel(32);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = MetricsRecordingSink {
            seen_jitter_p99: Arc::clone(&seen),
        };
        let engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        );
        let stop = engine.stop_handle();
        let join = tokio::spawn(engine.run());
        for (seq, ts) in [(0, 0), (1, 4_000), (2, 8_000)] {
            tx.send(frame(seq, ts, 3300))
                .await
                .expect("source channel open");
            sleep(Duration::from_millis(50)).await;
        }
        stop.stop();
        timeout(Duration::from_secs(5), join)
            .await
            .expect("run() returns within 5 s of stop()")
            .expect("engine task joins cleanly");
        // Board timestamps 4000 µs apart (250 Hz): once two frames
        // have arrived the jitter samples are exactly 0, and the
        // sink must have observed that live — not "unmeasured"
        // forever.
        let seen = seen.lock().expect("read recorded metrics");
        assert!(
            seen.contains(&Some(0)),
            "sink never observed a measured jitter p99: {seen:?}"
        );
    }

    #[tokio::test]
    async fn duplicate_frames_dropped_silently() {
        let mut harness = start(false);
        harness
            .tx
            .send(frame(5, 0, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(60)).await;
        // Same sequence again: a retransmission, dropped silently.
        harness
            .tx
            .send(frame(5, 5_000, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(60)).await;
        harness
            .tx
            .send(frame(6, 10_000, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(60)).await;
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_processed, 2);
        assert_eq!(report.counters.frames_dropped_duplicate, 1);
        assert_eq!(report.sequence_duplicates, 1);
    }

    #[tokio::test]
    async fn gap_counted_and_loop_continues() {
        let mut harness = start(false);
        harness
            .tx
            .send(frame(10, 0, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(60)).await;
        // Four sequences skipped before seq 15.
        harness
            .tx
            .send(frame(15, 5_000, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(60)).await;
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_processed, 2);
        assert_eq!(report.sequence_gaps, 4);
        assert!(report.metrics.loss_fraction() > 0.0);
    }

    #[tokio::test]
    async fn malformed_and_duplicate_frames_do_not_kill_loop() {
        // "Malformed" at engine level is what survives parsing: a
        // duplicate, an empty frame (no axes at all), and a wild
        // sequence jump. None of them may kill the loop.
        let mut harness = start(false);
        harness
            .tx
            .send(frame(1, 0, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(60)).await;
        harness
            .tx
            .send(frame(1, 5_000, 3300))
            .await
            .expect("duplicate accepted by channel");
        sleep(Duration::from_millis(60)).await;
        let empty = StreamFrame::new(2, 10_000, StreamFlags::default(), &[], &[], 0);
        harness.tx.send(empty).await.expect("channel open");
        sleep(Duration::from_millis(60)).await;
        harness
            .tx
            .send(frame(900, 15_000, 3300))
            .await
            .expect("channel open");
        sleep(Duration::from_millis(60)).await;
        assert!(!harness.join.is_finished(), "loop still alive");
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_processed, 3);
        assert_eq!(report.counters.frames_dropped_duplicate, 1);
        assert_eq!(report.sequence_gaps, 897);
    }

    #[tokio::test]
    async fn transport_drop_reconnects_and_loop_stays_alive() {
        let (tx, rx) = mpsc::channel(32);
        let (sink, states) = RecordingSink::new(false);
        let factory = ChannelFactory::new();
        let attempts = factory.attempts();
        let senders = factory.senders();
        let engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        )
        .with_source_factory(Box::new(factory));
        let stop = engine.stop_handle();
        let join = tokio::spawn(engine.run());
        tx.send(frame(0, 0, 3300)).await.expect("channel open");
        sleep(Duration::from_millis(60)).await;
        // Drop the transport: the only sender goes away.
        drop(tx);
        assert!(!join.is_finished(), "loop alive right after drop");
        // Reconnect fires 2 s after the drop; poll for the attempt
        // instead of a fixed sleep — a loaded runner can delay the
        // timer past the old 300 ms margin.
        let reconnected = timeout(Duration::from_secs(10), async {
            loop {
                if attempts.load(Ordering::SeqCst) >= 1 {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(reconnected.is_ok(), "reconnect attempted");
        let fresh_tx = {
            let guard = senders.lock().expect("factory senders lock");
            guard.last().expect("factory handed out a sender").clone()
        };
        fresh_tx
            .send(frame(1, 5_000, 3300))
            .await
            .expect("reconnected source accepts frames");
        sleep(Duration::from_millis(100)).await;
        assert!(!join.is_finished(), "loop alive after reconnect");
        stop.stop();
        let report = timeout(Duration::from_secs(5), join)
            .await
            .expect("run() returns after stop()")
            .expect("engine task joins cleanly");
        assert!(report.counters.source_reconnects >= 1);
        assert_eq!(report.counters.frames_processed, 2);
        assert!(
            recorded(&states).iter().any(|s| s.steering > 0.9),
            "post-reconnect frame reached the sink"
        );
    }

    #[tokio::test]
    async fn no_factory_parks_but_keeps_ticking_neutral() {
        let (tx, rx) = mpsc::channel(32);
        let (sink, states) = RecordingSink::new(false);
        let engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        );
        let stop = engine.stop_handle();
        let join = tokio::spawn(engine.run());
        tx.send(frame(0, 0, 3300)).await.expect("channel open");
        sleep(Duration::from_millis(60)).await;
        drop(tx);
        // No factory: no reconnect, but the loop keeps ticking and,
        // once the watchdog goes stale, keeps sending neutral.
        sleep(Duration::from_millis(600)).await;
        assert!(!join.is_finished(), "loop alive while parked");
        let recorded_states = recorded(&states);
        assert!(
            recorded_states.iter().any(|s| *s == OutputState::neutral()),
            "parked engine sends neutral"
        );
        stop.stop();
        let report = timeout(Duration::from_secs(5), join)
            .await
            .expect("run() returns after stop()")
            .expect("engine task joins cleanly");
        assert_eq!(report.counters.source_reconnects, 0);
    }

    /// DS-31: the parked delay is 5 ms live, 100 ms parked, wakes
    /// early for a due reconnect, fires at once when one is
    /// overdue — and never collapses to 5 ms when there is no
    /// factory to reconnect with.
    #[test]
    fn ds31_parked_tick_delay_parks_without_source_and_wakes_for_reconnect() {
        let (_tx, rx) = mpsc::channel(32);
        let (sink, _states) = RecordingSink::new(false);
        let mut engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        );
        let now = Instant::now();
        // R2-39: a source with no frames yet is PARKED, not full
        // rate — silence parks the tick even when the source object
        // still exists (the old code returned `TICK_INTERVAL` here
        // for any present source, so a board that stopped streaming
        // kept the engine ticking 200 Hz idle forever).
        assert_eq!(engine.parked_tick_delay(now), PARKED_TICK_INTERVAL);
        assert!(!engine.frames_fresh(now));
        assert!(!engine.source_effectively_live(now));
        // A frame just arrived: fresh again, full rate.
        engine.watchdog.tick(now);
        assert!(engine.frames_fresh(now));
        assert!(engine.source_effectively_live(now));
        // ...and silence for the full 2 s parks it again.
        assert!(!engine.frames_fresh(now + FRAME_SILENCE_PARK_AFTER));
        assert!(!engine.source_effectively_live(now + FRAME_SILENCE_PARK_AFTER));
        // No source, no factory, no reconnect pending: parked.
        engine.source = None;
        assert_eq!(engine.parked_tick_delay(now), PARKED_TICK_INTERVAL);
        // No source, factory, reconnect far away: still parked.
        engine.factory = Some(Box::new(ChannelFactory::new()));
        engine.next_reconnect_at = Some(now + Duration::from_secs(2));
        assert_eq!(engine.parked_tick_delay(now), PARKED_TICK_INTERVAL);
        // Reconnect due soon: wake early for it, never past it.
        engine.next_reconnect_at = Some(now + Duration::from_millis(50));
        let delay = engine.parked_tick_delay(now);
        assert!(
            !delay.is_zero() && delay <= PARKED_TICK_INTERVAL,
            "{delay:?}"
        );
        // Reconnect overdue: wake at once.
        engine.next_reconnect_at =
            Some(now.checked_sub(Duration::from_secs(1)).expect("test time"));
        assert_eq!(engine.parked_tick_delay(now), Duration::ZERO);
        // With no factory an overdue retry time must NOT collapse
        // the delay (there is no reconnect to wait for).
        engine.factory = None;
        assert_eq!(engine.parked_tick_delay(now), PARKED_TICK_INTERVAL);
    }

    /// DS-31: behaviour — after the source drops, the parked engine
    /// sends ~6 outputs in 600 ms (10 Hz), not ~120 (200 Hz).
    #[tokio::test]
    async fn ds31_parked_engine_ticks_at_10hz_not_200hz() {
        let (tx, rx) = mpsc::channel(32);
        let (sink, states) = RecordingSink::new(false);
        let engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        );
        let stop = engine.stop_handle();
        let join = tokio::spawn(engine.run());
        tx.send(frame(0, 0, 3300)).await.expect("channel open");
        sleep(Duration::from_millis(60)).await;
        drop(tx);
        // 600 ms parked: ~6 ticks at 10 Hz (plus ~12 live ticks
        // before the drop). At the old 200 Hz this would be ~120
        // more sends — the bound below separates the two by 3×.
        sleep(Duration::from_millis(600)).await;
        let sends = recorded(&states).len();
        assert!(
            sends < 40,
            "parked engine must tick ~10 Hz, not 200 Hz: {sends} sends in 600 ms"
        );
        assert!(
            recorded(&states)
                .iter()
                .any(|s| *s == OutputState::neutral()),
            "parked engine still sends neutral"
        );
        stop.stop();
        let _report = timeout(Duration::from_secs(5), join)
            .await
            .expect("run() returns after stop()")
            .expect("engine task joins cleanly");
    }

    #[tokio::test]
    async fn failing_sink_loop_survives_and_counts_errors() {
        let mut harness = start(true);
        harness
            .tx
            .send(frame(0, 0, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(300)).await;
        assert!(!harness.join.is_finished(), "loop alive with failing sink");
        let report = stop_and_report(&mut harness).await;
        assert!(report.counters.frames_processed >= 1);
        assert!(report.counters.sink_errors > 0, "sink errors counted");
        // The engine fell back to neutral on every failed send, and
        // the recording sink observed those attempts.
        let states = recorded(&harness.states);
        assert!(
            states.iter().any(|s| *s == OutputState::neutral()),
            "neutral fallback attempted on sink failure"
        );
    }

    #[tokio::test]
    async fn stop_while_source_stuck_returns_promptly() {
        let (sink, _states) = RecordingSink::new(false);
        let engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            StuckSource,
            Box::new(sink),
        );
        let stop = engine.stop_handle();
        let join = tokio::spawn(engine.run());
        sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        stop.stop();
        let report = timeout(Duration::from_secs(5), join)
            .await
            .expect("run() returns within 5 s of stop() with a stuck source")
            .expect("engine task joins cleanly");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stop bounded: {:?}",
            started.elapsed()
        );
        assert_eq!(report.counters.frames_processed, 0);
    }

    #[tokio::test]
    async fn stop_before_run_returns_immediately() {
        let (tx, rx) = mpsc::channel(32);
        drop(tx);
        let (sink, _states) = RecordingSink::new(false);
        let engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        );
        engine.stop();
        let report = timeout(Duration::from_secs(5), Box::pin(engine.run()))
            .await
            .expect("run() returns promptly when already stopped");
        assert_eq!(report.counters.frames_processed, 0);
    }

    #[tokio::test]
    async fn watchdog_stale_sends_neutral() {
        let mut harness = start(false);
        harness
            .tx
            .send(frame(0, 0, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(100)).await;
        // One live frame, then silence: after 250 ms the watchdog is
        // stale and every tick sends neutral.
        sleep(Duration::from_millis(500)).await;
        let states = recorded(&harness.states);
        assert!(
            states.iter().any(|s| *s == OutputState::neutral()),
            "neutral observed while stale, before stop: {states:?}"
        );
        assert!(
            states.iter().any(|s| s.steering > 0.9),
            "live frame was sent before going stale"
        );
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_processed, 1);
    }

    #[tokio::test]
    async fn f4_arrival_gap_and_counters_are_recorded() {
        // F4 (v2.0.21): three frames 50 ms apart — the engine
        // records the receipt spacing (arrival gap ≈ 50 ms), the
        // received count, the age at output (receipt → send, a
        // fraction of a tick), and the output sends.
        let mut harness = start(false);
        for (seq, ts) in [(0, 0), (1, 5_000), (2, 10_000)] {
            harness
                .tx
                .send(frame(seq, ts, 3300))
                .await
                .expect("source channel open");
            sleep(Duration::from_millis(50)).await;
        }
        sleep(Duration::from_millis(100)).await;
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_processed, 3);
        assert_eq!(report.metrics.frames_received, 3);
        assert_eq!(report.metrics.stale_dropped, 0);
        assert!(
            report.metrics.outputs_sent >= 3,
            "outputs sent: {}",
            report.metrics.outputs_sent
        );
        assert!(report.metrics.frames_per_tick_max >= 1);
        let gap = report
            .metrics
            .arrival_gap_p99()
            .expect("arrival gap measured");
        assert!(
            (20_000..=200_000).contains(&gap),
            "arrival-gap p99 {gap} µs for 50 ms-spaced frames"
        );
        let age = report
            .metrics
            .age_at_output_p99()
            .expect("age at output measured");
        assert!(
            age < 100_000,
            "age-at-output p99 {age} µs must stay well under one tick"
        );
    }

    #[tokio::test]
    async fn f4_duplicate_is_counted_stale_not_received() {
        // F4: a retransmitted frame is a duplicate — it counts in
        // `stale_dropped` (and the duplicate counter), never in
        // `frames_received` and never in the arrival-gap series.
        let mut harness = start(false);
        for _ in 0..2 {
            harness
                .tx
                .send(frame(0, 0, 3300))
                .await
                .expect("source channel open");
        }
        sleep(Duration::from_millis(100)).await;
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.counters.frames_processed, 1);
        assert_eq!(report.counters.frames_dropped_duplicate, 1);
        assert_eq!(report.metrics.frames_received, 1);
        assert_eq!(report.metrics.stale_dropped, 1);
        assert_eq!(
            report.metrics.arrival_gap_p99(),
            None,
            "one accepted frame defines no gap"
        );
    }

    #[tokio::test]
    async fn f5_wait_wake_returns_on_frame_arrival() {
        // F5 (v2.0.21): `wait_wake` resolves on frame arrival even
        // when the tick is far away — the run loop no longer waits
        // out the tick (or the 100 ms parked sleep) to process a
        // frame. The delivered frame is stored in `pending_frame`,
        // never dropped.
        let (tx, rx) = mpsc::channel(32);
        let (sink, _states) = RecordingSink::new(false);
        let mut engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        );
        tx.send(frame(7, 0, 3300)).await.expect("channel open");
        let wake = timeout(
            Duration::from_secs(2),
            engine.wait_wake(tokio::time::sleep(Duration::from_secs(10))),
        )
        .await
        .expect("wait_wake resolves on frame arrival, not on the tick");
        assert_eq!(wake, Wake::Frame);
        assert_eq!(
            engine.pending_frame.as_ref().map(|(frame, _)| frame.seq),
            Some(7),
            "the woken frame is kept for the drain"
        );
        // No frame queued: the tick arm wins instead.
        let wake = timeout(Duration::from_secs(2), engine.wait_wake(async {}))
            .await
            .expect("wait_wake resolves on the tick");
        assert_eq!(wake, Wake::Tick);
        assert_eq!(
            engine.pending_frame.as_ref().map(|(frame, _)| frame.seq),
            Some(7),
            "a tick wake leaves the pending frame alone"
        );
    }

    #[tokio::test]
    async fn ping_request_sent_each_second() {
        let (tx, rx) = mpsc::channel(32);
        let (sink, _states) = RecordingSink::new(false);
        let (ping_sender, sent) = RecordingPingSender::new();
        let engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        )
        .with_ping_sender(Box::new(ping_sender));
        let stop = engine.stop_handle();
        let join = tokio::spawn(engine.run());
        drop(tx);
        // Wait for the pings instead of a fixed sleep: the 0/1/2 s
        // pings can land late on a loaded runner, past the old
        // 200 ms margin.
        let pings_landed = timeout(Duration::from_secs(10), async {
            loop {
                if sent.lock().expect("ping sent lock").len() >= 2 {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(pings_landed.is_ok(), "pings at 0 s, 1 s, 2 s");
        stop.stop();
        let report = timeout(Duration::from_secs(5), join)
            .await
            .expect("run() returns after stop()")
            .expect("engine task joins cleanly");
        let sent = sent.lock().expect("ping sent lock");
        assert!(sent.len() >= 2, "pings at 0 s, 1 s, 2 s: {}", sent.len());
        assert_eq!(sent[0].seq, 0);
        assert_eq!(sent[1].seq, 1);
        // No replies: every round times out, E2E stays unmeasured.
        assert!(report.ping_timeouts >= 1);
        assert_eq!(report.ping_last_delay_us, None);
        assert_eq!(report.metrics.e2e_latency_p99(), None);
    }

    #[tokio::test]
    async fn ping_reply_feeds_e2e_metric() {
        let (tx, rx) = mpsc::channel(32);
        let (sink, _states) = RecordingSink::new(false);
        let (ping_sender, sent) = RecordingPingSender::new();
        let engine = WheelEngine::new(
            ProcessingPipeline::new(PipelinePlan::default()),
            ChannelSource::new(rx),
            Box::new(sink),
        )
        .with_ping_sender(Box::new(ping_sender));
        let reply_tx = engine.ping_reply_sender();
        let stop = engine.stop_handle();
        let join = tokio::spawn(engine.run());
        drop(tx);
        // Wait for the first ping instead of a fixed sleep: on a
        // loaded runner the engine task may not have run within
        // 150 ms, and `.first().expect()` would panic on an empty vec.
        let ping_arrived = timeout(Duration::from_secs(5), async {
            loop {
                if !sent.lock().expect("ping sent lock").is_empty() {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(ping_arrived.is_ok(), "a ping request was sent");
        let request = {
            let guard = sent.lock().expect("ping sent lock");
            *guard.first().expect("a ping request was sent")
        };
        // Board answers 100 µs after receiving, 50 µs processing.
        let reply = PingFrame::reply(request.seq, request.t0, request.t0 + 100, request.t0 + 150);
        reply_tx.send(reply).await.expect("reply channel open");
        sleep(Duration::from_millis(150)).await;
        stop.stop();
        let report = timeout(Duration::from_secs(5), join)
            .await
            .expect("run() returns after stop()")
            .expect("engine task joins cleanly");
        let delay = report
            .ping_last_delay_us
            .expect("reply measured an E2E delay");
        assert!(
            delay > 50_000,
            "delay reflects the ~150 ms round trip: {delay}"
        );
        assert_eq!(report.metrics.e2e_latency_p99(), Some(delay));
    }

    #[tokio::test]
    async fn status_packet_updates_metrics() {
        let mut harness = start(false);
        // Status first: seq_gap 7, tx_fail 3.
        harness
            .status_tx
            .send(status(7, 3))
            .await
            .expect("status channel open");
        sleep(Duration::from_millis(60)).await;
        harness
            .tx
            .send(frame(0, 0, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(60)).await;
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.metrics.seq_gap, 7);
        assert_eq!(report.metrics.tx_fail, 3);
    }

    /// v2.0.22: the board cycle values (`maxCycleUs` / `overruns` /
    /// governor) and the PC-side gap count reach the metrics — the
    /// loss split is `pc_seq_gaps` (air/PC) against `seq_gap` /
    /// `tx_fail` (board). The status packet is sent after the frames
    /// (the board sends status at 1 Hz, so the pass-through refreshes
    /// on that cadence, like `seq_gap` / `tx_fail` already did).
    #[tokio::test]
    async fn status_packet_updates_board_cycle_and_loss_split() {
        let mut harness = start(false);
        // Frames 0 then 3: the PC itself sees 2 skipped sequences.
        harness
            .tx
            .send(frame(0, 0, 3300))
            .await
            .expect("source channel open");
        harness
            .tx
            .send(frame(3, 5000, 3300))
            .await
            .expect("source channel open");
        sleep(Duration::from_millis(60)).await;
        let mut board_status = status(7, 3);
        board_status.overruns = 5;
        board_status.max_cycle_us = 2140;
        board_status.governor = 2;
        harness
            .status_tx
            .send(board_status)
            .await
            .expect("status channel open");
        sleep(Duration::from_millis(60)).await;
        let report = stop_and_report(&mut harness).await;
        assert_eq!(report.metrics.seq_gap, 7);
        assert_eq!(report.metrics.tx_fail, 3);
        assert_eq!(report.metrics.max_cycle_us, 2140);
        assert_eq!(report.metrics.overruns, 5);
        assert_eq!(report.metrics.governor, 2);
        assert_eq!(report.metrics.pc_seq_gaps, 2);
    }
}
