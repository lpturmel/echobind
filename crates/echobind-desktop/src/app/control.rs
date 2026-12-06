//! Forwards the viewer's keyboard, mouse, and clipboard to a host that
//! allows remote control.
//!
//! Two pointer modes are supported:
//! - **Absolute (default):** the viewer's own cursor drives the host pointer
//!   1:1 over the video. Moving over a game that hides the host hardware
//!   cursor (such as a custom software cursor) hides the redundant local
//!   cursor only while inside the video, without trapping it.
//! - **Mouse lock (relative / game mode):** toggled with `Ctrl+Alt+Shift+M`
//!   or the toolbar button. Locks and hides the local cursor and streams raw
//!   relative mouse deltas (`PointerDelta`) so games using Raw Input,
//!   `ClipCursor`, or camera lock behave like a local USB mouse.
//!
//! Escape, F9, F10, and F11 are never stolen while controlling the host;
//! local viewer actions always use `Ctrl+Alt+Shift+<key>`.

use super::{EchobindApp, Mode};
use crate::session::ControlInput;
use echobind_core::{
    input::{MouseButton, RemoteEvent, Shortcut},
    HostOs,
};
use eframe::egui::{
    self, viewport::CursorGrab, Event, Key, Modifiers, MouseWheelUnit, PointerButton, Pos2, Rect,
    Vec2, ViewportCommand,
};
use std::time::{Duration, Instant};

/// egui's default scroll distance for one wheel notch, in points.
const POINTS_PER_NOTCH: f32 = 40.0;
const UNITS_PER_NOTCH: f32 = 120.0;
/// How long the fullscreen release hint stays visible after locking the mouse
/// when the stats HUD is hidden.
const LOCK_HINT_DURATION: Duration = Duration::from_secs(4);

const HID_C: u16 = 0x06;
const HID_X: u16 = 0x1b;
const HID_DELETE: u16 = 0x4c;

/// Local viewer toggles triggered by non-conflicting shortcuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ViewerToggle {
    PointerLock,
    Fullscreen,
    Stats,
    Fill,
}

/// Where a frame drew the remote video, and the controls drawn over it.
pub(super) struct Stage {
    /// The whole picture, which reaches past `view` when it is cropped.
    pub(super) video: Rect,
    /// The part of the picture on screen.
    pub(super) view: Rect,
    pub(super) blockers: Vec<Rect>,
}

impl Stage {
    pub(super) fn new(video: Rect, view: Rect) -> Self {
        Self {
            video,
            view,
            blockers: Vec::new(),
        }
    }
}

#[derive(Default)]
pub(super) struct RemoteControl {
    /// Set while painting; read by the next frame to route its input.
    pub(super) stage: Option<Stage>,
    /// The host has the keyboard.
    pub(super) keyboard: bool,
    /// Relative mouse / pointer-lock mode is active for games.
    pub(super) pointer_locked: bool,
    /// Shows a brief unlock hint in fullscreen when stats are hidden.
    pub(super) lock_hint_until: Option<Instant>,
    /// Whether the previous pointer position was inside the video view, used
    /// to send one final clamped edge move on fast exits in windowed mode.
    was_over_stage: bool,
    /// Sub-pixel remainder accumulated from relative `Event::MouseMoved` deltas.
    delta_remainder: Vec2,
    /// The last frame's video view rect, kept across `stage.take()` so
    /// keyboard-triggered pointer lock can center an outside cursor.
    last_view: Option<Rect>,
    /// The last frame's blockers, for panning and cursor visibility checks.
    blockers: Vec<Rect>,
    buttons: Vec<MouseButton>,
    keys: Vec<u16>,
    scroll: Vec2,
}

impl RemoteControl {
    fn holds_anything(&self) -> bool {
        !self.buttons.is_empty() || !self.keys.is_empty()
    }

    /// A mouse button is down on the host, as in a drag.
    pub(super) fn dragging(&self) -> bool {
        !self.buttons.is_empty()
    }

    pub(super) fn blocked(&self, pos: Pos2) -> bool {
        self.blockers.iter().any(|blocker| blocker.contains(pos))
    }

    /// Registers a control drawn over the video, which keeps its clicks.
    pub(super) fn block(&mut self, rect: Rect) {
        if let Some(stage) = &mut self.stage {
            stage.blockers.push(rect);
        }
    }

    pub(super) fn show_lock_hint(&self) -> bool {
        self.pointer_locked
            && self
                .lock_hint_until
                .is_some_and(|until| Instant::now() < until)
    }
}

impl EchobindApp {
    /// Whether the viewer's input reaches the host right now.
    pub(super) fn controlling(&self) -> bool {
        self.mode == Mode::Connect
            && !self.reconnecting
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.remote_control())
    }

    /// Whether the connected host accepts relative pointer deltas.
    pub(super) fn relative_pointer_supported(&self) -> bool {
        self.controlling()
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.relative_pointer())
    }

    fn host_os(&self) -> Option<HostOs> {
        self.session.as_ref().and_then(|session| session.host_os())
    }

    /// Locks or unlocks the local pointer for relative game mouse mode.
    pub(super) fn set_pointer_locked(&mut self, context: &egui::Context, locked: bool) {
        if locked {
            if !self.relative_pointer_supported() || !self.has_video() {
                return;
            }
            if !context.input(|input| input.focused) {
                return;
            }
            // egui-winit only delivers DeviceEvent::MouseMotion when it knows
            // the cursor is inside the window. If the user locked via keyboard
            // while hovering outside, place the cursor at the stage center
            // before locking so relative motion always flows.
            let view = self
                .control
                .stage
                .as_ref()
                .map(|stage| stage.view)
                .or(self.control.last_view);
            if let Some(view) = view.filter(|view| view.is_positive()) {
                let hover = context.input(|input| input.pointer.hover_pos());
                if hover.is_none_or(|pos| !view.contains(pos)) {
                    context.send_viewport_cmd(ViewportCommand::CursorPosition(view.center()));
                }
            }
            self.control.pointer_locked = true;
            self.control.keyboard = true;
            self.control.delta_remainder = Vec2::ZERO;
            self.control.was_over_stage = false;
            self.control.lock_hint_until = Some(Instant::now() + LOCK_HINT_DURATION);
        } else if self.control.pointer_locked {
            self.control.pointer_locked = false;
            self.control.delta_remainder = Vec2::ZERO;
            self.control.lock_hint_until = None;
            if self.control.holds_anything() {
                self.control.keys.clear();
                self.control.buttons.clear();
                if let Some(session) = &self.session {
                    session.send_input(vec![ControlInput::Event(RemoteEvent::ReleaseAll)]);
                }
            }
        }
        self.sync_cursor_mode(context);
    }

    /// Ensures the OS cursor grab and visibility always match the current
    /// control state, so disconnect, focus loss, or exit can never leave the
    /// user's mouse trapped or invisible.
    pub(super) fn sync_cursor_mode(&mut self, context: &egui::Context) {
        let focused = context.input(|input| input.focused);
        let active = self.controlling() && focused && self.has_video();
        if !active && self.control.pointer_locked {
            self.control.pointer_locked = false;
            self.control.delta_remainder = Vec2::ZERO;
            self.control.lock_hint_until = None;
        }

        let desired_grab = if active && self.control.pointer_locked {
            CursorGrab::Locked
        } else {
            CursorGrab::None
        };

        let host_cursor_hidden = self.remote_cursor.is_some_and(|cursor| !cursor.visible);
        let pointer_over_video = self.control.stage.as_ref().is_some_and(|stage| {
            context
                .input(|input| input.pointer.hover_pos())
                .is_some_and(|pos| {
                    let in_video = if self.fullscreen {
                        !stage.blockers.iter().any(|blocker| blocker.contains(pos))
                    } else {
                        stage.view.contains(pos)
                            && !stage.blockers.iter().any(|blocker| blocker.contains(pos))
                    };
                    in_video
                        && context
                            .layer_id_at(pos)
                            .is_none_or(|layer| layer.order == egui::Order::Background)
                })
        });

        // Hide the local cursor when pointer-locked, or when the host game
        // hides its hardware cursor (e.g. drawing its own in-game cursor)
        // while the pointer is strictly inside the video area.
        let desired_visible = if !active {
            true
        } else if self.control.pointer_locked {
            false
        } else {
            !(host_cursor_hidden && pointer_over_video)
        };

        if desired_grab != self.applied_cursor_grab {
            context.send_viewport_cmd(ViewportCommand::CursorGrab(desired_grab));
            self.applied_cursor_grab = desired_grab;
        }
        if desired_visible != self.applied_cursor_visible {
            context.send_viewport_cmd(ViewportCommand::CursorVisible(desired_visible));
            self.applied_cursor_visible = desired_visible;
        }
    }

    /// Releases any OS cursor grab and restores cursor visibility immediately
    /// (used on shutdown and disconnect).
    pub(super) fn reset_cursor_mode(&mut self, context: &egui::Context) {
        self.control.pointer_locked = false;
        self.control.delta_remainder = Vec2::ZERO;
        self.control.lock_hint_until = None;
        if self.applied_cursor_grab != CursorGrab::None {
            context.send_viewport_cmd(ViewportCommand::CursorGrab(CursorGrab::None));
            self.applied_cursor_grab = CursorGrab::None;
        }
        if !self.applied_cursor_visible {
            context.send_viewport_cmd(ViewportCommand::CursorVisible(true));
            self.applied_cursor_visible = true;
        }
    }

    /// Runs before any widget, handling local viewer shortcuts and forwarding
    /// remote-control input to the host without stealing game keys.
    pub(super) fn forward_input(&mut self, context: &egui::Context) -> Vec<ViewerToggle> {
        let mut actions = Vec::new();
        let stage = self.control.stage.take();
        let (events, mut pointer, focused, global_modifiers) = context.input(|input| {
            (
                input.events.clone(),
                input.pointer.latest_pos(),
                input.focused,
                input.modifiers,
            )
        });
        let live_video = self.mode == Mode::Connect && self.has_video();

        let Some(stage) = stage.filter(|_| self.controlling()) else {
            self.release_control(context);
            // When not controlling a host (watch-only or idle), allow viewer
            // chords and bare convenience keys if no text widget has focus.
            if live_video && focused {
                let wants_kb = context.egui_wants_keyboard_input();
                for event in &events {
                    if let Event::Key {
                        key,
                        physical_key,
                        pressed: true,
                        modifiers,
                        ..
                    } = event
                    {
                        let phys = physical_key.unwrap_or(*key);
                        if let Some(action) = viewer_chord_action(phys, *modifiers) {
                            actions.push(action);
                        } else if !wants_kb {
                            if let Some(action) =
                                idle_shortcut_action(*key, *modifiers, self.fullscreen)
                            {
                                actions.push(action);
                            }
                        }
                    }
                }
            }
            return actions;
        };

        let fullscreen = self.fullscreen;
        if !focused {
            self.release_on_unfocus(context);
            return actions;
        }
        if fullscreen {
            self.control.keyboard = true;
        }
        self.control.last_view = Some(stage.view);
        self.control.blockers.clone_from(&stage.blockers);

        let is_blocked = |pos: Pos2| {
            stage.blockers.iter().any(|blocker| blocker.contains(pos))
                // Menus and popups float above the video.
                || !context
                    .layer_id_at(pos)
                    .is_none_or(|layer| layer.order == egui::Order::Background)
        };
        let over_stage = |pos: Pos2| {
            // In fullscreen, letterbox bars still clamp onto the video edge so
            // edge-scrolling in games hits 0 / u16::MAX reliably.
            (fullscreen || stage.view.contains(pos)) && !is_blocked(pos)
        };

        let mac_to_windows = cfg!(target_os = "macos") && self.host_os() == Some(HostOs::Windows);
        let wants_kb = context.egui_wants_keyboard_input();
        let mut inputs = Vec::new();
        let mut consumed_keys = Vec::<Key>::new();
        let mut unfocused = false;

        for event in &events {
            match event {
                Event::MouseMoved(delta) if self.control.pointer_locked => {
                    self.control.delta_remainder += *delta;
                    let whole = Vec2::new(
                        self.control.delta_remainder.x.trunc(),
                        self.control.delta_remainder.y.trunc(),
                    );
                    self.control.delta_remainder -= whole;
                    if whole != Vec2::ZERO {
                        let clamp = |v: f32| v.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
                        push_delta(&mut inputs, clamp(whole.x), clamp(whole.y));
                    }
                }
                Event::PointerMoved(pos) if !self.control.pointer_locked => {
                    pointer = Some(*pos);
                    let inside = over_stage(*pos);
                    // A drag that leaves the video keeps following the mouse.
                    if inside || !self.control.buttons.is_empty() {
                        push_move(&mut inputs, stage.video, *pos);
                        self.control.was_over_stage = inside;
                    } else if self.control.was_over_stage && !is_blocked(*pos) {
                        // One final clamped edge move on fast exit so edge-
                        // panning reaches the exact screen border.
                        push_move(&mut inputs, stage.video, *pos);
                        self.control.was_over_stage = false;
                    } else {
                        self.control.was_over_stage = false;
                    }
                }
                Event::PointerGone => {
                    self.control.was_over_stage = false;
                    if self.control.pointer_locked {
                        // The OS released pointer grab unexpectedly; unlock
                        // cleanly so the user never ends up with a hidden cursor.
                        self.control.pointer_locked = false;
                        self.control.delta_remainder = Vec2::ZERO;
                        self.control.lock_hint_until = None;
                        self.release_held_inputs(&mut inputs);
                    }
                }
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    let Some(button) = mouse_button(*button) else {
                        continue;
                    };
                    if self.control.pointer_locked {
                        if *pressed {
                            if !self.control.buttons.contains(&button) {
                                self.control.buttons.push(button);
                            }
                            inputs.push(ControlInput::Event(RemoteEvent::Button {
                                button,
                                pressed: true,
                            }));
                        } else if let Some(index) =
                            self.control.buttons.iter().position(|held| *held == button)
                        {
                            self.control.buttons.remove(index);
                            inputs.push(ControlInput::Event(RemoteEvent::Button {
                                button,
                                pressed: false,
                            }));
                        }
                    } else if *pressed {
                        if over_stage(*pos) {
                            self.control.keyboard = true;
                            push_move(&mut inputs, stage.video, *pos);
                            if !self.control.buttons.contains(&button) {
                                self.control.buttons.push(button);
                            }
                            inputs.push(ControlInput::Event(RemoteEvent::Button {
                                button,
                                pressed: true,
                            }));
                        } else if !fullscreen {
                            self.release_keyboard(&mut inputs);
                        }
                    } else if let Some(index) =
                        self.control.buttons.iter().position(|held| *held == button)
                    {
                        self.control.buttons.remove(index);
                        push_move(&mut inputs, stage.video, *pos);
                        inputs.push(ControlInput::Event(RemoteEvent::Button {
                            button,
                            pressed: false,
                        }));
                    }
                }
                Event::MouseWheel { unit, delta, .. }
                    if self.control.pointer_locked || pointer.is_some_and(over_stage) =>
                {
                    let notches = match unit {
                        MouseWheelUnit::Point => *delta / POINTS_PER_NOTCH,
                        MouseWheelUnit::Line => *delta,
                        MouseWheelUnit::Page => *delta * 10.0,
                    };
                    self.control.scroll += notches * UNITS_PER_NOTCH;
                    let whole =
                        Vec2::new(self.control.scroll.x.trunc(), self.control.scroll.y.trunc());
                    self.control.scroll -= whole;
                    if whole != Vec2::ZERO {
                        let units =
                            |value: f32| value.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
                        inputs.push(ControlInput::Event(RemoteEvent::Scroll {
                            x: units(whole.x),
                            y: units(whole.y),
                        }));
                    }
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    repeat,
                    modifiers,
                } => {
                    let phys = physical_key.unwrap_or(*key);
                    // Dedicated Ctrl+Alt+Shift chords always stay local and
                    // release any held modifiers on the host so they never stick.
                    if let Some(action) = viewer_chord_action(phys, *modifiers) {
                        if *pressed && !*repeat {
                            actions.push(action);
                            self.release_keyboard_keys(&mut inputs);
                        }
                        consumed_keys.push(*key);
                        continue;
                    }
                    if !self.control.keyboard {
                        if *pressed && !*repeat && !wants_kb {
                            if let Some(action) =
                                idle_shortcut_action(*key, *modifiers, fullscreen)
                            {
                                actions.push(action);
                                consumed_keys.push(*key);
                            }
                        }
                        continue;
                    }
                    // On a macOS viewer controlling a Windows host, Command
                    // belongs to macOS (Cmd+Tab, Cmd+Space, Cmd+Q) and must
                    // never leak as the Windows key (which pops Start Menu or
                    // locks the PC on Cmd+L). Clipboard Cmd+C/X/V still work
                    // through egui's Event::Copy/Cut/Paste below.
                    if mac_to_windows
                        && (matches!(phys, Key::SuperLeft | Key::SuperRight) || modifiers.mac_cmd)
                    {
                        continue;
                    }
                    // The physical key, so the host's layout decides what it types.
                    let Some(code) = hid_usage(phys) else {
                        continue;
                    };
                    if *pressed {
                        if *repeat && is_modifier_hid(code) {
                            continue;
                        }
                        if !self.control.keys.contains(&code) {
                            self.control.keys.push(code);
                        }
                        inputs.push(ControlInput::Event(RemoteEvent::Key {
                            code,
                            pressed: true,
                        }));
                    } else if let Some(index) =
                        self.control.keys.iter().position(|held| *held == code)
                    {
                        self.control.keys.remove(index);
                        inputs.push(ControlInput::Event(RemoteEvent::Key {
                            code,
                            pressed: false,
                        }));
                    }
                }
                // egui turns the clipboard shortcuts into these instead of
                // key presses, so the host performs its own. When Shift or Alt
                // is also held (e.g. Ctrl+Shift+C in a terminal, or Shift+Delete
                // on Windows), preserve the raw key instead of stripping Shift.
                Event::Copy if self.control.keyboard => {
                    if global_modifiers.shift || global_modifiers.alt {
                        inputs.push(ControlInput::Event(RemoteEvent::Key {
                            code: HID_C,
                            pressed: true,
                        }));
                        inputs.push(ControlInput::Event(RemoteEvent::Key {
                            code: HID_C,
                            pressed: false,
                        }));
                    } else {
                        inputs.push(ControlInput::Event(RemoteEvent::Shortcut(Shortcut::Copy)));
                    }
                }
                Event::Cut if self.control.keyboard => {
                    if global_modifiers.shift || global_modifiers.alt {
                        let code = if global_modifiers.ctrl || global_modifiers.mac_cmd {
                            HID_X
                        } else {
                            // Windows egui-winit maps Shift+Delete to Event::Cut.
                            HID_DELETE
                        };
                        inputs.push(ControlInput::Event(RemoteEvent::Key {
                            code,
                            pressed: true,
                        }));
                        inputs.push(ControlInput::Event(RemoteEvent::Key {
                            code,
                            pressed: false,
                        }));
                    } else {
                        inputs.push(ControlInput::Event(RemoteEvent::Shortcut(Shortcut::Cut)));
                    }
                }
                Event::Paste(text) if self.control.keyboard => {
                    inputs.push(ControlInput::Paste(text.clone()));
                }
                Event::WindowFocused(false) => {
                    unfocused = true;
                    self.control.pointer_locked = false;
                    self.control.keyboard = false;
                    self.control.delta_remainder = Vec2::ZERO;
                    self.control.was_over_stage = false;
                    self.control.lock_hint_until = None;
                    self.release_held_inputs(&mut inputs);
                }
                _ => {}
            }
        }

        if self.control.keyboard || !consumed_keys.is_empty() {
            let keep_local_text = !self.control.keyboard;
            // Keep the host's keystrokes and viewer chords away from this app's widgets.
            context.input_mut(|input| {
                input.events.retain(|event| match event {
                    Event::Key { key, .. } => {
                        if consumed_keys.contains(key) {
                            false
                        } else {
                            keep_local_text
                        }
                    }
                    Event::Text(_) | Event::Copy | Event::Cut | Event::Paste(_) => keep_local_text,
                    _ => true,
                });
            });
            if self.control.keyboard {
                if let Some(focused) = context.memory(|memory| memory.focused()) {
                    context.memory_mut(|memory| memory.surrender_focus(focused));
                }
            }
        }
        if !inputs.is_empty() {
            if let Some(session) = &self.session {
                session.send_input(inputs);
            }
        }
        if unfocused {
            self.reset_cursor_mode(context);
        }
        actions
    }

    fn release_held_inputs(&mut self, inputs: &mut Vec<ControlInput>) {
        if self.control.holds_anything() {
            self.control.keys.clear();
            self.control.buttons.clear();
            inputs.push(ControlInput::Event(RemoteEvent::ReleaseAll));
        }
    }

    fn release_keyboard_keys(&mut self, inputs: &mut Vec<ControlInput>) {
        for code in self.control.keys.drain(..) {
            inputs.push(ControlInput::Event(RemoteEvent::Key {
                code,
                pressed: false,
            }));
        }
    }

    /// Gives the keyboard back to this app, releasing the keys the host holds.
    fn release_keyboard(&mut self, inputs: &mut Vec<ControlInput>) {
        self.control.keyboard = false;
        self.release_keyboard_keys(inputs);
    }

    fn release_on_unfocus(&mut self, context: &egui::Context) {
        let had_state = self.control.keyboard
            || self.control.pointer_locked
            || self.control.holds_anything();
        self.control.keyboard = false;
        self.control.pointer_locked = false;
        self.control.delta_remainder = Vec2::ZERO;
        self.control.was_over_stage = false;
        self.control.lock_hint_until = None;
        if had_state {
            self.control.keys.clear();
            self.control.buttons.clear();
            if let Some(session) = &self.session {
                session.send_input(vec![ControlInput::Event(RemoteEvent::ReleaseAll)]);
            }
        }
        self.reset_cursor_mode(context);
    }

    /// Moves the host's pointer to what is under the viewer's again, after
    /// the picture panned beneath it. Never sends absolute moves while
    /// pointer-locked.
    pub(super) fn repoint(&self, video: Rect, pos: Pos2) {
        if self.control.pointer_locked {
            return;
        }
        let mut inputs = Vec::new();
        push_move(&mut inputs, video, pos);
        if let Some(session) = &self.session {
            session.send_input(inputs);
        }
    }

    /// Ends forwarding, as when the video goes away or the host disconnects.
    pub(super) fn release_control(&mut self, context: &egui::Context) {
        if self.control.holds_anything() {
            if let Some(session) = &self.session {
                session.send_input(vec![ControlInput::Event(RemoteEvent::ReleaseAll)]);
            }
        }
        self.control = RemoteControl::default();
        self.reset_cursor_mode(context);
    }
}

/// Non-conflicting viewer chords (`Ctrl+Alt+Shift+<key>`) that work in every
/// mode — including fullscreen and pointer-locked games — without ever
/// stealing `Escape`, `F9`, `F10`, or `F11` from the host.
fn viewer_chord_action(key: Key, modifiers: Modifiers) -> Option<ViewerToggle> {
    if !(modifiers.ctrl && modifiers.alt && modifiers.shift && !modifiers.mac_cmd) {
        return None;
    }
    match key {
        Key::M => Some(ViewerToggle::PointerLock),
        Key::F => Some(ViewerToggle::Fullscreen),
        Key::S => Some(ViewerToggle::Stats),
        Key::Z => Some(ViewerToggle::Fill),
        _ => None,
    }
}

/// Convenience bare keys used only when keyboard forwarding is NOT active
/// (watch-only sessions or unfocused windowed stage).
fn idle_shortcut_action(key: Key, modifiers: Modifiers, fullscreen: bool) -> Option<ViewerToggle> {
    if !modifiers.is_none() {
        return None;
    }
    match key {
        Key::F11 => Some(ViewerToggle::Fullscreen),
        Key::Escape if fullscreen => Some(ViewerToggle::Fullscreen),
        Key::F10 => Some(ViewerToggle::Stats),
        Key::F9 => Some(ViewerToggle::Fill),
        _ => None,
    }
}

fn is_modifier_hid(code: u16) -> bool {
    (0xe0..=0xe7).contains(&code)
}

fn push_move(inputs: &mut Vec<ControlInput>, video: Rect, pos: Pos2) {
    let scale = f32::from(u16::MAX);
    let normalized = |value: f32, start: f32, length: f32| {
        (((value - start) / length.max(1.0)).clamp(0.0, 1.0) * scale).round() as u16
    };
    let event = RemoteEvent::PointerMove {
        x: normalized(pos.x, video.left(), video.width()),
        y: normalized(pos.y, video.top(), video.height()),
    };
    // Only the latest position since the last button or key matters.
    if let Some(ControlInput::Event(last @ RemoteEvent::PointerMove { .. })) = inputs.last_mut() {
        *last = event;
    } else {
        inputs.push(ControlInput::Event(event));
    }
}

fn push_delta(inputs: &mut Vec<ControlInput>, dx: i16, dy: i16) {
    if dx == 0 && dy == 0 {
        return;
    }
    if let Some(ControlInput::Event(RemoteEvent::PointerDelta {
        dx: last_dx,
        dy: last_dy,
    })) = inputs.last_mut()
    {
        *last_dx = last_dx.saturating_add(dx);
        *last_dy = last_dy.saturating_add(dy);
    } else {
        inputs.push(ControlInput::Event(RemoteEvent::PointerDelta { dx, dy }));
    }
}

fn mouse_button(button: PointerButton) -> Option<MouseButton> {
    Some(match button {
        PointerButton::Primary => MouseButton::Left,
        PointerButton::Secondary => MouseButton::Right,
        PointerButton::Middle => MouseButton::Middle,
        PointerButton::Extra1 => MouseButton::Back,
        PointerButton::Extra2 => MouseButton::Forward,
    })
}

/// The USB HID keyboard usage for an egui key.
fn hid_usage(key: Key) -> Option<u16> {
    Some(match key {
        Key::A => 0x04,
        Key::B => 0x05,
        Key::C => 0x06,
        Key::D => 0x07,
        Key::E => 0x08,
        Key::F => 0x09,
        Key::G => 0x0a,
        Key::H => 0x0b,
        Key::I => 0x0c,
        Key::J => 0x0d,
        Key::K => 0x0e,
        Key::L => 0x0f,
        Key::M => 0x10,
        Key::N => 0x11,
        Key::O => 0x12,
        Key::P => 0x13,
        Key::Q => 0x14,
        Key::R => 0x15,
        Key::S => 0x16,
        Key::T => 0x17,
        Key::U => 0x18,
        Key::V => 0x19,
        Key::W => 0x1a,
        Key::X => 0x1b,
        Key::Y => 0x1c,
        Key::Z => 0x1d,
        Key::Num1 | Key::Exclamationmark => 0x1e,
        Key::Num2 => 0x1f,
        Key::Num3 => 0x20,
        Key::Num4 => 0x21,
        Key::Num5 => 0x22,
        Key::Num6 => 0x23,
        Key::Num7 => 0x24,
        Key::Num8 => 0x25,
        Key::Num9 => 0x26,
        Key::Num0 => 0x27,
        Key::Enter => 0x28,
        Key::Escape => 0x29,
        Key::Backspace => 0x2a,
        Key::Tab => 0x2b,
        Key::Space => 0x2c,
        Key::Minus => 0x2d,
        Key::Equals => 0x2e,
        Key::OpenBracket | Key::OpenCurlyBracket => 0x2f,
        Key::CloseBracket | Key::CloseCurlyBracket => 0x30,
        Key::Backslash | Key::Pipe => 0x31,
        Key::Semicolon | Key::Colon => 0x33,
        Key::Quote => 0x34,
        Key::Backtick => 0x35,
        Key::Comma => 0x36,
        Key::Period => 0x37,
        Key::Slash | Key::Questionmark => 0x38,
        Key::F1 => 0x3a,
        Key::F2 => 0x3b,
        Key::F3 => 0x3c,
        Key::F4 => 0x3d,
        Key::F5 => 0x3e,
        Key::F6 => 0x3f,
        Key::F7 => 0x40,
        Key::F8 => 0x41,
        Key::F9 => 0x42,
        Key::F10 => 0x43,
        Key::F11 => 0x44,
        Key::F12 => 0x45,
        Key::Insert => 0x49,
        Key::Home => 0x4a,
        Key::PageUp => 0x4b,
        Key::Delete => 0x4c,
        Key::End => 0x4d,
        Key::PageDown => 0x4e,
        Key::ArrowRight => 0x4f,
        Key::ArrowLeft => 0x50,
        Key::ArrowDown => 0x51,
        Key::ArrowUp => 0x52,
        // winit reports the keypad + as Plus; every other keypad key shares
        // its egui key with the main keyboard.
        Key::Plus => 0x57,
        Key::IntlBackslash => 0x64,
        Key::F13 => 0x68,
        Key::F14 => 0x69,
        Key::F15 => 0x6a,
        Key::F16 => 0x6b,
        Key::F17 => 0x6c,
        Key::F18 => 0x6d,
        Key::F19 => 0x6e,
        Key::F20 => 0x6f,
        Key::F21 => 0x70,
        Key::F22 => 0x71,
        Key::F23 => 0x72,
        Key::F24 => 0x73,
        Key::ControlLeft => 0xe0,
        Key::ShiftLeft => 0xe1,
        Key::AltLeft => 0xe2,
        Key::SuperLeft => 0xe3,
        Key::ControlRight => 0xe4,
        Key::ShiftRight => 0xe5,
        Key::AltRight => 0xe6,
        Key::SuperRight => 0xe7,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_keys_to_hid_usages() {
        assert_eq!(hid_usage(Key::A), Some(0x04));
        assert_eq!(hid_usage(Key::Z), Some(0x1d));
        assert_eq!(hid_usage(Key::Num0), Some(0x27));
        assert_eq!(hid_usage(Key::F12), Some(0x45));
        assert_eq!(hid_usage(Key::SuperLeft), Some(0xe3));
        assert_eq!(hid_usage(Key::Copy), None);
    }

    #[test]
    fn viewer_chords_do_not_steal_bare_game_keys() {
        let chord = Modifiers {
            alt: true,
            ctrl: true,
            shift: true,
            mac_cmd: false,
            command: false,
        };
        assert_eq!(
            viewer_chord_action(Key::M, chord),
            Some(ViewerToggle::PointerLock)
        );
        assert_eq!(
            viewer_chord_action(Key::F, chord),
            Some(ViewerToggle::Fullscreen)
        );
        assert_eq!(
            viewer_chord_action(Key::S, chord),
            Some(ViewerToggle::Stats)
        );
        assert_eq!(
            viewer_chord_action(Key::Z, chord),
            Some(ViewerToggle::Fill)
        );
        // Bare F9/F10/F11/Escape and Ctrl+Shift+Esc are never chords.
        for key in [Key::F9, Key::F10, Key::F11, Key::Escape, Key::M] {
            assert_eq!(viewer_chord_action(key, Modifiers::NONE), None);
        }
        assert_eq!(
            viewer_chord_action(
                Key::Escape,
                Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Modifiers::NONE
                }
            ),
            None
        );
    }

    #[test]
    fn idle_shortcuts_require_no_modifiers() {
        assert_eq!(
            idle_shortcut_action(Key::F11, Modifiers::NONE, false),
            Some(ViewerToggle::Fullscreen)
        );
        assert_eq!(
            idle_shortcut_action(Key::Escape, Modifiers::NONE, true),
            Some(ViewerToggle::Fullscreen)
        );
        assert_eq!(idle_shortcut_action(Key::Escape, Modifiers::NONE, false), None);
        assert_eq!(
            idle_shortcut_action(Key::Escape, Modifiers::CTRL | Modifiers::SHIFT, true),
            None
        );
        assert_eq!(
            idle_shortcut_action(Key::F9, Modifiers::NONE, false),
            Some(ViewerToggle::Fill)
        );
    }

    #[test]
    fn pointer_positions_are_normalized_and_coalesced() {
        let video = Rect::from_min_size(Pos2::new(100.0, 50.0), Vec2::new(200.0, 100.0));
        let mut inputs = Vec::new();
        push_move(&mut inputs, video, Pos2::new(100.0, 50.0));
        push_move(&mut inputs, video, Pos2::new(400.0, 100.0));
        assert_eq!(inputs.len(), 1);
        let ControlInput::Event(RemoteEvent::PointerMove { x, y }) = &inputs[0] else {
            panic!("expected a pointer move");
        };
        assert_eq!((*x, *y), (u16::MAX, u16::MAX / 2 + 1));
    }

    #[test]
    fn relative_deltas_coalesce_with_saturation() {
        let mut inputs = Vec::new();
        push_delta(&mut inputs, 10, -5);
        push_delta(&mut inputs, 20, -15);
        push_delta(&mut inputs, 0, 0);
        assert_eq!(inputs.len(), 1);
        assert!(matches!(
            inputs[0],
            ControlInput::Event(RemoteEvent::PointerDelta { dx: 30, dy: -20 })
        ));
    }
}
