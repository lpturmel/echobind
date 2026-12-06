use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::{borrow::Cow, convert::TryInto, fmt, str::FromStr};

const MAGIC: &[u8; 4] = b"ECB2";
const HEADER_LEN: usize = MAGIC.len() + 1;
const AUDIO_HEADER_LEN: usize = 12;
const VIDEO_HEADER_LEN: usize = 21;
const CLIPBOARD_HEADER_LEN: usize = 12;
const EVENTS_HEADER_LEN: usize = 16;
const VIDEO_FLAG_KEYFRAME: u8 = 1;
const VIDEO_FLAG_RECOVERY: u8 = 1 << 1;
const HELLO_FLAG_AUDIO_ONLY: u8 = 1;
const HELLO_FLAG_HEVC: u8 = 1 << 1;
const HELLO_FLAG_MULTI_FEC: u8 = 1 << 2;
const HELLO_CAPABILITY_LEN: usize = 3;
const HELLO_IDENTIFIED_LEN: usize = HELLO_CAPABILITY_LEN + VIEWER_ID_LEN;
const VIEWER_ID_LEN: usize = 16;
const PRESENCE_FLAG_VIDEO: u8 = 1;
const PRESENCE_FLAG_BUSY: u8 = 1 << 1;
const LEGACY_SERVER_STATS_LEN: usize = 9 * size_of::<f32>() + 7 * size_of::<u64>();
const STAGED_SERVER_STATS_LEN: usize = 15 * size_of::<f32>() + 9 * size_of::<u64>();
const NVENC_COUNTER_SERVER_STATS_LEN: usize = 15 * size_of::<f32>() + 11 * size_of::<u64>();
const SERVER_STATS_LEN: usize = 21 * size_of::<f32>() + 15 * size_of::<u64>();
pub const VIDEO_RECOVERY_HEADER_LEN: usize = 4;
/// Maximum number of interleaved XOR parity stripes per video frame.
pub const MAX_FEC_STRIPES: usize = 4;

// The standard mode keeps the complete IPv6 packet below an Ethernet 1500-byte
// MTU. Jumbo mode is only used after the client advertises support and the host
// explicitly enables it; 8 KiB leaves headroom inside a 9000-byte jumbo frame.
pub const STANDARD_DATAGRAM_SIZE: usize = 1400;
pub const JUMBO_DATAGRAM_SIZE: usize = 8192;
pub const MAX_DATAGRAM_SIZE: usize = JUMBO_DATAGRAM_SIZE;
pub const MAX_CLIPBOARD_CHUNK_PAYLOAD: usize = 1024;
/// Remote-control events always fit a standard datagram.
pub const MAX_EVENTS_PAYLOAD: usize = STANDARD_DATAGRAM_SIZE - HEADER_LEN - EVENTS_HEADER_LEN;
pub const MAX_AUDIO_FRAME_PAYLOAD: usize = STANDARD_DATAGRAM_SIZE - HEADER_LEN - AUDIO_HEADER_LEN;
pub const STANDARD_VIDEO_FRAGMENT_PAYLOAD: usize =
    STANDARD_DATAGRAM_SIZE - HEADER_LEN - VIDEO_HEADER_LEN;
pub const MAX_VIDEO_FRAGMENT_PAYLOAD: usize = MAX_DATAGRAM_SIZE - HEADER_LEN - VIDEO_HEADER_LEN;
pub const MAX_VIDEO_FRAME_SIZE: usize = 8 * 1024 * 1024;
pub const MAX_VIDEO_FRAGMENTS: usize =
    MAX_VIDEO_FRAME_SIZE.div_ceil(STANDARD_VIDEO_FRAGMENT_PAYLOAD - VIDEO_RECOVERY_HEADER_LEN);

#[derive(Debug, PartialEq)]
pub enum Packet<'a> {
    /// `audio_only` asks the host to skip video for this viewer. A Hello
    /// that carries `viewer_id` is longer than older hosts accept, so a
    /// viewer sends it in addition to its plain Hellos.
    Hello {
        max_datagram_size: u16,
        audio_only: bool,
        viewer_id: Option<ViewerId>,
        supports_hevc: bool,
        supports_multi_fec: bool,
    },
    Config(&'a [u8]),
    Ping(u64),
    Pong(u64),
    Audio(AudioFrame<'a>),
    Clipboard(ClipboardChunk<'a>),
    Video(VideoFragment<'a>),
    CursorPosition(CursorPosition),
    ServerStats(ServerStats),
    VideoKeyframeRequest,
    ConnectionRejected(&'a [u8]),
    /// Either side is ending the session on purpose: the host stopped sharing
    /// or the viewer disconnected. Peers that predate it ignore it as invalid.
    Goodbye,
    /// Asks a host whether it is sharing, without asking to watch.
    Probe,
    /// A sharing host's answer to a probe.
    ProbeReply(HostPresence),
    /// Remote-control events in sequence, starting at `first`; see
    /// [`crate::input`]. `base` is the oldest event the sender still waits
    /// to have acknowledged.
    Events {
        base: u64,
        first: u64,
        payload: &'a [u8],
    },
    /// Every event up to this sequence was applied.
    EventsAck(u64),
}

/// A viewer's random, persistent identity, so a host can recognize it from
/// any address. It travels unencrypted, like the stream itself: it lets a
/// host skip the approval prompt, not authenticate a viewer.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ViewerId(pub [u8; VIEWER_ID_LEN]);

impl ViewerId {
    /// The first eight hex digits, enough to tell viewers apart on screen.
    pub fn short(&self) -> String {
        self.to_string()[..8].to_owned()
    }
}

impl fmt::Display for ViewerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for ViewerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ViewerId({self})")
    }
}

impl FromStr for ViewerId {
    type Err = PacketParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        // `from_str_radix` alone would also take a sign, as in "+f".
        if text.len() != VIEWER_ID_LEN * 2 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(PacketParseError::Invalid);
        }
        let mut bytes = [0_u8; VIEWER_ID_LEN];
        for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
            let pair = std::str::from_utf8(pair).map_err(|_| PacketParseError::Invalid)?;
            *byte = u8::from_str_radix(pair, 16).map_err(|_| PacketParseError::Invalid)?;
        }
        Ok(Self(bytes))
    }
}

impl Serialize for ViewerId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ViewerId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse()
            .map_err(|_| de::Error::custom("a viewer ID is 32 hex digits"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostPresence {
    /// The host shares its screen, not only system audio.
    pub video: bool,
    /// A viewer is connected, so the host would refuse another request.
    pub busy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFrame<'a> {
    pub sequence: u32,
    pub timestamp_us: u64,
    pub payload: &'a [u8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFragment<'a> {
    pub frame_id: u64,
    pub timestamp_us: u64,
    pub index: u16,
    pub total: u16,
    pub is_keyframe: bool,
    pub is_recovery: bool,
    pub payload: Cow<'a, [u8]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipboardChunk<'a> {
    pub transfer_id: u64,
    pub index: u16,
    pub total: u16,
    pub payload: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorPosition {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
}

/// A one-second snapshot of the host's capture and encode pipeline.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ServerStats {
    pub fps: f32,
    pub source_fps: f32,
    pub megabits_per_second: f32,
    pub capture_ms: f32,
    pub gpu_wait_ms: f32,
    pub gpu_lock_ms: f32,
    pub encode_ms: f32,
    pub send_ms: f32,
    pub encode_queue_ms: f32,
    pub copy_wait_ms: f32,
    pub convert_wait_ms: f32,
    pub map_ms: f32,
    pub submit_ms: f32,
    pub completion_wait_ms: f32,
    pub bitstream_ms: f32,
    pub dxgi_timeouts: u64,
    pub dxgi_backlog: u64,
    pub dxgi_backlog_max: u64,
    pub pacing_skips: u64,
    pub slot_busy_skips: u64,
    pub cursor_only_frames: u64,
    pub stale_frames: u64,
    pub preprocess_busy_skips: u64,
    pub no_free_slot_skips: u64,
    pub nvenc_submissions: u64,
    pub nvenc_completions: u64,
    pub submit_api_ms: f32,
    pub submit_busy_wait_ms: f32,
    pub submit_busy_retries: u64,
    pub bitstream_lock_ms: f32,
    pub bitstream_copy_ms: f32,
    pub bitstream_unlock_ms: f32,
    pub unmap_ms: f32,
    /// Windows D3DKMT process scheduling class (2 normal, 3 above-normal, 4 high).
    pub gpu_priority_class: u64,
    pub nvenc_buffer_count: u64,
    pub video_send_failures: u64,
}

impl Packet<'_> {
    const HELLO: u8 = 1;
    const CONFIG: u8 = 2;
    const PING: u8 = 3;
    const PONG: u8 = 4;
    const AUDIO: u8 = 5;
    const CLIPBOARD: u8 = 6;
    const VIDEO: u8 = 7;
    const VIDEO_KEYFRAME_REQUEST: u8 = 8;
    const CONNECTION_REJECTED: u8 = 9;
    const CURSOR_POSITION: u8 = 10;
    const SERVER_STATS: u8 = 11;
    const GOODBYE: u8 = 12;
    const PROBE: u8 = 13;
    const PROBE_REPLY: u8 = 14;
    const EVENTS: u8 = 15;
    const EVENTS_ACK: u8 = 16;

    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Packet::Hello {
                max_datagram_size,
                audio_only,
                viewer_id,
                supports_hevc,
                supports_multi_fec,
            } => {
                let flags = (u8::from(*audio_only) * HELLO_FLAG_AUDIO_ONLY)
                    | (u8::from(*supports_hevc) * HELLO_FLAG_HEVC)
                    | (u8::from(*supports_multi_fec) * HELLO_FLAG_MULTI_FEC);
                if let Some(viewer_id) = viewer_id {
                    let [high, low] = max_datagram_size.to_be_bytes();
                    Self::begin_packet(Self::HELLO, out);
                    out.extend_from_slice(&[high, low, flags]);
                    out.extend_from_slice(&viewer_id.0);
                } else if flags != 0 {
                    let [high, low] = max_datagram_size.to_be_bytes();
                    Self::encode_packet(Self::HELLO, &[high, low, flags], out);
                } else if usize::from(*max_datagram_size) <= STANDARD_DATAGRAM_SIZE {
                    Self::encode_packet(Self::HELLO, &[], out);
                } else {
                    Self::encode_packet(Self::HELLO, &max_datagram_size.to_be_bytes(), out);
                }
            }
            Packet::Config(payload) => Self::encode_packet(Self::CONFIG, payload, out),
            Packet::Ping(id) => Self::encode_packet(Self::PING, &id.to_be_bytes(), out),
            Packet::Pong(id) => Self::encode_packet(Self::PONG, &id.to_be_bytes(), out),
            Packet::Audio(frame) => {
                Self::begin_packet(Self::AUDIO, out);
                out.extend_from_slice(&frame.sequence.to_be_bytes());
                out.extend_from_slice(&frame.timestamp_us.to_be_bytes());
                out.extend_from_slice(frame.payload);
            }
            Packet::Clipboard(chunk) => {
                Self::begin_packet(Self::CLIPBOARD, out);
                out.extend_from_slice(&chunk.transfer_id.to_be_bytes());
                out.extend_from_slice(&chunk.index.to_be_bytes());
                out.extend_from_slice(&chunk.total.to_be_bytes());
                out.extend_from_slice(chunk.payload);
            }
            Packet::Video(fragment) => {
                Self::begin_packet(Self::VIDEO, out);
                out.extend_from_slice(&fragment.frame_id.to_be_bytes());
                out.extend_from_slice(&fragment.timestamp_us.to_be_bytes());
                out.extend_from_slice(&fragment.index.to_be_bytes());
                out.extend_from_slice(&fragment.total.to_be_bytes());
                out.push(
                    u8::from(fragment.is_keyframe)
                        | (u8::from(fragment.is_recovery) * VIDEO_FLAG_RECOVERY),
                );
                out.extend_from_slice(fragment.payload.as_ref());
            }
            Packet::CursorPosition(position) => {
                Self::begin_packet(Self::CURSOR_POSITION, out);
                out.extend_from_slice(&position.x.to_be_bytes());
                out.extend_from_slice(&position.y.to_be_bytes());
                out.push(u8::from(position.visible));
            }
            Packet::ServerStats(stats) => {
                Self::begin_packet(Self::SERVER_STATS, out);
                for value in [
                    stats.fps,
                    stats.source_fps,
                    stats.megabits_per_second,
                    stats.capture_ms,
                    stats.gpu_wait_ms,
                    stats.gpu_lock_ms,
                    stats.encode_ms,
                    stats.send_ms,
                    stats.encode_queue_ms,
                ] {
                    out.extend_from_slice(&value.to_bits().to_be_bytes());
                }
                for value in [
                    stats.dxgi_timeouts,
                    stats.dxgi_backlog,
                    stats.dxgi_backlog_max,
                    stats.pacing_skips,
                    stats.slot_busy_skips,
                    stats.cursor_only_frames,
                    stats.stale_frames,
                ] {
                    out.extend_from_slice(&value.to_be_bytes());
                }
                for value in [
                    stats.copy_wait_ms,
                    stats.convert_wait_ms,
                    stats.map_ms,
                    stats.submit_ms,
                    stats.completion_wait_ms,
                    stats.bitstream_ms,
                ] {
                    out.extend_from_slice(&value.to_bits().to_be_bytes());
                }
                for value in [
                    stats.preprocess_busy_skips,
                    stats.no_free_slot_skips,
                    stats.nvenc_submissions,
                    stats.nvenc_completions,
                ] {
                    out.extend_from_slice(&value.to_be_bytes());
                }
                for value in [
                    stats.submit_api_ms,
                    stats.submit_busy_wait_ms,
                    stats.bitstream_lock_ms,
                    stats.bitstream_copy_ms,
                    stats.bitstream_unlock_ms,
                    stats.unmap_ms,
                ] {
                    out.extend_from_slice(&value.to_bits().to_be_bytes());
                }
                out.extend_from_slice(&stats.submit_busy_retries.to_be_bytes());
                out.extend_from_slice(&stats.gpu_priority_class.to_be_bytes());
                out.extend_from_slice(&stats.nvenc_buffer_count.to_be_bytes());
                out.extend_from_slice(&stats.video_send_failures.to_be_bytes());
            }
            Packet::VideoKeyframeRequest => {
                Self::encode_packet(Self::VIDEO_KEYFRAME_REQUEST, &[], out);
            }
            Packet::ConnectionRejected(reason) => {
                Self::encode_packet(Self::CONNECTION_REJECTED, reason, out);
            }
            Packet::Goodbye => Self::encode_packet(Self::GOODBYE, &[], out),
            Packet::Probe => Self::encode_packet(Self::PROBE, &[], out),
            Packet::ProbeReply(presence) => {
                let flags = (u8::from(presence.video) * PRESENCE_FLAG_VIDEO)
                    | (u8::from(presence.busy) * PRESENCE_FLAG_BUSY);
                Self::encode_packet(Self::PROBE_REPLY, &[flags], out);
            }
            Packet::Events {
                base,
                first,
                payload,
            } => {
                Self::begin_packet(Self::EVENTS, out);
                out.extend_from_slice(&base.to_be_bytes());
                out.extend_from_slice(&first.to_be_bytes());
                out.extend_from_slice(payload);
            }
            Packet::EventsAck(sequence) => {
                Self::encode_packet(Self::EVENTS_ACK, &sequence.to_be_bytes(), out);
            }
        }
    }

    fn begin_packet(kind: u8, out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(MAGIC);
        out.push(kind);
    }

    fn encode_packet(kind: u8, payload: &[u8], out: &mut Vec<u8>) {
        Self::begin_packet(kind, out);
        out.extend_from_slice(payload);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketParseError {
    Invalid,
    TooShort,
    TooLarge,
}

impl fmt::Display for PacketParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PacketParseError::Invalid => write!(f, "invalid packet"),
            PacketParseError::TooShort => write!(f, "packet is too short"),
            PacketParseError::TooLarge => write!(f, "packet exceeds protocol limits"),
        }
    }
}

impl std::error::Error for PacketParseError {}

impl<'a> TryFrom<&'a [u8]> for Packet<'a> {
    type Error = PacketParseError;

    fn try_from(data: &'a [u8]) -> Result<Self, Self::Error> {
        if data.len() < HEADER_LEN {
            return Err(PacketParseError::TooShort);
        }
        if &data[..MAGIC.len()] != MAGIC {
            return Err(PacketParseError::Invalid);
        }

        let payload = &data[HEADER_LEN..];
        match data[MAGIC.len()] {
            Packet::HELLO if payload.is_empty() => Ok(Packet::Hello {
                // Legacy peers did not advertise transport capabilities.
                max_datagram_size: STANDARD_DATAGRAM_SIZE as u16,
                audio_only: false,
                viewer_id: None,
                supports_hevc: false,
                supports_multi_fec: false,
            }),
            Packet::HELLO
                if payload.len() == 2
                    || payload.len() == HELLO_CAPABILITY_LEN
                    || payload.len() == HELLO_IDENTIFIED_LEN =>
            {
                let flags = payload.get(2).copied().unwrap_or(0);
                Ok(Packet::Hello {
                    max_datagram_size: u16::from_be_bytes(
                        payload[..2]
                            .try_into()
                            .map_err(|_| PacketParseError::Invalid)?,
                    ),
                    audio_only: flags & HELLO_FLAG_AUDIO_ONLY != 0,
                    viewer_id: payload
                        .get(HELLO_CAPABILITY_LEN..)
                        .and_then(|id| id.try_into().ok())
                        .map(ViewerId),
                    supports_hevc: flags & HELLO_FLAG_HEVC != 0,
                    supports_multi_fec: flags & HELLO_FLAG_MULTI_FEC != 0,
                })
            }
            Packet::CONFIG => Ok(Packet::Config(payload)),
            Packet::PING => parse_u64(payload).map(Packet::Ping),
            Packet::PONG => parse_u64(payload).map(Packet::Pong),
            Packet::AUDIO => parse_audio_frame(payload).map(Packet::Audio),
            Packet::CLIPBOARD => parse_clipboard_chunk(payload).map(Packet::Clipboard),
            Packet::VIDEO => parse_video_fragment(payload).map(Packet::Video),
            Packet::CURSOR_POSITION => parse_cursor_position(payload).map(Packet::CursorPosition),
            Packet::SERVER_STATS => parse_server_stats(payload).map(Packet::ServerStats),
            Packet::VIDEO_KEYFRAME_REQUEST if payload.is_empty() => {
                Ok(Packet::VideoKeyframeRequest)
            }
            Packet::CONNECTION_REJECTED => Ok(Packet::ConnectionRejected(payload)),
            Packet::GOODBYE if payload.is_empty() => Ok(Packet::Goodbye),
            Packet::PROBE if payload.is_empty() => Ok(Packet::Probe),
            // Unknown flag bits are reserved for later presence details.
            Packet::PROBE_REPLY if payload.len() == 1 => Ok(Packet::ProbeReply(HostPresence {
                video: payload[0] & PRESENCE_FLAG_VIDEO != 0,
                busy: payload[0] & PRESENCE_FLAG_BUSY != 0,
            })),
            Packet::EVENTS => parse_events(payload),
            Packet::EVENTS_ACK => parse_u64(payload).map(Packet::EventsAck),
            _ => Err(PacketParseError::Invalid),
        }
    }
}

fn parse_events(payload: &[u8]) -> Result<Packet<'_>, PacketParseError> {
    if payload.len() <= EVENTS_HEADER_LEN {
        return Err(PacketParseError::TooShort);
    }
    if payload.len() - EVENTS_HEADER_LEN > MAX_EVENTS_PAYLOAD {
        return Err(PacketParseError::TooLarge);
    }
    let base = parse_u64(&payload[..8])?;
    let first = parse_u64(&payload[8..EVENTS_HEADER_LEN])?;
    // Sequences start at 1, and a packet never starts before its base.
    if base == 0 || first < base {
        return Err(PacketParseError::Invalid);
    }
    Ok(Packet::Events {
        base,
        first,
        payload: &payload[EVENTS_HEADER_LEN..],
    })
}

fn parse_server_stats(payload: &[u8]) -> Result<ServerStats, PacketParseError> {
    if payload.len() != LEGACY_SERVER_STATS_LEN
        && payload.len() != STAGED_SERVER_STATS_LEN
        && payload.len() != NVENC_COUNTER_SERVER_STATS_LEN
        && payload.len() != SERVER_STATS_LEN
    {
        return Err(PacketParseError::Invalid);
    }

    let f32_at = |offset: usize| {
        payload
            .get(offset..offset + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_be_bytes)
            .map(f32::from_bits)
            .ok_or(PacketParseError::Invalid)
    };
    let u64_at = |offset: usize| {
        payload
            .get(offset..offset + 8)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_be_bytes)
            .ok_or(PacketParseError::Invalid)
    };
    let stats = ServerStats {
        fps: f32_at(0)?,
        source_fps: f32_at(4)?,
        megabits_per_second: f32_at(8)?,
        capture_ms: f32_at(12)?,
        gpu_wait_ms: f32_at(16)?,
        gpu_lock_ms: f32_at(20)?,
        encode_ms: f32_at(24)?,
        send_ms: f32_at(28)?,
        encode_queue_ms: f32_at(32)?,
        dxgi_timeouts: u64_at(36)?,
        dxgi_backlog: u64_at(44)?,
        dxgi_backlog_max: u64_at(52)?,
        pacing_skips: u64_at(60)?,
        slot_busy_skips: u64_at(68)?,
        cursor_only_frames: u64_at(76)?,
        stale_frames: u64_at(84)?,
        copy_wait_ms: 0.0,
        convert_wait_ms: 0.0,
        map_ms: 0.0,
        submit_ms: 0.0,
        completion_wait_ms: 0.0,
        bitstream_ms: 0.0,
        preprocess_busy_skips: 0,
        no_free_slot_skips: 0,
        nvenc_submissions: 0,
        nvenc_completions: 0,
        submit_api_ms: 0.0,
        submit_busy_wait_ms: 0.0,
        submit_busy_retries: 0,
        bitstream_lock_ms: 0.0,
        bitstream_copy_ms: 0.0,
        bitstream_unlock_ms: 0.0,
        unmap_ms: 0.0,
        gpu_priority_class: 0,
        nvenc_buffer_count: 0,
        video_send_failures: 0,
    };
    let stats = if payload.len() >= STAGED_SERVER_STATS_LEN {
        ServerStats {
            copy_wait_ms: f32_at(92)?,
            convert_wait_ms: f32_at(96)?,
            map_ms: f32_at(100)?,
            submit_ms: f32_at(104)?,
            completion_wait_ms: f32_at(108)?,
            bitstream_ms: f32_at(112)?,
            preprocess_busy_skips: u64_at(116)?,
            no_free_slot_skips: u64_at(124)?,
            ..stats
        }
    } else {
        stats
    };
    let stats = if payload.len() >= NVENC_COUNTER_SERVER_STATS_LEN {
        ServerStats {
            nvenc_submissions: u64_at(132)?,
            nvenc_completions: u64_at(140)?,
            ..stats
        }
    } else {
        stats
    };
    let stats = if payload.len() == SERVER_STATS_LEN {
        ServerStats {
            submit_api_ms: f32_at(148)?,
            submit_busy_wait_ms: f32_at(152)?,
            bitstream_lock_ms: f32_at(156)?,
            bitstream_copy_ms: f32_at(160)?,
            bitstream_unlock_ms: f32_at(164)?,
            unmap_ms: f32_at(168)?,
            submit_busy_retries: u64_at(172)?,
            gpu_priority_class: u64_at(180)?,
            nvenc_buffer_count: u64_at(188)?,
            video_send_failures: u64_at(196)?,
            ..stats
        }
    } else {
        stats
    };
    if [
        stats.fps,
        stats.source_fps,
        stats.megabits_per_second,
        stats.capture_ms,
        stats.gpu_wait_ms,
        stats.gpu_lock_ms,
        stats.encode_ms,
        stats.send_ms,
        stats.encode_queue_ms,
        stats.copy_wait_ms,
        stats.convert_wait_ms,
        stats.map_ms,
        stats.submit_ms,
        stats.completion_wait_ms,
        stats.bitstream_ms,
        stats.submit_api_ms,
        stats.submit_busy_wait_ms,
        stats.bitstream_lock_ms,
        stats.bitstream_copy_ms,
        stats.bitstream_unlock_ms,
        stats.unmap_ms,
    ]
    .into_iter()
    .any(|value| !value.is_finite())
    {
        return Err(PacketParseError::Invalid);
    }
    Ok(stats)
}

fn parse_cursor_position(payload: &[u8]) -> Result<CursorPosition, PacketParseError> {
    if payload.len() != 9 || payload[8] > 1 {
        return Err(PacketParseError::Invalid);
    }
    Ok(CursorPosition {
        x: i32::from_be_bytes(
            payload[..4]
                .try_into()
                .map_err(|_| PacketParseError::Invalid)?,
        ),
        y: i32::from_be_bytes(
            payload[4..8]
                .try_into()
                .map_err(|_| PacketParseError::Invalid)?,
        ),
        visible: payload[8] != 0,
    })
}

fn parse_u64(payload: &[u8]) -> Result<u64, PacketParseError> {
    let bytes: [u8; 8] = payload.try_into().map_err(|_| PacketParseError::Invalid)?;
    Ok(u64::from_be_bytes(bytes))
}

fn parse_audio_frame(payload: &[u8]) -> Result<AudioFrame<'_>, PacketParseError> {
    if payload.len() <= AUDIO_HEADER_LEN {
        return Err(PacketParseError::TooShort);
    }
    if payload.len() - AUDIO_HEADER_LEN > MAX_AUDIO_FRAME_PAYLOAD {
        return Err(PacketParseError::TooLarge);
    }

    Ok(AudioFrame {
        sequence: u32::from_be_bytes(
            payload[..4]
                .try_into()
                .map_err(|_| PacketParseError::Invalid)?,
        ),
        timestamp_us: u64::from_be_bytes(
            payload[4..12]
                .try_into()
                .map_err(|_| PacketParseError::Invalid)?,
        ),
        payload: &payload[AUDIO_HEADER_LEN..],
    })
}

fn parse_video_fragment(payload: &[u8]) -> Result<VideoFragment<'_>, PacketParseError> {
    if payload.len() <= VIDEO_HEADER_LEN {
        return Err(PacketParseError::TooShort);
    }

    let index = u16::from_be_bytes(
        payload[16..18]
            .try_into()
            .map_err(|_| PacketParseError::Invalid)?,
    );
    let total = u16::from_be_bytes(
        payload[18..20]
            .try_into()
            .map_err(|_| PacketParseError::Invalid)?,
    );
    let flags = payload[20];

    let is_recovery = flags & VIDEO_FLAG_RECOVERY != 0;
    let recovery_stripe = index.checked_sub(total).map(usize::from);
    if total == 0
        || (!is_recovery && index >= total)
        || (is_recovery && !recovery_stripe.is_some_and(|stripe| stripe < MAX_FEC_STRIPES))
        || total as usize > MAX_VIDEO_FRAGMENTS
        || flags & !(VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_RECOVERY) != 0
        || payload.len() - VIDEO_HEADER_LEN > MAX_VIDEO_FRAGMENT_PAYLOAD
        || (is_recovery && payload.len() - VIDEO_HEADER_LEN <= VIDEO_RECOVERY_HEADER_LEN)
    {
        return Err(PacketParseError::Invalid);
    }

    Ok(VideoFragment {
        frame_id: u64::from_be_bytes(
            payload[..8]
                .try_into()
                .map_err(|_| PacketParseError::Invalid)?,
        ),
        timestamp_us: u64::from_be_bytes(
            payload[8..16]
                .try_into()
                .map_err(|_| PacketParseError::Invalid)?,
        ),
        index,
        total,
        is_keyframe: flags & VIDEO_FLAG_KEYFRAME != 0,
        is_recovery,
        payload: Cow::Borrowed(&payload[VIDEO_HEADER_LEN..]),
    })
}

fn parse_clipboard_chunk(payload: &[u8]) -> Result<ClipboardChunk<'_>, PacketParseError> {
    if payload.len() < CLIPBOARD_HEADER_LEN {
        return Err(PacketParseError::TooShort);
    }

    let transfer_id = u64::from_be_bytes(
        payload[..8]
            .try_into()
            .map_err(|_| PacketParseError::Invalid)?,
    );
    let index = u16::from_be_bytes(
        payload[8..10]
            .try_into()
            .map_err(|_| PacketParseError::Invalid)?,
    );
    let total = u16::from_be_bytes(
        payload[10..12]
            .try_into()
            .map_err(|_| PacketParseError::Invalid)?,
    );

    if total == 0 || index >= total {
        return Err(PacketParseError::Invalid);
    }

    Ok(ClipboardChunk {
        transfer_id,
        index,
        total,
        payload: &payload[CLIPBOARD_HEADER_LEN..],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(packet: Packet<'_>) -> Vec<u8> {
        let mut encoded = Vec::new();
        packet.encode(&mut encoded);
        encoded
    }

    #[test]
    fn encodes_and_parses_ping() {
        let encoded = round_trip(Packet::Ping(42));
        assert_eq!(Packet::try_from(encoded.as_slice()), Ok(Packet::Ping(42)));
    }

    #[test]
    fn hello_advertises_datagram_capability_and_accepts_legacy() {
        let hello = Packet::Hello {
            max_datagram_size: JUMBO_DATAGRAM_SIZE as u16,
            audio_only: false,
            viewer_id: None,
            supports_hevc: false,
            supports_multi_fec: false,
        };
        let encoded = round_trip(hello);
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Ok(Packet::Hello {
                max_datagram_size: JUMBO_DATAGRAM_SIZE as u16,
                audio_only: false,
                viewer_id: None,
                supports_hevc: false,
                supports_multi_fec: false,
            })
        );

        let mut legacy = MAGIC.to_vec();
        legacy.push(Packet::HELLO);
        assert_eq!(
            Packet::try_from(legacy.as_slice()),
            Ok(Packet::Hello {
                max_datagram_size: STANDARD_DATAGRAM_SIZE as u16,
                audio_only: false,
                viewer_id: None,
                supports_hevc: false,
                supports_multi_fec: false,
            })
        );
    }

    #[test]
    fn hello_carries_the_audio_only_request() {
        let hello = Packet::Hello {
            max_datagram_size: STANDARD_DATAGRAM_SIZE as u16,
            audio_only: true,
            viewer_id: None,
            supports_hevc: false,
            supports_multi_fec: false,
        };
        let encoded = round_trip(hello);
        assert_eq!(encoded.len(), HEADER_LEN + 3);
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Ok(Packet::Hello {
                max_datagram_size: STANDARD_DATAGRAM_SIZE as u16,
                audio_only: true,
                viewer_id: None,
                supports_hevc: false,
                supports_multi_fec: false,
            })
        );

        // Capability and unknown flag bits must not imply audio-only.
        let mut future = MAGIC.to_vec();
        future.push(Packet::HELLO);
        future.extend_from_slice(&(STANDARD_DATAGRAM_SIZE as u16).to_be_bytes());
        future.push(0b1000_0110);
        assert_eq!(
            Packet::try_from(future.as_slice()),
            Ok(Packet::Hello {
                max_datagram_size: STANDARD_DATAGRAM_SIZE as u16,
                audio_only: false,
                viewer_id: None,
                supports_hevc: true,
                supports_multi_fec: true,
            })
        );
    }

    #[test]
    fn hello_carries_the_viewer_identity() {
        let viewer_id = ViewerId(*b"0123456789abcdef");
        for audio_only in [false, true] {
            let hello = Packet::Hello {
                max_datagram_size: JUMBO_DATAGRAM_SIZE as u16,
                audio_only,
                viewer_id: Some(viewer_id),
                supports_hevc: true,
                supports_multi_fec: true,
            };
            let encoded = round_trip(hello);
            // Hosts that predate identities reject this length, so they only
            // ever see a viewer's plain Hellos.
            assert_eq!(encoded.len(), HEADER_LEN + HELLO_IDENTIFIED_LEN);
            assert_eq!(
                Packet::try_from(encoded.as_slice()),
                Ok(Packet::Hello {
                    max_datagram_size: JUMBO_DATAGRAM_SIZE as u16,
                    audio_only,
                    viewer_id: Some(viewer_id),
                    supports_hevc: true,
                    supports_multi_fec: true,
                })
            );
        }

        let mut truncated = round_trip(Packet::Hello {
            max_datagram_size: STANDARD_DATAGRAM_SIZE as u16,
            audio_only: false,
            viewer_id: Some(viewer_id),
            supports_hevc: false,
            supports_multi_fec: false,
        });
        truncated.pop();
        assert_eq!(
            Packet::try_from(truncated.as_slice()),
            Err(PacketParseError::Invalid)
        );
    }

    #[test]
    fn viewer_ids_round_trip_as_hex() {
        let viewer_id = ViewerId([
            0x00, 0x1f, 0xa0, 0xff, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
        ]);
        let text = viewer_id.to_string();
        assert_eq!(text, "001fa0ff0102030405060708090a0b0c");
        assert_eq!(text.parse(), Ok(viewer_id));
        assert_eq!(viewer_id.short(), "001fa0ff");
        assert_eq!(
            text.to_uppercase().parse::<ViewerId>(),
            Ok(viewer_id),
            "hex digits are case-insensitive"
        );

        let json = serde_json::to_string(&viewer_id).unwrap();
        assert_eq!(json, format!("\"{text}\""));
        assert_eq!(serde_json::from_str::<ViewerId>(&json).unwrap(), viewer_id);

        for invalid in [
            "",
            "001fa0ff",
            &format!("{text}00"),
            &"zz".repeat(16),
            &"+f".repeat(16),
        ] {
            assert!(invalid.parse::<ViewerId>().is_err(), "{invalid:?}");
        }
        assert!(serde_json::from_str::<ViewerId>("\"001f\"").is_err());
        // A multi-byte character must not split a hex pair.
        assert!(format!("é{}", &text[2..]).parse::<ViewerId>().is_err());
    }

    #[test]
    fn rejects_v1_packets() {
        assert_eq!(
            Packet::try_from(&b"ECB1\x01"[..]),
            Err(PacketParseError::Invalid)
        );
    }

    #[test]
    fn encodes_and_parses_audio() {
        let frame = AudioFrame {
            sequence: 7,
            timestamp_us: 140_000,
            payload: &[1, 2, 3],
        };
        let encoded = round_trip(Packet::Audio(frame));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Ok(Packet::Audio(frame))
        );
    }

    #[test]
    fn rejects_oversized_audio_frame() {
        let payload = vec![0; MAX_AUDIO_FRAME_PAYLOAD + 1];
        let frame = AudioFrame {
            sequence: 1,
            timestamp_us: 0,
            payload: &payload,
        };
        let encoded = round_trip(Packet::Audio(frame));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Err(PacketParseError::TooLarge)
        );
    }

    #[test]
    fn encodes_and_parses_video_fragment() {
        let fragment = VideoFragment {
            frame_id: 9,
            timestamp_us: 150_000,
            index: 1,
            total: 3,
            is_keyframe: true,
            is_recovery: false,
            payload: Cow::Borrowed(&[4, 5, 6]),
        };
        let encoded = round_trip(Packet::Video(fragment.clone()));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Ok(Packet::Video(fragment))
        );
        assert!(encoded.len() <= MAX_DATAGRAM_SIZE);
    }

    #[test]
    fn rejects_oversized_video_fragment() {
        let payload = vec![0; MAX_VIDEO_FRAGMENT_PAYLOAD + 1];
        let fragment = VideoFragment {
            frame_id: 1,
            timestamp_us: 0,
            index: 0,
            total: 1,
            is_keyframe: false,
            is_recovery: false,
            payload: Cow::Borrowed(&payload),
        };
        let encoded = round_trip(Packet::Video(fragment));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Err(PacketParseError::Invalid)
        );
    }

    #[test]
    fn encodes_and_parses_clipboard_chunk() {
        let chunk = ClipboardChunk {
            transfer_id: 7,
            index: 1,
            total: 3,
            payload: b"hello",
        };
        let encoded = round_trip(Packet::Clipboard(chunk));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Ok(Packet::Clipboard(chunk))
        );
    }

    #[test]
    fn encodes_and_parses_connection_rejection() {
        let encoded = round_trip(Packet::ConnectionRejected(b"busy"));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Ok(Packet::ConnectionRejected(b"busy"))
        );
    }

    #[test]
    fn encodes_and_parses_goodbye() {
        let encoded = round_trip(Packet::Goodbye);
        assert_eq!(encoded.len(), HEADER_LEN);
        assert_eq!(Packet::try_from(encoded.as_slice()), Ok(Packet::Goodbye));

        let mut padded = encoded;
        padded.push(0);
        assert_eq!(
            Packet::try_from(padded.as_slice()),
            Err(PacketParseError::Invalid)
        );
    }

    #[test]
    fn encodes_and_parses_presence_probes() {
        let encoded = round_trip(Packet::Probe);
        assert_eq!(Packet::try_from(encoded.as_slice()), Ok(Packet::Probe));

        for (video, busy) in [(false, false), (true, false), (false, true), (true, true)] {
            let presence = HostPresence { video, busy };
            let encoded = round_trip(Packet::ProbeReply(presence));
            assert_eq!(
                Packet::try_from(encoded.as_slice()),
                Ok(Packet::ProbeReply(presence))
            );
        }

        let mut future = MAGIC.to_vec();
        future.extend_from_slice(&[Packet::PROBE_REPLY, 0b100 | PRESENCE_FLAG_VIDEO]);
        assert_eq!(
            Packet::try_from(future.as_slice()),
            Ok(Packet::ProbeReply(HostPresence {
                video: true,
                busy: false,
            }))
        );
    }

    #[test]
    fn encodes_and_parses_remote_control_events() {
        let packet = || Packet::Events {
            base: 3,
            first: 5,
            payload: &[7, 7],
        };
        let encoded = round_trip(packet());
        assert_eq!(Packet::try_from(encoded.as_slice()), Ok(packet()));

        let encoded = round_trip(Packet::EventsAck(9));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Ok(Packet::EventsAck(9))
        );

        for (base, first) in [(0, 0), (4, 3)] {
            let encoded = round_trip(Packet::Events {
                base,
                first,
                payload: &[7],
            });
            assert_eq!(
                Packet::try_from(encoded.as_slice()),
                Err(PacketParseError::Invalid)
            );
        }
        let oversized = vec![7; MAX_EVENTS_PAYLOAD + 1];
        let encoded = round_trip(Packet::Events {
            base: 1,
            first: 1,
            payload: &oversized,
        });
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Err(PacketParseError::TooLarge)
        );
    }

    #[test]
    fn encodes_and_parses_cursor_position() {
        let position = CursorPosition {
            x: 1234,
            y: -7,
            visible: true,
        };
        let encoded = round_trip(Packet::CursorPosition(position));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Ok(Packet::CursorPosition(position))
        );
    }

    #[test]
    fn encodes_and_parses_server_stats() {
        let stats = ServerStats {
            fps: 119.5,
            source_fps: 120.0,
            megabits_per_second: 87.25,
            capture_ms: 1.2,
            gpu_wait_ms: 0.3,
            gpu_lock_ms: 0.1,
            encode_ms: 2.4,
            send_ms: 0.8,
            encode_queue_ms: 0.2,
            copy_wait_ms: 0.4,
            convert_wait_ms: 0.5,
            map_ms: 0.6,
            submit_ms: 0.7,
            completion_wait_ms: 0.8,
            bitstream_ms: 0.9,
            dxgi_timeouts: 3,
            dxgi_backlog: 4,
            dxgi_backlog_max: 2,
            pacing_skips: 5,
            slot_busy_skips: 6,
            cursor_only_frames: 7,
            stale_frames: 8,
            preprocess_busy_skips: 9,
            no_free_slot_skips: 10,
            nvenc_submissions: 11,
            nvenc_completions: 12,
            submit_api_ms: 1.0,
            submit_busy_wait_ms: 1.1,
            submit_busy_retries: 13,
            bitstream_lock_ms: 1.2,
            bitstream_copy_ms: 1.3,
            bitstream_unlock_ms: 1.4,
            unmap_ms: 1.5,
            gpu_priority_class: 4,
            nvenc_buffer_count: 12,
            video_send_failures: 14,
        };
        let encoded = round_trip(Packet::ServerStats(stats));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Ok(Packet::ServerStats(stats))
        );
    }

    #[test]
    fn parses_legacy_server_stats_without_stage_breakdown() {
        let stats = ServerStats {
            fps: 60.0,
            source_fps: 90.0,
            copy_wait_ms: 4.0,
            preprocess_busy_skips: 12,
            ..ServerStats::default()
        };
        let mut encoded = Vec::new();
        Packet::ServerStats(stats).encode(&mut encoded);
        encoded.truncate(HEADER_LEN + LEGACY_SERVER_STATS_LEN);
        let Packet::ServerStats(parsed) = Packet::try_from(encoded.as_slice()).unwrap() else {
            panic!("legacy server stats changed packet type");
        };
        assert_eq!(parsed.fps, stats.fps);
        assert_eq!(parsed.source_fps, stats.source_fps);
        assert_eq!(parsed.copy_wait_ms, 0.0);
        assert_eq!(parsed.preprocess_busy_skips, 0);
        assert_eq!(parsed.nvenc_submissions, 0);
        assert_eq!(parsed.submit_api_ms, 0.0);
        assert_eq!(parsed.submit_busy_retries, 0);
        assert_eq!(parsed.gpu_priority_class, 0);
        assert_eq!(parsed.nvenc_buffer_count, 0);
        assert_eq!(parsed.video_send_failures, 0);
    }

    #[test]
    fn parses_staged_server_stats_without_nvenc_counters() {
        let stats = ServerStats {
            fps: 60.0,
            copy_wait_ms: 4.0,
            preprocess_busy_skips: 12,
            nvenc_submissions: 20,
            nvenc_completions: 19,
            ..ServerStats::default()
        };
        let mut encoded = Vec::new();
        Packet::ServerStats(stats).encode(&mut encoded);
        encoded.truncate(HEADER_LEN + STAGED_SERVER_STATS_LEN);
        let Packet::ServerStats(parsed) = Packet::try_from(encoded.as_slice()).unwrap() else {
            panic!("staged server stats changed packet type");
        };
        assert_eq!(parsed.fps, stats.fps);
        assert_eq!(parsed.copy_wait_ms, stats.copy_wait_ms);
        assert_eq!(parsed.preprocess_busy_skips, stats.preprocess_busy_skips);
        assert_eq!(parsed.nvenc_submissions, 0);
        assert_eq!(parsed.nvenc_completions, 0);
        assert_eq!(parsed.submit_api_ms, 0.0);
        assert_eq!(parsed.submit_busy_retries, 0);
        assert_eq!(parsed.gpu_priority_class, 0);
        assert_eq!(parsed.nvenc_buffer_count, 0);
        assert_eq!(parsed.video_send_failures, 0);
    }

    #[test]
    fn parses_nvenc_counter_server_stats_without_timing_breakdown() {
        let stats = ServerStats {
            fps: 60.0,
            nvenc_submissions: 20,
            nvenc_completions: 19,
            submit_api_ms: 2.0,
            submit_busy_wait_ms: 3.0,
            submit_busy_retries: 21,
            bitstream_lock_ms: 4.0,
            bitstream_copy_ms: 5.0,
            bitstream_unlock_ms: 6.0,
            unmap_ms: 7.0,
            ..ServerStats::default()
        };
        let mut encoded = Vec::new();
        Packet::ServerStats(stats).encode(&mut encoded);
        encoded.truncate(HEADER_LEN + NVENC_COUNTER_SERVER_STATS_LEN);
        let Packet::ServerStats(parsed) = Packet::try_from(encoded.as_slice()).unwrap() else {
            panic!("NVENC counter server stats changed packet type");
        };
        assert_eq!(parsed.fps, stats.fps);
        assert_eq!(parsed.nvenc_submissions, stats.nvenc_submissions);
        assert_eq!(parsed.nvenc_completions, stats.nvenc_completions);
        assert_eq!(parsed.submit_api_ms, 0.0);
        assert_eq!(parsed.submit_busy_wait_ms, 0.0);
        assert_eq!(parsed.submit_busy_retries, 0);
        assert_eq!(parsed.bitstream_lock_ms, 0.0);
        assert_eq!(parsed.bitstream_copy_ms, 0.0);
        assert_eq!(parsed.bitstream_unlock_ms, 0.0);
        assert_eq!(parsed.unmap_ms, 0.0);
        assert_eq!(parsed.gpu_priority_class, 0);
        assert_eq!(parsed.nvenc_buffer_count, 0);
        assert_eq!(parsed.video_send_failures, 0);
    }

    #[test]
    fn rejects_non_finite_server_stats() {
        let encoded = round_trip(Packet::ServerStats(ServerStats {
            fps: f32::NAN,
            ..ServerStats::default()
        }));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Err(PacketParseError::Invalid)
        );
    }

    #[test]
    fn rejects_non_finite_nvenc_timing_breakdown() {
        let encoded = round_trip(Packet::ServerStats(ServerStats {
            submit_busy_wait_ms: f32::INFINITY,
            ..ServerStats::default()
        }));
        assert_eq!(
            Packet::try_from(encoded.as_slice()),
            Err(PacketParseError::Invalid)
        );
    }
}
