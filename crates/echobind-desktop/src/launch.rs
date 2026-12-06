//! Optional CLI launch flags and JSONL telemetry export.
//!
//! Normal interactive launches pass no arguments and behave identically to the
//! default GUI flow. CLI flags enable automated host/viewer startup and
//! structured per-second metrics capture for performance and soak testing.

use crate::session::VideoResolution;
use serde_json::Value;
use std::{
    fs::OpenOptions,
    io::{BufWriter, Write},
    net::SocketAddr,
    path::PathBuf,
    sync::mpsc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LaunchConfig {
    pub(crate) auto_host: bool,
    pub(crate) auto_connect: Option<SocketAddr>,
    pub(crate) bind_ip: Option<String>,
    pub(crate) port: Option<u16>,
    pub(crate) fps: Option<u32>,
    pub(crate) bitrate_mbps: Option<u32>,
    pub(crate) resolution: Option<VideoResolution>,
    pub(crate) jumbo_datagrams: bool,
    pub(crate) fullscreen: bool,
    pub(crate) metrics_log: Option<PathBuf>,
    pub(crate) exit_after: Option<Duration>,
}

impl LaunchConfig {
    pub(crate) fn from_env_args() -> Result<Self, String> {
        Self::parse(std::env::args().skip(1))
    }

    pub(crate) fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut config = Self::default();
        let mut iter = args.into_iter().map(Into::into);
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--host" => config.auto_host = true,
                "--connect" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "--connect requires HOST:PORT".to_owned())?;
                    let addr: SocketAddr = value
                        .parse()
                        .map_err(|_| format!("Invalid --connect address: {value}"))?;
                    config.auto_connect = Some(addr);
                }
                "--bind" => {
                    config.bind_ip = Some(
                        iter.next()
                            .ok_or_else(|| "--bind requires an IP address".to_owned())?,
                    );
                }
                "--port" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "--port requires a port number".to_owned())?;
                    let port: u16 = value
                        .parse()
                        .ok()
                        .filter(|&p| p > 0)
                        .ok_or_else(|| format!("Invalid --port value: {value}"))?;
                    config.port = Some(port);
                }
                "--fps" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "--fps requires an integer".to_owned())?;
                    let fps: u32 = value
                        .parse()
                        .ok()
                        .filter(|&f| (1..=240).contains(&f))
                        .ok_or_else(|| format!("Invalid --fps value: {value}"))?;
                    config.fps = Some(fps);
                }
                "--bitrate" | "--bitrate-mbps" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| format!("{arg} requires an integer Mbps value"))?;
                    let mbps: u32 = value
                        .parse()
                        .ok()
                        .filter(|&b| (1..=500).contains(&b))
                        .ok_or_else(|| format!("Invalid {arg} value: {value}"))?;
                    config.bitrate_mbps = Some(mbps);
                }
                "--resolution" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "--resolution requires native|1080p|720p".to_owned())?;
                    config.resolution = Some(match value.to_ascii_lowercase().as_str() {
                        "native" => VideoResolution::Native,
                        "1080p" => VideoResolution::P1080,
                        "720p" => VideoResolution::P720,
                        _ => return Err(format!("Invalid --resolution value: {value}")),
                    });
                }
                "--jumbo" => config.jumbo_datagrams = true,
                "--fullscreen" => config.fullscreen = true,
                "--metrics-log" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "--metrics-log requires a file path".to_owned())?;
                    config.metrics_log = Some(PathBuf::from(value));
                }
                "--exit-after" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "--exit-after requires seconds".to_owned())?;
                    let secs: u64 = value
                        .parse()
                        .ok()
                        .filter(|&s| s > 0)
                        .ok_or_else(|| format!("Invalid --exit-after value: {value}"))?;
                    config.exit_after = Some(Duration::from_secs(secs));
                }
                // macOS LaunchServices passes -psn_... when launching .app bundles.
                other if other.starts_with("-psn_") => {}
                other => return Err(format!("Unknown argument: {other}")),
            }
        }
        if config.auto_host && config.auto_connect.is_some() {
            return Err("--host and --connect cannot be combined".to_owned());
        }
        Ok(config)
    }
}

/// Non-blocking JSONL telemetry writer; drops samples instead of stalling UI/media.
pub(crate) struct TelemetryWriter {
    sender: mpsc::SyncSender<Value>,
}

impl TelemetryWriter {
    pub(crate) fn open(path: &PathBuf) -> Result<Self, String> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| format!("Unable to open telemetry log {}: {error}", path.display()))?;
        let (sender, receiver) = mpsc::sync_channel::<Value>(256);
        thread::Builder::new()
            .name("echobind-telemetry".to_owned())
            .spawn(move || {
                let mut writer = BufWriter::new(file);
                while let Ok(sample) = receiver.recv() {
                    if serde_json::to_writer(&mut writer, &sample).is_err()
                        || writer.write_all(b"\n").is_err()
                        || writer.flush().is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|error| format!("Unable to spawn telemetry writer: {error}"))?;
        Ok(Self { sender })
    }

    pub(crate) fn record(&self, mut sample: Value) {
        if let Value::Object(map) = &mut sample {
            let ts_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            map.insert("ts_ms".to_owned(), Value::from(ts_ms));
        }
        let _ = self.sender.try_send(sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_and_connect_launch_flags() {
        let host = LaunchConfig::parse([
            "--host",
            "--fps",
            "100",
            "--bitrate",
            "130",
            "--resolution",
            "native",
            "--port",
            "3014",
            "--exit-after",
            "30",
        ])
        .unwrap();
        assert!(host.auto_host);
        assert_eq!(host.fps, Some(100));
        assert_eq!(host.bitrate_mbps, Some(130));
        assert_eq!(host.resolution, Some(VideoResolution::Native));
        assert_eq!(host.port, Some(3014));
        assert_eq!(host.exit_after, Some(Duration::from_secs(30)));

        let client = LaunchConfig::parse([
            "--connect",
            "192.168.2.35:3013",
            "--fullscreen",
            "--metrics-log",
            "/tmp/client.jsonl",
        ])
        .unwrap();
        assert_eq!(
            client.auto_connect,
            Some("192.168.2.35:3013".parse().unwrap())
        );
        assert!(client.fullscreen);
        assert_eq!(client.metrics_log, Some(PathBuf::from("/tmp/client.jsonl")));
    }

    #[test]
    fn rejects_host_and_connect_together() {
        assert!(LaunchConfig::parse(["--host", "--connect", "127.0.0.1:3013"]).is_err());
    }
}
