mod control;
mod framing;
mod views;

use crate::{
    launch::{LaunchConfig, TelemetryWriter},
    presence::Presence,
    saved::{SavedSession, SavedSessions},
    session::{
        DesktopSession, DisplayFrameData, SessionEvent, VideoResolution, ViewerEnd, RECONNECT_GRACE,
    },
    theme::{self, Tone},
    trust::{self, TrustedViewers},
};
use echobind_core::protocol::{CursorPosition, ServerStats, ViewerId};
use eframe::egui;
use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

const SERVER_STATS_STALE_AFTER: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Host,
    Connect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchPhase {
    Idle,
    Waiting,
    Live,
    /// Connected to an audio-only session.
    Listening,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SharePhase {
    Idle,
    Listening,
    Live,
}

/// A message shown as a banner until the next session starts.
struct Notice {
    tone: Tone,
    title: String,
    body: String,
}

impl Notice {
    fn new(tone: Tone, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            tone,
            title: title.into(),
            body: body.into(),
        }
    }
}

/// The edit dialog for one saved session, holding unsaved field text.
struct SavedEditor {
    original: SocketAddr,
    name: String,
    ip: String,
    port: String,
    audio_only: bool,
    error: Option<String>,
}

struct SessionShutdown {
    complete: mpsc::Receiver<()>,
    handle: Option<thread::JoinHandle<()>>,
}

pub struct EchobindApp {
    mode: Mode,
    host_ip: String,
    server_ip: String,
    port_text: String,
    port: u16,
    ip_error: Option<String>,
    port_error: Option<String>,
    frames_per_second: u32,
    bitrate_mbps: u32,
    resolution: VideoResolution,
    jumbo_datagrams: bool,
    transport: String,
    notice: Option<Notice>,
    listen_address: Option<SocketAddr>,
    capture_ready: bool,
    target: Option<SocketAddr>,
    peer: Option<SocketAddr>,
    reconnecting: bool,
    reconnecting_since: Option<Instant>,
    pending_peer: Option<SocketAddr>,
    /// The waiting viewer's identity, when it sent one it can be trusted by.
    pending_viewer: Option<ViewerId>,
    /// The request dialog's "Always allow" choice.
    always_allow: bool,
    /// The connected viewer's identity, when it sent one.
    peer_viewer: Option<ViewerId>,
    /// Viewers this host accepts without asking.
    trusted: TrustedViewers,
    /// Who this device is to the hosts it watches.
    viewer_id: ViewerId,
    saved: SavedSessions,
    /// The connect form's name. A named connection is saved for next time.
    save_name: String,
    /// The saved session the connect form was last loaded from or saved as.
    form_origin: Option<SocketAddr>,
    editor: Option<SavedEditor>,
    /// Whether each saved host is sharing, checked while the list shows.
    presence: Presence,
    /// The friendly name of the host being watched, when it was saved.
    session_name: Option<String>,
    health_open: bool,
    drawer_open: bool,
    watch_audio_only: bool,
    share_audio_only: bool,
    /// Whether viewers may drive this computer's keyboard and mouse.
    share_remote_control: bool,
    control: control::RemoteControl,
    /// Last cursor grab/visibility commands sent to the OS window, kept outside
    /// `RemoteControl` so resets and disconnects always restore a free cursor.
    applied_cursor_grab: egui::viewport::CursorGrab,
    applied_cursor_visible: bool,
    /// Last observed OS fullscreen state, to stay synced with native controls
    /// (such as macOS's green fullscreen button).
    last_viewport_fullscreen: Option<bool>,
    /// Non-sticky host notice shown while the OS blocks injected input (e.g.
    /// Windows UIPI over an elevated window).
    control_blocked: Option<String>,
    /// Fit or fill for the remote video, and where a filled one is panned.
    framing: framing::Framing,
    watch_volume: u32,
    watch_muted: bool,
    share_volume: u32,
    share_muted: bool,
    /// Whether the connected session carries video, once the peer says so.
    peer_video: Option<bool>,
    pending_video: bool,
    session: Option<DesktopSession>,
    shutdown: Option<SessionShutdown>,
    /// The YUV renderer holds a frame to draw.
    yuv_ready: bool,
    nv12_ready: bool,
    remote_cursor: Option<CursorPosition>,
    render_state: eframe::egui_wgpu::RenderState,
    stream_fps: f32,
    received_fps: f32,
    dropped_frames: u64,
    stream_mbps: f32,
    stream_width: u32,
    stream_height: u32,
    video_backend: String,
    audio_output_devices: Vec<String>,
    audio_output_device: Option<String>,
    audio_backend: String,
    fullscreen: bool,
    presented_frames: Arc<AtomicU64>,
    present_latency_us: Arc<AtomicU64>,
    present_fps: f32,
    present_latency_ms: f32,
    present_stats_at: Instant,
    source_fps: f32,
    capture_ms: f32,
    gpu_wait_ms: f32,
    gpu_lock_ms: f32,
    encode_ms: f32,
    send_ms: f32,
    encode_queue_ms: f32,
    copy_wait_ms: f32,
    convert_wait_ms: f32,
    map_ms: f32,
    submit_ms: f32,
    submit_api_ms: f32,
    submit_busy_wait_ms: f32,
    submit_busy_retries: u64,
    completion_wait_ms: f32,
    bitstream_ms: f32,
    bitstream_lock_ms: f32,
    bitstream_copy_ms: f32,
    bitstream_unlock_ms: f32,
    unmap_ms: f32,
    dxgi_timeouts: u64,
    dxgi_backlog: u64,
    dxgi_backlog_max: u64,
    pacing_skips: u64,
    slot_busy_skips: u64,
    preprocess_busy_skips: u64,
    no_free_slot_skips: u64,
    nvenc_submissions: u64,
    nvenc_completions: u64,
    video_send_failures: u64,
    cursor_only_frames: u64,
    stale_frames: u64,
    reassembly_ms: f32,
    decode_ms: f32,
    decode_queue_ms: f32,
    jitter_ms: f32,
    rtt_ms: f32,
    lost_frames: u64,
    server_stats: Option<ServerStats>,
    server_stats_received_at: Option<Instant>,
    telemetry: Option<TelemetryWriter>,
    exit_deadline: Option<Instant>,
}

impl EchobindApp {
    pub(crate) fn new_with_launch(
        creation_context: &eframe::CreationContext<'_>,
        launch: LaunchConfig,
    ) -> Self {
        let mut app = Self::new(creation_context);
        if let Some(path) = &launch.metrics_log {
            match TelemetryWriter::open(path) {
                Ok(writer) => app.telemetry = Some(writer),
                Err(error) => tracing::warn!("{error}"),
            }
        }
        if let Some(duration) = launch.exit_after {
            app.exit_deadline = Some(Instant::now() + duration);
        }
        if let Some(bind_ip) = launch.bind_ip {
            app.host_ip = bind_ip;
        }
        if let Some(port) = launch.port {
            app.port = port;
            app.port_text = port.to_string();
        }
        if let Some(fps) = launch.fps {
            app.frames_per_second = fps;
        }
        if let Some(bitrate) = launch.bitrate_mbps {
            app.bitrate_mbps = bitrate;
        }
        if let Some(resolution) = launch.resolution {
            app.resolution = resolution;
        }
        if launch.jumbo_datagrams {
            app.jumbo_datagrams = true;
        }
        if launch.auto_host {
            app.mode = Mode::Host;
            app.start_host();
        } else if let Some(addr) = launch.auto_connect {
            app.mode = Mode::Connect;
            app.server_ip = addr.ip().to_string();
            app.port = addr.port();
            app.port_text = addr.port().to_string();
            app.connect(&creation_context.egui_ctx);
        }
        if launch.fullscreen {
            app.set_fullscreen(&creation_context.egui_ctx, true);
        }
        app
    }

    pub fn new(creation_context: &eframe::CreationContext<'_>) -> Self {
        theme::install(&creation_context.egui_ctx);
        let audio_output_devices = DesktopSession::audio_output_devices().unwrap_or_default();
        let (saved, saved_error) = SavedSessions::load();
        let (trusted, trusted_error) = TrustedViewers::load();
        let repaint_context = creation_context.egui_ctx.clone();
        let presence_notifier = crate::repaint::frame_notifier(repaint_context.clone())
            .unwrap_or_else(|_| Arc::new(move || repaint_context.request_repaint()));
        let presence = Presence::start(presence_notifier);
        let notice = saved_error
            .map(|error| {
                Notice::new(
                    Tone::Caution,
                    "Saved sessions couldn't be read",
                    format!("{error}. The file was set aside and a new list started."),
                )
            })
            .or_else(|| {
                trusted_error.map(|error| {
                    Notice::new(
                        Tone::Caution,
                        "Trusted viewers couldn't be read",
                        format!("{error}. The file was set aside, so every viewer asks again."),
                    )
                })
            });
        let render_state = creation_context
            .wgpu_render_state
            .clone()
            .expect("Echobind requires the wgpu renderer");
        let presented_frames = Arc::new(AtomicU64::new(0));
        let present_latency_us = Arc::new(AtomicU64::new(0));
        let yuv_renderer = crate::video_renderer::YuvVideoRenderer::new(
            &render_state.device,
            render_state.target_format,
            presented_frames.clone(),
            present_latency_us.clone(),
        );
        render_state
            .renderer
            .write()
            .callback_resources
            .insert(yuv_renderer);
        #[cfg(target_os = "macos")]
        {
            let video_renderer = crate::video_renderer_macos::MacVideoRenderer::new(
                &render_state.device,
                render_state.target_format,
                presented_frames.clone(),
                present_latency_us.clone(),
            )
            .expect("Echobind requires Metal video-texture interop");
            render_state
                .renderer
                .write()
                .callback_resources
                .insert(video_renderer);
        }

        Self {
            mode: Mode::Connect,
            host_ip: "0.0.0.0".to_owned(),
            server_ip: "127.0.0.1".to_owned(),
            port_text: "3013".to_owned(),
            port: 3013,
            ip_error: None,
            port_error: None,
            frames_per_second: 60,
            // Native high-refresh game streaming needs high headroom to keep
            // fine foliage, UI text, and fast camera motion crisp on gigabit LAN.
            bitrate_mbps: 120,
            resolution: VideoResolution::Native,
            jumbo_datagrams: false,
            transport: "Standard MTU".to_owned(),
            notice,
            listen_address: None,
            capture_ready: false,
            target: None,
            peer: None,
            reconnecting: false,
            reconnecting_since: None,
            pending_peer: None,
            pending_viewer: None,
            always_allow: false,
            peer_viewer: None,
            trusted,
            viewer_id: trust::local_viewer_id(),
            saved,
            save_name: String::new(),
            form_origin: None,
            editor: None,
            presence,
            session_name: None,
            health_open: true,
            drawer_open: false,
            watch_audio_only: false,
            share_audio_only: false,
            share_remote_control: true,
            control: control::RemoteControl::default(),
            applied_cursor_grab: egui::viewport::CursorGrab::None,
            applied_cursor_visible: true,
            last_viewport_fullscreen: None,
            control_blocked: None,
            framing: framing::Framing::default(),
            watch_volume: 100,
            watch_muted: false,
            share_volume: 100,
            share_muted: false,
            peer_video: None,
            pending_video: true,
            session: None,
            shutdown: None,
            yuv_ready: false,
            nv12_ready: false,
            remote_cursor: None,
            render_state,
            stream_fps: 0.0,
            received_fps: 0.0,
            dropped_frames: 0,
            stream_mbps: 0.0,
            stream_width: 0,
            stream_height: 0,
            video_backend: "initializing".to_owned(),
            audio_output_devices,
            audio_output_device: None,
            audio_backend: "System default output".to_owned(),
            fullscreen: false,
            presented_frames,
            present_latency_us,
            present_fps: 0.0,
            present_latency_ms: 0.0,
            present_stats_at: Instant::now(),
            source_fps: 0.0,
            capture_ms: 0.0,
            gpu_wait_ms: 0.0,
            gpu_lock_ms: 0.0,
            encode_ms: 0.0,
            send_ms: 0.0,
            encode_queue_ms: 0.0,
            copy_wait_ms: 0.0,
            convert_wait_ms: 0.0,
            map_ms: 0.0,
            submit_ms: 0.0,
            submit_api_ms: 0.0,
            submit_busy_wait_ms: 0.0,
            submit_busy_retries: 0,
            completion_wait_ms: 0.0,
            bitstream_ms: 0.0,
            bitstream_lock_ms: 0.0,
            bitstream_copy_ms: 0.0,
            bitstream_unlock_ms: 0.0,
            unmap_ms: 0.0,
            dxgi_timeouts: 0,
            dxgi_backlog: 0,
            dxgi_backlog_max: 0,
            pacing_skips: 0,
            slot_busy_skips: 0,
            preprocess_busy_skips: 0,
            no_free_slot_skips: 0,
            nvenc_submissions: 0,
            nvenc_completions: 0,
            video_send_failures: 0,
            cursor_only_frames: 0,
            stale_frames: 0,
            reassembly_ms: 0.0,
            decode_ms: 0.0,
            decode_queue_ms: 0.0,
            jitter_ms: 0.0,
            rtt_ms: 0.0,
            lost_frames: 0,
            server_stats: None,
            server_stats_received_at: None,
            telemetry: None,
            exit_deadline: None,
        }
    }

    fn has_video(&self) -> bool {
        self.yuv_ready || self.nv12_ready
    }

    fn watch_phase(&self) -> WatchPhase {
        if self.mode != Mode::Connect || self.session.is_none() {
            WatchPhase::Idle
        } else if self.has_video() {
            WatchPhase::Live
        } else if self.peer.is_some() && self.audio_only_session() {
            WatchPhase::Listening
        } else {
            WatchPhase::Waiting
        }
    }

    /// True when the current or next session carries no video: either side
    /// chose audio only, or the peer reported it has none.
    fn audio_only_session(&self) -> bool {
        let chosen = match self.mode {
            Mode::Connect => self.watch_audio_only,
            Mode::Host => self.share_audio_only,
        };
        chosen || self.peer_video == Some(false)
    }

    fn volume_gain(&self) -> f32 {
        match self.mode {
            Mode::Connect => volume_gain(self.watch_volume, self.watch_muted),
            Mode::Host => volume_gain(self.share_volume, self.share_muted),
        }
    }

    fn apply_volume(&self) {
        if let Some(session) = &self.session {
            session.set_volume(self.volume_gain());
        }
    }

    /// The watched host as the user knows it: its saved name, else its IP.
    fn host_label(&self) -> String {
        self.session_name
            .clone()
            .or_else(|| self.target.map(|target| target.ip().to_string()))
            .unwrap_or_else(|| "the host".to_owned())
    }

    /// The banner for a viewer session that ended without the user.
    fn viewer_end_notice(&self, end: ViewerEnd) -> Notice {
        let host = self.host_label();
        match end {
            ViewerEnd::HostStopped => Notice::new(
                Tone::Caution,
                format!("{host} stopped sharing"),
                "The host ended the session. Connect again once it's sharing.",
            ),
            ViewerEnd::HostNotSharing => Notice::new(
                Tone::Caution,
                format!("{host} isn't sharing"),
                format!(
                    "Nothing answered at {}. Start sharing on the host, then connect again.",
                    self.target
                        .map(|target| target.to_string())
                        .unwrap_or_else(|| "that address".to_owned())
                ),
            ),
            ViewerEnd::HostUnreachable => Notice::new(
                Tone::Danger,
                format!("Lost connection to {host}"),
                format!(
                    "No response for {} s. Check the network and that the host is still sharing.",
                    RECONNECT_GRACE.as_secs()
                ),
            ),
            ViewerEnd::Failed(error) => Notice::new(Tone::Danger, "Connection ended", error),
        }
    }

    fn share_phase(&self) -> SharePhase {
        if self.mode != Mode::Host || self.session.is_none() {
            SharePhase::Idle
        } else if self.peer.is_some() {
            SharePhase::Live
        } else {
            SharePhase::Listening
        }
    }

    fn process_session_updates(&mut self, context: &egui::Context) {
        let stopped = self.shutdown.as_ref().is_some_and(|shutdown| {
            matches!(
                shutdown.complete.try_recv(),
                Ok(()) | Err(mpsc::TryRecvError::Disconnected)
            )
        });
        if stopped {
            if let Some(mut shutdown) = self.shutdown.take() {
                if let Some(handle) = shutdown.handle.take() {
                    let _ = handle.join();
                }
            }
        }
        let Some(session) = &self.session else {
            if self.shutdown.is_some() {
                context.request_repaint_after(std::time::Duration::from_millis(20));
            } else if self.exit_deadline.is_some() {
                context.request_repaint_after(std::time::Duration::from_millis(200));
            }
            return;
        };

        let events: Vec<_> = session.drain_events().collect();
        let newest_frame = session.take_latest_frame();
        let mut rejected = false;
        let mut ended = None;

        for event in events {
            match event {
                SessionEvent::Listening(address) => {
                    self.listen_address = Some(address);
                }
                SessionEvent::AwaitingApproval => {}
                SessionEvent::PendingConnection {
                    peer,
                    video,
                    viewer,
                } => {
                    // A new viewer starts unchecked; one that repeats its
                    // request keeps what the host already chose.
                    if self.pending_peer != Some(peer) {
                        self.always_allow = false;
                    }
                    self.pending_peer = Some(peer);
                    self.pending_video = video;
                    self.pending_viewer = viewer;
                }
                SessionEvent::PeerMedia { video } => {
                    self.peer_video = Some(video);
                }
                SessionEvent::Connected(peer) => {
                    self.record_event("connected", serde_json::json!({ "peer": peer.to_string() }));
                    self.peer = Some(peer);
                    self.peer_viewer = None;
                    self.pending_peer = None;
                    self.pending_viewer = None;
                    self.reconnecting = false;
                    self.reconnecting_since = None;
                    self.notice = None;
                }
                SessionEvent::ConnectionRejected(reason) => {
                    self.notice = Some(Notice::new(Tone::Danger, "The host declined", reason));
                    self.server_stats = None;
                    self.server_stats_received_at = None;
                    rejected = true;
                }
                SessionEvent::Disconnected(reason) => {
                    self.record_event("disconnected", serde_json::json!({ "reason": reason }));
                    if self.mode == Mode::Host {
                        self.peer = None;
                        self.control_blocked = None;
                        self.notice =
                            Some(Notice::new(Tone::Caution, "Viewer connection lost", reason));
                    } else if !self.reconnecting {
                        // The stage shows the reconnect, so no banner.
                        self.reconnecting = true;
                        self.reconnecting_since = Some(Instant::now());
                    }
                    self.pending_peer = None;
                    self.server_stats = None;
                    self.server_stats_received_at = None;
                }
                SessionEvent::ViewerLeft(peer) => {
                    self.peer = None;
                    self.control_blocked = None;
                    self.notice = Some(Notice::new(
                        Tone::Neutral,
                        "Viewer left",
                        format!("{peer} disconnected. Sharing stays on for the next viewer."),
                    ));
                }
                SessionEvent::RequestWithdrawn(peer) => {
                    if self.pending_peer == Some(peer) {
                        self.pending_peer = None;
                        self.notice = Some(Notice::new(
                            Tone::Neutral,
                            "Request withdrawn",
                            format!("{peer} cancelled before you answered."),
                        ));
                    }
                }
                SessionEvent::ViewerIdentity(viewer) => {
                    self.peer_viewer = Some(viewer);
                    // Keep where a trusted viewer was last seen current.
                    if let Some(peer) = self.peer.filter(|_| self.trusted.contains(viewer)) {
                        if let Err(error) = self.trusted.trust(viewer, peer.ip()) {
                            self.notice = Some(trust_failed_notice(error));
                        }
                    }
                }
                SessionEvent::ViewerEnded(end) => {
                    self.record_event("viewer_ended", serde_json::json!({ "end": format!("{end:?}") }));
                    ended = Some(self.viewer_end_notice(end));
                }
                SessionEvent::CaptureReady => {
                    self.capture_ready = true;
                }
                SessionEvent::VideoConfigured { width, height } => {
                    self.stream_width = width;
                    self.stream_height = height;
                }
                SessionEvent::VideoBackend(backend) => {
                    self.record_event("video_backend", serde_json::json!({ "backend": backend }));
                    self.video_backend = backend;
                }
                SessionEvent::AudioBackend(backend) => {
                    self.audio_backend = backend;
                }
                SessionEvent::CursorPosition(position) => {
                    self.remote_cursor = Some(position);
                }
                SessionEvent::RemoteClipboard(text) => {
                    context.copy_text(text);
                }
                SessionEvent::ControlUnavailable(reason) => {
                    self.notice = Some(Notice::new(
                        Tone::Caution,
                        "Viewers can't control this computer yet",
                        reason,
                    ));
                }
                SessionEvent::ControlBlocked(reason) => {
                    self.control_blocked = reason;
                }
                SessionEvent::Stats(stats) => {
                    self.stream_fps = stats.fps;
                    self.received_fps = stats.fps;
                    self.stream_mbps = stats.megabits_per_second;
                    self.source_fps = stats.source_fps;
                    self.capture_ms = stats.capture_ms;
                    self.gpu_wait_ms = stats.gpu_wait_ms;
                    self.gpu_lock_ms = stats.gpu_lock_ms;
                    self.encode_ms = stats.encode_ms;
                    self.send_ms = stats.send_ms;
                    self.encode_queue_ms = stats.encode_queue_ms;
                    self.copy_wait_ms = stats.copy_wait_ms;
                    self.convert_wait_ms = stats.convert_wait_ms;
                    self.map_ms = stats.map_ms;
                    self.submit_ms = stats.submit_ms;
                    self.submit_api_ms = stats.submit_api_ms;
                    self.submit_busy_wait_ms = stats.submit_busy_wait_ms;
                    self.submit_busy_retries = stats.submit_busy_retries;
                    self.completion_wait_ms = stats.completion_wait_ms;
                    self.bitstream_ms = stats.bitstream_ms;
                    self.bitstream_lock_ms = stats.bitstream_lock_ms;
                    self.bitstream_copy_ms = stats.bitstream_copy_ms;
                    self.bitstream_unlock_ms = stats.bitstream_unlock_ms;
                    self.unmap_ms = stats.unmap_ms;
                    self.dxgi_timeouts = stats.dxgi_timeouts;
                    self.dxgi_backlog = stats.dxgi_backlog;
                    self.dxgi_backlog_max = stats.dxgi_backlog_max;
                    self.pacing_skips = stats.pacing_skips;
                    self.slot_busy_skips = stats.slot_busy_skips;
                    self.preprocess_busy_skips = stats.preprocess_busy_skips;
                    self.no_free_slot_skips = stats.no_free_slot_skips;
                    self.nvenc_submissions = stats.nvenc_submissions;
                    self.nvenc_completions = stats.nvenc_completions;
                    self.video_send_failures = stats.video_send_failures;
                    self.cursor_only_frames = stats.cursor_only_frames;
                    self.stale_frames = stats.stale_frames;
                    self.record_server_stats("host_stats", &stats);
                }
                SessionEvent::ServerStats(stats) => {
                    self.record_server_stats("server_stats", &stats);
                    self.server_stats = Some(stats);
                    self.server_stats_received_at = Some(Instant::now());
                }
                SessionEvent::ClientStats {
                    received_fps,
                    decoded_fps,
                    megabits_per_second,
                    dropped_frames,
                    reassembly_ms,
                    decode_ms,
                    decode_queue_ms,
                    jitter_ms,
                    rtt_ms,
                    lost_frames,
                } => {
                    self.received_fps = received_fps;
                    self.stream_fps = decoded_fps;
                    self.stream_mbps = megabits_per_second;
                    self.dropped_frames = dropped_frames;
                    self.reassembly_ms = reassembly_ms;
                    self.decode_ms = decode_ms;
                    self.decode_queue_ms = decode_queue_ms;
                    self.jitter_ms = jitter_ms;
                    self.rtt_ms = rtt_ms;
                    self.lost_frames = lost_frames;
                    self.record_event(
                        "client_stats",
                        serde_json::json!({
                            "received_fps": received_fps,
                            "decoded_fps": decoded_fps,
                            "present_fps": self.present_fps,
                            "present_latency_ms": self.present_latency_ms,
                            "mbps": megabits_per_second,
                            "dropped_frames": dropped_frames,
                            "lost_frames": lost_frames,
                            "reassembly_ms": reassembly_ms,
                            "decode_ms": decode_ms,
                            "decode_queue_ms": decode_queue_ms,
                            "jitter_ms": jitter_ms,
                            "rtt_ms": rtt_ms,
                            "width": self.stream_width,
                            "height": self.stream_height,
                        }),
                    );
                }
                SessionEvent::TransportConfigured { datagram_size } => {
                    self.transport = transport_label(datagram_size);
                }
                SessionEvent::Error(error) => {
                    self.record_event("error", serde_json::json!({ "error": error }));
                    self.notice = Some(Notice::new(Tone::Danger, "Something went wrong", error));
                }
            }
        }

        if let Some(frame) = newest_frame {
            self.stream_width = frame.width as u32;
            self.stream_height = frame.height as u32;
            self.upload_frame(frame);
        }
        let present_elapsed = self.present_stats_at.elapsed();
        if present_elapsed >= std::time::Duration::from_secs(1) {
            let frames = self.presented_frames.swap(0, Ordering::Relaxed);
            let latency_us = self.present_latency_us.swap(0, Ordering::Relaxed);
            self.present_fps = frames as f32 / present_elapsed.as_secs_f32();
            self.present_latency_ms = if frames == 0 {
                0.0
            } else {
                latency_us as f32 / frames as f32 / 1_000.0
            };
            self.present_stats_at = Instant::now();
        }

        // A rejected or ended viewer's network thread has already exited;
        // release the socket and audio device instead of leaving a dead
        // session running.
        if rejected {
            self.stop();
        }
        if let Some(notice) = ended {
            self.stop();
            self.notice = Some(notice);
            if self.fullscreen {
                self.set_fullscreen(context, false);
            }
        }

        context.request_repaint_after(std::time::Duration::from_millis(100));
    }

    /// Validates the IP and port fields, flagging the one that is wrong.
    fn parse_fields(&mut self, ip: &str) -> Option<SocketAddr> {
        self.ip_error = None;
        self.port_error = None;
        let port = match parse_port(&self.port_text) {
            Ok(port) => port,
            Err(error) => {
                self.port_error = Some(error);
                return None;
            }
        };
        self.port = port;
        match parse_address(ip, port) {
            Ok(address) => Some(address),
            Err(error) => {
                self.ip_error = Some(error);
                None
            }
        }
    }

    fn start_host(&mut self) {
        if self.shutdown.is_some() {
            self.notice = Some(still_stopping_notice());
            return;
        }
        let host_ip = self.host_ip.clone();
        let Some(address) = self.parse_fields(&host_ip) else {
            return;
        };
        self.stop();
        self.notice = None;

        match DesktopSession::start_host(
            address,
            self.frames_per_second,
            self.bitrate_mbps.saturating_mul(1_000_000),
            self.resolution,
            self.jumbo_datagrams,
            !self.share_audio_only,
            self.volume_gain(),
            self.trusted.ids(),
            self.share_remote_control,
        ) {
            Ok(session) => {
                self.session = Some(session);
            }
            Err(error) => {
                self.notice = Some(Notice::new(Tone::Danger, "Couldn't start sharing", error));
            }
        }
    }

    fn connect(&mut self, context: &egui::Context) {
        if self.shutdown.is_some() {
            self.notice = Some(still_stopping_notice());
            return;
        }
        let server_ip = self.server_ip.clone();
        let Some(address) = self.parse_fields(&server_ip) else {
            return;
        };
        self.stop();
        self.notice = None;

        let repaint_context = context.clone();
        let frame_notifier = crate::repaint::frame_notifier(repaint_context.clone())
            .unwrap_or_else(|_| Arc::new(move || repaint_context.request_repaint()));
        match DesktopSession::start_client(
            address,
            self.audio_output_device.clone(),
            frame_notifier,
            self.watch_audio_only,
            self.volume_gain(),
            self.viewer_id,
        ) {
            Ok(session) => {
                self.target = Some(address);
                self.session = Some(session);
                self.session_name = self.remember_session(address);
            }
            Err(error) => {
                self.notice = Some(Notice::new(Tone::Danger, "Couldn't connect", error));
            }
        }
    }

    /// Saves the host when the form names it, or marks an already saved
    /// address as just used, and returns the name to show while watching.
    fn remember_session(&mut self, address: SocketAddr) -> Option<String> {
        let typed = self.save_name.trim().to_owned();
        let name = if typed.is_empty() {
            self.saved.find(address)?.name.clone()
        } else {
            typed
        };
        let result = self
            .saved
            .remember(&name, address, self.watch_audio_only, self.form_origin);
        if let Err(error) = result {
            self.notice = Some(save_failed_notice(error));
        }
        self.form_origin = Some(address);
        self.saved.find(address).map(|saved| saved.name.clone())
    }

    /// Loads a saved session into the connect form and connects to it.
    fn connect_saved(&mut self, saved: SavedSession, context: &egui::Context) {
        self.server_ip = saved.address.ip().to_string();
        self.port_text = saved.address.port().to_string();
        self.watch_audio_only = saved.audio_only;
        self.save_name = saved.name;
        self.form_origin = Some(saved.address);
        self.connect(context);
    }

    /// Saves the connect form under its name without connecting.
    fn save_form(&mut self) {
        let name = self.save_name.trim().to_owned();
        if name.is_empty() {
            return;
        }
        let server_ip = self.server_ip.clone();
        let Some(address) = self.parse_fields(&server_ip) else {
            return;
        };
        let result = self
            .saved
            .remember(&name, address, self.watch_audio_only, self.form_origin);
        if let Err(error) = result {
            self.notice = Some(save_failed_notice(error));
        }
        self.form_origin = Some(address);
    }

    fn open_editor(&mut self, saved: &SavedSession) {
        self.editor = Some(SavedEditor {
            original: saved.address,
            name: saved.name.clone(),
            ip: saved.address.ip().to_string(),
            port: saved.address.port().to_string(),
            audio_only: saved.audio_only,
            error: None,
        });
    }

    fn save_editor(&mut self) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let name = editor.name.trim().to_owned();
        let address = if name.is_empty() {
            Err("Give this session a name.".to_owned())
        } else {
            parse_port(&editor.port).and_then(|port| parse_address(&editor.ip, port))
        };
        let address = match address {
            Ok(address) if self.saved.taken_by_another(editor.original, address) => {
                editor.error = Some(format!("Another saved session already uses {address}."));
                return;
            }
            Ok(address) => address,
            Err(error) => {
                editor.error = Some(error);
                return;
            }
        };
        let original = editor.original;
        let edited = SavedSession {
            name,
            address,
            audio_only: editor.audio_only,
            last_used: 0,
        };
        self.editor = None;
        if let Err(error) = self.saved.update(original, edited.clone()) {
            self.notice = Some(save_failed_notice(error));
        }
        // Keep a form showing this session in step with the edit.
        if self.form_origin == Some(original) && self.session.is_none() {
            self.server_ip = address.ip().to_string();
            self.port_text = address.port().to_string();
            self.watch_audio_only = edited.audio_only;
            self.save_name = edited.name;
            self.form_origin = Some(address);
        }
    }

    fn remove_edited(&mut self) {
        let Some(editor) = self.editor.take() else {
            return;
        };
        if let Err(error) = self.saved.remove(editor.original) {
            self.notice = Some(save_failed_notice(error));
        }
        if self.form_origin == Some(editor.original) {
            self.form_origin = None;
        }
    }

    fn stop(&mut self) {
        if let Some(mut session) = self.session.take() {
            let (complete_tx, complete_rx) = mpsc::channel();
            let handle = thread::Builder::new()
                .name("echobind-session-shutdown".to_owned())
                .spawn(move || {
                    session.stop();
                    let _ = complete_tx.send(());
                })
                .expect("unable to start the session shutdown worker");
            self.shutdown = Some(SessionShutdown {
                complete: complete_rx,
                handle: Some(handle),
            });
        }
        self.listen_address = None;
        self.capture_ready = false;
        self.target = None;
        self.peer = None;
        self.reconnecting = false;
        self.reconnecting_since = None;
        self.session_name = None;
        self.pending_peer = None;
        self.pending_video = true;
        self.pending_viewer = None;
        self.always_allow = false;
        self.peer_viewer = None;
        self.peer_video = None;
        self.remote_cursor = None;
        self.control_blocked = None;
        self.control = control::RemoteControl::default();
        self.framing.recenter();
        self.clear_texture();
        self.stream_fps = 0.0;
        self.received_fps = 0.0;
        self.dropped_frames = 0;
        self.stream_mbps = 0.0;
        self.stream_width = 0;
        self.stream_height = 0;
        self.video_backend = "initializing".to_owned();
        self.audio_backend = "System default output".to_owned();
        self.present_fps = 0.0;
        self.present_latency_ms = 0.0;
        self.source_fps = 0.0;
        self.capture_ms = 0.0;
        self.gpu_wait_ms = 0.0;
        self.gpu_lock_ms = 0.0;
        self.encode_ms = 0.0;
        self.send_ms = 0.0;
        self.reassembly_ms = 0.0;
        self.decode_ms = 0.0;
        self.encode_queue_ms = 0.0;
        self.copy_wait_ms = 0.0;
        self.convert_wait_ms = 0.0;
        self.map_ms = 0.0;
        self.submit_ms = 0.0;
        self.submit_api_ms = 0.0;
        self.submit_busy_wait_ms = 0.0;
        self.submit_busy_retries = 0;
        self.completion_wait_ms = 0.0;
        self.bitstream_ms = 0.0;
        self.bitstream_lock_ms = 0.0;
        self.bitstream_copy_ms = 0.0;
        self.bitstream_unlock_ms = 0.0;
        self.unmap_ms = 0.0;
        self.decode_queue_ms = 0.0;
        self.jitter_ms = 0.0;
        self.rtt_ms = 0.0;
        self.lost_frames = 0;
        self.server_stats = None;
        self.server_stats_received_at = None;
        self.dxgi_timeouts = 0;
        self.dxgi_backlog = 0;
        self.dxgi_backlog_max = 0;
        self.pacing_skips = 0;
        self.slot_busy_skips = 0;
        self.preprocess_busy_skips = 0;
        self.no_free_slot_skips = 0;
        self.nvenc_submissions = 0;
        self.nvenc_completions = 0;
        self.video_send_failures = 0;
        self.cursor_only_frames = 0;
        self.stale_frames = 0;
        self.transport = "Standard MTU".to_owned();
    }

    fn accept_pending(&mut self) {
        let Some(peer) = self.pending_peer else {
            return;
        };
        // Trusting first also lets the host accept the viewer's next Hello
        // on its own; it connects once either way.
        if let Some(viewer) = self.pending_viewer.filter(|_| self.always_allow) {
            if let Err(error) = self.trusted.trust(viewer, peer.ip()) {
                self.notice = Some(trust_failed_notice(error));
            }
        }
        if let Some(session) = &self.session {
            session.accept(peer);
        }
    }

    fn forget_viewer(&mut self, viewer: ViewerId) {
        if let Err(error) = self.trusted.forget(viewer) {
            self.notice = Some(trust_failed_notice(error));
        }
    }

    /// Whether the connected viewer is one this host always allows.
    fn peer_trusted(&self) -> bool {
        self.peer_viewer
            .is_some_and(|viewer| self.trusted.contains(viewer))
    }

    fn reject_pending(&mut self) {
        if let Some(peer) = self.pending_peer.take() {
            if let Some(session) = &self.session {
                session.reject(peer);
            }
        }
    }

    fn upload_frame(&mut self, frame: crate::session::DisplayFrame) {
        match frame.data {
            DisplayFrameData::Yuv(yuv) => {
                let upload_result = {
                    let mut renderer = self.render_state.renderer.write();
                    renderer
                        .callback_resources
                        .get_mut::<crate::video_renderer::YuvVideoRenderer>()
                        .ok_or_else(|| "YUV video renderer is unavailable".to_owned())
                        .and_then(|video| {
                            video.set_frame(
                                &self.render_state.device,
                                &self.render_state.queue,
                                frame.width,
                                frame.height,
                                &yuv,
                                frame.published_at,
                            )
                        })
                };
                self.nv12_ready = false;
                match upload_result {
                    Ok(()) => self.yuv_ready = true,
                    Err(error) => {
                        self.yuv_ready = false;
                        self.notice = Some(Notice::new(Tone::Danger, "Video upload failed", error));
                    }
                }
            }
            #[cfg(target_os = "macos")]
            DisplayFrameData::Nv12(pixel_buffer) => {
                let import_result = {
                    let mut renderer = self.render_state.renderer.write();
                    renderer
                        .callback_resources
                        .get_mut::<crate::video_renderer_macos::MacVideoRenderer>()
                        .ok_or_else(|| "Metal video renderer is unavailable".to_owned())
                        .and_then(|video| {
                            video.set_frame(
                                &self.render_state.device,
                                pixel_buffer,
                                frame.published_at,
                            )
                        })
                };
                self.yuv_ready = false;
                match import_result {
                    Ok(()) => self.nv12_ready = true,
                    Err(error) => {
                        self.nv12_ready = false;
                        self.notice = Some(Notice::new(
                            Tone::Danger,
                            "Metal video import failed",
                            error,
                        ));
                    }
                }
            }
        }
    }

    fn clear_texture(&mut self) {
        self.yuv_ready = false;
        self.nv12_ready = false;
        if let Some(renderer) = self
            .render_state
            .renderer
            .write()
            .callback_resources
            .get_mut::<crate::video_renderer::YuvVideoRenderer>()
        {
            renderer.clear();
        }
        #[cfg(target_os = "macos")]
        if let Some(renderer) = self
            .render_state
            .renderer
            .write()
            .callback_resources
            .get_mut::<crate::video_renderer_macos::MacVideoRenderer>()
        {
            renderer.clear();
        }
    }

    fn refresh_audio_devices(&mut self) {
        match DesktopSession::audio_output_devices() {
            Ok(devices) => {
                self.audio_output_devices = devices;
            }
            Err(error) => {
                self.audio_backend = format!("Audio outputs unavailable: {error}");
            }
        }
    }

    fn set_audio_output(&mut self, device: Option<String>) {
        self.audio_output_device = device;
        if let Some(session) = &self.session {
            session.set_audio_output_device(self.audio_output_device.clone());
        }
    }

    fn set_fullscreen(&mut self, context: &egui::Context, fullscreen: bool) {
        self.fullscreen = fullscreen;
        self.last_viewport_fullscreen = Some(fullscreen);
        context.send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
    }

    /// Paints the remote video inside `area`, letterboxed or filling it.
    fn paint_video(&mut self, ui: &egui::Ui, area: egui::Rect) -> control::Stage {
        if !self.has_video() || self.stream_width == 0 || self.stream_height == 0 {
            return control::Stage::new(egui::Rect::NOTHING, egui::Rect::NOTHING);
        }
        let source = egui::vec2(self.stream_width as f32, self.stream_height as f32);
        let video_rect = self.frame_video(ui.ctx(), area, source);
        let view = video_rect.intersect(area);
        // The clip keeps a filled picture's overflow off the rest of the UI.
        let painter = ui.painter_at(view);
        if self.nv12_ready {
            #[cfg(target_os = "macos")]
            painter.add(egui::Shape::Callback(
                crate::video_renderer_macos::paint_callback(view, video_rect),
            ));
        } else if self.yuv_ready {
            painter.add(egui::Shape::Callback(
                crate::video_renderer::paint_callback(view, video_rect),
            ));
        }
        self.paint_remote_cursor(&painter, video_rect);
        control::Stage::new(video_rect, view)
    }

    /// Draws the host's pointer for a watch-only viewer or a pointer-locked
    /// viewer (when the host hardware cursor is visible). In normal absolute
    /// control the viewer uses its own native cursor directly.
    fn paint_remote_cursor(&self, painter: &egui::Painter, video_rect: egui::Rect) {
        if self.controlling() && !self.control.pointer_locked {
            return;
        }
        let Some(cursor) = self.remote_cursor.filter(|cursor| cursor.visible) else {
            return;
        };
        if self.mode != Mode::Connect
            || self.stream_width == 0
            || self.stream_height == 0
            || !video_rect.is_positive()
        {
            return;
        }

        let x = cursor.x as f32 / self.stream_width as f32;
        let y = cursor.y as f32 / self.stream_height as f32;
        let origin = egui::pos2(
            video_rect.left() + x * video_rect.width(),
            video_rect.top() + y * video_rect.height(),
        );
        if !video_rect.expand(24.0).contains(origin) {
            return;
        }

        // A small client-side arrow keeps cursor motion independent from the
        // video codec. DXGI reports the top-left of the hardware pointer, so
        // the arrow tip uses that exact streamed position.
        let points = vec![
            origin,
            origin + egui::vec2(1.5, 22.0),
            origin + egui::vec2(14.0, 14.0),
        ];
        painter.add(egui::Shape::convex_polygon(
            points,
            egui::Color32::WHITE,
            egui::Stroke::new(2.0, egui::Color32::BLACK),
        ));
    }
}

impl eframe::App for EchobindApp {
    fn on_exit(&mut self) {
        self.shut_down();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let context = ui.ctx().clone();
        if self
            .exit_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.reset_cursor_mode(&context);
            self.shut_down();
            context.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let os_fullscreen = context.input(|input| input.viewport().fullscreen);
        if os_fullscreen != self.last_viewport_fullscreen {
            self.last_viewport_fullscreen = os_fullscreen;
            if let Some(fullscreen) = os_fullscreen {
                self.fullscreen = fullscreen;
            }
        }
        self.process_session_updates(&context);
        let actions = self.forward_input(&context);
        let compact = Self::compact(&context);
        for action in actions {
            match action {
                control::ViewerToggle::PointerLock => {
                    self.set_pointer_locked(&context, !self.control.pointer_locked);
                }
                control::ViewerToggle::Fullscreen => {
                    self.set_fullscreen(&context, !self.fullscreen);
                }
                control::ViewerToggle::Stats => {
                    if compact && !self.fullscreen {
                        self.drawer_open = !self.drawer_open;
                    } else {
                        self.health_open = !self.health_open;
                    }
                }
                control::ViewerToggle::Fill => {
                    self.framing.fill = !self.framing.fill;
                }
            }
        }
        // Saved hosts are probed only while their list is on screen.
        self.presence.watch(
            self.saved.sessions().iter().map(|saved| saved.address),
            self.mode == Mode::Connect && self.session.is_none() && !self.fullscreen,
        );

        if self.fullscreen {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(egui::Color32::BLACK))
                .show(ui, |ui| {
                    let area = ui.max_rect();
                    self.control.stage = Some(self.paint_video(ui, area));
                    if self.reconnecting {
                        ui.painter().rect_filled(area, 0, views::DIM_FILL);
                        self.reconnect_message(ui, area);
                    }
                });
            self.show_fullscreen_stats(&context);
            self.show_pointer_lock_hint(&context);
            self.sync_cursor_mode(&context);
            if self.control.show_lock_hint() {
                context.request_repaint_after(Duration::from_millis(250));
            }
            return;
        }

        egui::Panel::top("top-bar")
            .resizable(false)
            .show_separator_line(true)
            .frame(
                egui::Frame::new()
                    .fill(theme::WINDOW)
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| self.show_top_bar(ui));
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::WINDOW)
                    .inner_margin(theme::GUTTER as i8),
            )
            .show(ui, |ui| self.show_body(ui));
        self.sync_cursor_mode(&context);
    }
}

impl EchobindApp {
    fn record_event(&self, kind: &str, mut data: serde_json::Value) {
        let Some(telemetry) = &self.telemetry else {
            return;
        };
        if let serde_json::Value::Object(map) = &mut data {
            map.insert("kind".to_owned(), serde_json::Value::from(kind));
        }
        telemetry.record(data);
    }

    fn record_server_stats(&self, kind: &str, stats: &ServerStats) {
        self.record_event(
            kind,
            serde_json::json!({
                "fps": stats.fps,
                "source_fps": stats.source_fps,
                "mbps": stats.megabits_per_second,
                "capture_ms": stats.capture_ms,
                "copy_wait_ms": stats.copy_wait_ms,
                "convert_wait_ms": stats.convert_wait_ms,
                "map_ms": stats.map_ms,
                "submit_ms": stats.submit_ms,
                "completion_wait_ms": stats.completion_wait_ms,
                "bitstream_ms": stats.bitstream_ms,
                "encode_ms": stats.encode_ms,
                "encode_queue_ms": stats.encode_queue_ms,
                "send_ms": stats.send_ms,
                "dxgi_timeouts": stats.dxgi_timeouts,
                "dxgi_backlog": stats.dxgi_backlog,
                "dxgi_backlog_max": stats.dxgi_backlog_max,
                "pacing_skips": stats.pacing_skips,
                "slot_busy_skips": stats.slot_busy_skips,
                "preprocess_busy_skips": stats.preprocess_busy_skips,
                "no_free_slot_skips": stats.no_free_slot_skips,
                "stale_frames": stats.stale_frames,
                "nvenc_submissions": stats.nvenc_submissions,
                "nvenc_completions": stats.nvenc_completions,
                "gpu_priority_class": stats.gpu_priority_class,
                "nvenc_buffer_count": stats.nvenc_buffer_count,
                "video_send_failures": stats.video_send_failures,
            }),
        );
    }

    /// Stops the session in place, so its peer gets a goodbye before the
    /// process exits, and waits for any earlier shutdown to finish.
    fn shut_down(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.stop();
        }
        if let Some(mut shutdown) = self.shutdown.take() {
            if let Some(handle) = shutdown.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for EchobindApp {
    fn drop(&mut self) {
        self.shut_down();
    }
}

fn save_failed_notice(error: String) -> Notice {
    Notice::new(Tone::Danger, "Couldn't save your sessions", error)
}

/// The change still applies until Echobind quits.
fn trust_failed_notice(error: String) -> Notice {
    Notice::new(
        Tone::Danger,
        "Couldn't save trusted viewers",
        format!("{error}. The change lasts until Echobind quits."),
    )
}

fn still_stopping_notice() -> Notice {
    Notice::new(
        Tone::Caution,
        "Still stopping the last session",
        "Releasing the media devices and socket. Try again in a moment.",
    )
}

fn transport_label(datagram_size: usize) -> String {
    if datagram_size > 1400 {
        format!("Jumbo · {datagram_size} B")
    } else {
        "Standard MTU".to_owned()
    }
}

/// When a trusted viewer last connected, from Unix seconds.
fn seen_label(last_seen: u64, now: u64) -> String {
    const HOUR: u64 = 60 * 60;
    const DAY: u64 = 24 * HOUR;
    match now.saturating_sub(last_seen) {
        elapsed if elapsed < HOUR => "Seen just now".to_owned(),
        elapsed if elapsed < DAY => format!("Seen {} h ago", elapsed / HOUR),
        elapsed if elapsed < 2 * DAY => "Seen 1 day ago".to_owned(),
        elapsed => format!("Seen {} days ago", elapsed / DAY),
    }
}

fn parse_address(ip: &str, port: u16) -> Result<SocketAddr, String> {
    let ip: IpAddr = ip
        .trim()
        .parse()
        .map_err(|_| "Enter a full IPv4 or IPv6 address.".to_owned())?;
    Ok(SocketAddr::new(ip, port))
}

/// Maps a 0–100 volume slider to a linear gain on a squared curve, which
/// follows perceived loudness more closely than a linear one.
fn volume_gain(percent: u32, muted: bool) -> f32 {
    if muted {
        return 0.0;
    }
    let level = percent.min(100) as f32 / 100.0;
    level * level
}

fn parse_port(port: &str) -> Result<u16, String> {
    match port.trim().parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err("Enter a port from 1 to 65535.".to_owned()),
    }
}

fn nvenc_busy_skips(total: u64, preprocess_full: u64, no_free_slot: u64) -> u64 {
    total.saturating_sub(preprocess_full.saturating_add(no_free_slot))
}

fn gpu_priority_label(class: u64) -> &'static str {
    match class {
        5 => "realtime",
        4 => "high",
        3 => "above-normal",
        2 => "normal",
        _ => "unknown",
    }
}

fn nvenc_slot_label(count: u64) -> String {
    if count == 0 {
        "unknown slots".to_owned()
    } else {
        format!("{count} slots")
    }
}

fn stale_server_stats_age(received_at: Option<Instant>, now: Instant) -> Option<Duration> {
    let age = now.saturating_duration_since(received_at?);
    (age >= SERVER_STATS_STALE_AFTER).then_some(age)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ipv4_and_ipv6_addresses() {
        assert_eq!(
            parse_address("127.0.0.1", 3013).unwrap(),
            "127.0.0.1:3013".parse().unwrap()
        );
        assert_eq!(
            parse_address("::1", 3013).unwrap(),
            "[::1]:3013".parse().unwrap()
        );
        assert!(parse_address("192.168.1", 3013).is_err());
    }

    #[test]
    fn parses_only_nonzero_ports() {
        assert_eq!(parse_port(" 3013 ").unwrap(), 3013);
        assert!(parse_port("0").is_err());
        assert!(parse_port("65536").is_err());
        assert!(parse_port("udp").is_err());
    }

    #[test]
    fn volume_slider_maps_to_a_squared_gain() {
        assert_eq!(volume_gain(100, false), 1.0);
        assert_eq!(volume_gain(50, false), 0.25);
        assert_eq!(volume_gain(0, false), 0.0);
        assert_eq!(volume_gain(150, false), 1.0);
        assert_eq!(volume_gain(100, true), 0.0);
    }

    #[test]
    fn labels_jumbo_transport_only_above_standard_datagrams() {
        assert_eq!(transport_label(1400), "Standard MTU");
        assert_eq!(transport_label(8192), "Jumbo · 8192 B");
    }

    #[test]
    fn labels_when_a_trusted_viewer_was_seen() {
        let now = 1_000_000;
        assert_eq!(seen_label(now - 59 * 60, now), "Seen just now");
        assert_eq!(seen_label(now - 3 * 60 * 60, now), "Seen 3 h ago");
        assert_eq!(seen_label(now - 30 * 60 * 60, now), "Seen 1 day ago");
        assert_eq!(seen_label(now - 9 * 24 * 60 * 60, now), "Seen 9 days ago");
        // A clock that moved backwards is not a future visit.
        assert_eq!(seen_label(now + 60, now), "Seen just now");
    }

    #[test]
    fn isolates_nvenc_busy_skips_from_ring_saturation() {
        assert_eq!(nvenc_busy_skips(17, 5, 3), 9);
        assert_eq!(nvenc_busy_skips(2, 5, 3), 0);
    }

    #[test]
    fn server_stats_become_stale_only_after_the_snapshot_deadline() {
        let now = Instant::now();

        assert_eq!(stale_server_stats_age(None, now), None);
        assert_eq!(
            stale_server_stats_age(Some(now - SERVER_STATS_STALE_AFTER), now),
            Some(SERVER_STATS_STALE_AFTER),
        );
        assert_eq!(
            stale_server_stats_age(
                Some(now - SERVER_STATS_STALE_AFTER + Duration::from_millis(1)),
                now,
            ),
            None,
        );
    }
}
