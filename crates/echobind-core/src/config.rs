use serde::{Deserialize, Serialize};

/// The host's operating system, advertised so cross-platform viewers can
/// avoid OS-specific shortcut traps (such as macOS Command triggering Windows
/// Win-key shortcuts).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOs {
    Windows,
    MacOs,
    Linux,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<VideoConfig>,
    /// The host accepts keyboard, mouse, and clipboard input from this
    /// viewer. Hosts that predate remote control never set it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote_control: bool,
    /// The host supports relative pointer deltas (`RemoteEvent::PointerDelta`)
    /// for pointer-locked game control.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relative_pointer: bool,
    /// The host's operating system, when advertised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_os: Option<HostOs>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfig {
    pub sample_format: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub buffer_size: BufferSize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BufferSize {
    pub min: u32,
    pub max: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub frame_rate: FrameRate,
    pub bitrate_bps: u32,
    #[serde(default = "default_video_datagram_size")]
    pub datagram_size: u16,
}

fn default_video_datagram_size() -> u16 {
    crate::protocol::STANDARD_DATAGRAM_SIZE as u16
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    H264,
    H265,
    Av1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameRate {
    pub numerator: u32,
    pub denominator: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_only_session_round_trips() {
        let config = SessionConfig {
            audio: Some(AudioConfig {
                sample_format: "f32".to_owned(),
                sample_rate: 48_000,
                channels: 2,
                buffer_size: BufferSize {
                    min: 128,
                    max: 1024,
                },
            }),
            video: None,
            remote_control: false,
            relative_pointer: false,
            host_os: None,
        };

        let json = serde_json::to_vec(&config).unwrap();
        assert_eq!(
            serde_json::from_slice::<SessionConfig>(&json).unwrap(),
            config
        );
    }

    #[test]
    fn video_only_session_round_trips() {
        let config = SessionConfig {
            audio: None,
            video: Some(VideoConfig {
                codec: VideoCodec::H264,
                width: 1280,
                height: 720,
                frame_rate: FrameRate {
                    numerator: 60,
                    denominator: 1,
                },
                bitrate_bps: 6_000_000,
                datagram_size: default_video_datagram_size(),
            }),
            remote_control: true,
            relative_pointer: true,
            host_os: Some(HostOs::Windows),
        };

        let json = serde_json::to_vec(&config).unwrap();
        assert_eq!(
            serde_json::from_slice::<SessionConfig>(&json).unwrap(),
            config
        );
    }

    #[test]
    fn legacy_video_config_defaults_to_standard_mtu() {
        let json = br#"{
            "video": {
                "codec": "h264",
                "width": 1280,
                "height": 720,
                "frame_rate": {"numerator": 60, "denominator": 1},
                "bitrate_bps": 6000000
            }
        }"#;
        let config: SessionConfig = serde_json::from_slice(json).unwrap();
        assert!(!config.remote_control);
        assert!(!config.relative_pointer);
        assert_eq!(config.host_os, None);
        assert_eq!(
            config.video.unwrap().datagram_size,
            crate::protocol::STANDARD_DATAGRAM_SIZE as u16
        );
    }
}
