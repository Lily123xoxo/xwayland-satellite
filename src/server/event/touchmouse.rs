//! touch-mouse: phone-style touch for X11 apps that only understand a mouse (RuneLite).
//!
//! Stock behaviour: satellite forwards wl_touch to Xwayland, whose pointer emulation warps the
//! cursor and presses the button in the same instant. Clients that resolve a click against the
//! cursor position of their previous frame (the OSRS client) then miss the tap.
//!
//! For allowlisted windows this module consumes wl_touch and drives Xwayland's wl_pointer
//! itself:
//!
//! * The cursor moves first. A button only changes state once the X client has committed
//!   `frames` new frames with the cursor where that button event will happen.
//! * Every action fires from a finger event (down, lift, or movement past a spatial slop) or
//!   from the client's own frame commits. There are no timers, no randomness and no synthesized
//!   paths, and one gesture produces exactly one mouse action.
//!
//! Gestures:
//!   tap               left click (on lift, like a phone)
//!   hold, then lift   right click (on lift; the hold length only picks the button)
//!   one-finger drag   left drag
//!   two-finger tap    right click, at the first finger
//!   two-finger drag   middle drag (OSRS camera)
//!   pinch             mouse wheel (OSRS zoom)
//!
//! Configuration (environment, read once at startup):
//!   XWLS_TOUCH_MOUSE   comma-separated, case-insensitive substrings of WM_CLASS.
//!                      Default "runelite". Set it empty to disable the feature.
//!   XWLS_TOUCH_FRAMES  frames to wait before a button event (default 2)
//!   XWLS_TOUCH_SLOP    distance in px before a touch counts as moving (default 12)
//!   XWLS_TOUCH_HOLD    ms a still finger must stay down for its lift to right-click (default 400).
//!                      Measured from the compositor's touch timestamps. The click is still sent
//!                      at the lift, so this never shows up in the timing of the events sent.
//!   XWLS_TOUCH_PINCH   px of finger spread per wheel notch (default 48)

use super::*;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::Instant;
use wayland_server::protocol::wl_pointer;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

struct Config {
    classes: Vec<String>,
    frames: u32,
    slop: f64,
    pinch: f64,
    hold_ms: u32,
}

fn config() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let classes = std::env::var("XWLS_TOUCH_MOUSE")
            .unwrap_or_else(|_| "runelite".into())
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let num = |key: &str, default: f64| {
            std::env::var(key)
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .unwrap_or(default)
        };
        let config = Config {
            classes,
            frames: num("XWLS_TOUCH_FRAMES", 2.0).max(1.0) as u32,
            slop: num("XWLS_TOUCH_SLOP", 12.0).max(0.0),
            pinch: num("XWLS_TOUCH_PINCH", 48.0).max(1.0),
            hold_ms: num("XWLS_TOUCH_HOLD", 400.0).max(0.0) as u32,
        };
        log::info!(
            "touch-mouse: classes={:?} frames={} slop={} pinch={} hold={}ms",
            config.classes,
            config.frames,
            config.slop,
            config.pinch,
            config.hold_ms
        );
        crate::audit!(
            "touch-mouse config classes={:?} frames={} slop={} pinch={} hold={}ms",
            config.classes,
            config.frames,
            config.slop,
            config.pinch,
            config.hold_ms
        );
        config
    })
}

type Pt = (f64, f64);

fn dist(a: Pt, b: Pt) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

fn mid(a: Pt, b: Pt) -> Pt {
    ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)
}

/// What a button step waits for before it is sent.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Gate {
    /// The client has committed `frames` frames since the cursor last moved.
    Frames,
    /// The client has committed a frame since the previous button event.
    AfterButton,
    /// Nothing (only used to release a held button when the compositor cancels the touch).
    Now,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Move { surface: Entity, pos: Pt },
    Button { button: u32, pressed: bool, gate: Gate },
    Scroll(i32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// One finger, not moved past the slop yet.
    Tap,
    Drag,
    /// Two fingers, neither moved nor spread past the slop yet.
    TwoFinger,
    Camera,
    Pinch,
    /// Gesture has produced its action; ignore fingers until all are lifted.
    Done,
}

#[derive(Clone, Copy, Debug)]
struct Finger {
    id: i32,
    start: Pt,
    pos: Pt,
    down: u32,
}

struct Gesture {
    surface: Entity,
    /// Compositor timestamp of the first finger's touchdown.
    down_time: u32,
    scale: f64,
    fingers: Vec<Finger>,
    mode: Mode,
    centroid0: Pt,
    spread0: f64,
    pinch_ref: f64,
    /// Where the cursor sits when a camera drag starts (the first finger's touchdown point).
    camera_base: Pt,
}

/// Per-seat state. Inserted on the first intercepted touch and kept from then on.
pub(super) struct TouchMouse {
    gesture: Option<Gesture>,
    /// Extra fingers on an intercepted surface that the gesture ignores.
    ignored: Vec<i32>,
    queue: VecDeque<Step>,
    /// Surface Xwayland's pointer focus was moved to by touch. Cleared once the real pointer
    /// has been put back.
    focus: Option<Entity>,
    held: Option<u32>,
    /// Where Xwayland's cursor was last put by touch (for the audit log).
    cursor: Pt,
    frames_since_move: u32,
    frames_since_button: u32,
    serial: u32,
    time_base: u32,
    time_at: Instant,
    real_pos: Pt,
    real_serial: u32,
    /// Serial of the compositor's last real enter; niri only honours set_cursor for that one.
    real_enter_serial: u32,
}

impl TouchMouse {
    fn new() -> Self {
        Self {
            gesture: None,
            ignored: Vec::new(),
            queue: VecDeque::new(),
            focus: None,
            held: None,
            cursor: (0.0, 0.0),
            frames_since_move: 0,
            frames_since_button: u32::MAX,
            serial: 0,
            time_base: 0,
            time_at: Instant::now(),
            real_pos: (0.0, 0.0),
            real_serial: 0,
            real_enter_serial: 0,
        }
    }

    fn set_time(&mut self, time: u32) {
        self.time_base = time;
        self.time_at = Instant::now();
    }

    /// Event timestamp for synthesized events: the last compositor timestamp plus the time
    /// elapsed since it. This only labels events and never decides when they are sent.
    fn now(&self) -> u32 {
        self.time_base
            .wrapping_add(self.time_at.elapsed().as_millis() as u32)
    }

    fn push(&mut self, step: Step) {
        // Coalesce consecutive moves that are waiting behind a gated button event.
        if let (Step::Move { .. }, Some(back @ Step::Move { .. })) = (&step, self.queue.back_mut())
        {
            *back = step;
            return;
        }
        self.queue.push_back(step);
    }

    fn press(&mut self, button: u32, gate: Gate) {
        self.push(Step::Button {
            button,
            pressed: true,
            gate,
        });
    }

    fn release(&mut self, button: u32, gate: Gate) {
        self.push(Step::Button {
            button,
            pressed: false,
            gate,
        });
    }

    fn click(&mut self, button: u32) {
        self.press(button, Gate::Frames);
        self.release(button, Gate::AfterButton);
    }

    fn on_motion(&mut self) {
        let cfg = config();
        let Some(g) = self.gesture.as_mut() else {
            return;
        };
        let mut steps = Vec::new();
        match g.mode {
            Mode::Tap => {
                let f = g.fingers[0];
                if dist(f.start, f.pos) > cfg.slop {
                    g.mode = Mode::Drag;
                    crate::audit!("gesture drag start");
                    steps.push(Step::Button {
                        button: BTN_LEFT,
                        pressed: true,
                        gate: Gate::Frames,
                    });
                    steps.push(Step::Move {
                        surface: g.surface,
                        pos: f.pos,
                    });
                }
            }
            Mode::Drag => steps.push(Step::Move {
                surface: g.surface,
                pos: g.fingers[0].pos,
            }),
            Mode::TwoFinger | Mode::Camera | Mode::Pinch if g.fingers.len() == 2 => {
                let (a, b) = (g.fingers[0].pos, g.fingers[1].pos);
                let c = mid(a, b);
                let d = dist(a, b);
                let camera_pos = (
                    g.camera_base.0 + c.0 - g.centroid0.0,
                    g.camera_base.1 + c.1 - g.centroid0.1,
                );
                match g.mode {
                    Mode::TwoFinger => {
                        if (d - g.spread0).abs() > cfg.slop {
                            g.mode = Mode::Pinch;
                            crate::audit!("gesture pinch start");
                            g.pinch_ref = d;
                        } else if dist(c, g.centroid0) > cfg.slop {
                            g.mode = Mode::Camera;
                            crate::audit!("gesture camera start");
                            steps.push(Step::Button {
                                button: BTN_MIDDLE,
                                pressed: true,
                                gate: Gate::Frames,
                            });
                            steps.push(Step::Move {
                                surface: g.surface,
                                pos: camera_pos,
                            });
                        }
                    }
                    Mode::Camera => steps.push(Step::Move {
                        surface: g.surface,
                        pos: camera_pos,
                    }),
                    Mode::Pinch => {
                        // Spreading the fingers zooms in. In RuneLite that is a positive
                        // (downward) wheel step; flipped after testing on 2026-12-29.
                        while d - g.pinch_ref >= cfg.pinch {
                            steps.push(Step::Scroll(1));
                            g.pinch_ref += cfg.pinch;
                        }
                        while g.pinch_ref - d >= cfg.pinch {
                            steps.push(Step::Scroll(-1));
                            g.pinch_ref -= cfg.pinch;
                        }
                    }
                    _ => unreachable!(),
                }
            }
            _ => {}
        }
        for step in steps {
            self.push(step);
        }
    }

    fn on_lift(&mut self, id: i32, time: u32) {
        let Some(g) = self.gesture.as_mut() else {
            return;
        };
        let mode = g.mode;
        let held = time.wrapping_sub(g.down_time) >= config().hold_ms;
        if let Some(f) = g.fingers.iter().find(|f| f.id == id) {
            let action = match mode {
                Mode::Tap if held => "right-click (hold)",
                Mode::Tap => "left-click",
                Mode::Drag => "drag end",
                Mode::TwoFinger => "right-click (two-finger)",
                Mode::Camera => "camera end",
                Mode::Pinch => "pinch end",
                Mode::Done => "none",
            };
            crate::audit!(
                "touch up finger={id} at=({:.0},{:.0}) held={}ms -> {action}",
                f.pos.0,
                f.pos.1,
                time.wrapping_sub(f.down)
            );
        }
        g.mode = Mode::Done;
        g.fingers.retain(|f| f.id != id);
        if g.fingers.is_empty() {
            self.gesture = None;
        }
        match mode {
            Mode::Tap if held => self.click(BTN_RIGHT),
            Mode::Tap => self.click(BTN_LEFT),
            Mode::Drag => self.release(BTN_LEFT, Gate::Frames),
            Mode::TwoFinger => self.click(BTN_RIGHT),
            Mode::Camera => self.release(BTN_MIDDLE, Gate::Frames),
            Mode::Pinch | Mode::Done => {}
        }
    }
}

fn wants(world: &World, surface: Entity) -> bool {
    let Ok(data) = world.get::<&WindowData>(surface) else {
        return false;
    };
    let Some(class) = data.attrs.class.as_deref() else {
        return false;
    };
    let class = class.to_lowercase();
    config().classes.iter().any(|c| class.contains(c.as_str()))
}

fn xwayland_focus(world: &World, seat: Entity, tm: &TouchMouse) -> Option<Entity> {
    tm.focus.or_else(|| match world.get::<&CurrentSurface>(seat).as_deref() {
        Ok(CurrentSurface::Xwayland(e)) => Some(*e),
        _ => None,
    })
}

/// Send every queued step whose gate is open.
fn pump(world: &World, seat: Entity) {
    let Ok(mut tm) = world.get::<&mut TouchMouse>(seat) else {
        return;
    };
    let Ok(pointer) = world.get::<&WlPointer>(seat) else {
        tm.queue.clear();
        return;
    };
    let frames = config().frames;
    while let Some(step) = tm.queue.front().copied() {
        match step {
            Step::Move { surface, pos } => {
                if let Ok(server_surface) = world.get::<&WlSurface>(surface) {
                    let xfocus = xwayland_focus(world, seat, &tm);
                    if xfocus == Some(surface) {
                        pointer.motion(tm.now(), pos.0, pos.1);
                    } else {
                        if let Some(old) = xfocus
                            && let Ok(old) = world.get::<&WlSurface>(old)
                            && old.is_alive()
                        {
                            pointer.leave(tm.serial, &old);
                        }
                        pointer.enter(tm.serial, &server_surface, pos.0, pos.1);
                    }
                    trace!("touch-mouse: cursor to {pos:?}");
                    tm.cursor = pos;
                    tm.focus = Some(surface);
                    tm.frames_since_move = 0;
                }
            }
            Step::Button {
                button,
                pressed,
                gate,
            } => {
                let ready = match gate {
                    Gate::Frames => tm.frames_since_move >= frames,
                    Gate::AfterButton => tm.frames_since_button >= 1,
                    Gate::Now => true,
                };
                if !ready {
                    break;
                }
                let state = if pressed {
                    wl_pointer::ButtonState::Pressed
                } else {
                    wl_pointer::ButtonState::Released
                };
                debug!(
                    "touch-mouse: button {button:#x} {state:?} after {} frames",
                    tm.frames_since_move
                );
                pointer.button(tm.serial, tm.now(), button, state);
                crate::audit!(
                    "mouse {} {} at=({:.0},{:.0}) frames={}",
                    match button {
                        BTN_LEFT => "left",
                        BTN_RIGHT => "right",
                        BTN_MIDDLE => "middle",
                        _ => "other",
                    },
                    if pressed { "press" } else { "release" },
                    tm.cursor.0,
                    tm.cursor.1,
                    tm.frames_since_move
                );
                tm.held = pressed.then_some(button);
                tm.frames_since_button = 0;
            }
            Step::Scroll(dir) => {
                let version = pointer.version();
                if version >= 5 {
                    pointer.axis_source(wl_pointer::AxisSource::Wheel);
                }
                if version >= 8 {
                    pointer.axis_value120(wl_pointer::Axis::VerticalScroll, dir * 120);
                } else if version >= 5 {
                    pointer.axis_discrete(wl_pointer::Axis::VerticalScroll, dir);
                }
                pointer.axis(
                    tm.now(),
                    wl_pointer::Axis::VerticalScroll,
                    f64::from(dir) * 15.0,
                );
                crate::audit!(
                    "mouse wheel {} ({})",
                    if dir > 0 { "down" } else { "up" },
                    if dir > 0 { "zoom in" } else { "zoom out" }
                );
            }
        }
        tm.queue.pop_front();
        // One step per pointer frame, so a move and a button never arrive as one event.
        if pointer.version() >= 5 {
            pointer.frame();
        }
    }
}

/// Called for every commit Xwayland makes. Frames on the touched surface open the gates.
pub(crate) fn on_commit(world: &World, surface: Entity) {
    let seats: Vec<Entity> = world
        .query::<&TouchMouse>()
        .iter()
        .filter(|(_, tm)| tm.focus == Some(surface))
        .map(|(seat, _)| seat)
        .collect();
    for seat in seats {
        {
            let mut tm = world.get::<&mut TouchMouse>(seat).unwrap();
            tm.frames_since_move = tm.frames_since_move.saturating_add(1);
            tm.frames_since_button = tm.frames_since_button.saturating_add(1);
            if tm.queue.is_empty() {
                continue;
            }
        }
        pump(world, seat);
    }
}

/// Handle a wl_touch event. Returns true when touch-mouse consumed it, in which case the caller
/// must not forward it to Xwayland.
pub(super) fn handle_touch<C: XConnection>(
    event: &client::wl_touch::Event,
    seat: Entity,
    state: &mut ServerState<C>,
) -> bool {
    use client::wl_touch::Event as E;
    if config().classes.is_empty() {
        return false;
    }
    match event {
        E::Down {
            serial,
            time,
            surface,
            id,
            x,
            y,
        } => {
            let Some(s_entity) = surface.data().copied() else {
                return false;
            };
            let active = state
                .world
                .get::<&TouchMouse>(seat)
                .ok()
                .and_then(|tm| tm.gesture.as_ref().map(|g| g.surface));
            if let Some(g_surface) = active {
                if g_surface != s_entity {
                    return false;
                }
                let mut tm = state.world.get::<&mut TouchMouse>(seat).unwrap();
                tm.serial = *serial;
                tm.set_time(*time);
                let g = tm.gesture.as_mut().unwrap();
                let pos = (x * g.scale, y * g.scale);
                if g.mode == Mode::Tap && g.fingers.len() == 1 {
                    let first = g.fingers[0].pos;
                    crate::audit!(
                        "touch down finger={id} at=({:.0},{:.0}) second-finger",
                        pos.0,
                        pos.1
                    );
                    g.fingers.push(Finger {
                        id: *id,
                        start: pos,
                        pos,
                        down: *time,
                    });
                    g.mode = Mode::TwoFinger;
                    g.centroid0 = mid(first, pos);
                    g.spread0 = dist(first, pos);
                } else {
                    crate::audit!(
                        "touch down finger={id} at=({:.0},{:.0}) ignored",
                        pos.0,
                        pos.1
                    );
                    tm.ignored.push(*id);
                }
                return true;
            }

            if !wants(&state.world, s_entity) || state.world.get::<&WlPointer>(seat).is_err() {
                return false;
            }
            let Ok(scale) = state
                .world
                .get::<&SurfaceScaleFactor>(s_entity)
                .map(|s| s.0)
            else {
                return false;
            };
            if let Ok(window) = state.world.get::<&x::Window>(s_entity).map(|w| *w) {
                state.connection.raise_to_top(window);
            }
            if state.world.get::<&TouchMouse>(seat).is_err() {
                state.world.insert_one(seat, TouchMouse::new()).unwrap();
            }
            {
                let mut tm = state.world.get::<&mut TouchMouse>(seat).unwrap();
                tm.serial = *serial;
                tm.set_time(*time);
                let pos = (x * scale, y * scale);
                let desc = state
                    .world
                    .get::<&WindowData>(s_entity)
                    .map(|w| w.audit_desc())
                    .unwrap_or_default();
                let xid = state
                    .world
                    .get::<&x::Window>(s_entity)
                    .map(|w| xcb::Xid::resource_id(&*w))
                    .unwrap_or(0);
                crate::audit!(
                    "touch down finger={id} at=({:.0},{:.0}) window={xid:#x} {desc}",
                    pos.0,
                    pos.1
                );
                tm.gesture = Some(Gesture {
                    surface: s_entity,
                    down_time: *time,
                    scale,
                    fingers: vec![Finger {
                        id: *id,
                        start: pos,
                        pos,
                        down: *time,
                    }],
                    mode: Mode::Tap,
                    centroid0: pos,
                    spread0: 0.0,
                    pinch_ref: 0.0,
                    camera_base: pos,
                });
                tm.push(Step::Move {
                    surface: s_entity,
                    pos,
                });
            }
            pump(&state.world, seat);
            true
        }
        E::Motion { time, id, x, y } => {
            {
                let Ok(mut tm) = state.world.get::<&mut TouchMouse>(seat) else {
                    return false;
                };
                if tm.ignored.contains(id) {
                    return true;
                }
                let Some(g) = tm.gesture.as_mut() else {
                    return false;
                };
                let Some(f) = g.fingers.iter_mut().find(|f| f.id == *id) else {
                    return false;
                };
                f.pos = (x * g.scale, y * g.scale);
                tm.set_time(*time);
                tm.on_motion();
            }
            pump(&state.world, seat);
            true
        }
        E::Up { serial, time, id } => {
            {
                let Ok(mut tm) = state.world.get::<&mut TouchMouse>(seat) else {
                    return false;
                };
                if let Some(i) = tm.ignored.iter().position(|i| i == id) {
                    tm.ignored.swap_remove(i);
                    return true;
                }
                let ours = tm
                    .gesture
                    .as_ref()
                    .is_some_and(|g| g.fingers.iter().any(|f| f.id == *id));
                if !ours {
                    return false;
                }
                tm.serial = *serial;
                tm.set_time(*time);
                tm.on_lift(*id, *time);
            }
            pump(&state.world, seat);
            true
        }
        E::Cancel => {
            if let Ok(mut tm) = state.world.get::<&mut TouchMouse>(seat) {
                if tm.gesture.is_some() {
                    crate::audit!("touch cancel (by compositor)");
                }
                tm.gesture = None;
                tm.ignored.clear();
                tm.queue.clear();
                if let Some(button) = tm.held {
                    tm.release(button, Gate::Now);
                }
            }
            pump(&state.world, seat);
            // Xwayland still gets the cancel for any touches it was sent.
            false
        }
        E::Shape { id, .. } | E::Orientation { id, .. } => {
            state.world.get::<&TouchMouse>(seat).is_ok_and(|tm| {
                tm.ignored.contains(id)
                    || tm
                        .gesture
                        .as_ref()
                        .is_some_and(|g| g.fingers.iter().any(|f| f.id == *id))
            })
        }
        _ => false,
    }
}

/// A real (non-touch) pointer event from the compositor.
#[derive(Clone, Copy)]
pub(super) enum RealEvent {
    /// `surface` is the X surface entered, or None for a satellite decoration.
    Enter {
        serial: u32,
        surface: Option<Entity>,
        pos: Pt,
    },
    Leave {
        serial: u32,
    },
    Motion {
        pos: Pt,
    },
    Button {
        serial: u32,
    },
    Axis,
}

/// Called before each real pointer event is forwarded to Xwayland. Returns false when the caller
/// must NOT forward it (the caller still does its own bookkeeping).
///
/// While touch owns Xwayland's pointer (`focus` is set), Xwayland must keep seeing exactly one
/// entered surface: the touched one. niri sends wl_pointer.leave as soon as a finger touches the
/// screen (it hides the pointer), so real leaves are swallowed, and real enters/motion/buttons are
/// swallowed while a gesture is still being delivered. The first real event after the gesture
/// hands the pointer back, keeping Xwayland's enter/leave strictly paired.
pub(super) fn real_pointer(world: &World, seat: Entity, event: RealEvent) -> bool {
    let Ok(mut tm) = world.get::<&mut TouchMouse>(seat) else {
        return true;
    };
    match event {
        RealEvent::Enter { serial, pos, .. } => {
            tm.real_serial = serial;
            tm.real_enter_serial = serial;
            tm.real_pos = pos;
        }
        RealEvent::Leave { serial } | RealEvent::Button { serial } => tm.real_serial = serial,
        RealEvent::Motion { pos } => tm.real_pos = pos,
        RealEvent::Axis => {}
    }
    let Some(touched) = tm.focus else {
        return true;
    };
    if matches!(event, RealEvent::Leave { .. }) {
        return false;
    }
    if tm.gesture.is_some() || !tm.queue.is_empty() {
        return false;
    }
    let Ok(pointer) = world.get::<&WlPointer>(seat) else {
        return true;
    };

    // Idle: hand the pointer back to the real one.
    tm.focus = None;
    let serial = tm.real_serial;
    let enter_serial = tm.real_enter_serial;
    let leave_touched = || {
        if let Ok(s) = world.get::<&WlSurface>(touched)
            && s.is_alive()
        {
            pointer.leave(serial, &s);
        }
    };
    let enter = |surface: Entity, pos: Pt| {
        if let Ok(s) = world.get::<&WlSurface>(surface) {
            pointer.enter(enter_serial, &s, pos.0, pos.1);
        }
    };
    let real = match event {
        RealEvent::Enter { surface, .. } => surface,
        _ => match world.get::<&CurrentSurface>(seat).as_deref() {
            Ok(CurrentSurface::Xwayland(e)) => Some(*e),
            _ => None,
        },
    };
    let pos = match event {
        RealEvent::Enter { pos, .. } | RealEvent::Motion { pos } => pos,
        _ => tm.real_pos,
    };
    debug!("touch-mouse: handing the pointer back");
    let forward = match (real, event) {
        // Xwayland already has this surface entered: never enter it twice.
        (Some(r), RealEvent::Enter { .. }) if r == touched => {
            pointer.motion(tm.now(), pos.0, pos.1);
            false
        }
        (Some(r), RealEvent::Motion { .. }) if r == touched => true,
        (Some(r), _) if r == touched => {
            pointer.motion(tm.now(), pos.0, pos.1);
            true
        }
        (Some(_), RealEvent::Enter { .. }) => {
            leave_touched();
            true
        }
        (Some(r), _) => {
            leave_touched();
            enter(r, pos);
            true
        }
        (None, _) => {
            leave_touched();
            true
        }
    };
    if pointer.version() >= 5 {
        pointer.frame();
    }
    forward
}
