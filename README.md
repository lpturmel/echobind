# Echobind

Low-footprint real-time audio and video streaming.

The repository is a Cargo workspace:

- `echobind-core` contains shared configuration, the versioned wire protocol,
  and bounded video fragmentation/reassembly.
- `echobind-cli` contains the current audio CLI and platform integrations. Its
  binary is still named `echobind`.
- `echobind-desktop` is the native `wgpu` desktop application for manually
  approved H.264 screen sharing.

Video remains desktop-only; the CLI continues to provide its audio workflow.

## Desktop video MVP

Run the native desktop application:

```sh
cargo run --release -p echobind-desktop
```

On the sharing machine:

1. Select **Share**.
2. Choose the bind IP and UDP port, then select **Start sharing**.
3. Accept the viewer when its IP address appears. Turn on **Always allow this
   device** first to skip this step the next time it connects.

On the viewing machine:

1. Select **Watch**.
2. Enter the host's IP address and UDP port. Give it a name to save it.
3. Select **Connect** and wait for the host to accept.

Named hosts appear under **Saved sessions** for one-click connect; the pencil
edits or removes one. They are stored as JSON in `saved-sessions.json` under
`~/Library/Application Support/Echobind` on macOS, `%APPDATA%\Echobind` on
Windows, and `$XDG_CONFIG_HOME/echobind` (or `~/.config/echobind`) elsewhere.
While the list is on screen, each saved host is probed every two seconds and
shows **Online**, **In use** (another viewer is connected), or **Offline**.
Desktop hosts from earlier releases and the CLI server never answer the probe,
so they show as offline, though connecting to them still works.

Each desktop viewer has a random device ID, created on first launch and kept
in `viewer-id.json` in the same directory, which it sends with its connection
request. A host that always allows that ID accepts the viewer on its own, from
any IP address, and lists it under **Trusted viewers** in the Share panel with
its last IP and when it last connected; its × button forgets it, so it is
asked about again next time. Trusted IDs are stored in `trusted-viewers.json`. The ID travels
unencrypted, like the stream itself, so anyone who can capture traffic on your
network could copy it: it saves an approval click, it does not authenticate
the viewer. Viewers from earlier releases and the CLI send no ID, so they are
always asked about.

### Remote control

With **Let viewers control this computer** on (the default, under **Remote
control** in the Share panel), a viewer drives the host's keyboard and mouse.
Two pointer modes are available:

- **Absolute mode (default):** the viewer's own cursor drives the host pointer
  1:1 over the video, with no duplicate cursor drawn into the stream. When a
  game hides the host hardware cursor to draw its own in-game cursor, the
  viewer hides the redundant local cursor while hovering over the video without
  trapping it. Click the video to give the host the keyboard; click anywhere
  else in Echobind, or switch apps, to take it back. Fullscreen always forwards
  the keyboard while focused.
- **Game / Mouse Lock mode (`Ctrl+Alt+Shift+M` or the crosshair toolbar
  button):** locks and hides the local cursor and streams raw relative mouse
  deltas (`MOUSEEVENTF_MOVE` on Windows, delta-tagged `CGEvent` on macOS). Use
  this for games that use Raw Input, `ClipCursor`, edge-panning, or 3D camera
  lock (such as League of Legends and FPS titles) so the mouse cannot hit
  local screen edges or trigger `MOUSE_MOVE_ABSOLUTE` corner traps. Switching
  apps, disconnecting, or pressing `Ctrl+Alt+Shift+M` immediately releases the
  mouse and every held key or button.

While controlling the host, `Escape`, `F9`, `F10`, and `F11` always reach the
remote computer instead of being stolen by Echobind. Local viewer shortcuts use
non-conflicting chords:

- `Ctrl+Alt+Shift+M` — lock or release mouse for games (relative mode)
- `Ctrl+Alt+Shift+F` — toggle fullscreen
- `Ctrl+Alt+Shift+S` — hide or show stream statistics
- `Ctrl+Alt+Shift+Z` — toggle fit / fill framing

Keys travel as physical key positions, so the host's own keyboard layout
decides what they type. On a macOS viewer controlling a Windows host, Command
stays local (so `Cmd+Tab` and `Cmd+L` never open the Windows Start menu or lock
the PC), while `Cmd+C`, `Cmd+X`, and `Cmd+V` still sync clipboard text and
trigger Windows copy/cut/paste. Copy, cut, and paste use the host's shortcut:
pasting sends the viewer's clipboard text (up to 256 KiB) to the host first,
and copying brings the host's new clipboard text back to the viewer. The host's
clipboard is only sent after a copy or cut the viewer made.

Input uses a small acknowledged stream on the same UDP socket, so a lost
datagram can't leave a key or button stuck down, and the host releases
everything the viewer held when it disconnects. The host applies input on its
own thread, apart from capture, encoding, and sending. A macOS host needs
Echobind turned on under System Settings › Privacy & Security › Accessibility;
it asks the first time it shares with control on. Windows can't inject input
into elevated windows (such as administrator launchers, UAC prompts, or
elevated games) unless Echobind itself runs elevated; when Windows blocks
injected input, the Share panel warns you automatically.

The viewer letterboxes a host screen whose shape differs from its own, such as
an ultrawide host on a 16:9 viewer. Press `Ctrl+Alt+Shift+Z`, or use the fill
button in the toolbar, to fill the window instead and crop the overflow. A
filled picture pans to show the rest: in absolute control, push the pointer
against a cropped edge to scroll that way, and the host's pointer stays on what
is under yours; when watching or mouse-locked, the view follows the host's
pointer. Fill scales the stream up, so it is a little softer than fit.

If a viewer hears nothing from the host for 5 seconds, the stream pauses and
the viewer reconnects on its own. The host releases a silent viewer after 10
seconds but restores it from the same IP without a new approval for 30
seconds, so the viewer gives up after 30 seconds of reconnecting. Stopping on
either side sends a goodbye: a viewer ends its session at once when the host
stops sharing or quits, and a host frees its slot, or withdraws a pending
request, as soon as the viewer disconnects. A viewer whose host port is closed
(the host quit without a goodbye) ends its session as well. Any other socket
error, such as Windows reporting an operation still in progress after the
machine idles, no longer ends a session: both sides retry, and a viewer whose
socket keeps failing for a second opens a new one, which the host accepts as
the same viewer.

The desktop app streams the primary display at native, 720p, or 1080p
resolution and up to 120 FPS. Windows uses DXGI Desktop Duplication, a
rate-sized four-to-twelve-slot asynchronous NVENC pipeline, and GPU scaling.
Capture textures and video-processor views are allocated before pacing and
stall detection begin. Acquired desktop surfaces are copied into the
application-owned BGRA ring and converted to NV12 with the D3D11 video
processor. Automatic video enhancements are disabled for desktop frames.
NVENC resource mapping supplies the documented D3D11 completion
synchronization, avoiding redundant GPU query waits and per-frame context
flushes. NVENC submission stays on a non-blocking producer thread while a
dedicated output thread waits for events and copies completed bitstreams in
submission order.

Only two frames may remain in the copy/convert/submit stages, while the deeper
ring retains frames already accepted by NVENC. Prepared and converted frames
older than 50 ms (two frame intervals below 40 FPS) are discarded, queued
desktop samples are coalesced before conversion, and conversion is limited to
one frame of work-ahead. A loaded GPU can hold the frame being mapped for
longer than two 120 FPS intervals, so a frame-relative limit would discard the
next frame on every cycle. GPU overload therefore cannot flood the graphics queue with stale
full-screen copies or scaler work. A transient `NV_ENC_ERR_ENCODER_BUSY`
response is retried only within the frame's latency budget instead of tearing
down the stream; a genuinely stalled session is rebuilt with a bounded retry
count. Capture waits for an active viewer before creating its duplication
session and recreates it after reconnect, so a static desktop always supplies a
bootstrap surface. Every acquired desktop update carries a session-local
generation through post-NVENC completion; if the final update is discarded
before the desktop becomes static, the host refreshes the current surface with
non-fatal bounded backoff. A pending decoder keyframe request or failed video
send uses the same refresh path when an unchanged desktop has no new bitmap to
encode. Cursor-only acquisition can provide the initial desktop surface, while
pointer traffic itself is coalesced off the highest-priority capture thread.
Device-removal status from D3D11 or NVENC triggers a fresh device/session retry.
The Windows host requests realtime GPU scheduling priority and falls back to
high when it isn't elevated. With hardware-accelerated GPU scheduling and an
uncapped game saturating the GPU, high priority left every NVENC frame waiting
about 190 ms and capped the stream near 10 FPS; realtime kept 120 FPS with a
4 ms encode. Set `ECHOBIND_GPU_REALTIME=0` to stay at high priority.
macOS uses ScreenCaptureKit and a four-frame
asynchronous VideoToolbox pipeline for hardware encode.
`VTCompressionSessionCompleteFrames` is used only for final drain rather than
serializing every frame. The client uses VideoToolbox NV12 decode and
IOSurface-to-Metal presentation without a CPU pixel copy. OpenH264 is retained
as a reported fallback.

The low-latency path has no B-frame reordering, uses one H.264 slice per picture
and a one-frame NVENC VBV (recovery IDRs may use twice the P-frame budget so
they do not blur the picture), generates IDRs only for startup or recovery, requests
UI repaints directly from the decoder callback, and bounds every host and
decode queue. On Windows at most one forced recovery IDR is in flight: a
viewer keyframe request, send failure, or discarded P-frame raised before that
IDR reaches the sender is resolved by it instead of forcing another. The UI reports
capture, encode, send, reassembly, decode,
presentation, RTT, jitter, drop, loss, and host send-failure measurements.
Encoded datagrams are paced in byte-bounded batches on both hardware backends
to avoid burst loss at high frame rates. The viewer receives
the host's pipeline snapshot once per second and keeps both host and client
health visible while the remote video is fullscreen. If those snapshots stop
for three seconds, the viewer marks the retained server values as stale so an
exited or stalled host video pipeline cannot continue to look healthy. On
Windows it also reports
the DXGI update rate, accumulated desktop frames, timeouts, pacing,
preprocessing and encoder-slot skips, plus copy, conversion, mapping,
submission, completion, and bitstream timing. Opus system
audio is streamed independently and the viewer can select the default or a
named output device.

Standard mode uses 1400-byte UDP datagrams to avoid IP fragmentation. The host
can explicitly enable **Jumbo MTU 9000**; it uses 8192-byte UDP datagrams only
when the desktop client advertises support. Enable it only when every LAN hop,
including both network adapters and switches, is configured for a 9000-byte
MTU. The bitrate control describes encoded video before recovery and network
overhead; use 80 Mbps or less on a physical 100-Mbps path. A 100-Mbps encoded
stream requires roughly 108–110 Mbps on the wire at 90–120 FPS.

# Build

```
cargo build --release
```

Add `./target/release/echobind` to your `PATH` variable.


## Server

```
echobind record --port 3013
```


## Client

```
echobind connect --ip X.X.X.X --dest-port 3013 --src-port 3013
```

## Default ports

UDP: 3013

Echobind uses UDP for setup, heartbeat, media, and clipboard synchronization.
The client sends a UDP hello to receive the session config, then sends periodic
UDP pings; either side treats 3 seconds without a UDP response as a disconnect.
The desktop app's timeouts and reconnects are described above.

Protocol v2 uses 1400-byte media datagrams by default and negotiates optional
8192-byte video datagrams. Audio frames carry sequence numbers and presentation
timestamps. Encoded video frames are split into independently identified
fragments and reassembled with bounded memory and expiration deadlines.
