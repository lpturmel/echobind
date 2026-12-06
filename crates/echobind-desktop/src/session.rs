use crate::{
    trust::TrustedIds,
    video::I420Frame,
    video_renderer::{YuvFrame, YuvPlane},
};
use echobind_core::{
    input::{ClipboardAssembler, EventReceiver, EventSender, RemoteEvent},
    protocol::{
        CursorPosition, HostPresence, Packet, ServerStats, ViewerId, JUMBO_DATAGRAM_SIZE,
        MAX_DATAGRAM_SIZE, STANDARD_DATAGRAM_SIZE,
    },
    video::{fragment_video_frame_with_datagram_size, VideoFrame, VideoReassembler},
    AudioConfig, FrameRate as SessionFrameRate, HostOs, SessionConfig, VideoCodec, VideoConfig,
};
use openh264::{
    decoder::Decoder,
    encoder::{
        BitRate, Complexity, Encoder, EncoderConfig, FrameRate as EncoderFrameRate,
        FrameType as EncodedFrameType, IntraFramePeriod, RateControlMode, UsageType,
    },
    formats::YUVSource,
    OpenH264API,
};
use scap::{
    capturer::{Capturer, Options, Resolution},
    frame::{BGRAFrame, Frame, FrameType, YUVFrame},
};
use socket2::SockRef;
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    net::{SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tracing::{debug, info, warn};

#[cfg(target_os = "windows")]
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        System::Threading::{
            CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, SYNCHRONIZATION_SYNCHRONIZE,
            TIMER_MODIFY_STATE,
        },
    },
};

#[path = "audio.rs"]
mod audio;

#[path = "remote_input.rs"]
mod remote_input;

#[cfg(target_os = "macos")]
#[path = "decoder_macos.rs"]
mod decoder_macos;

#[cfg(target_os = "windows")]
#[path = "decoder_windows.rs"]
mod decoder_windows;

#[cfg(target_os = "macos")]
#[path = "hardware_macos.rs"]
mod hardware_macos;

#[cfg(target_os = "windows")]
#[path = "hardware_windows.rs"]
mod hardware_windows;

const CONNECTION_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a host restores a returning viewer without asking for approval.
pub const RECONNECT_GRACE: Duration = Duration::from_secs(30);
/// A viewer that hears nothing from the host for this long starts
/// reconnecting. The host waits longer before it drops the viewer, so the
/// first Hellos of a reconnect usually find the viewer's slot still held.
const HOST_SILENCE_TIMEOUT: Duration = Duration::from_secs(8);
/// A connected viewer requires sustained ICMP port-closed replies before
/// treating the host as gone, avoiding disconnects from transient NIC hiccups.
const PORT_CLOSED_CONFIRM_AFTER: Duration = Duration::from_secs(2);
/// A viewer gives up reconnecting once the host would no longer restore it
/// without a fresh approval.
const RECONNECT_WINDOW: Duration = RECONNECT_GRACE;
/// UDP can drop any one datagram, so a farewell is sent more than once.
const GOODBYE_COPIES: usize = 3;
const KEYFRAME_RETRY_INTERVAL: Duration = Duration::from_millis(100);
/// A viewer replaces a socket whose receives keep failing for this long.
const SOCKET_REBUILD_AFTER: Duration = Duration::from_secs(1);
/// How often a host logs a socket error that keeps repeating.
const SOCKET_ERROR_LOG_INTERVAL: Duration = Duration::from_secs(5);
const SOCKET_TIMEOUT: Duration = Duration::from_millis(20);
const VIDEO_SOCKET_WRITE_TIMEOUT: Duration = Duration::from_millis(5);
const VIDEO_REASSEMBLY_AGE: Duration = Duration::from_millis(100);
// Must absorb a ~90 ms VideoToolbox hardware session cold-start at 100-120 FPS
// (~10-12 frames) without overflowing into an IDR recovery storm. Steady-state
// queue depth stays at 0-1 frames because hardware decode outpaces frame rate.
const VIDEO_DECODE_QUEUE_CAPACITY: usize = 24;
const VIDEO_REORDER_WINDOW: usize = 4;
pub(super) const VIDEO_SEND_STALE_AGE: Duration = Duration::from_millis(50);
const CLIENT_SOCKET_BUFFER_SIZE: usize = 16 * 1024 * 1024;
const HOST_SOCKET_BUFFER_SIZE: usize = 8 * 1024 * 1024;
const HELLO_INTERVAL: Duration = Duration::from_millis(400);
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);
const KEYFRAME_REQUEST_LOG_INTERVAL: Duration = Duration::from_secs(1);
#[cfg(any(target_os = "macos", target_os = "windows"))]
const VIDEO_PACING_RATE_MULTIPLIER: u64 = 3;
#[cfg(any(target_os = "macos", target_os = "windows"))]
const VIDEO_PACING_BATCH_BYTES: usize = 8 * STANDARD_DATAGRAM_SIZE;
#[cfg(target_os = "macos")]
const VIDEO_PACING_SLEEP_GUARD: Duration = Duration::from_micros(500);
#[cfg(target_os = "windows")]
const VIDEO_PACING_SLEEP_GUARD: Duration = Duration::from_millis(2);
#[cfg(target_os = "windows")]
const VIDEO_PACING_TIMER_SPIN_GUARD: Duration = Duration::from_micros(50);

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(super) struct DatagramPacer {
    bits_per_second: u64,
    next_batch_at: Instant,
    #[cfg(target_os = "windows")]
    waiter: PreciseSleeper,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(super) fn video_pacing_batch_datagrams(datagram_size: usize) -> usize {
    (VIDEO_PACING_BATCH_BYTES / datagram_size.max(1)).max(1)
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl DatagramPacer {
    pub(super) fn new(bits_per_second: u32) -> Self {
        Self {
            // Smooth a frame over roughly one quarter of its configured frame
            // budget. This avoids UDP microbursts without adding a full frame
            // of transport latency.
            bits_per_second: u64::from(bits_per_second.max(1))
                .saturating_mul(VIDEO_PACING_RATE_MULTIPLIER),
            next_batch_at: Instant::now(),
            #[cfg(target_os = "windows")]
            waiter: PreciseSleeper::new(),
        }
    }

    pub(super) fn begin_frame(&mut self) {
        let now = Instant::now();
        if self.next_batch_at < now {
            self.next_batch_at = now;
        }
    }

    pub(super) fn account(&mut self, bytes: usize) {
        let transmission_nanos = (bytes as u128)
            .saturating_mul(8)
            .saturating_mul(1_000_000_000)
            / u128::from(self.bits_per_second);
        self.next_batch_at +=
            Duration::from_nanos(transmission_nanos.min(u128::from(u64::MAX)) as u64);
    }

    pub(super) fn wait(&self) {
        #[cfg(target_os = "windows")]
        self.waiter.wait_until(self.next_batch_at);

        #[cfg(target_os = "macos")]
        loop {
            let Some(remaining) = self.next_batch_at.checked_duration_since(Instant::now()) else {
                return;
            };
            if remaining > VIDEO_PACING_SLEEP_GUARD {
                thread::sleep(remaining - VIDEO_PACING_SLEEP_GUARD);
            } else {
                while Instant::now() < self.next_batch_at {
                    std::hint::spin_loop();
                }
                return;
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub(super) struct PreciseSleeper {
    timer: Option<HANDLE>,
    spin_guard: Duration,
}

#[cfg(target_os = "windows")]
impl PreciseSleeper {
    pub(super) fn new() -> Self {
        let access = TIMER_MODIFY_STATE.0 | SYNCHRONIZATION_SYNCHRONIZE.0;
        let high_resolution = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                access,
            )
        };
        let (timer, spin_guard) = match high_resolution {
            Ok(timer) => (Some(timer), VIDEO_PACING_TIMER_SPIN_GUARD),
            Err(_) => (
                unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), 0, access).ok() },
                VIDEO_PACING_SLEEP_GUARD,
            ),
        };
        Self { timer, spin_guard }
    }

    pub(super) fn sleep(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        // NVENC uses this path only for transient BUSY backoff. Do not reuse
        // the pacer's spin-tail policy here: when high-resolution timers are
        // unavailable, its 2 ms guard would busy-spin every 1 ms retry on a
        // highest-priority submission thread for the entire overload window.
        if let Some(timer) = self.timer {
            let ticks = duration.as_nanos().div_ceil(100).min(i64::MAX as u128) as i64;
            let due_time = -ticks.max(1);
            let armed = unsafe { SetWaitableTimer(timer, &due_time, 0, None, None, false).is_ok() };
            if armed && unsafe { WaitForSingleObject(timer, INFINITE) } == WAIT_OBJECT_0 {
                return;
            }
        }
        thread::sleep(duration);
    }

    fn wait_until(&self, deadline: Instant) {
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            if let Some(timer) = self.timer {
                if remaining > self.spin_guard {
                    let timer_wait = remaining - self.spin_guard;
                    let ticks = timer_wait.as_nanos().div_ceil(100).min(i64::MAX as u128) as i64;
                    let due_time = -ticks.max(1);
                    let armed =
                        unsafe { SetWaitableTimer(timer, &due_time, 0, None, None, false).is_ok() };
                    if armed && unsafe { WaitForSingleObject(timer, INFINITE) } == WAIT_OBJECT_0 {
                        continue;
                    }
                }
            } else if remaining > VIDEO_PACING_SLEEP_GUARD {
                thread::sleep(remaining - VIDEO_PACING_SLEEP_GUARD);
                continue;
            }

            while Instant::now() < deadline {
                std::hint::spin_loop();
            }
            return;
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for PreciseSleeper {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            unsafe {
                let _ = CloseHandle(timer);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoResolution {
    Native,
    P720,
    P1080,
}

impl VideoResolution {
    pub const fn dimensions(self) -> Option<(u32, u32)> {
        match self {
            Self::Native => None,
            Self::P720 => Some((1280, 720)),
            Self::P1080 => Some((1920, 1080)),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::P720 => "720p",
            Self::P1080 => "1080p",
        }
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn capture_resolution(self) -> Resolution {
        match self {
            Self::Native => Resolution::Captured,
            Self::P720 => Resolution::_720p,
            Self::P1080 => Resolution::_1080p,
        }
    }
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
enum CapturedFrame {
    Nv12(YUVFrame),
    Bgra(BGRAFrame),
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
impl CapturedFrame {
    fn update_i420(
        &self,
        destination: &mut I420Frame,
        resolution: VideoResolution,
    ) -> Result<(), String> {
        match self {
            Self::Nv12(frame) => destination.update_from_nv12(frame),
            Self::Bgra(frame) => {
                let (width, height) = match resolution.dimensions() {
                    Some(dimensions) => dimensions,
                    None => (
                        u32::try_from(frame.width).map_err(|_| "negative capture width")?,
                        u32::try_from(frame.height).map_err(|_| "negative capture height")?,
                    ),
                };
                destination.update_from_bgra_scaled(frame, width, height)
            }
        }
    }
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
struct CapturedSample {
    frame: CapturedFrame,
    captured_at: Instant,
}

type CaptureSlot = Arc<(Mutex<Option<CapturedSample>>, Condvar)>;
pub(super) type LatestFrame = Arc<Mutex<Option<DisplayFrame>>>;
pub(super) type FrameNotifier = Arc<dyn Fn() + Send + Sync>;
pub(super) type PendingServerStats = Arc<Mutex<Option<ServerStats>>>;

#[derive(Clone, Debug)]
pub(super) struct DisplayFrame {
    pub width: usize,
    pub height: usize,
    pub data: DisplayFrameData,
    pub published_at: Instant,
}

#[derive(Clone, Debug)]
pub(super) enum DisplayFrameData {
    /// Decoded planes the GPU converts to RGB while drawing.
    Yuv(YuvFrame),
    #[cfg(target_os = "macos")]
    Nv12(apple_cf::cv::CVPixelBuffer),
}

#[derive(Default)]
pub(super) struct ClientMetrics {
    received_bytes: AtomicU64,
    reassembled_frames: AtomicU64,
    decoded_frames: AtomicU64,
    dropped_frames: AtomicU64,
    reassembly_us: AtomicU64,
    reassembly_samples: AtomicU64,
    decode_us: AtomicU64,
    decode_samples: AtomicU64,
    decode_queue_us: AtomicU64,
    decode_queue_samples: AtomicU64,
    jitter_us: AtomicU64,
    jitter_samples: AtomicU64,
    rtt_us: AtomicU64,
    lost_frames: AtomicU64,
}

#[derive(Clone, Debug)]
pub(super) struct ReceivedVideoFrame {
    pub frame: VideoFrame,
    pub received_at: Instant,
}

#[derive(Clone)]
pub(super) struct DecodeQueue {
    inner: Arc<(Mutex<DecodeQueueState>, Condvar)>,
}

#[derive(Default)]
struct DecodeQueueState {
    frames: VecDeque<ReceivedVideoFrame>,
    waiting_for_keyframe: bool,
    generation: u64,
}

#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
pub(super) fn codec_from_atomic(value: u8) -> VideoCodec {
    match value {
        1 => VideoCodec::H265,
        _ => VideoCodec::H264,
    }
}

pub(super) fn codec_to_atomic(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::H265 => 1,
        _ => 0,
    }
}

fn codec_env_forces_h264() -> bool {
    std::env::var("ECHOBIND_CODEC").is_ok_and(|value| value.eq_ignore_ascii_case("h264"))
}

fn host_supports_hevc() -> bool {
    cfg!(target_os = "windows") && !codec_env_forces_h264()
}

fn client_supports_hevc() -> bool {
    #[cfg(target_os = "macos")]
    {
        decoder_macos::supports_hardware_hevc() && !codec_env_forces_h264()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

fn negotiated_codec(host_hevc: bool, client_hevc: bool, video: bool) -> VideoCodec {
    if video && host_hevc && client_hevc {
        VideoCodec::H265
    } else {
        VideoCodec::H264
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeQueuePush {
    Queued,
    WaitingForKeyframe,
    Overflowed,
}

impl DecodeQueue {
    fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(DecodeQueueState::default()), Condvar::new())),
        }
    }

    fn push(&self, frame: ReceivedVideoFrame) -> DecodeQueuePush {
        let (lock, ready) = &*self.inner;
        let mut state = lock.lock().unwrap();
        if state.waiting_for_keyframe && !frame.frame.is_keyframe {
            return DecodeQueuePush::WaitingForKeyframe;
        }
        if state.frames.len() >= VIDEO_DECODE_QUEUE_CAPACITY {
            state.frames.clear();
            state.waiting_for_keyframe = true;
            if !frame.frame.is_keyframe {
                return DecodeQueuePush::Overflowed;
            }
        }
        if frame.frame.is_keyframe {
            state.waiting_for_keyframe = false;
        }
        state.frames.push_back(frame);
        ready.notify_one();
        DecodeQueuePush::Queued
    }

    /// Pops the next frame together with the decoder generation it belongs
    /// to. Both are read under one lock because the receive thread advances
    /// the generation and queues the new IDR back to back. A decoder that read
    /// the generation before waiting here would build its new session under
    /// the old generation, discard every picture as stale, and keep requesting
    /// keyframes until a lucky wake-up order broke the cycle.
    pub(super) fn pop_timeout(&self, timeout: Duration) -> Option<(ReceivedVideoFrame, u64)> {
        let (lock, ready) = &*self.inner;
        let mut state = lock.lock().unwrap();
        if state.frames.is_empty() {
            state = ready.wait_timeout(state, timeout).unwrap().0;
        }
        let frame = state.frames.pop_front()?;
        Some((frame, state.generation))
    }

    fn require_keyframe(&self) {
        let mut state = self.inner.0.lock().unwrap();
        state.frames.clear();
        state.waiting_for_keyframe = true;
        state.generation = state.generation.wrapping_add(1);
        self.inner.1.notify_all();
    }

    fn generation(&self) -> u64 {
        self.inner.0.lock().unwrap().generation
    }
}

#[derive(Clone, Debug)]
pub enum SessionEvent {
    Listening(SocketAddr),
    AwaitingApproval,
    PendingConnection {
        peer: SocketAddr,
        video: bool,
        /// The viewer's identity, which a host can choose to always allow.
        /// Viewers that predate identities send none.
        viewer: Option<ViewerId>,
    },
    Connected(SocketAddr),
    /// The identity of the viewer a host just connected, when it sent one.
    ViewerIdentity(ViewerId),
    /// Whether the connected session carries video, or only audio.
    PeerMedia {
        video: bool,
    },
    ConnectionRejected(String),
    /// The peer stopped responding. A viewer keeps reconnecting on its own;
    /// a host keeps sharing and restores the viewer if it returns.
    Disconnected(String),
    /// The connected viewer disconnected on purpose.
    ViewerLeft(SocketAddr),
    /// A viewer waiting for approval cancelled its request.
    RequestWithdrawn(SocketAddr),
    /// The viewer's network thread ended the session on its own.
    ViewerEnded(ViewerEnd),
    CaptureReady,
    VideoConfigured {
        width: u32,
        height: u32,
    },
    VideoBackend(String),
    AudioBackend(String),
    CursorPosition(CursorPosition),
    /// Text the host copied at the viewer's request, for the viewer's own
    /// clipboard.
    RemoteClipboard(String),
    /// The host offers remote control, but this computer won't accept
    /// injected input yet.
    ControlUnavailable(String),
    /// Remote input is currently blocked by the host OS (e.g. an elevated
    /// window or UAC prompt on Windows), or `None` once input flows again.
    ControlBlocked(Option<String>),
    Stats(ServerStats),
    ServerStats(ServerStats),
    ClientStats {
        received_fps: f32,
        decoded_fps: f32,
        megabits_per_second: f32,
        dropped_frames: u64,
        reassembly_ms: f32,
        decode_ms: f32,
        decode_queue_ms: f32,
        jitter_ms: f32,
        rtt_ms: f32,
        lost_frames: u64,
    },
    TransportConfigured {
        datagram_size: usize,
    },
    Error(String),
}

/// Why a viewer's session ended without the user stopping it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewerEnd {
    /// The host stopped sharing or quit Echobind.
    HostStopped,
    /// Nothing listens at the host's address and port.
    HostNotSharing,
    /// The host stayed silent for the whole reconnect window.
    HostUnreachable,
    Failed(String),
}

/// Input the viewer forwards to a host that allows remote control.
#[derive(Clone, Debug)]
pub enum ControlInput {
    Event(RemoteEvent),
    /// Pastes this text on the host: it becomes the host's clipboard, then
    /// the host performs its paste shortcut.
    Paste(String),
}

fn current_host_os() -> Option<HostOs> {
    if cfg!(target_os = "windows") {
        Some(HostOs::Windows)
    } else if cfg!(target_os = "macos") {
        Some(HostOs::MacOs)
    } else if cfg!(target_os = "linux") {
        Some(HostOs::Linux)
    } else {
        None
    }
}

fn host_os_to_atomic(os: Option<HostOs>) -> u8 {
    match os {
        None => 0,
        Some(HostOs::Windows) => 1,
        Some(HostOs::MacOs) => 2,
        Some(HostOs::Linux) => 3,
    }
}

fn host_os_from_atomic(value: u8) -> Option<HostOs> {
    match value {
        1 => Some(HostOs::Windows),
        2 => Some(HostOs::MacOs),
        3 => Some(HostOs::Linux),
        _ => None,
    }
}

/// A viewer's outgoing remote-control stream. The UI thread queues and sends
/// input itself, so a key press never waits for the network thread's next
/// wake-up; the network thread handles acknowledgements and resends.
struct InputLink {
    /// A clone of the network thread's socket, replaced when it rebuilds it.
    socket: Mutex<UdpSocket>,
    sender: Mutex<EventSender>,
    /// The host accepted this viewer and allows remote control.
    enabled: AtomicBool,
    /// The host accepts `RemoteEvent::PointerDelta` for pointer-locked games.
    relative_pointer: AtomicBool,
    /// The host's operating system, when advertised in `SessionConfig`.
    host_os: AtomicU8,
}

impl InputLink {
    fn send(&self, inputs: impl IntoIterator<Item = ControlInput>) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let mut sender = self.sender.lock().unwrap();
        for input in inputs {
            match input {
                ControlInput::Event(event) => {
                    if !sender.push(&event) {
                        warn!("The host stopped acknowledging input; released held keys");
                    }
                }
                ControlInput::Paste(text) => {
                    if sender.push_clipboard(&text) {
                        sender.push(&RemoteEvent::Shortcut(
                            echobind_core::input::Shortcut::Paste,
                        ));
                    } else {
                        warn!("Not pasting {} bytes: too large to send", text.len());
                    }
                }
            }
        }
        let mut packet = Vec::with_capacity(STANDARD_DATAGRAM_SIZE);
        let socket = self.socket.lock().unwrap();
        sender.send_new(&mut packet, |datagram| {
            let _ = socket.send(datagram);
        });
    }

    fn acknowledge(&self, sequence: u64, packet: &mut Vec<u8>) {
        let mut sender = self.sender.lock().unwrap();
        sender.acknowledge(sequence);
        let socket = self.socket.lock().unwrap();
        sender.send_new(packet, |datagram| {
            let _ = socket.send(datagram);
        });
    }

    fn resend_if_due(&self, packet: &mut Vec<u8>) {
        let mut sender = self.sender.lock().unwrap();
        if sender.retransmit_due(Instant::now()) {
            let socket = self.socket.lock().unwrap();
            sender.retransmit(packet, |datagram| {
                let _ = socket.send(datagram);
            });
        }
    }

    /// Stops forwarding and drops queued input; a release-all goes out first
    /// thing once the host accepts this viewer again.
    fn suspend(&self) {
        self.enabled.store(false, Ordering::Release);
        self.relative_pointer.store(false, Ordering::Release);
        self.sender.lock().unwrap().discard();
    }
}

#[derive(Clone, Copy, Debug)]
enum HostCommand {
    Accept(SocketAddr),
    Reject(SocketAddr),
}

pub struct DesktopSession {
    running: Arc<AtomicBool>,
    host_commands: Option<mpsc::Sender<HostCommand>>,
    audio_commands: Option<mpsc::Sender<Option<String>>>,
    events: mpsc::Receiver<SessionEvent>,
    latest_frame: LatestFrame,
    capture_slot: Option<CaptureSlot>,
    decode_queue: Option<DecodeQueue>,
    input: Option<Arc<InputLink>>,
    volume: audio::AudioGain,
    handles: Vec<JoinHandle<()>>,
}

/// The accepted viewer as each host pipeline sees it. Audio, control and stats
/// always follow the viewer; video only does when the viewer asked for it.
struct HostPeers {
    active: Arc<Mutex<Option<SocketAddr>>>,
    video: Arc<Mutex<Option<SocketAddr>>>,
    epoch: Arc<AtomicU64>,
}

/// A host's remote-control plumbing: events for the injector thread, text it
/// copied for the viewer, and (on macOS) relative-move cursor updates.
struct HostControl {
    injector: mpsc::Sender<remote_input::InjectorCommand>,
    clipboard: mpsc::Receiver<String>,
    cursor: Option<mpsc::Receiver<CursorPosition>>,
}

/// The serialized session configs a host offers, chosen per viewer.
struct HostConfigs {
    h264_standard: Vec<u8>,
    h264_jumbo: Vec<u8>,
    hevc_standard: Vec<u8>,
    hevc_jumbo: Vec<u8>,
    audio_only: Vec<u8>,
    video: bool,
    hevc: bool,
}

impl HostConfigs {
    fn for_viewer(&self, datagram_size: usize, codec: VideoCodec, video: bool) -> &[u8] {
        if !video {
            &self.audio_only
        } else if codec == VideoCodec::H265 && self.hevc {
            if datagram_size == JUMBO_DATAGRAM_SIZE {
                &self.hevc_jumbo
            } else {
                &self.hevc_standard
            }
        } else if datagram_size == JUMBO_DATAGRAM_SIZE {
            &self.h264_jumbo
        } else {
            &self.h264_standard
        }
    }
}

impl DesktopSession {
    pub fn audio_output_devices() -> Result<Vec<String>, String> {
        audio::output_device_names()
    }

    /// Starts a host. With `video` off it shares system audio only and never
    /// captures the screen. Viewers whose IDs are in `trusted` are accepted
    /// without asking. With `remote_control` on, a video viewer's keyboard,
    /// mouse, and clipboard drive this computer.
    #[allow(clippy::too_many_arguments)]
    pub fn start_host(
        bind_addr: SocketAddr,
        frames_per_second: u32,
        bitrate_bps: u32,
        resolution: VideoResolution,
        jumbo_datagrams: bool,
        video: bool,
        volume: f32,
        trusted: TrustedIds,
        remote_control: bool,
    ) -> Result<Self, String> {
        let remote_control = remote_control && video && remote_input::SUPPORTED;
        let (audio_capture, audio_probe_error) = match audio::discover_system_audio_capture() {
            Ok(settings) => (Some(settings), None),
            Err(error) => (None, Some(error)),
        };
        if !video {
            if let Some(error) = &audio_probe_error {
                return Err(format!("System audio isn't available to share: {error}"));
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        if video {
            ensure_software_capture_available()?;
        }

        let socket = Arc::new(
            UdpSocket::bind(bind_addr)
                .map_err(|error| format!("Unable to bind {bind_addr}: {error}"))?,
        );
        configure_socket_buffers(&socket, HOST_SOCKET_BUFFER_SIZE)?;
        socket
            .set_read_timeout(Some(SOCKET_TIMEOUT))
            .map_err(|error| format!("Unable to configure server socket: {error}"))?;
        // Video, audio, and control share this socket. A full kernel send
        // buffer must drop a frame promptly instead of freezing the sender,
        // filling the NVENC ring, and being misdiagnosed as an encoder stall.
        socket
            .set_write_timeout(Some(VIDEO_SOCKET_WRITE_TIMEOUT))
            .map_err(|error| format!("Unable to bound server socket writes: {error}"))?;
        let local_addr = socket
            .local_addr()
            .map_err(|error| format!("Unable to read server address: {error}"))?;

        let running = Arc::new(AtomicBool::new(true));
        let active_peer = Arc::new(Mutex::new(None::<SocketAddr>));
        let video_peer = Arc::new(Mutex::new(None::<SocketAddr>));
        let peer_epoch = Arc::new(AtomicU64::new(0));
        let force_keyframe = Arc::new(AtomicBool::new(true));
        let active_datagram_size = Arc::new(AtomicUsize::new(STANDARD_DATAGRAM_SIZE));
        let active_codec = Arc::new(AtomicU8::new(codec_to_atomic(VideoCodec::H264)));
        let active_multi_fec = Arc::new(AtomicBool::new(false));
        let latest_frame = Arc::new(Mutex::new(None));
        let (event_tx, event_rx) = mpsc::channel();
        let (command_tx, command_rx) = mpsc::channel();
        let pending_server_stats = Arc::new(Mutex::new(None));
        let volume = audio::AudioGain::new(volume);

        let dimensions = if video {
            Some(configured_video_dimensions(resolution)?)
        } else {
            None
        };
        let session_config = SessionConfig {
            audio: audio_capture
                .as_ref()
                .map(audio::AudioCaptureSettings::session_config),
            video: dimensions.map(|(width, height)| VideoConfig {
                codec: VideoCodec::H264,
                width,
                height,
                frame_rate: SessionFrameRate {
                    numerator: frames_per_second,
                    denominator: 1,
                },
                bitrate_bps,
                datagram_size: STANDARD_DATAGRAM_SIZE as u16,
            }),
            remote_control,
            relative_pointer: remote_control,
            host_os: current_host_os(),
        };
        let serialize = |config: &SessionConfig| {
            serde_json::to_vec(config)
                .map_err(|error| format!("Unable to serialize session config: {error}"))
        };
        let mut h264_jumbo_config = session_config.clone();
        if let Some(video) = h264_jumbo_config.video.as_mut() {
            video.datagram_size = JUMBO_DATAGRAM_SIZE as u16;
        }
        let mut hevc_standard_config = session_config.clone();
        if let Some(video) = hevc_standard_config.video.as_mut() {
            video.codec = VideoCodec::H265;
        }
        let mut hevc_jumbo_config = hevc_standard_config.clone();
        if let Some(video) = hevc_jumbo_config.video.as_mut() {
            video.datagram_size = JUMBO_DATAGRAM_SIZE as u16;
        }
        let audio_only_config = SessionConfig {
            audio: session_config.audio.clone(),
            video: None,
            remote_control: false,
            relative_pointer: false,
            host_os: current_host_os(),
        };
        let configs = HostConfigs {
            h264_standard: serialize(&session_config)?,
            h264_jumbo: serialize(&h264_jumbo_config)?,
            hevc_standard: serialize(&hevc_standard_config)?,
            hevc_jumbo: serialize(&hevc_jumbo_config)?,
            audio_only: serialize(&audio_only_config)?,
            video,
            hevc: host_supports_hevc(),
        };

        let mut control_handles = Vec::new();
        let control = remote_control.then(|| {
            let (injector_tx, injector_rx) = mpsc::channel();
            let (clipboard_tx, clipboard_rx) = mpsc::channel();
            let (cursor_tx, cursor_rx) = if cfg!(target_os = "macos") {
                let (tx, rx) = mpsc::sync_channel(1);
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            control_handles.push(remote_input::spawn_injector(
                injector_rx,
                clipboard_tx,
                cursor_tx,
                dimensions,
                event_tx.clone(),
            ));
            HostControl {
                injector: injector_tx,
                clipboard: clipboard_rx,
                cursor: cursor_rx,
            }
        });
        let network_handle = spawn_host_network(
            socket.clone(),
            running.clone(),
            HostPeers {
                active: active_peer.clone(),
                video: video_peer.clone(),
                epoch: peer_epoch.clone(),
            },
            force_keyframe.clone(),
            command_rx,
            event_tx.clone(),
            configs,
            jumbo_datagrams,
            active_datagram_size.clone(),
            active_codec.clone(),
            active_multi_fec.clone(),
            pending_server_stats.clone(),
            trusted,
            control,
        );
        if let Some(error) = audio_probe_error {
            let _ = event_tx.send(SessionEvent::AudioBackend(format!(
                "Audio unavailable: {error}"
            )));
        }

        // Video pipelines follow `video_peer`, so an audio-only viewer never
        // starts screen capture or the encoder.
        #[cfg(target_os = "macos")]
        let (capture_slot, mut media_handles) = match dimensions {
            Some(_) => {
                let hardware_handle = hardware_macos::spawn_hardware_pipeline(
                    socket.clone(),
                    running.clone(),
                    video_peer,
                    force_keyframe.clone(),
                    event_tx.clone(),
                    frames_per_second,
                    bitrate_bps,
                    resolution,
                    active_datagram_size.clone(),
                    pending_server_stats.clone(),
                    // A controlling viewer sees its own cursor in place of
                    // the host's, which would trail it by the stream latency.
                    !remote_control,
                );
                (None::<CaptureSlot>, vec![hardware_handle])
            }
            None => (None, Vec::new()),
        };

        #[cfg(target_os = "windows")]
        let (capture_slot, mut media_handles) = match dimensions {
            Some((width, height)) => {
                let hardware_handle = hardware_windows::spawn_hardware_pipeline(
                    socket.clone(),
                    running.clone(),
                    video_peer,
                    peer_epoch,
                    force_keyframe.clone(),
                    event_tx.clone(),
                    frames_per_second,
                    bitrate_bps,
                    width,
                    height,
                    active_datagram_size.clone(),
                    active_codec.clone(),
                    active_multi_fec.clone(),
                    pending_server_stats.clone(),
                );
                (None::<CaptureSlot>, vec![hardware_handle])
            }
            None => (None, Vec::new()),
        };

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let (capture_slot, mut media_handles) = match dimensions {
            Some(_) => {
                let capture_slot: CaptureSlot = Arc::new((Mutex::new(None), Condvar::new()));
                let capture_handle = spawn_capture(
                    running.clone(),
                    capture_slot.clone(),
                    event_tx.clone(),
                    frames_per_second,
                    resolution,
                );
                let encoder_handle = spawn_encoder(
                    socket.clone(),
                    running.clone(),
                    video_peer,
                    force_keyframe.clone(),
                    capture_slot.clone(),
                    event_tx.clone(),
                    frames_per_second,
                    bitrate_bps,
                    resolution,
                    active_datagram_size.clone(),
                    pending_server_stats,
                );
                (Some(capture_slot), vec![capture_handle, encoder_handle])
            }
            None => (None, Vec::new()),
        };

        if let Some(settings) = audio_capture {
            media_handles.push(audio::spawn_audio_capture(
                socket,
                running.clone(),
                active_peer,
                event_tx.clone(),
                settings,
                volume.clone(),
            ));
        }
        let _ = event_tx.send(SessionEvent::Listening(local_addr));
        if let Some((width, height)) = dimensions {
            let _ = event_tx.send(SessionEvent::VideoConfigured { width, height });
        }
        // The injector ends once the network thread drops its sender.
        let mut handles = vec![network_handle];
        handles.append(&mut control_handles);
        handles.append(&mut media_handles);
        Ok(Self {
            running,
            host_commands: Some(command_tx),
            audio_commands: None,
            events: event_rx,
            latest_frame,
            capture_slot,
            decode_queue: None,
            input: None,
            volume,
            handles,
        })
    }

    /// Connects to a host. With `audio_only` set the viewer asks the host to
    /// skip video and ignores any video it still receives. `viewer_id` lets a
    /// host that trusts this device accept it without asking.
    pub fn start_client(
        server_addr: SocketAddr,
        audio_output_device: Option<String>,
        frame_notifier: FrameNotifier,
        audio_only: bool,
        volume: f32,
        viewer_id: ViewerId,
    ) -> Result<Self, String> {
        let socket = open_client_socket(server_addr)?;

        let running = Arc::new(AtomicBool::new(true));
        let latest_frame = Arc::new(Mutex::new(None));
        let decode_queue = DecodeQueue::new();
        let metrics = Arc::new(ClientMetrics::default());
        let decoder_needs_keyframe = Arc::new(AtomicBool::new(true));
        let active_codec = Arc::new(AtomicU8::new(codec_to_atomic(VideoCodec::H264)));
        let (event_tx, event_rx) = mpsc::channel();
        let (audio_command_tx, audio_command_rx) = mpsc::channel();
        let volume = audio::AudioGain::new(volume);
        let input = Arc::new(InputLink {
            socket: Mutex::new(
                socket
                    .try_clone()
                    .map_err(|error| format!("Unable to share the client socket: {error}"))?,
            ),
            sender: Mutex::new(EventSender::new()),
            enabled: AtomicBool::new(false),
            relative_pointer: AtomicBool::new(false),
            host_os: AtomicU8::new(0),
        });
        let network_handle = spawn_client_network(
            socket,
            server_addr,
            running.clone(),
            decode_queue.clone(),
            metrics.clone(),
            decoder_needs_keyframe.clone(),
            active_codec.clone(),
            event_tx.clone(),
            frame_notifier.clone(),
            audio_output_device,
            audio_command_rx,
            audio_only,
            volume.clone(),
            viewer_id,
            input.clone(),
        );
        let decoder_handle = spawn_video_decoder(
            running.clone(),
            decode_queue.clone(),
            latest_frame.clone(),
            metrics,
            decoder_needs_keyframe,
            active_codec,
            event_tx,
            frame_notifier,
        );

        Ok(Self {
            running,
            host_commands: None,
            audio_commands: Some(audio_command_tx),
            events: event_rx,
            latest_frame,
            capture_slot: None,
            decode_queue: Some(decode_queue),
            input: Some(input),
            volume,
            handles: vec![network_handle, decoder_handle],
        })
    }

    /// Sets the linear gain applied to shared audio on a host, or to playback
    /// on a viewer. Takes effect on the next audio buffer.
    pub fn set_volume(&self, gain: f32) {
        self.volume.set(gain);
    }

    /// Whether a viewer's input currently reaches the host.
    pub fn remote_control(&self) -> bool {
        self.input
            .as_ref()
            .is_some_and(|input| input.enabled.load(Ordering::Acquire))
    }

    /// Whether the host supports relative pointer deltas (`PointerDelta`).
    pub fn relative_pointer(&self) -> bool {
        self.input
            .as_ref()
            .is_some_and(|input| input.relative_pointer.load(Ordering::Acquire))
    }

    /// The host's operating system, once reported in `SessionConfig`.
    pub fn host_os(&self) -> Option<HostOs> {
        self.input
            .as_ref()
            .and_then(|input| host_os_from_atomic(input.host_os.load(Ordering::Acquire)))
    }

    /// Forwards a viewer's input to the host, if it allows remote control.
    pub fn send_input(&self, inputs: Vec<ControlInput>) {
        if let Some(input) = &self.input {
            input.send(inputs);
        }
    }

    pub fn accept(&self, peer: SocketAddr) {
        if let Some(commands) = &self.host_commands {
            let _ = commands.send(HostCommand::Accept(peer));
        }
    }

    pub fn reject(&self, peer: SocketAddr) {
        if let Some(commands) = &self.host_commands {
            let _ = commands.send(HostCommand::Reject(peer));
        }
    }

    pub fn set_audio_output_device(&self, device: Option<String>) {
        if let Some(commands) = &self.audio_commands {
            let _ = commands.send(device);
        }
    }

    pub fn drain_events(&self) -> impl Iterator<Item = SessionEvent> + '_ {
        self.events.try_iter()
    }

    pub fn take_latest_frame(&self) -> Option<DisplayFrame> {
        self.latest_frame.lock().unwrap().take()
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(slot) = &self.capture_slot {
            slot.1.notify_all();
        }
        if let Some(queue) = &self.decode_queue {
            queue.inner.1.notify_all();
        }
        self.host_commands.take();
        self.audio_commands.take();
        // Stop is complete only after every worker has dropped its socket and
        // platform media resources. The app invokes this method from a
        // dedicated shutdown thread so these joins never block egui.
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// A viewer's socket, connected to the host on a fresh ephemeral port.
fn open_client_socket(server_addr: SocketAddr) -> Result<UdpSocket, String> {
    let bind_addr = if server_addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind_addr)
        .map_err(|error| format!("Unable to create client socket: {error}"))?;
    configure_socket_buffers(&socket, CLIENT_SOCKET_BUFFER_SIZE)?;
    socket
        .connect(server_addr)
        .map_err(|error| format!("Unable to connect to {server_addr}: {error}"))?;
    socket
        .set_read_timeout(Some(SOCKET_TIMEOUT))
        .map_err(|error| format!("Unable to configure client socket: {error}"))?;
    Ok(socket)
}

fn configure_socket_buffers(socket: &UdpSocket, requested_size: usize) -> Result<(), String> {
    let socket_ref = SockRef::from(socket);
    let candidates = [
        requested_size,
        8 * 1024 * 1024,
        4 * 1024 * 1024,
        2 * 1024 * 1024,
        1024 * 1024,
    ];
    let mut last_recv_error = None;
    for size in candidates {
        if size > requested_size {
            continue;
        }
        match socket_ref.set_recv_buffer_size(size) {
            Ok(()) => {
                if size < requested_size {
                    debug!(
                        "UDP receive buffer capped by OS at {} bytes (requested {})",
                        size, requested_size
                    );
                }
                last_recv_error = None;
                break;
            }
            Err(error) => last_recv_error = Some(error),
        }
    }
    if let Some(error) = last_recv_error {
        return Err(format!("Unable to enlarge UDP receive buffer: {error}"));
    }

    let mut last_send_error = None;
    for size in candidates {
        if size > requested_size {
            continue;
        }
        match socket_ref.set_send_buffer_size(size) {
            Ok(()) => {
                if size < requested_size {
                    debug!(
                        "UDP send buffer capped by OS at {} bytes (requested {})",
                        size, requested_size
                    );
                }
                last_send_error = None;
                break;
            }
            Err(error) => last_send_error = Some(error),
        }
    }
    if let Some(error) = last_send_error {
        return Err(format!("Unable to enlarge UDP send buffer: {error}"));
    }
    Ok(())
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn ensure_software_capture_available() -> Result<(), String> {
    if !scap::is_supported() {
        return Err("Screen capture is not supported on this system".to_owned());
    }
    if !scap::has_permission() && !scap::request_permission() {
        return Err(
            "Screen capture permission was not granted. On macOS, grant it in System Settings and restart Echobind."
                .to_owned(),
        );
    }
    Ok(())
}

fn configured_video_dimensions(resolution: VideoResolution) -> Result<(u32, u32), String> {
    #[cfg(target_os = "windows")]
    let (native_width, native_height) = {
        let monitor = windows_capture::monitor::Monitor::primary()
            .map_err(|error| format!("Unable to find the primary display: {error}"))?;
        let width = monitor
            .width()
            .map_err(|error| format!("Unable to detect display width: {error}"))?;
        let height = monitor
            .height()
            .map_err(|error| format!("Unable to detect display height: {error}"))?;
        (width, height)
    };

    #[cfg(not(target_os = "windows"))]
    let (native_width, native_height) = {
        let mut probe = Capturer::build(Options {
            output_resolution: Resolution::Captured,
            ..Default::default()
        })
        .map_err(|error| format!("Unable to detect native display resolution: {error}"))?;
        let [width, height] = probe.get_output_frame_size();
        (width, height)
    };

    let (width, height) = match resolution.dimensions() {
        Some((max_width, max_height)) => {
            fit_capture_dimensions(native_width, native_height, max_width, max_height)
        }
        None => (native_width & !1, native_height & !1),
    };
    if width == 0 || height == 0 {
        return Err("Native display has invalid dimensions".to_owned());
    }
    Ok((width, height))
}

fn fit_capture_dimensions(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (max_width, max_height);
    }
    let scale = (max_width as f64 / width as f64)
        .min(max_height as f64 / height as f64)
        .min(1.0);
    let fitted_width = ((width as f64 * scale).floor() as u32).max(2) & !1;
    let fitted_height = ((height as f64 * scale).floor() as u32).max(2) & !1;
    (fitted_width, fitted_height)
}

impl Drop for DesktopSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Replaces the accepted viewer; `replacement` carries whether it receives
/// video. Returns the previous viewer.
fn replace_active_peer(
    peers: &HostPeers,
    replacement: Option<(SocketAddr, bool)>,
) -> Option<SocketAddr> {
    let previous = std::mem::replace(
        &mut *peers.active.lock().unwrap(),
        replacement.map(|(peer, _)| peer),
    );
    *peers.video.lock().unwrap() = replacement.and_then(|(peer, video)| video.then_some(peer));
    // The address can be reused after a disconnect, so SocketAddr alone is
    // not a session identity. Every transition advances an ABA-resistant
    // epoch consumed by the Windows capture and sender pipelines.
    peers.epoch.fetch_add(1, Ordering::AcqRel);
    previous
}

/// Capabilities folded across a viewer's Hellos (identified, legacy, and
/// extended).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingCapabilities {
    max_datagram_size: usize,
    video: bool,
    supports_hevc: bool,
    supports_multi_fec: bool,
}

/// Folds a pending viewer's latest Hello into what it asked for earlier. The
/// largest advertised datagram and capability bits win, and one audio-only
/// request is enough to keep video off, since viewers also send a legacy Hello
/// without the flag.
fn merge_pending_hello(
    previous: Option<PendingCapabilities>,
    advertised: usize,
    video: bool,
    supports_hevc: bool,
    supports_multi_fec: bool,
) -> PendingCapabilities {
    match previous {
        Some(prev) => PendingCapabilities {
            max_datagram_size: prev.max_datagram_size.max(advertised),
            video: prev.video && video,
            supports_hevc: prev.supports_hevc || supports_hevc,
            supports_multi_fec: prev.supports_multi_fec || supports_multi_fec,
        },
        None => PendingCapabilities {
            max_datagram_size: advertised,
            video,
            supports_hevc,
            supports_multi_fec,
        },
    }
}

/// Picks the datagram size for a viewer: jumbo only when the host enabled it,
/// the viewer supports it, and the viewer receives video.
fn negotiated_datagram_size(jumbo_requested: bool, client_max: usize, video: bool) -> usize {
    if video && jumbo_requested && client_max >= JUMBO_DATAGRAM_SIZE {
        JUMBO_DATAGRAM_SIZE
    } else {
        STANDARD_DATAGRAM_SIZE
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_host_network(
    socket: Arc<UdpSocket>,
    running: Arc<AtomicBool>,
    peers: HostPeers,
    force_keyframe: Arc<AtomicBool>,
    commands: mpsc::Receiver<HostCommand>,
    events: mpsc::Sender<SessionEvent>,
    configs: HostConfigs,
    jumbo_requested: bool,
    active_datagram_size: Arc<AtomicUsize>,
    active_codec: Arc<AtomicU8>,
    active_multi_fec: Arc<AtomicBool>,
    pending_server_stats: PendingServerStats,
    trusted: TrustedIds,
    control: Option<HostControl>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut packet_buffer = [0_u8; MAX_DATAGRAM_SIZE];
        let mut response = Vec::with_capacity(MAX_DATAGRAM_SIZE);
        // The viewer's input, and clipboard text going back to it. Both
        // streams start over whenever the viewer changes.
        let mut input_events = EventReceiver::new();
        let mut clipboard_events = EventSender::new();
        let mut control_packet = Vec::with_capacity(STANDARD_DATAGRAM_SIZE);
        let mut control_epoch = peers.epoch.load(Ordering::Acquire);
        let mut last_socket_error_log = None::<Instant>;
        // (peer, folded capabilities, identity)
        let mut pending_peer = None::<(SocketAddr, PendingCapabilities, Option<ViewerId>)>;
        let mut last_seen = None::<Instant>;
        // (peer, datagram_size, video, codec, multi_fec, viewer, since)
        let mut reconnect_peer =
            None::<(SocketAddr, usize, bool, VideoCodec, bool, Option<ViewerId>, Instant)>;
        let mut active_video = false;
        let mut active_viewer = None::<ViewerId>;
        let mut keyframe_requests = 0_u64;
        let mut keyframe_requests_since = Instant::now();

        while running.load(Ordering::Relaxed) {
            while let Ok(command) = commands.try_recv() {
                match command {
                    HostCommand::Accept(peer)
                        if pending_peer.is_some_and(|(pending, ..)| pending == peer) =>
                    {
                        let (_, caps, viewer) =
                            pending_peer.expect("the pending peer was just matched");
                        let datagram_size = negotiated_datagram_size(
                            jumbo_requested,
                            caps.max_datagram_size,
                            caps.video,
                        );
                        let codec = negotiated_codec(configs.hevc, caps.supports_hevc, caps.video);
                        let multi_fec = caps.video && caps.supports_multi_fec;
                        active_datagram_size.store(datagram_size, Ordering::Release);
                        active_codec.store(codec_to_atomic(codec), Ordering::Release);
                        active_multi_fec.store(multi_fec, Ordering::Release);
                        replace_active_peer(&peers, Some((peer, caps.video)));
                        active_video = caps.video;
                        active_viewer = viewer;
                        pending_peer = None;
                        reconnect_peer = None;
                        last_seen = Some(Instant::now());
                        force_keyframe.store(true, Ordering::Relaxed);
                        Packet::Config(configs.for_viewer(datagram_size, codec, caps.video))
                            .encode(&mut response);
                        if let Err(error) = socket.send_to(&response, peer) {
                            let _ = events.send(SessionEvent::Error(format!(
                                "Unable to accept {peer}: {error}"
                            )));
                            replace_active_peer(&peers, None);
                        } else {
                            let _ = events.send(SessionEvent::Connected(peer));
                            let _ = events.send(SessionEvent::PeerMedia { video: caps.video });
                            let _ =
                                events.send(SessionEvent::TransportConfigured { datagram_size });
                            if let Some(viewer) = viewer {
                                let _ = events.send(SessionEvent::ViewerIdentity(viewer));
                            }
                        }
                    }
                    HostCommand::Reject(peer)
                        if pending_peer.is_some_and(|(pending, ..)| pending == peer) =>
                    {
                        Packet::ConnectionRejected(b"Connection rejected by host")
                            .encode(&mut response);
                        let _ = socket.send_to(&response, peer);
                        pending_peer = None;
                    }
                    HostCommand::Accept(_) | HostCommand::Reject(_) => {}
                }
            }

            let epoch = peers.epoch.load(Ordering::Acquire);
            if epoch != control_epoch {
                control_epoch = epoch;
                input_events.reset();
                clipboard_events = EventSender::new();
                if let Some(control) = &control {
                    let _ = control
                        .injector
                        .send(remote_input::InjectorCommand::ReleaseAll);
                }
            }

            match socket.recv_from(&mut packet_buffer) {
                Ok((size, peer)) => {
                    let packet = match Packet::try_from(&packet_buffer[..size]) {
                        Ok(packet) => packet,
                        Err(error) => {
                            debug!("Ignoring invalid packet from {peer}: {error}");
                            continue;
                        }
                    };
                    let current_peer = *peers.active.lock().unwrap();

                    match packet {
                        Packet::Hello {
                            audio_only,
                            supports_hevc,
                            supports_multi_fec,
                            viewer_id,
                            ..
                        } if current_peer == Some(peer) => {
                            last_seen = Some(Instant::now());
                            // The identified Hello can trail a plain one that
                            // already restored or migrated this viewer.
                            if let (Some(viewer), None) = (viewer_id, active_viewer) {
                                active_viewer = Some(viewer);
                                let _ = events.send(SessionEvent::ViewerIdentity(viewer));
                            }
                            if active_video && supports_multi_fec {
                                active_multi_fec.store(true, Ordering::Release);
                            }
                            // Viewers send a legacy Hello alongside the one that
                            // carries their request, so an audio-only request
                            // sticks: it can downgrade video but never upgrade.
                            if audio_only && active_video {
                                active_video = false;
                                replace_active_peer(&peers, Some((peer, false)));
                                active_datagram_size
                                    .store(STANDARD_DATAGRAM_SIZE, Ordering::Release);
                                active_codec
                                    .store(codec_to_atomic(VideoCodec::H264), Ordering::Release);
                                active_multi_fec.store(false, Ordering::Release);
                                let _ = events.send(SessionEvent::PeerMedia { video: false });
                                let _ = events.send(SessionEvent::TransportConfigured {
                                    datagram_size: STANDARD_DATAGRAM_SIZE,
                                });
                            } else if active_video && supports_hevc && configs.hevc {
                                let previous =
                                    codec_from_atomic(active_codec.load(Ordering::Acquire));
                                if previous != VideoCodec::H265 {
                                    active_codec.store(
                                        codec_to_atomic(VideoCodec::H265),
                                        Ordering::Release,
                                    );
                                    replace_active_peer(&peers, Some((peer, true)));
                                    force_keyframe.store(true, Ordering::Release);
                                }
                            }
                            let datagram_size = active_datagram_size.load(Ordering::Acquire);
                            let codec = codec_from_atomic(active_codec.load(Ordering::Acquire));
                            Packet::Config(configs.for_viewer(datagram_size, codec, active_video))
                                .encode(&mut response);
                            let _ = socket.send_to(&response, peer);
                        }
                        Packet::Hello {
                            max_datagram_size,
                            audio_only,
                            supports_hevc,
                            supports_multi_fec,
                            viewer_id,
                        } if current_peer.is_some_and(|current| {
                            current != peer && current.ip() == peer.ip()
                        }) =>
                        {
                            // A manually restarted client keeps the same host
                            // address but receives a new ephemeral UDP port.
                            // Treat that Hello as an endpoint migration instead
                            // of rejecting the user's own Mac as a second peer.
                            let client_max = usize::from(max_datagram_size)
                                .clamp(STANDARD_DATAGRAM_SIZE, MAX_DATAGRAM_SIZE);
                            let video = configs.video && !audio_only;
                            let datagram_size =
                                negotiated_datagram_size(jumbo_requested, client_max, video);
                            let codec = negotiated_codec(configs.hevc, supports_hevc, video);
                            active_datagram_size.store(datagram_size, Ordering::Release);
                            active_codec.store(codec_to_atomic(codec), Ordering::Release);
                            active_multi_fec.store(video && supports_multi_fec, Ordering::Release);
                            replace_active_peer(&peers, Some((peer, video)));
                            active_video = video;
                            active_viewer = viewer_id;
                            last_seen = Some(Instant::now());
                            reconnect_peer = None;
                            force_keyframe.store(true, Ordering::Release);
                            Packet::Config(configs.for_viewer(datagram_size, codec, video))
                                .encode(&mut response);
                            if socket.send_to(&response, peer).is_ok() {
                                let _ = events.send(SessionEvent::Connected(peer));
                                let _ = events.send(SessionEvent::PeerMedia { video });
                                if let Some(viewer) = viewer_id {
                                    let _ = events.send(SessionEvent::ViewerIdentity(viewer));
                                }
                            }
                        }
                        // A viewer restarted within the grace window comes back
                        // from a new ephemeral port, so the grace follows the
                        // IP, as the endpoint migration above does.
                        Packet::Hello {
                            supports_hevc,
                            supports_multi_fec,
                            viewer_id,
                            ..
                        } if current_peer.is_none()
                            && reconnect_peer.is_some_and(|(returning, .., since)| {
                                returning.ip() == peer.ip() && since.elapsed() < RECONNECT_GRACE
                            }) =>
                        {
                            let (_, datagram_size, video, saved_codec, saved_multi_fec, viewer, _) =
                                reconnect_peer
                                    .take()
                                    .expect("the reconnect peer was just matched");
                            let viewer = viewer_id.or(viewer);
                            let codec = if saved_codec == VideoCodec::H265 {
                                VideoCodec::H265
                            } else {
                                negotiated_codec(configs.hevc, supports_hevc, video)
                            };
                            let multi_fec = video && (saved_multi_fec || supports_multi_fec);
                            active_datagram_size.store(datagram_size, Ordering::Release);
                            active_codec.store(codec_to_atomic(codec), Ordering::Release);
                            active_multi_fec.store(multi_fec, Ordering::Release);
                            replace_active_peer(&peers, Some((peer, video)));
                            active_video = video;
                            active_viewer = viewer;
                            last_seen = Some(Instant::now());
                            force_keyframe.store(true, Ordering::Release);
                            Packet::Config(configs.for_viewer(datagram_size, codec, video))
                                .encode(&mut response);
                            if let Err(error) = socket.send_to(&response, peer) {
                                replace_active_peer(&peers, None);
                                reconnect_peer = Some((
                                    peer,
                                    datagram_size,
                                    video,
                                    codec,
                                    multi_fec,
                                    viewer,
                                    Instant::now(),
                                ));
                                last_seen = None;
                                let _ = events.send(SessionEvent::Error(format!(
                                    "Unable to restore {peer}: {error}"
                                )));
                            } else {
                                let _ = events.send(SessionEvent::Connected(peer));
                                let _ = events.send(SessionEvent::PeerMedia { video });
                                if let Some(viewer) = viewer {
                                    let _ = events.send(SessionEvent::ViewerIdentity(viewer));
                                }
                            }
                        }
                        // A viewer the host chose to always allow is accepted
                        // from any address, as if the host approved it again.
                        Packet::Hello {
                            max_datagram_size,
                            audio_only,
                            supports_hevc,
                            supports_multi_fec,
                            viewer_id: Some(viewer),
                        } if current_peer.is_none()
                            && trusted.read().unwrap().contains(&viewer) =>
                        {
                            let advertised = usize::from(max_datagram_size)
                                .clamp(STANDARD_DATAGRAM_SIZE, MAX_DATAGRAM_SIZE);
                            let previous = pending_peer.filter(|(pending, ..)| *pending == peer);
                            let caps = merge_pending_hello(
                                previous.map(|(_, caps, _)| caps),
                                advertised,
                                configs.video && !audio_only,
                                supports_hevc,
                                supports_multi_fec,
                            );
                            let datagram_size = negotiated_datagram_size(
                                jumbo_requested,
                                caps.max_datagram_size,
                                caps.video,
                            );
                            let codec =
                                negotiated_codec(configs.hevc, caps.supports_hevc, caps.video);
                            let multi_fec = caps.video && caps.supports_multi_fec;
                            active_datagram_size.store(datagram_size, Ordering::Release);
                            active_codec.store(codec_to_atomic(codec), Ordering::Release);
                            active_multi_fec.store(multi_fec, Ordering::Release);
                            replace_active_peer(&peers, Some((peer, caps.video)));
                            active_video = caps.video;
                            active_viewer = Some(viewer);
                            // Another viewer's request is now refused on its
                            // next Hello, since the host is taken.
                            pending_peer = None;
                            reconnect_peer = None;
                            last_seen = Some(Instant::now());
                            force_keyframe.store(true, Ordering::Release);
                            Packet::Config(configs.for_viewer(datagram_size, codec, caps.video))
                                .encode(&mut response);
                            if let Err(error) = socket.send_to(&response, peer) {
                                let _ = events.send(SessionEvent::Error(format!(
                                    "Unable to accept {peer}: {error}"
                                )));
                                replace_active_peer(&peers, None);
                            } else {
                                let _ = events.send(SessionEvent::Connected(peer));
                                let _ = events.send(SessionEvent::PeerMedia { video: caps.video });
                                let _ = events
                                    .send(SessionEvent::TransportConfigured { datagram_size });
                                let _ = events.send(SessionEvent::ViewerIdentity(viewer));
                            }
                        }
                        Packet::Hello {
                            max_datagram_size,
                            audio_only,
                            supports_hevc,
                            supports_multi_fec,
                            viewer_id,
                        } if current_peer.is_none() => {
                            let advertised = usize::from(max_datagram_size)
                                .clamp(STANDARD_DATAGRAM_SIZE, MAX_DATAGRAM_SIZE);
                            let previous = pending_peer.filter(|(pending, ..)| *pending == peer);
                            let caps = merge_pending_hello(
                                previous.map(|(_, caps, _)| caps),
                                advertised,
                                configs.video && !audio_only,
                                supports_hevc,
                                supports_multi_fec,
                            );
                            let viewer = viewer_id.or(previous.and_then(|(.., viewer)| viewer));
                            pending_peer = Some((peer, caps, viewer));
                            // Ask again whenever the request changes, so the
                            // host answers what the viewer asks for now.
                            if previous.is_none_or(|(_, previous_caps, previous_viewer)| {
                                previous_caps.video != caps.video || previous_viewer != viewer
                            }) {
                                let _ = events.send(SessionEvent::PendingConnection {
                                    peer,
                                    video: caps.video,
                                    viewer,
                                });
                            }
                        }
                        Packet::Hello { .. } => {
                            Packet::ConnectionRejected(b"Host is already connected")
                                .encode(&mut response);
                            let _ = socket.send_to(&response, peer);
                        }
                        Packet::Ping(id) if current_peer == Some(peer) => {
                            last_seen = Some(Instant::now());
                            Packet::Pong(id).encode(&mut response);
                            let _ = socket.send_to(&response, peer);
                        }
                        Packet::VideoKeyframeRequest if current_peer == Some(peer) => {
                            last_seen = Some(Instant::now());
                            keyframe_requests = keyframe_requests.saturating_add(1);
                            force_keyframe.store(true, Ordering::Relaxed);
                        }
                        Packet::Goodbye if current_peer == Some(peer) => {
                            // A viewer that left on purpose gets no reconnect
                            // grace; a later request needs approval again.
                            replace_active_peer(&peers, None);
                            active_datagram_size.store(STANDARD_DATAGRAM_SIZE, Ordering::Release);
                            active_codec
                                .store(codec_to_atomic(VideoCodec::H264), Ordering::Release);
                            active_multi_fec.store(false, Ordering::Release);
                            active_viewer = None;
                            last_seen = None;
                            reconnect_peer = None;
                            let _ = events.send(SessionEvent::ViewerLeft(peer));
                        }
                        Packet::Goodbye
                            if pending_peer.is_some_and(|(pending, ..)| pending == peer) =>
                        {
                            pending_peer = None;
                            let _ = events.send(SessionEvent::RequestWithdrawn(peer));
                        }
                        Packet::Goodbye
                            if reconnect_peer.is_some_and(|(returning, ..)| returning == peer) =>
                        {
                            reconnect_peer = None;
                        }
                        Packet::Events {
                            base,
                            first,
                            payload,
                        } if current_peer == Some(peer) => {
                            last_seen = Some(Instant::now());
                            let mut batch = Vec::new();
                            let applied = input_events.receive(base, first, payload, |event| {
                                batch.push(event);
                            });
                            // Acknowledged even when ignored, so a viewer that
                            // isn't allowed control stops resending.
                            if let Some(control) = control.as_ref().filter(|_| active_video) {
                                if !batch.is_empty() {
                                    let _ = control
                                        .injector
                                        .send(remote_input::InjectorCommand::Events(batch));
                                }
                            }
                            Packet::EventsAck(applied).encode(&mut response);
                            let _ = socket.send_to(&response, peer);
                        }
                        Packet::EventsAck(sequence) if current_peer == Some(peer) => {
                            last_seen = Some(Instant::now());
                            clipboard_events.acknowledge(sequence);
                            clipboard_events.send_new(&mut control_packet, |datagram| {
                                let _ = socket.send_to(datagram, peer);
                            });
                        }
                        // Anyone may ask whether this host is sharing, so a
                        // saved session can show it online. The answer never
                        // touches the session or a pending request.
                        Packet::Probe => {
                            Packet::ProbeReply(HostPresence {
                                video: configs.video,
                                busy: current_peer.is_some(),
                            })
                            .encode(&mut response);
                            let _ = socket.send_to(&response, peer);
                        }
                        Packet::Clipboard(_)
                        | Packet::Audio(_)
                        | Packet::Video(_)
                        | Packet::CursorPosition(_)
                        | Packet::ServerStats(_)
                        | Packet::Config(_)
                        | Packet::Pong(_)
                        | Packet::Ping(_)
                        | Packet::VideoKeyframeRequest
                        | Packet::ConnectionRejected(_)
                        | Packet::Goodbye
                        | Packet::ProbeReply(_)
                        | Packet::Events { .. }
                        | Packet::EventsAck(_) => {}
                    }
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut => {}
                // Windows reports an ICMP port-unreachable reply to an earlier
                // send as a reset, even on this unconnected socket. It means a
                // viewer vanished without a goodbye, never that the host failed.
                Err(error) if peer_port_closed(&error) => {
                    debug!("A viewer's port closed: {error}");
                }
                // Sharing outlives a socket error: Windows can report an
                // operation still in progress after the machine idles, and
                // a network change surfaces as several kinds. A viewer that
                // stays silent meanwhile is handled by the timeouts below.
                Err(error) => {
                    if last_socket_error_log
                        .is_none_or(|logged| logged.elapsed() >= SOCKET_ERROR_LOG_INTERVAL)
                    {
                        warn!("Server receive failed, retrying: {error}");
                        last_socket_error_log = Some(Instant::now());
                    }
                    thread::sleep(SOCKET_TIMEOUT);
                }
            }

            if let Some(control) = &control {
                let viewer = *peers.active.lock().unwrap();
                while let Ok(text) = control.clipboard.try_recv() {
                    if viewer.is_some() && !clipboard_events.push_clipboard(&text) {
                        warn!("Not sending {} bytes of copied text: too large", text.len());
                    }
                }
                if let Some(cursor_rx) = &control.cursor {
                    let mut latest_cursor = None;
                    while let Ok(pos) = cursor_rx.try_recv() {
                        latest_cursor = Some(pos);
                    }
                    if let (Some(pos), Some(video_viewer)) =
                        (latest_cursor, *peers.video.lock().unwrap())
                    {
                        Packet::CursorPosition(pos).encode(&mut response);
                        let _ = socket.send_to(&response, video_viewer);
                    }
                }
                if let Some(viewer) = viewer {
                    let send = |datagram: &[u8]| {
                        let _ = socket.send_to(datagram, viewer);
                    };
                    clipboard_events.send_new(&mut control_packet, send);
                    if clipboard_events.retransmit_due(Instant::now()) {
                        clipboard_events.retransmit(&mut control_packet, send);
                    }
                }
            }

            let latest_stats = pending_server_stats.lock().unwrap().take();
            if let (Some(stats), Some(peer)) = (latest_stats, *peers.active.lock().unwrap()) {
                Packet::ServerStats(stats).encode(&mut response);
                if let Err(error) = socket.send_to(&response, peer) {
                    warn!("Server stats send to {peer} failed: {error}");
                }
            }
            if keyframe_requests_since.elapsed() >= KEYFRAME_REQUEST_LOG_INTERVAL {
                // Every viewer request becomes a host IDR. Reporting the
                // request rate separates viewer-side loss from IDRs that the
                // host pipeline forces on its own.
                if keyframe_requests > 0 {
                    info!(
                        "Viewer requested {keyframe_requests} keyframe(s) in the last {:.1} s",
                        keyframe_requests_since.elapsed().as_secs_f32()
                    );
                }
                keyframe_requests = 0;
                keyframe_requests_since = Instant::now();
            }

            if last_seen.is_some_and(|seen| seen.elapsed() >= CONNECTION_TIMEOUT) {
                if let Some(peer) = replace_active_peer(&peers, None) {
                    let viewer = active_viewer.take();
                    reconnect_peer = Some((
                        peer,
                        active_datagram_size.load(Ordering::Acquire),
                        active_video,
                        codec_from_atomic(active_codec.load(Ordering::Acquire)),
                        active_multi_fec.load(Ordering::Acquire),
                        viewer,
                        Instant::now(),
                    ));
                    let always_allowed =
                        viewer.is_some_and(|viewer| trusted.read().unwrap().contains(&viewer));
                    let _ = events.send(SessionEvent::Disconnected(if always_allowed {
                        format!("{peer} stopped responding. It's always allowed, so it can rejoin anytime.")
                    } else {
                        format!(
                            "{peer} stopped responding. It can rejoin without approval for {} s.",
                            RECONNECT_GRACE.as_secs()
                        )
                    }));
                }
                last_seen = None;
            }
            if reconnect_peer.is_some_and(|(.., since)| since.elapsed() >= RECONNECT_GRACE) {
                reconnect_peer = None;
                active_datagram_size.store(STANDARD_DATAGRAM_SIZE, Ordering::Release);
                active_codec.store(codec_to_atomic(VideoCodec::H264), Ordering::Release);
                active_multi_fec.store(false, Ordering::Release);
            }
        }

        // Sharing stopped: tell the viewer, or one still waiting for
        // approval, so it ends at once instead of reconnecting to nothing.
        let viewer = (*peers.active.lock().unwrap()).or(pending_peer.map(|(peer, ..)| peer));
        if let Some(viewer) = viewer {
            Packet::Goodbye.encode(&mut response);
            for _ in 0..GOODBYE_COPIES {
                let _ = socket.send_to(&response, viewer);
            }
        }
    })
}

/// A UDP socket reports an ICMP port-unreachable reply to an earlier send as
/// a refused (BSD) or reset (Windows) connection: nothing listens there now.
fn peer_port_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset
    )
}

/// Errors a viewer rides out while the network comes back, such as a Wi-Fi
/// drop or a machine waking from sleep.
fn network_interrupted(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::AddrNotAvailable
            | io::ErrorKind::Interrupted
    )
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn spawn_capture(
    running: Arc<AtomicBool>,
    capture_slot: CaptureSlot,
    events: mpsc::Sender<SessionEvent>,
    frames_per_second: u32,
    resolution: VideoResolution,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let options = Options {
            fps: frames_per_second,
            show_cursor: true,
            show_highlight: false,
            output_type: if cfg!(target_os = "windows") {
                FrameType::BGRAFrame
            } else {
                FrameType::YUVFrame
            },
            output_resolution: resolution.capture_resolution(),
            ..Default::default()
        };

        let mut capturer = match Capturer::build(options) {
            Ok(capturer) => capturer,
            Err(error) => {
                let _ = events.send(SessionEvent::Error(format!(
                    "Unable to start screen capture: {error}"
                )));
                return;
            }
        };
        capturer.start_capture();
        let _ = events.send(SessionEvent::CaptureReady);

        while running.load(Ordering::Relaxed) {
            match capturer.get_next_frame() {
                Ok(Frame::YUVFrame(frame)) => {
                    let (slot, available) = &*capture_slot;
                    *slot.lock().unwrap() = Some(CapturedSample {
                        frame: CapturedFrame::Nv12(frame),
                        captured_at: Instant::now(),
                    });
                    available.notify_one();
                }
                Ok(Frame::BGRA(frame)) => {
                    let (slot, available) = &*capture_slot;
                    *slot.lock().unwrap() = Some(CapturedSample {
                        frame: CapturedFrame::Bgra(frame),
                        captured_at: Instant::now(),
                    });
                    available.notify_one();
                }
                Ok(
                    Frame::RGB(_)
                    | Frame::RGBx(_)
                    | Frame::XBGR(_)
                    | Frame::BGRx(_)
                    | Frame::BGR0(_),
                ) => {}
                Err(error) => {
                    let _ = events.send(SessionEvent::Error(format!(
                        "Screen capture stopped: {error}"
                    )));
                    break;
                }
            }
        }

        capturer.stop_capture();
    })
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn spawn_encoder(
    socket: Arc<UdpSocket>,
    running: Arc<AtomicBool>,
    active_peer: Arc<Mutex<Option<SocketAddr>>>,
    force_keyframe: Arc<AtomicBool>,
    capture_slot: CaptureSlot,
    events: mpsc::Sender<SessionEvent>,
    frames_per_second: u32,
    bitrate_bps: u32,
    resolution: VideoResolution,
    active_datagram_size: Arc<AtomicUsize>,
    pending_server_stats: PendingServerStats,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let encoder_config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(EncoderFrameRate::from_hz(frames_per_second as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::ScreenContentRealTime)
            .complexity(Complexity::Low)
            .adaptive_quantization(false)
            .background_detection(false)
            .skip_frames(true)
            .intra_frame_period(IntraFramePeriod::from_num_frames(u32::MAX));
        let mut encoder = match Encoder::with_api_config(OpenH264API::from_source(), encoder_config)
        {
            Ok(encoder) => encoder,
            Err(error) => {
                let _ = events.send(SessionEvent::Error(format!(
                    "Unable to initialize H.264 encoder: {error}"
                )));
                return;
            }
        };
        let _ = events.send(SessionEvent::VideoBackend(
            "OpenH264 software encoder".to_owned(),
        ));

        let started = Instant::now();
        let mut frame_id = 0_u64;
        let mut encoded_any = false;
        let mut packet = Vec::with_capacity(MAX_DATAGRAM_SIZE);
        let mut stats_started = Instant::now();
        let mut stats_frames = 0_u64;
        let mut stats_bytes = 0_u64;
        let mut stats_capture_us = 0_u64;
        let mut stats_encode_us = 0_u64;
        let mut stats_send_us = 0_u64;
        let mut stats_send_failures = 0_u64;
        let mut stats_encode_queue_us = 0_u64;
        let mut frame = I420Frame::default();

        while running.load(Ordering::Relaxed) {
            let capture = {
                let (slot, available) = &*capture_slot;
                let guard = slot.lock().unwrap();
                let (mut guard, _) = available
                    .wait_timeout_while(guard, Duration::from_millis(50), |frame| {
                        frame.is_none() && running.load(Ordering::Relaxed)
                    })
                    .unwrap();
                guard.take()
            };
            let Some(capture) = capture else {
                continue;
            };
            if capture.captured_at.elapsed() > VIDEO_SEND_STALE_AGE {
                force_keyframe.store(true, Ordering::Release);
                continue;
            }
            let Some(peer) = *active_peer.lock().unwrap() else {
                continue;
            };

            let capture_started = Instant::now();
            if let Err(error) = capture.frame.update_i420(&mut frame, resolution) {
                let _ = events.send(SessionEvent::Error(format!(
                    "Unable to convert captured frame: {error}"
                )));
                continue;
            }
            let capture_us = capture_started
                .elapsed()
                .as_micros()
                .min(u128::from(u64::MAX)) as u64;

            if encoded_any && force_keyframe.swap(false, Ordering::Relaxed) {
                encoder.force_intra_frame();
            }

            let encode_started = Instant::now();
            let encoded = match encoder.encode(&frame) {
                Ok(encoded) => encoded,
                Err(error) => {
                    let _ = events.send(SessionEvent::Error(format!(
                        "H.264 encoding failed: {error}"
                    )));
                    continue;
                }
            };
            let encode_us = encode_started
                .elapsed()
                .as_micros()
                .min(u128::from(u64::MAX)) as u64;
            if capture.captured_at.elapsed() > VIDEO_SEND_STALE_AGE {
                force_keyframe.store(true, Ordering::Release);
                continue;
            }
            let frame_type = encoded.frame_type();
            if frame_type == EncodedFrameType::Skip {
                continue;
            }
            let encoded = encoded.to_vec();
            if encoded.is_empty() {
                continue;
            }
            if !encoded_any {
                force_keyframe.store(false, Ordering::Relaxed);
            }
            encoded_any = true;

            let is_keyframe = matches!(frame_type, EncodedFrameType::IDR | EncodedFrameType::I);
            let timestamp_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            let encoded_at = Instant::now();
            let fragments = match fragment_video_frame_with_datagram_size(
                frame_id,
                timestamp_us,
                is_keyframe,
                &encoded,
                active_datagram_size.load(Ordering::Acquire),
            ) {
                Ok(fragments) => fragments,
                Err(error) => {
                    let _ = events.send(SessionEvent::Error(format!(
                        "Encoded frame cannot be packetized: {error}"
                    )));
                    continue;
                }
            };
            let encode_queue_us = encoded_at.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;

            let send_started = Instant::now();
            let mut frame_sent = true;
            for fragment in fragments {
                Packet::Video(fragment).encode(&mut packet);
                if let Err(error) = socket.send_to(&packet, peer) {
                    warn!("Video send to {peer} failed: {error}");
                    stats_send_failures = stats_send_failures.saturating_add(1);
                    frame_sent = false;
                    break;
                }
                stats_bytes = stats_bytes.saturating_add(packet.len() as u64);
            }
            frame_id = frame_id.wrapping_add(1);
            if frame_sent {
                stats_frames = stats_frames.saturating_add(1);
                stats_capture_us = stats_capture_us.saturating_add(capture_us);
                stats_encode_us = stats_encode_us.saturating_add(encode_us);
                stats_send_us = stats_send_us.saturating_add(
                    send_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
                );
                stats_encode_queue_us = stats_encode_queue_us.saturating_add(encode_queue_us);
            }

            let elapsed = stats_started.elapsed();
            if elapsed >= Duration::from_secs(1) {
                let seconds = elapsed.as_secs_f32();
                publish_server_stats(
                    &events,
                    &pending_server_stats,
                    ServerStats {
                        fps: stats_frames as f32 / seconds,
                        source_fps: stats_frames as f32 / seconds,
                        megabits_per_second: stats_bytes as f32 * 8.0 / seconds / 1_000_000.0,
                        capture_ms: average_milliseconds(stats_capture_us, stats_frames),
                        gpu_wait_ms: 0.0,
                        gpu_lock_ms: 0.0,
                        encode_ms: average_milliseconds(stats_encode_us, stats_frames),
                        send_ms: average_milliseconds(stats_send_us, stats_frames),
                        encode_queue_ms: average_milliseconds(stats_encode_queue_us, stats_frames),
                        video_send_failures: stats_send_failures,
                        dxgi_timeouts: 0,
                        dxgi_backlog: 0,
                        dxgi_backlog_max: 0,
                        pacing_skips: 0,
                        slot_busy_skips: 0,
                        cursor_only_frames: 0,
                        stale_frames: 0,
                        ..ServerStats::default()
                    },
                );
                stats_started = Instant::now();
                stats_frames = 0;
                stats_bytes = 0;
                stats_capture_us = 0;
                stats_encode_us = 0;
                stats_send_us = 0;
                stats_send_failures = 0;
                stats_encode_queue_us = 0;
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_client_network(
    socket: UdpSocket,
    server_addr: SocketAddr,
    running: Arc<AtomicBool>,
    decode_queue: DecodeQueue,
    metrics: Arc<ClientMetrics>,
    decoder_needs_keyframe: Arc<AtomicBool>,
    active_codec: Arc<AtomicU8>,
    events: mpsc::Sender<SessionEvent>,
    frame_notifier: FrameNotifier,
    mut audio_output_device: Option<String>,
    audio_commands: mpsc::Receiver<Option<String>>,
    audio_only: bool,
    volume: audio::AudioGain,
    viewer_id: ViewerId,
    input: Arc<InputLink>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut socket = socket;
        // Since when every receive has failed, if they are failing.
        let mut socket_failing_since = None::<Instant>;
        let mut port_closed_since = None::<Instant>;
        // Clipboard text the host sends back after a forwarded copy.
        let mut host_events = EventReceiver::new();
        let mut host_clipboard = ClipboardAssembler::default();
        let mut control_packet = Vec::with_capacity(STANDARD_DATAGRAM_SIZE);
        let mut reassembler = VideoReassembler::new(8, VIDEO_REASSEMBLY_AGE);
        // Set from the host's config; an audio-only viewer never enables it.
        let mut video_enabled = false;
        let mut packet_buffer = [0_u8; MAX_DATAGRAM_SIZE];
        let mut outgoing = Vec::with_capacity(MAX_DATAGRAM_SIZE);
        let mut accepted = false;
        // Whether the host ever accepted this viewer, and since when the
        // viewer has been trying to get back after the host went silent.
        let mut was_connected = false;
        let mut reconnecting_since = None::<Instant>;
        let mut last_hello = Instant::now() - HELLO_INTERVAL;
        let mut last_ping = Instant::now() - HEARTBEAT_INTERVAL;
        let mut last_server_response = Instant::now();
        let mut ping_id = 0_u64;
        let mut last_keyframe_request = Instant::now() - Duration::from_secs(1);
        let mut stats_started = Instant::now();
        let mut next_frame_id = None::<u64>;
        let mut completed_frames = BTreeMap::<u64, ReceivedVideoFrame>::new();
        let mut reassembly_started = BTreeMap::<u64, Instant>::new();
        let mut ping_sent = BTreeMap::<u64, Instant>::new();
        let mut last_frame_arrival = None::<(Instant, u64)>;
        let mut negotiated_datagram_size = STANDARD_DATAGRAM_SIZE;
        let mut waiting_for_keyframe = true;
        let mut audio_config = None::<AudioConfig>;
        let mut audio_configured = false;
        let mut audio_playback = None::<audio::AudioPlayback>;
        let _ = events.send(SessionEvent::AwaitingApproval);

        while running.load(Ordering::Relaxed) {
            let expired = reassembler.expire_stale() as u64;
            if expired > 0 {
                metrics.dropped_frames.fetch_add(expired, Ordering::Relaxed);
                metrics.lost_frames.fetch_add(expired, Ordering::Relaxed);
                reassembly_started.retain(|_, started| started.elapsed() <= VIDEO_REASSEMBLY_AGE);
                // A missing H.264 reference frame invalidates every dependent
                // frame after it. Do not let VideoToolbox conceal that damage
                // as colored bands or blocky smearing: discard the chain and
                // immediately resume from a new IDR.
                decode_queue.require_keyframe();
                completed_frames.clear();
                next_frame_id = None;
                waiting_for_keyframe = true;
                if accepted
                    && video_enabled
                    && last_keyframe_request.elapsed() >= KEYFRAME_RETRY_INTERVAL
                {
                    request_keyframe(&socket, &mut outgoing);
                    last_keyframe_request = Instant::now();
                }
            }
            if decoder_needs_keyframe.swap(false, Ordering::AcqRel) {
                decode_queue.require_keyframe();
                completed_frames.clear();
                next_frame_id = None;
                waiting_for_keyframe = true;
                if accepted
                    && video_enabled
                    && last_keyframe_request.elapsed() >= KEYFRAME_RETRY_INTERVAL
                {
                    request_keyframe(&socket, &mut outgoing);
                    last_keyframe_request = Instant::now();
                }
            }
            while let Ok(device) = audio_commands.try_recv() {
                audio_output_device = device;
                audio_playback.take();
                if let Some(config) = audio_config.clone() {
                    audio_playback = Some(audio::spawn_audio_playback(
                        config,
                        audio_output_device.clone(),
                        events.clone(),
                        volume.clone(),
                    ));
                }
            }
            if !accepted && last_hello.elapsed() >= HELLO_INTERVAL {
                match send_hellos(&socket, &mut outgoing, audio_only, viewer_id) {
                    Ok(_) => {}
                    Err(error) if peer_port_closed(&error) => {
                        if !was_connected {
                            let _ = events.send(SessionEvent::ViewerEnded(ViewerEnd::HostNotSharing));
                            return;
                        }
                        let since = *port_closed_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= PORT_CLOSED_CONFIRM_AFTER {
                            let _ = events.send(SessionEvent::ViewerEnded(ViewerEnd::HostStopped));
                            return;
                        }
                    }
                    // A viewer that was watching keeps trying for the whole
                    // reconnect window, whatever the socket reports.
                    Err(error) if was_connected => {
                        debug!("Reconnect request not sent yet: {error}");
                    }
                    Err(error) => {
                        let _ = events.send(SessionEvent::ViewerEnded(ViewerEnd::Failed(format!(
                            "Connection request failed: {error}"
                        ))));
                        return;
                    }
                }
                last_hello = Instant::now();
            }
            if accepted && last_ping.elapsed() >= HEARTBEAT_INTERVAL {
                Packet::Ping(ping_id).encode(&mut outgoing);
                let _ = socket.send(&outgoing);
                ping_sent.insert(ping_id, Instant::now());
                while ping_sent.len() > 4 {
                    ping_sent.pop_first();
                }
                ping_id = ping_id.wrapping_add(1);
                last_ping = Instant::now();
            }

            match socket.recv(&mut packet_buffer) {
                Ok(size) => {
                    socket_failing_since = None;
                    port_closed_since = None;
                    metrics
                        .received_bytes
                        .fetch_add(size as u64, Ordering::Relaxed);
                    let packet = match Packet::try_from(&packet_buffer[..size]) {
                        Ok(packet) => packet,
                        Err(error) => {
                            debug!("Ignoring invalid packet from {server_addr}: {error}");
                            continue;
                        }
                    };
                    last_server_response = Instant::now();

                    match packet {
                        Packet::Config(json) => {
                            let config: SessionConfig = match serde_json::from_slice(json) {
                                Ok(config) => config,
                                Err(error) => {
                                    let _ =
                                        events.send(SessionEvent::ViewerEnded(ViewerEnd::Failed(
                                            format!("Host sent an invalid session config: {error}"),
                                        )));
                                    return;
                                }
                            };
                            let remote_control = config.remote_control && !audio_only;
                            let relative_pointer = remote_control && config.relative_pointer;
                            input
                                .host_os
                                .store(host_os_to_atomic(config.host_os), Ordering::Release);
                            if !audio_configured {
                                audio_configured = true;
                                audio_config = config.audio.clone();
                                if let Some(config) = audio_config.clone() {
                                    audio_playback = Some(audio::spawn_audio_playback(
                                        config,
                                        audio_output_device.clone(),
                                        events.clone(),
                                        volume.clone(),
                                    ));
                                } else {
                                    let _ = events.send(SessionEvent::AudioBackend(
                                        "Host did not offer audio".to_owned(),
                                    ));
                                }
                            }
                            // Older hosts ignore the audio-only request, so an
                            // audio-only viewer also drops any video offer.
                            let Some(video) = config.video.filter(|_| !audio_only) else {
                                input.enabled.store(false, Ordering::Release);
                                input.relative_pointer.store(false, Ordering::Release);
                                video_enabled = false;
                                negotiated_datagram_size = STANDARD_DATAGRAM_SIZE;
                                let _ = events.send(SessionEvent::TransportConfigured {
                                    datagram_size: negotiated_datagram_size,
                                });
                                if !accepted {
                                    accepted = true;
                                    was_connected = true;
                                    reconnecting_since = None;
                                    let _ = events.send(SessionEvent::Connected(server_addr));
                                    let _ = events.send(SessionEvent::PeerMedia { video: false });
                                }
                                continue;
                            };
                            let codec_supported = match video.codec {
                                VideoCodec::H264 => true,
                                VideoCodec::H265 => client_supports_hevc(),
                                _ => false,
                            };
                            if !codec_supported {
                                let _ = events.send(SessionEvent::ViewerEnded(ViewerEnd::Failed(
                                    format!("Unsupported video codec: {:?}", video.codec),
                                )));
                                return;
                            }
                            let offered_datagram_size = usize::from(video.datagram_size);
                            if offered_datagram_size != STANDARD_DATAGRAM_SIZE
                                && offered_datagram_size != JUMBO_DATAGRAM_SIZE
                            {
                                let _ = events.send(SessionEvent::ViewerEnded(ViewerEnd::Failed(
                                    format!(
                                        "Host selected unsupported datagram size {offered_datagram_size}"
                                    ),
                                )));
                                return;
                            }
                            let previous_codec =
                                codec_from_atomic(active_codec.load(Ordering::Acquire));
                            active_codec
                                .store(codec_to_atomic(video.codec), Ordering::Release);
                            if previous_codec != video.codec {
                                decode_queue.require_keyframe();
                                completed_frames.clear();
                                next_frame_id = None;
                                waiting_for_keyframe = true;
                            }
                            negotiated_datagram_size = offered_datagram_size;
                            let _ = events.send(SessionEvent::TransportConfigured {
                                datagram_size: negotiated_datagram_size,
                            });
                            let _ = events.send(SessionEvent::VideoConfigured {
                                width: video.width,
                                height: video.height,
                            });
                            video_enabled = true;
                            input.enabled.store(remote_control, Ordering::Release);
                            input
                                .relative_pointer
                                .store(relative_pointer, Ordering::Release);
                            if !accepted {
                                accepted = true;
                                was_connected = true;
                                reconnecting_since = None;
                                let _ = events.send(SessionEvent::Connected(server_addr));
                                let _ = events.send(SessionEvent::PeerMedia { video: true });
                                request_keyframe(&socket, &mut outgoing);
                            }
                        }
                        Packet::ConnectionRejected(reason) => {
                            let reason = String::from_utf8_lossy(reason).into_owned();
                            let _ = events.send(SessionEvent::ConnectionRejected(reason));
                            return;
                        }
                        Packet::Pong(id) => {
                            if let Some(sent) = ping_sent.remove(&id) {
                                metrics.rtt_us.store(
                                    sent.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
                                    Ordering::Relaxed,
                                );
                            }
                        }
                        Packet::Ping(id) => {
                            Packet::Pong(id).encode(&mut outgoing);
                            let _ = socket.send(&outgoing);
                        }
                        Packet::Audio(frame) if accepted => {
                            if let Some(playback) = &audio_playback {
                                playback.push(frame);
                            }
                        }
                        Packet::Video(fragment) if accepted && video_enabled => {
                            if size > negotiated_datagram_size {
                                metrics.dropped_frames.fetch_add(1, Ordering::Relaxed);
                                metrics.lost_frames.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            let fragmented_frame_id = fragment.frame_id;
                            reassembly_started
                                .entry(fragmented_frame_id)
                                .or_insert_with(Instant::now);
                            while reassembly_started.len() > 16 {
                                reassembly_started.pop_first();
                            }
                            match reassembler.push(fragment) {
                                Ok(Some(frame)) => {
                                    let completed_at = Instant::now();
                                    if let Some(started) =
                                        reassembly_started.remove(&frame.frame_id)
                                    {
                                        metrics.reassembly_us.fetch_add(
                                            started.elapsed().as_micros().min(u128::from(u64::MAX))
                                                as u64,
                                            Ordering::Relaxed,
                                        );
                                        metrics.reassembly_samples.fetch_add(1, Ordering::Relaxed);
                                    }
                                    metrics.reassembled_frames.fetch_add(1, Ordering::Relaxed);
                                    if let Some((previous_arrival, previous_timestamp)) =
                                        last_frame_arrival.filter(|(_, timestamp)| {
                                            frame.timestamp_us > *timestamp
                                        })
                                    {
                                        let arrival_delta = completed_at
                                            .saturating_duration_since(previous_arrival)
                                            .as_micros()
                                            .min(u128::from(u64::MAX))
                                            as u64;
                                        let source_delta =
                                            frame.timestamp_us.saturating_sub(previous_timestamp);
                                        metrics.jitter_us.fetch_add(
                                            arrival_delta.abs_diff(source_delta),
                                            Ordering::Relaxed,
                                        );
                                        metrics.jitter_samples.fetch_add(1, Ordering::Relaxed);
                                        last_frame_arrival =
                                            Some((completed_at, frame.timestamp_us));
                                    } else if last_frame_arrival.is_none() {
                                        last_frame_arrival =
                                            Some((completed_at, frame.timestamp_us));
                                    }
                                    if waiting_for_keyframe && !frame.is_keyframe {
                                        metrics.dropped_frames.fetch_add(1, Ordering::Relaxed);
                                        if last_keyframe_request.elapsed()
                                            >= KEYFRAME_RETRY_INTERVAL
                                        {
                                            request_keyframe(&socket, &mut outgoing);
                                            last_keyframe_request = Instant::now();
                                        }
                                        continue;
                                    }

                                    // A complete later frame can arrive before an earlier frame when
                                    // UDP reorders datagrams. Hold a tiny reorder window instead of
                                    // treating that as packet loss immediately.
                                    if frame.is_keyframe && next_frame_id != Some(frame.frame_id) {
                                        // A forced IDR with a discontinuous frame id marks a new
                                        // encoder timeline (for example after DXGI is rebuilt by
                                        // Alt-Tab). SPS/PPS can remain byte-identical, so explicitly
                                        // advance the decoder generation instead of retaining stale
                                        // VideoToolbox reference surfaces from the old timeline.
                                        decode_queue.require_keyframe();
                                        completed_frames.clear();
                                        next_frame_id = Some(frame.frame_id);
                                        waiting_for_keyframe = false;
                                        last_frame_arrival =
                                            Some((completed_at, frame.timestamp_us));
                                    } else if waiting_for_keyframe {
                                        next_frame_id = Some(frame.frame_id);
                                        waiting_for_keyframe = false;
                                    }
                                    let frame_id = frame.frame_id;
                                    if next_frame_id.is_some_and(|next| frame_id < next) {
                                        metrics.dropped_frames.fetch_add(1, Ordering::Relaxed);
                                        continue;
                                    }
                                    completed_frames.entry(frame_id).or_insert(
                                        ReceivedVideoFrame {
                                            frame,
                                            received_at: completed_at,
                                        },
                                    );

                                    let expected =
                                        next_frame_id.expect("a completed frame sets order");
                                    if !completed_frames.contains_key(&expected)
                                        && completed_frames.len() >= VIDEO_REORDER_WINDOW
                                    {
                                        let newest = completed_frames
                                            .last_key_value()
                                            .map_or(expected, |(id, _)| *id);
                                        let span =
                                            newest.saturating_sub(expected).saturating_add(1);
                                        let lost = span
                                            .saturating_sub(completed_frames.len() as u64)
                                            .max(1);
                                        let unusable =
                                            lost.saturating_add(completed_frames.len() as u64);
                                        metrics
                                            .dropped_frames
                                            .fetch_add(unusable, Ordering::Relaxed);
                                        metrics.lost_frames.fetch_add(lost, Ordering::Relaxed);
                                        completed_frames.clear();
                                        decode_queue.require_keyframe();
                                        next_frame_id = None;
                                        waiting_for_keyframe = true;
                                    }

                                    while let Some(expected) = next_frame_id {
                                        let Some(ordered_frame) =
                                            completed_frames.remove(&expected)
                                        else {
                                            break;
                                        };
                                        match decode_queue.push(ordered_frame) {
                                            DecodeQueuePush::Queued => {
                                                next_frame_id = Some(expected.wrapping_add(1));
                                            }
                                            DecodeQueuePush::WaitingForKeyframe
                                            | DecodeQueuePush::Overflowed => {
                                                metrics
                                                    .dropped_frames
                                                    .fetch_add(1, Ordering::Relaxed);
                                                completed_frames.clear();
                                                next_frame_id = None;
                                                waiting_for_keyframe = true;
                                                break;
                                            }
                                        }
                                    }
                                    if waiting_for_keyframe
                                        && last_keyframe_request.elapsed()
                                            >= KEYFRAME_RETRY_INTERVAL
                                    {
                                        request_keyframe(&socket, &mut outgoing);
                                        last_keyframe_request = Instant::now();
                                    }
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    reassembly_started.remove(&fragmented_frame_id);
                                    warn!("Video reassembly failed: {error}");
                                    metrics.dropped_frames.fetch_add(1, Ordering::Relaxed);
                                    metrics.lost_frames.fetch_add(1, Ordering::Relaxed);
                                    decode_queue.require_keyframe();
                                    completed_frames.clear();
                                    next_frame_id = None;
                                    waiting_for_keyframe = true;
                                    if last_keyframe_request.elapsed() >= KEYFRAME_RETRY_INTERVAL {
                                        request_keyframe(&socket, &mut outgoing);
                                        last_keyframe_request = Instant::now();
                                    }
                                }
                            }
                        }
                        Packet::CursorPosition(position) if accepted => {
                            let _ = events.send(SessionEvent::CursorPosition(position));
                            frame_notifier();
                        }
                        Packet::ServerStats(stats) if accepted => {
                            let _ = events.send(SessionEvent::ServerStats(stats));
                        }
                        Packet::EventsAck(sequence) if accepted => {
                            input.acknowledge(sequence, &mut control_packet);
                        }
                        Packet::Events {
                            base,
                            first,
                            payload,
                        } if accepted => {
                            let mut copied = None;
                            let applied = host_events.receive(base, first, payload, |event| {
                                if let RemoteEvent::ClipboardText { first, last, chunk } = event {
                                    copied =
                                        host_clipboard.push(first, last, &chunk).or(copied.take());
                                }
                            });
                            Packet::EventsAck(applied).encode(&mut outgoing);
                            let _ = socket.send(&outgoing);
                            if let Some(text) = copied {
                                let _ = events.send(SessionEvent::RemoteClipboard(text));
                                frame_notifier();
                            }
                        }
                        Packet::Goodbye => {
                            let _ = events.send(SessionEvent::ViewerEnded(ViewerEnd::HostStopped));
                            return;
                        }
                        Packet::Hello { .. }
                        | Packet::Clipboard(_)
                        | Packet::Audio(_)
                        | Packet::Video(_)
                        | Packet::CursorPosition(_)
                        | Packet::ServerStats(_)
                        | Packet::VideoKeyframeRequest
                        | Packet::Probe
                        | Packet::ProbeReply(_)
                        | Packet::Events { .. }
                        | Packet::EventsAck(_) => {}
                    }
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    socket_failing_since = None;
                }
                // The host machine answered that nothing listens on its port:
                // fail immediately during initial connect, but require
                // sustained port-closed replies once connected so a transient
                // OS/NIC ICMP glitch never drops an active gaming session.
                Err(error) if peer_port_closed(&error) => {
                    if !was_connected {
                        let _ = events.send(SessionEvent::ViewerEnded(ViewerEnd::HostNotSharing));
                        return;
                    }
                    let since = *port_closed_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= PORT_CLOSED_CONFIRM_AFTER {
                        let _ = events.send(SessionEvent::ViewerEnded(ViewerEnd::HostStopped));
                        return;
                    }
                    debug!("Transient port-closed error while connected: {error}");
                    thread::sleep(SOCKET_TIMEOUT);
                }
                // Any other error is ridden out rather than ending the
                // session. Network loss and sleep surface as several kinds, and
                // Windows can report an operation as still in progress (os
                // error 997 or 10036) after the machine idles. Silence handling
                // below turns a lasting outage into a reconnect; until then,
                // don't spin on the failing socket.
                Err(error) => {
                    let since = *socket_failing_since.get_or_insert_with(Instant::now);
                    if network_interrupted(&error) {
                        debug!("Receive interrupted: {error}");
                    } else if since.elapsed() < SOCKET_TIMEOUT {
                        warn!("Receive failed, retrying: {error}");
                    }
                    thread::sleep(SOCKET_TIMEOUT);
                    // A socket that keeps failing is replaced. The host sees
                    // the new port as the same viewer moving, as after a
                    // restart, and carries on without asking for approval.
                    if since.elapsed() >= SOCKET_REBUILD_AFTER {
                        match open_client_socket(server_addr).and_then(|fresh| {
                            let clone = fresh.try_clone().map_err(|error| {
                                format!("Unable to share the client socket: {error}")
                            })?;
                            Ok((fresh, clone))
                        }) {
                            Ok((fresh, clone)) => {
                                info!("Replaced the viewer socket after: {error}");
                                socket = fresh;
                                *input.socket.lock().unwrap() = clone;
                                socket_failing_since = None;
                                if was_connected {
                                    let _ =
                                        send_hellos(&socket, &mut outgoing, audio_only, viewer_id);
                                    last_hello = Instant::now();
                                }
                            }
                            Err(rebuild_error) => {
                                debug!("Viewer socket not replaced yet: {rebuild_error}");
                                socket_failing_since = Some(Instant::now());
                            }
                        }
                    }
                }
            }

            if reconnecting_since.is_some_and(|since| since.elapsed() >= RECONNECT_WINDOW) {
                // A host that comes back now would show this viewer as a new
                // request; withdraw it, since nobody is waiting on it.
                send_goodbye(&socket, &mut outgoing);
                let _ = events.send(SessionEvent::ViewerEnded(ViewerEnd::HostUnreachable));
                return;
            }
            if accepted && last_server_response.elapsed() >= HOST_SILENCE_TIMEOUT {
                let _ = events.send(SessionEvent::Disconnected(
                    "Host stopped responding; reconnecting…".to_owned(),
                ));
                reconnecting_since = Some(Instant::now());
                accepted = false;
                input.suspend();
                host_events.reset();
                reassembler = VideoReassembler::new(8, VIDEO_REASSEMBLY_AGE);
                reassembly_started.clear();
                completed_frames.clear();
                decode_queue.require_keyframe();
                next_frame_id = None;
                waiting_for_keyframe = true;
                last_hello = Instant::now() - HELLO_INTERVAL;
                last_server_response = Instant::now();
            }

            if accepted {
                input.resend_if_due(&mut control_packet);
            }

            let elapsed = stats_started.elapsed();
            if elapsed >= Duration::from_secs(1) {
                let seconds = elapsed.as_secs_f32();
                let received_frames = metrics.reassembled_frames.swap(0, Ordering::Relaxed);
                let decoded_frames = metrics.decoded_frames.swap(0, Ordering::Relaxed);
                let received_bytes = metrics.received_bytes.swap(0, Ordering::Relaxed);
                let dropped_frames = metrics.dropped_frames.swap(0, Ordering::Relaxed);
                let reassembly_us = metrics.reassembly_us.swap(0, Ordering::Relaxed);
                let reassembly_samples = metrics.reassembly_samples.swap(0, Ordering::Relaxed);
                let decode_us = metrics.decode_us.swap(0, Ordering::Relaxed);
                let decode_samples = metrics.decode_samples.swap(0, Ordering::Relaxed);
                let decode_queue_us = metrics.decode_queue_us.swap(0, Ordering::Relaxed);
                let decode_queue_samples = metrics.decode_queue_samples.swap(0, Ordering::Relaxed);
                let jitter_us = metrics.jitter_us.swap(0, Ordering::Relaxed);
                let jitter_samples = metrics.jitter_samples.swap(0, Ordering::Relaxed);
                let lost_frames = metrics.lost_frames.swap(0, Ordering::Relaxed);
                let _ = events.send(SessionEvent::ClientStats {
                    received_fps: received_frames as f32 / seconds,
                    decoded_fps: decoded_frames as f32 / seconds,
                    megabits_per_second: received_bytes as f32 * 8.0 / seconds / 1_000_000.0,
                    dropped_frames,
                    reassembly_ms: average_milliseconds(reassembly_us, reassembly_samples),
                    decode_ms: average_milliseconds(decode_us, decode_samples),
                    decode_queue_ms: average_milliseconds(decode_queue_us, decode_queue_samples),
                    jitter_ms: average_milliseconds(jitter_us, jitter_samples),
                    rtt_ms: metrics.rtt_us.load(Ordering::Relaxed) as f32 / 1_000.0,
                    lost_frames,
                });
                stats_started = Instant::now();
            }
        }

        // The user stopped watching: free the host's slot, or withdraw a
        // request still waiting for approval, instead of letting it time out.
        input.enabled.store(false, Ordering::Release);
        input.relative_pointer.store(false, Ordering::Release);
        send_goodbye(&socket, &mut outgoing);
    })
}

/// Asks the host to accept this viewer, or to take it back after a reconnect.
fn send_hellos(
    socket: &UdpSocket,
    outgoing: &mut Vec<u8>,
    audio_only: bool,
    viewer_id: ViewerId,
) -> io::Result<usize> {
    let supports_hevc = client_supports_hevc();
    let supports_multi_fec = true;
    // The identified Hello goes first, so a host that always allows this
    // device accepts it before a plain Hello can show the host an approval
    // prompt. Hosts that predate identities ignore it. The legacy empty hello
    // lets standard-MTU ECB2 hosts see the request, then the last one
    // advertises jumbo capability, HEVC/FEC support, and any audio-only
    // request to upgraded hosts.
    Packet::Hello {
        max_datagram_size: MAX_DATAGRAM_SIZE as u16,
        audio_only,
        supports_hevc,
        supports_multi_fec,
        viewer_id: Some(viewer_id),
    }
    .encode(outgoing);
    let _ = socket.send(outgoing);
    Packet::Hello {
        max_datagram_size: STANDARD_DATAGRAM_SIZE as u16,
        audio_only: false,
        supports_hevc: false,
        supports_multi_fec: false,
        viewer_id: None,
    }
    .encode(outgoing);
    let _ = socket.send(outgoing);
    Packet::Hello {
        max_datagram_size: MAX_DATAGRAM_SIZE as u16,
        audio_only,
        supports_hevc,
        supports_multi_fec,
        viewer_id: None,
    }
    .encode(outgoing);
    socket.send(outgoing)
}

fn send_goodbye(socket: &UdpSocket, outgoing: &mut Vec<u8>) {
    Packet::Goodbye.encode(outgoing);
    for _ in 0..GOODBYE_COPIES {
        let _ = socket.send(outgoing);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_video_decoder(
    running: Arc<AtomicBool>,
    decode_queue: DecodeQueue,
    latest_frame: LatestFrame,
    metrics: Arc<ClientMetrics>,
    needs_keyframe: Arc<AtomicBool>,
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] active_codec: Arc<AtomicU8>,
    events: mpsc::Sender<SessionEvent>,
    frame_notifier: FrameNotifier,
) -> JoinHandle<()> {
    thread::spawn(move || {
        #[cfg(target_os = "macos")]
        {
            match decoder_macos::run_decoder(
                running.clone(),
                decode_queue.clone(),
                latest_frame.clone(),
                metrics.clone(),
                needs_keyframe.clone(),
                active_codec.clone(),
                events.clone(),
                frame_notifier.clone(),
            ) {
                Ok(()) => return,
                Err(error) => {
                    warn!("VideoToolbox decoder unavailable: {error}");
                    let _ = events.send(SessionEvent::VideoBackend(format!(
                        "OpenH264 fallback (VideoToolbox unavailable: {error})"
                    )));
                    needs_keyframe.store(true, Ordering::Release);
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            match decoder_windows::run_decoder(
                running.clone(),
                decode_queue.clone(),
                latest_frame.clone(),
                metrics.clone(),
                needs_keyframe.clone(),
                events.clone(),
                frame_notifier.clone(),
            ) {
                Ok(()) => return,
                Err(error) => {
                    warn!("Media Foundation decoder unavailable: {error}");
                    let _ = events.send(SessionEvent::VideoBackend(format!(
                        "OpenH264 fallback (Media Foundation unavailable: {error})"
                    )));
                    needs_keyframe.store(true, Ordering::Release);
                }
            }
        }

        if let Err(error) = run_software_video_decoder(
            running,
            decode_queue,
            latest_frame,
            metrics,
            needs_keyframe,
            events.clone(),
            frame_notifier,
        ) {
            let _ = events.send(SessionEvent::Error(error));
        }
    })
}

fn run_software_video_decoder(
    running: Arc<AtomicBool>,
    decode_queue: DecodeQueue,
    latest_frame: LatestFrame,
    metrics: Arc<ClientMetrics>,
    needs_keyframe: Arc<AtomicBool>,
    events: mpsc::Sender<SessionEvent>,
    frame_notifier: FrameNotifier,
) -> Result<(), String> {
    let mut decoder =
        Decoder::new().map_err(|error| format!("Unable to initialize H.264 decoder: {error}"))?;
    let mut decoder_generation = decode_queue.generation();
    let _ = events.send(SessionEvent::VideoBackend(
        "OpenH264 software decoder · separate receive thread".to_owned(),
    ));

    while running.load(Ordering::Relaxed) {
        let Some((received, generation)) = decode_queue.pop_timeout(Duration::from_millis(20))
        else {
            continue;
        };
        if generation != decoder_generation {
            decoder = Decoder::new()
                .map_err(|error| format!("Unable to reset H.264 decoder: {error}"))?;
            decoder_generation = generation;
        }
        let queue_elapsed = received.received_at.elapsed();
        metrics.decode_queue_us.fetch_add(
            queue_elapsed.as_micros().min(u128::from(u64::MAX)) as u64,
            Ordering::Relaxed,
        );
        metrics.decode_queue_samples.fetch_add(1, Ordering::Relaxed);
        let mut frame = received.frame;
        if frame.is_keyframe {
            cap_sps_level_for_openh264(&mut frame.payload);
        }
        let decode_started = Instant::now();
        match decoder.decode(&frame.payload) {
            Ok(Some(decoded)) => {
                // Hand the planes to the GPU as decoded; converting to RGBA
                // here cost as much as decoding at 1440p.
                let (width, height) = decoded.dimensions();
                let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
                let (y_stride, u_stride, v_stride) = decoded.strides();
                let yuv = YuvFrame::I420 {
                    y: YuvPlane::copy_rows(decoded.y(), y_stride, width, height),
                    u: YuvPlane::copy_rows(decoded.u(), u_stride, chroma_width, chroma_height),
                    v: YuvPlane::copy_rows(decoded.v(), v_stride, chroma_width, chroma_height),
                };
                *latest_frame.lock().unwrap() = Some(DisplayFrame {
                    width,
                    height,
                    data: DisplayFrameData::Yuv(yuv),
                    published_at: Instant::now(),
                });
                frame_notifier();
                metrics.decoded_frames.fetch_add(1, Ordering::Relaxed);
                metrics.decode_us.fetch_add(
                    decode_started
                        .elapsed()
                        .as_micros()
                        .min(u128::from(u64::MAX)) as u64,
                    Ordering::Relaxed,
                );
                metrics.decode_samples.fetch_add(1, Ordering::Relaxed);
            }
            Ok(None) => {}
            Err(error) => {
                warn!("H.264 decode failed: {error}");
                metrics.dropped_frames.fetch_add(1, Ordering::Relaxed);
                needs_keyframe.store(true, Ordering::Release);
            }
        }
    }
    Ok(())
}

/// The highest H.264 level OpenH264 parses (5.2).
const OPENH264_MAX_LEVEL_IDC: u8 = 52;

/// Lowers any SPS level above 5.2 to 5.2 so OpenH264 accepts the stream.
///
/// NVENC picks level 6.x for high resolutions at high frame rates, such as
/// 1440p or 4K above 60 FPS. OpenH264 rejects every SPS above 5.2, so each
/// IDR fails and the viewer keeps requesting new ones without ever showing a
/// picture. The level only states the decoder throughput a stream needs;
/// OpenH264 still checks the picture size itself against level 5.2.
fn cap_sps_level_for_openh264(payload: &mut [u8]) {
    cap_sps_level(payload, OPENH264_MAX_LEVEL_IDC);
}

/// Lowers any SPS level above `max_level_idc` to it.
pub(super) fn cap_sps_level(payload: &mut [u8], max_level_idc: u8) {
    let mut position = 0;
    while let Some(offset) = payload
        .get(position..)
        .and_then(|rest| rest.windows(3).position(|window| window == [0, 0, 1]))
    {
        let header = position + offset + 3;
        // NAL header, profile_idc, constraint flags, then level_idc. A
        // nonzero profile_idc means no emulation-prevention byte comes first.
        if payload.get(header).is_some_and(|nal| nal & 0x1f == 7) {
            if let Some(level) = payload.get_mut(header + 3) {
                if *level > max_level_idc {
                    *level = max_level_idc;
                }
            }
        }
        position = header;
    }
}

fn request_keyframe(socket: &UdpSocket, outgoing: &mut Vec<u8>) {
    Packet::VideoKeyframeRequest.encode(outgoing);
    let _ = socket.send(outgoing);
}

pub(super) fn publish_server_stats(
    events: &mpsc::Sender<SessionEvent>,
    pending: &PendingServerStats,
    stats: ServerStats,
) {
    *pending.lock().unwrap() = Some(stats);
    let _ = events.send(SessionEvent::Stats(stats));
}

fn average_milliseconds(total_us: u64, samples: u64) -> f32 {
    if samples == 0 {
        0.0
    } else {
        total_us as f32 / samples as f32 / 1_000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::RwLock;

    fn host_peers() -> HostPeers {
        HostPeers {
            active: Arc::new(Mutex::new(None)),
            video: Arc::new(Mutex::new(None)),
            epoch: Arc::new(AtomicU64::new(0)),
        }
    }

    /// The host's network loop alone on loopback, offering an empty session.
    struct LoopbackHost {
        // Held so the port stays open after the loop exits: only a goodbye,
        // never an ICMP port-unreachable reply, can end a viewer's session.
        socket: Arc<UdpSocket>,
        running: Arc<AtomicBool>,
        commands: mpsc::Sender<HostCommand>,
        events: mpsc::Receiver<SessionEvent>,
        active: Arc<Mutex<Option<SocketAddr>>>,
        handle: Option<JoinHandle<()>>,
    }

    impl LoopbackHost {
        fn start() -> Self {
            Self::start_trusting(TrustedIds::default())
        }

        /// A host that always allows the viewers in `trusted`.
        fn start_trusting(trusted: TrustedIds) -> Self {
            Self::start_with(trusted, b"{}".to_vec(), None)
        }

        /// A host offering `config` to every viewer, and video when the
        /// config has it.
        fn start_with(trusted: TrustedIds, config: Vec<u8>, control: Option<HostControl>) -> Self {
            let video = serde_json::from_slice::<SessionConfig>(&config)
                .unwrap()
                .video
                .is_some();
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            socket.set_read_timeout(Some(SOCKET_TIMEOUT)).unwrap();
            let peers = host_peers();
            let active = peers.active.clone();
            let running = Arc::new(AtomicBool::new(true));
            let (commands, command_rx) = mpsc::channel();
            let (event_tx, events) = mpsc::channel();
            let handle = spawn_host_network(
                socket.clone(),
                running.clone(),
                peers,
                Arc::new(AtomicBool::new(false)),
                command_rx,
                event_tx,
                HostConfigs {
                    h264_standard: config.clone(),
                    h264_jumbo: config.clone(),
                    hevc_standard: config.clone(),
                    hevc_jumbo: config.clone(),
                    audio_only: config,
                    video,
                    hevc: false,
                },
                false,
                Arc::new(AtomicUsize::new(STANDARD_DATAGRAM_SIZE)),
                Arc::new(AtomicU8::new(codec_to_atomic(VideoCodec::H264))),
                Arc::new(AtomicBool::new(false)),
                Arc::new(Mutex::new(None)),
                trusted,
                control,
            );
            Self {
                socket,
                running,
                commands,
                events,
                active,
                handle: Some(handle),
            }
        }

        fn address(&self) -> SocketAddr {
            self.socket.local_addr().unwrap()
        }

        fn next_request(&self) -> SocketAddr {
            match next_event(&self.events, |event| {
                matches!(event, SessionEvent::PendingConnection { .. })
            }) {
                SessionEvent::PendingConnection { peer, .. } => peer,
                _ => unreachable!(),
            }
        }

        fn stop_sharing(&mut self) {
            self.running.store(false, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                handle.join().unwrap();
            }
        }
    }

    impl Drop for LoopbackHost {
        fn drop(&mut self) {
            self.stop_sharing();
        }
    }

    fn next_event(
        events: &mpsc::Receiver<SessionEvent>,
        wanted: impl Fn(&SessionEvent) -> bool,
    ) -> SessionEvent {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(remaining) {
                Ok(event) if wanted(&event) => return event,
                Ok(_) => {}
                Err(_) => panic!("the expected session event never arrived"),
            }
        }
    }

    const LAPTOP: ViewerId = ViewerId([0x1a; 16]);

    fn loopback_viewer(host: SocketAddr) -> DesktopSession {
        loopback_viewer_as(host, LAPTOP)
    }

    fn loopback_viewer_as(host: SocketAddr, viewer_id: ViewerId) -> DesktopSession {
        DesktopSession::start_client(host, None, Arc::new(|| {}), true, 1.0, viewer_id).unwrap()
    }

    fn trusting(viewers: &[ViewerId]) -> TrustedIds {
        Arc::new(RwLock::new(viewers.iter().copied().collect()))
    }

    fn connected_viewer(host: &LoopbackHost) -> (DesktopSession, SocketAddr) {
        let viewer = loopback_viewer(host.address());
        let peer = host.next_request();
        host.commands.send(HostCommand::Accept(peer)).unwrap();
        next_event(&viewer.events, |event| {
            matches!(event, SessionEvent::Connected(_))
        });
        (viewer, peer)
    }

    #[test]
    fn a_controlling_viewers_input_and_the_hosts_copies_cross_in_order() {
        let (injector, injected) = mpsc::channel();
        let (copied, clipboard) = mpsc::channel();
        let config = serde_json::to_vec(&SessionConfig {
            audio: None,
            video: Some(VideoConfig {
                codec: VideoCodec::H264,
                width: 64,
                height: 64,
                frame_rate: SessionFrameRate {
                    numerator: 60,
                    denominator: 1,
                },
                bitrate_bps: 1_000_000,
                datagram_size: STANDARD_DATAGRAM_SIZE as u16,
            }),
            remote_control: true,
            relative_pointer: true,
            host_os: Some(HostOs::Windows),
        })
        .unwrap();
        let host = LoopbackHost::start_with(
            TrustedIds::default(),
            config,
            Some(HostControl {
                injector,
                clipboard,
                cursor: None,
            }),
        );
        let viewer =
            DesktopSession::start_client(host.address(), None, Arc::new(|| {}), false, 1.0, LAPTOP)
                .unwrap();
        let peer = host.next_request();
        host.commands.send(HostCommand::Accept(peer)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !viewer.remote_control() {
            assert!(Instant::now() < deadline, "the viewer never got control");
            thread::sleep(Duration::from_millis(5));
        }

        viewer.send_input(vec![
            ControlInput::Event(RemoteEvent::Key {
                code: 4,
                pressed: true,
            }),
            ControlInput::Event(RemoteEvent::Key {
                code: 4,
                pressed: false,
            }),
            ControlInput::Paste("from the viewer".to_owned()),
        ]);
        let mut received = Vec::new();
        while received.len() < 4 {
            match injected.recv_timeout(Duration::from_secs(5)) {
                Ok(remote_input::InjectorCommand::Events(batch)) => received.extend(batch),
                Ok(remote_input::InjectorCommand::ReleaseAll) => {}
                Err(_) => panic!("the host never applied the viewer's input"),
            }
        }
        assert_eq!(
            received,
            [
                RemoteEvent::Key {
                    code: 4,
                    pressed: true
                },
                RemoteEvent::Key {
                    code: 4,
                    pressed: false
                },
                RemoteEvent::ClipboardText {
                    first: true,
                    last: true,
                    chunk: b"from the viewer".to_vec(),
                },
                RemoteEvent::Shortcut(echobind_core::input::Shortcut::Paste),
            ]
        );

        copied.send("from the host".to_owned()).unwrap();
        let text = next_event(&viewer.events, |event| {
            matches!(event, SessionEvent::RemoteClipboard(_))
        });
        assert!(matches!(text, SessionEvent::RemoteClipboard(text) if text == "from the host"));
    }

    #[test]
    fn an_always_allowed_viewer_connects_without_asking() {
        let host = LoopbackHost::start_trusting(trusting(&[LAPTOP]));
        let viewer = loopback_viewer(host.address());

        // The identified Hello leads, so the host never shows a prompt.
        let first = next_event(&host.events, |event| {
            matches!(
                event,
                SessionEvent::Connected(_) | SessionEvent::PendingConnection { .. }
            )
        });
        assert!(matches!(first, SessionEvent::Connected(_)), "{first:?}");
        let identity = next_event(&host.events, |event| {
            matches!(event, SessionEvent::ViewerIdentity(_))
        });
        assert!(matches!(identity, SessionEvent::ViewerIdentity(id) if id == LAPTOP));
        next_event(&viewer.events, |event| {
            matches!(event, SessionEvent::Connected(_))
        });
    }

    #[test]
    fn other_viewers_still_ask_and_report_who_they_are() {
        let phone = ViewerId([0x2b; 16]);
        let host = LoopbackHost::start_trusting(trusting(&[LAPTOP]));
        let viewer = loopback_viewer_as(host.address(), phone);

        let request = next_event(&host.events, |event| {
            matches!(
                event,
                SessionEvent::PendingConnection {
                    viewer: Some(_),
                    ..
                }
            )
        });
        let SessionEvent::PendingConnection {
            peer, viewer: id, ..
        } = request
        else {
            unreachable!()
        };
        assert_eq!(id, Some(phone));
        assert_eq!(*host.active.lock().unwrap(), None);

        host.commands.send(HostCommand::Accept(peer)).unwrap();
        let identity = next_event(&host.events, |event| {
            matches!(event, SessionEvent::ViewerIdentity(_))
        });
        assert!(matches!(identity, SessionEvent::ViewerIdentity(id) if id == phone));
        next_event(&viewer.events, |event| {
            matches!(event, SessionEvent::Connected(_))
        });
    }

    #[test]
    fn allowing_a_waiting_viewer_lets_it_in_and_forgetting_asks_again() {
        let trusted = trusting(&[]);
        let host = LoopbackHost::start_trusting(trusted.clone());
        let mut viewer = loopback_viewer(host.address());
        let first = host.next_request();

        // The app trusts the viewer as it accepts; whichever reaches the
        // host first lets the viewer in, once.
        trusted.write().unwrap().insert(LAPTOP);
        next_event(&viewer.events, |event| {
            matches!(event, SessionEvent::Connected(_))
        });
        viewer.stop();
        next_event(&host.events, |event| {
            matches!(event, SessionEvent::ViewerLeft(_))
        });

        trusted.write().unwrap().remove(&LAPTOP);
        let _viewer = loopback_viewer(host.address());
        next_event(
            &host.events,
            |event| matches!(event, SessionEvent::PendingConnection { peer, .. } if *peer != first),
        );
        assert_eq!(*host.active.lock().unwrap(), None);
    }

    #[test]
    fn a_viewer_that_disconnects_frees_the_host_at_once() {
        let host = LoopbackHost::start();
        let (mut viewer, peer) = connected_viewer(&host);

        viewer.stop();
        let left = next_event(&host.events, |event| {
            matches!(event, SessionEvent::ViewerLeft(_))
        });
        assert!(matches!(left, SessionEvent::ViewerLeft(left) if left == peer));
        assert_eq!(*host.active.lock().unwrap(), None);
    }

    #[test]
    fn a_cancelled_request_is_withdrawn_from_the_host() {
        let host = LoopbackHost::start();
        let mut viewer = loopback_viewer(host.address());
        let peer = host.next_request();

        viewer.stop();
        let withdrawn = next_event(&host.events, |event| {
            matches!(event, SessionEvent::RequestWithdrawn(_))
        });
        assert!(matches!(withdrawn, SessionEvent::RequestWithdrawn(left) if left == peer));
    }

    #[test]
    fn stopping_sharing_ends_the_viewers_session() {
        let mut host = LoopbackHost::start();
        let (viewer, _) = connected_viewer(&host);

        host.stop_sharing();
        let ended = next_event(&viewer.events, |event| {
            matches!(event, SessionEvent::ViewerEnded(_))
        });
        assert!(matches!(
            ended,
            SessionEvent::ViewerEnded(ViewerEnd::HostStopped)
        ));
    }

    #[test]
    fn a_sharing_host_answers_probes_and_reports_a_viewer() {
        use crate::presence::{HostStatus, Presence};

        let host = LoopbackHost::start();
        let presence = Presence::start(Arc::new(|| {}));
        presence.watch(std::iter::once(host.address()), true);
        let status_becomes = |wanted: HostStatus| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while presence.status(host.address()) != wanted {
                assert!(
                    Instant::now() < deadline,
                    "the host never became {wanted:?}"
                );
                thread::sleep(Duration::from_millis(20));
            }
        };
        status_becomes(HostStatus::Online(HostPresence {
            video: false,
            busy: false,
        }));

        let (_viewer, _) = connected_viewer(&host);
        status_becomes(HostStatus::Online(HostPresence {
            video: false,
            busy: true,
        }));
    }

    #[test]
    fn a_viewer_reports_a_host_that_is_not_sharing() {
        let closed = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let viewer = loopback_viewer(closed);

        let ended = next_event(&viewer.events, |event| {
            matches!(event, SessionEvent::ViewerEnded(_))
        });
        assert!(matches!(
            ended,
            SessionEvent::ViewerEnded(ViewerEnd::HostNotSharing)
        ));
    }

    #[test]
    fn peer_epoch_distinguishes_a_reused_socket_address() {
        let peer = "127.0.0.1:3013".parse().unwrap();
        let peers = host_peers();

        assert_eq!(replace_active_peer(&peers, Some((peer, true))), None);
        assert_eq!(peers.epoch.load(Ordering::Acquire), 1);
        assert_eq!(replace_active_peer(&peers, Some((peer, true))), Some(peer));
        assert_eq!(peers.epoch.load(Ordering::Acquire), 2);
    }

    #[test]
    fn audio_only_viewer_never_reaches_the_video_pipelines() {
        let peer = "192.168.1.42:51820".parse().unwrap();
        let peers = host_peers();

        replace_active_peer(&peers, Some((peer, false)));
        assert_eq!(*peers.active.lock().unwrap(), Some(peer));
        assert_eq!(*peers.video.lock().unwrap(), None);

        replace_active_peer(&peers, Some((peer, true)));
        assert_eq!(*peers.video.lock().unwrap(), Some(peer));

        replace_active_peer(&peers, None);
        assert_eq!(*peers.active.lock().unwrap(), None);
        assert_eq!(*peers.video.lock().unwrap(), None);
    }

    #[test]
    fn host_offers_an_audio_only_config_to_audio_only_viewers() {
        let configs = HostConfigs {
            h264_standard: b"standard".to_vec(),
            h264_jumbo: b"jumbo".to_vec(),
            hevc_standard: b"hevc_standard".to_vec(),
            hevc_jumbo: b"hevc_jumbo".to_vec(),
            audio_only: b"audio".to_vec(),
            video: true,
            hevc: true,
        };
        assert_eq!(
            configs.for_viewer(STANDARD_DATAGRAM_SIZE, VideoCodec::H264, true),
            b"standard"
        );
        assert_eq!(
            configs.for_viewer(JUMBO_DATAGRAM_SIZE, VideoCodec::H264, true),
            b"jumbo"
        );
        assert_eq!(
            configs.for_viewer(STANDARD_DATAGRAM_SIZE, VideoCodec::H265, true),
            b"hevc_standard"
        );
        assert_eq!(
            configs.for_viewer(JUMBO_DATAGRAM_SIZE, VideoCodec::H265, true),
            b"hevc_jumbo"
        );
        assert_eq!(
            configs.for_viewer(JUMBO_DATAGRAM_SIZE, VideoCodec::H265, false),
            b"audio"
        );
    }

    #[test]
    fn hevc_requires_video_and_both_sides_to_agree() {
        assert_eq!(negotiated_codec(true, true, true), VideoCodec::H265);
        assert_eq!(negotiated_codec(false, true, true), VideoCodec::H264);
        assert_eq!(negotiated_codec(true, false, true), VideoCodec::H264);
        assert_eq!(negotiated_codec(true, true, false), VideoCodec::H264);
    }

    #[test]
    fn jumbo_datagrams_need_video_and_both_sides_to_agree() {
        assert_eq!(
            negotiated_datagram_size(true, JUMBO_DATAGRAM_SIZE, true),
            JUMBO_DATAGRAM_SIZE
        );
        assert_eq!(
            negotiated_datagram_size(false, JUMBO_DATAGRAM_SIZE, true),
            STANDARD_DATAGRAM_SIZE
        );
        assert_eq!(
            negotiated_datagram_size(true, STANDARD_DATAGRAM_SIZE, true),
            STANDARD_DATAGRAM_SIZE
        );
        assert_eq!(
            negotiated_datagram_size(true, JUMBO_DATAGRAM_SIZE, false),
            STANDARD_DATAGRAM_SIZE
        );
    }

    #[test]
    fn one_audio_only_hello_keeps_a_pending_viewer_audio_only() {
        // The legacy Hello (video) and the capability Hello (audio-only) can
        // arrive in either order; both orders end audio-only at jumbo size
        // while preserving HEVC and multi-FEC capability bits.
        let first = merge_pending_hello(None, STANDARD_DATAGRAM_SIZE, true, false, false);
        assert_eq!(
            merge_pending_hello(Some(first), JUMBO_DATAGRAM_SIZE, false, true, true),
            PendingCapabilities {
                max_datagram_size: JUMBO_DATAGRAM_SIZE,
                video: false,
                supports_hevc: true,
                supports_multi_fec: true,
            }
        );
        let first = merge_pending_hello(None, JUMBO_DATAGRAM_SIZE, false, true, true);
        assert_eq!(
            merge_pending_hello(Some(first), STANDARD_DATAGRAM_SIZE, true, false, false),
            PendingCapabilities {
                max_datagram_size: JUMBO_DATAGRAM_SIZE,
                video: false,
                supports_hevc: true,
                supports_multi_fec: true,
            }
        );
    }

    fn received(frame_id: u64, is_keyframe: bool, age: Duration) -> ReceivedVideoFrame {
        ReceivedVideoFrame {
            frame: VideoFrame {
                frame_id,
                timestamp_us: frame_id,
                is_keyframe,
                payload: vec![1],
            },
            received_at: Instant::now() - age,
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn pacing_batches_are_bounded_by_bytes_for_standard_and_jumbo_datagrams() {
        assert_eq!(video_pacing_batch_datagrams(STANDARD_DATAGRAM_SIZE), 8);
        assert_eq!(video_pacing_batch_datagrams(JUMBO_DATAGRAM_SIZE), 1);
        for datagram_size in [STANDARD_DATAGRAM_SIZE, JUMBO_DATAGRAM_SIZE] {
            let batch = video_pacing_batch_datagrams(datagram_size);
            assert!(batch * datagram_size <= VIDEO_PACING_BATCH_BYTES);
            assert!((batch + 1) * datagram_size > VIDEO_PACING_BATCH_BYTES);
        }
    }

    #[test]
    fn decode_queue_discards_backlog_until_a_fresh_keyframe() {
        let queue = DecodeQueue::new();
        for frame_id in 0..VIDEO_DECODE_QUEUE_CAPACITY as u64 {
            assert_eq!(
                queue.push(received(frame_id, frame_id == 0, Duration::ZERO)),
                DecodeQueuePush::Queued
            );
        }
        let overflow_id = VIDEO_DECODE_QUEUE_CAPACITY as u64;
        assert_eq!(
            queue.push(received(overflow_id, false, Duration::ZERO)),
            DecodeQueuePush::Overflowed
        );
        assert_eq!(
            queue.push(received(overflow_id + 1, false, Duration::ZERO)),
            DecodeQueuePush::WaitingForKeyframe
        );
        assert_eq!(
            queue.push(received(overflow_id + 2, true, Duration::ZERO)),
            DecodeQueuePush::Queued
        );
    }

    #[test]
    fn an_idr_queued_right_after_a_reset_is_popped_with_the_new_generation() {
        let queue = DecodeQueue::new();
        // The decoder last saw this generation before it waited for a frame.
        let decoder_generation = queue.generation();
        // The receive thread resets the decoder for a new IDR and queues the
        // IDR before the decoder wakes up.
        queue.require_keyframe();
        assert_eq!(
            queue.push(received(7, true, Duration::ZERO)),
            DecodeQueuePush::Queued
        );

        let (frame, generation) = queue
            .pop_timeout(Duration::ZERO)
            .expect("the IDR is queued");
        assert!(frame.frame.is_keyframe);
        assert_eq!(generation, queue.generation());
        assert_ne!(
            generation, decoder_generation,
            "the decoder must rebuild its session under the IDR's generation"
        );
    }

    #[test]
    fn decode_queue_preserves_reference_chain_after_brief_pause() {
        let queue = DecodeQueue::new();
        assert_eq!(
            queue.push(received(0, true, Duration::from_millis(60))),
            DecodeQueuePush::Queued
        );
        assert_eq!(
            queue.push(received(1, false, Duration::from_millis(55))),
            DecodeQueuePush::Queued
        );
    }

    /// One OpenH264-encoded IDR whose SPS claims `level_idc`, as NVENC
    /// writes for high resolutions at high frame rates.
    fn idr_with_level(level_idc: u8) -> Vec<u8> {
        let (width, height) = (64_u32, 64_u32);
        let mut source = I420Frame::default();
        source
            .update_from_nv12(&YUVFrame {
                display_time: 0,
                width: width as i32,
                height: height as i32,
                luminance_bytes: vec![96; (width * height) as usize],
                luminance_stride: width as i32,
                chrominance_bytes: vec![128; (width * height / 2) as usize],
                chrominance_stride: width as i32,
            })
            .unwrap();
        let mut payload = Encoder::new().unwrap().encode(&source).unwrap().to_vec();
        let sps = payload
            .windows(4)
            .position(|window| window[..3] == [0, 0, 1] && window[3] & 0x1f == 7)
            .expect("an IDR carries its SPS");
        payload[sps + 6] = level_idc;
        payload
    }

    #[test]
    fn the_software_decoder_accepts_level_6_streams() {
        let mut payload = idr_with_level(60);
        assert!(
            Decoder::new().unwrap().decode(&payload).is_err(),
            "OpenH264 rejects level 6.0 as is"
        );

        cap_sps_level_for_openh264(&mut payload);
        let mut decoder = Decoder::new().unwrap();
        let decoded = decoder
            .decode(&payload)
            .unwrap()
            .expect("the capped IDR decodes to a picture");
        assert_eq!(decoded.dimensions(), (64, 64));
    }

    #[test]
    fn capping_leaves_supported_levels_alone() {
        let mut payload = idr_with_level(51);
        let original = payload.clone();
        cap_sps_level_for_openh264(&mut payload);
        assert_eq!(payload, original);
    }
}
