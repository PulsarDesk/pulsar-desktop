//! Client-side controller subsystem on **SDL3** (raw `sdl3-sys` FFI). ONE process-global
//! SDL gamepad context that BOTH reads input (buttons/axes → [`GamepadState`], forwarded
//! to the host) AND actuates **rumble** (`SDL_RumbleGamepad` over SDL's own HID drivers).
//! This is the Moonlight model — one owner of the physical pads — and replaces gilrs.
//!
//! **Event-driven**, exactly like Moonlight's `SdlInputHandler` (verified in
//! `_ref/moonlight-qt/app/streaming/session.cpp`): the SDL thread blocks in
//! `SDL_WaitEventTimeout` and drains with `SDL_PollEvent`, so it consumes **0 CPU while
//! idle** and wakes **once per controller event** — i.e. at the pad's native report rate,
//! up to 1000 Hz, with NO fixed poll cap. On any change it pings the active session's
//! "wake" channel; the play reader blocks on that (also event-driven) and forwards the
//! changed state to the host. Rumble is applied here too (SDL is thread-affine, so the
//! `*mut SDL_Gamepad` handles never leave this thread).
//!
//! Consumers never touch SDL: they read a shared snapshot ([`SdlPads::snapshot`]), block on
//! a wake subscription ([`SdlPads::subscribe`]), and post rumble ([`SdlPads::rumble`]).

use std::collections::{HashMap, HashSet};
use std::ffi::{c_int, c_void, CStr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use pulsar_core::input::touchpad_mouse::{
    ds5_usb_touch, finger_from_normalized, TouchFrame, SDL_DS4_Y_SCALE, SDL_DS5_Y_SCALE,
};
use pulsar_core::input::{button, vid_pid_from_sdl_guid, GamepadKind, GamepadState};
use sdl3_sys::events::{
    SDL_PollEvent, SDL_WaitEventTimeout, SDL_Event, SDL_EVENT_GAMEPAD_ADDED,
    SDL_EVENT_GAMEPAD_REMAPPED, SDL_EVENT_GAMEPAD_REMOVED,
};
use sdl3_sys::gamepad::*;
use sdl3_sys::guid::SDL_GUID;
use sdl3_sys::joystick::SDL_JOYSTICK_CONNECTION_WIRELESS;
use sdl3_sys::hints::{
    SDL_SetHint, SDL_HINT_JOYSTICK_HIDAPI, SDL_HINT_JOYSTICK_HIDAPI_PS4,
    SDL_HINT_JOYSTICK_HIDAPI_PS5,
};
use sdl3_sys::init::{SDL_InitSubSystem, SDL_INIT_GAMEPAD};
use sdl3_sys::stdinc::SDL_free;

/// Rumble window handed to SDL — matches Moonlight's `SDL_GameControllerRumble(..., 30000)`.
/// The host re-sends on every force-feedback change (and 0/0 to stop), so the motors track
/// the game; the long fallback only self-stops if a stream of updates is cut off mid-rumble.
const RUMBLE_MS: u32 = 30_000;
/// One-shot test-pulse on-time (ms) — long enough to feel, short enough to self-stop.
const TEST_RUMBLE_MS: u32 = 500;

/// How long the SDL thread blocks waiting for an event before looping to service the rumble
/// channel. While blocked it uses no CPU; controller events wake it immediately (native
/// rate). 8 ms bounds idle rumble latency without a busy loop.
const EVENT_WAIT_MS: i32 = 8;

/// A connected pad + its current input state, as published by the SDL reader on each change.
/// `uuid` is the SDL GUID hex — the SAME stable key the rest of the app uses for
/// `controllerOrder` / emulation-target maps (gilrs derived its `uuid()` from this very SDL
/// GUID, so persisted slot/target assignments stay compatible).
#[derive(Clone)]
pub struct PadView {
    pub uuid: String,
    pub kind: GamepadKind,
    pub name: String,
    pub state: GamepadState,
    /// Battery charge 0..100, or `None` for a wired pad / unknown (SDL_GetGamepadPowerInfo).
    pub battery: Option<u8>,
    /// The pad's HID device path (SDL_GetGamepadPath), for raw HID access (DualSense
    /// passthrough, `ds5::client`). `None` when SDL doesn't drive it through hidapi.
    pub path: Option<std::ffi::CString>,
    /// The pad's touchpad contacts + pad click (DS4 / DualSense), read by the
    /// touchpad-as-mouse reader on Windows and macOS (`touchpad_mouse.rs`). `None` = the pad
    /// has no touchpad.
    pub touch: Option<TouchFrame>,
    /// Connected without a cable (Bluetooth / a wireless adapter).
    pub wireless: bool,
    /// Bluetooth address when the pad reports it (DS4 / DualSense: SDL's serial is the MAC).
    /// Lets the couch "turn off controller" drop the link (`pad_power.rs`).
    pub bt_addr: Option<u64>,
    /// SDL player index (on Windows = the XInput slot of an XInput pad), -1 = none.
    pub player_index: i32,
}

/// A rumble request routed to the SDL thread: prefer the GUID-matched pad, else slot-Nth.
struct RumbleCmd {
    guid: Option<String>,
    slot: u8,
    large: u8,
    small: u8,
    /// Motor on-time in ms. `None` = the streaming default ([`RUMBLE_MS`], a long ceiling that
    /// the host's continuous refresh keeps alive / stops with 0,0). A one-shot **test** pulse
    /// sets a short value so the motors stop on their own (no stop command follows).
    dur_ms: Option<u32>,
    /// Light-bar colour instead of a rumble (split-join player colours); motors untouched.
    led: Option<[u8; 3]>,
    /// The user's vibration test pulse ([`SdlPads::test_rumble`]).
    test: bool,
    /// A couch navigation tick: goes to the pad whose input changed last (`guid`/`slot`
    /// ignored), not to a slot.
    nav: bool,
}

struct Shared {
    /// Latest connected-pad snapshot, sorted by uuid (stable). Replaced when state changes.
    pads: Mutex<Vec<PadView>>,
    /// ALL live wake subscribers — pinged on any pad change so every blocked reader wakes
    /// immediately (no polling). Each entry is `(generation, sender)`; the generation lets a
    /// dropped subscription remove ONLY its own sender (see [`WakeSub::drop`]). A `Vec` (not a
    /// single slot) so that several concurrent sessions (split-mode panes) can EACH forward
    /// controllers without the 2nd subscriber's `subscribe()` evicting the 1st — the original
    /// single-slot design killed the 1st pane's forwarding on the 2nd connect.
    wake: Mutex<Vec<(u64, SyncSender<()>)>>,
    wake_gen: AtomicU64,
}

impl Shared {
    /// Wake EVERY live reader. Best-effort per subscriber: a full 1-slot channel already has a
    /// pending wake, so dropping is correct (the reader will read the latest snapshot). Any
    /// subscriber whose channel is Disconnected (its `WakeSub` dropped without running its
    /// generation-guarded drop, e.g. the receiver thread already exited) is pruned in place so
    /// the list doesn't grow unbounded across reconnects.
    fn ping(&self) {
        let mut subs = self.wake.lock().unwrap();
        subs.retain(|(_, tx)| !matches!(tx.try_send(()), Err(std::sync::mpsc::TrySendError::Disconnected(_))));
    }
}

/// Handle to the process-global SDL controller manager. `Sync` (Arc + SyncSender), so
/// `&'static SdlPads` can be read/subscribed/rumbled from any thread.
pub struct SdlPads {
    shared: Arc<Shared>,
    rumble_tx: SyncSender<RumbleCmd>,
}

/// A reader's wake subscription. Block on `rx` (`recv_timeout`) to sleep until the next pad
/// change. Dropping it detaches from the manager (so it stops pinging a dead channel).
pub struct WakeSub {
    pub rx: Receiver<()>,
    shared: Arc<Shared>,
    gen: u64,
}

impl Drop for WakeSub {
    fn drop(&mut self) {
        // Remove ONLY this subscription's own entry (matched by generation), leaving every
        // other live session's wake sender intact.
        let mut subs = self.shared.wake.lock().unwrap();
        subs.retain(|(g, _)| *g != self.gen);
    }
}

impl SdlPads {
    /// Current connected pads with their live input state (clone of the shared snapshot).
    pub fn snapshot(&self) -> Vec<PadView> {
        self.shared.pads.lock().unwrap().clone()
    }

    /// Subscribe to pad-change wakeups. PUSHES a new subscription (multiple sessions can each
    /// forward controllers at once — split-mode panes), instead of replacing the prior one.
    /// Every subscriber is pinged on every pad change ([`Shared::ping`]); each is removed only
    /// by its own [`WakeSub::drop`]. The returned `WakeSub` is seeded so a `recv` returns
    /// promptly if pads are already connected; block on `WakeSub::rx` to wait for changes.
    pub fn subscribe(&self) -> WakeSub {
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        let gen = self.shared.wake_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = tx.try_send(()); // seed: reader does an initial snapshot pass immediately
        self.shared.wake.lock().unwrap().push((gen, tx));
        WakeSub { rx, shared: self.shared.clone(), gen }
    }

    /// Replay a host rumble command on the physical pad. `guid` = the slot's device key from
    /// the live controller order (preferred match); 0/0 stops the motors. Best-effort.
    pub fn rumble(&self, guid: Option<String>, slot: u8, large: u8, small: u8) {
        let _ = self.rumble_tx.try_send(RumbleCmd { guid, slot, large, small, dur_ms: None, led: None, nav: false, test: false });
    }

    /// Fire a one-shot rumble PULSE on a pad (by uuid) so the user can FEEL its vibration
    /// setting. Both motors run full (apply_rumble still scales by the pad's level, so "off"
    /// pads stay silent) for a short, self-stopping `TEST_RUMBLE_MS`.
    pub fn test_rumble(&self, uuid: String) {
        let _ = self.rumble_tx.try_send(RumbleCmd {
            guid: Some(uuid),
            slot: 0,
            large: 255,
            small: 255,
            dur_ms: Some(TEST_RUMBLE_MS),
            led: None,
            nav: false,
            test: true,
        });
    }

    /// A short haptic tick on the pad last used (couch navigation feedback). `strength`
    /// 0-255; still scaled by that pad's own vibration setting (an "off" pad stays still).
    pub fn nav_pulse(&self, strength: u8, dur_ms: u32) {
        let _ = self.rumble_tx.try_send(RumbleCmd {
            guid: None,
            slot: 0,
            large: strength / 3,
            small: strength,
            dur_ms: Some(dur_ms),
            led: None,
            nav: true,
            test: false,
        });
    }

    /// Set a pad's light bar (DualSense / DS4; a no-op on pads without one).
    pub fn led(&self, uuid: String, rgb: [u8; 3]) {
        let _ = self.rumble_tx.try_send(RumbleCmd { guid: Some(uuid), slot: 0, large: 0, small: 0, dur_ms: None, led: Some(rgb), nav: false, test: false });
    }
}

static PADS: OnceLock<Option<SdlPads>> = OnceLock::new();

/// Input state for pads that the DualSense passthrough (`ds5::client`) drives over raw HID,
/// keyed by the lowercased HID path. While a path is here, the published [`PadView`] state
/// comes from the passthrough's own parse instead of SDL: a BT DualSense streaming its mic
/// interleaves mic reports into the same report id, and SDL's driver reads those as random
/// button presses (which fired the overlay / leave-session combos, 2026-11-11).
fn ds5_override_map() -> &'static Mutex<HashMap<Vec<u8>, (GamepadState, TouchFrame)>> {
    static M: OnceLock<Mutex<HashMap<Vec<u8>, (GamepadState, TouchFrame)>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

fn path_key(path: &CStr) -> Vec<u8> {
    path.to_bytes().to_ascii_lowercase()
}

/// The passthrough's latest input for the pad at `path` (USB input report 0x01, 64 B).
pub fn set_ds5_input(path: &CStr, usb_input: &[u8; 64]) {
    ds5_override_map()
        .lock()
        .unwrap()
        .insert(path_key(path), (ds5_usb_to_state(usb_input), ds5_usb_touch(usb_input)));
}

/// The passthrough let go of the pad: SDL's own reading applies again.
pub fn clear_ds5_input(path: &CStr) {
    ds5_override_map().lock().unwrap().remove(&path_key(path));
}

fn ds5_override(path: Option<&std::ffi::CString>) -> Option<(GamepadState, TouchFrame)> {
    let p = path?;
    let m = ds5_override_map().lock().unwrap();
    if m.is_empty() {
        return None;
    }
    m.get(&path_key(p)).copied()
}

/// A DualSense USB input report (0x01) as [`GamepadState`], with SDL's mapping (cross = A,
/// circle = B, square = X, triangle = Y, create = BACK, options = START, PS = GUIDE).
pub fn ds5_usb_to_state(r: &[u8; 64]) -> GamepadState {
    let mut st = GamepadState::default();
    let axis = |v: u8| ((v as i32 - 128) * 256).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    st.left_x = axis(r[1]);
    st.left_y = axis(r[2]).saturating_neg();
    st.right_x = axis(r[3]);
    st.right_y = axis(r[4]).saturating_neg();
    st.left_trigger = r[5];
    st.right_trigger = r[6];
    let (b0, b1, b2) = (r[8], r[9], r[10]);
    let hat = b0 & 0x0F;
    st.set(button::DPAD_UP, matches!(hat, 7 | 0 | 1));
    st.set(button::DPAD_RIGHT, matches!(hat, 1..=3));
    st.set(button::DPAD_DOWN, matches!(hat, 3..=5));
    st.set(button::DPAD_LEFT, matches!(hat, 5..=7));
    st.set(button::X, b0 & 0x10 != 0);
    st.set(button::A, b0 & 0x20 != 0);
    st.set(button::B, b0 & 0x40 != 0);
    st.set(button::Y, b0 & 0x80 != 0);
    st.set(button::LB, b1 & 0x01 != 0);
    st.set(button::RB, b1 & 0x02 != 0);
    st.set(button::BACK, b1 & 0x10 != 0);
    st.set(button::START, b1 & 0x20 != 0);
    st.set(button::L3, b1 & 0x40 != 0);
    st.set(button::R3, b1 & 0x80 != 0);
    st.set(button::GUIDE, b2 & 0x01 != 0);
    st
}

/// PER-CONTROLLER vibration strength, keyed by pad uuid (SDL GUID hex): 0 = off, 1 = weak,
/// 2 = medium (default), 3 = strong (full). [`apply_rumble`] (SDL thread) scales the host's
/// 8-bit motor magnitudes by `level/3` per pad, so "off" stops that pad's motors (×0) and
/// "strong" passes them through. Set by `set_controller_rumble` (driven by the UI's
/// `ui.controllerRumble` map). An uuid absent from the map uses the medium default.
static RUMBLE_LEVELS: OnceLock<Mutex<HashMap<String, u8>>> = OnceLock::new();

/// Lazily-initialised per-uuid vibration map (HashMap::new isn't const, so it can't be a
/// plain static Mutex).
fn rumble_map() -> &'static Mutex<HashMap<String, u8>> {
    RUMBLE_LEVELS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Replace the per-controller vibration map (uuid -> 0..3). Takes effect on the next rumble.
pub fn set_controller_rumble(map: HashMap<String, u8>) {
    *rumble_map().lock().unwrap() = map;
}

/// Per-controller DISABLED set (uuid hex). A disabled pad is forwarded to the host as
/// released (neutral; it keeps its player slot) and does not rumble — the user toggled it
/// off in the controller settings.
static DISABLED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
fn disabled_set() -> &'static Mutex<HashSet<String>> {
    DISABLED.get_or_init(|| Mutex::new(HashSet::new()))
}
/// Replace the disabled-controller set (uuid hex). Takes effect live.
pub fn set_disabled_controllers(set: HashSet<String>) {
    let newly: Vec<String> = {
        let mut cur = disabled_set().lock().unwrap();
        let newly = set.difference(&cur).cloned().collect();
        *cur = set;
        newly
    };
    // Stop the motors of a pad disabled mid-rumble now: the game may send no further
    // rumble, and the last SDL command ran for up to RUMBLE_MS.
    if let Some(Some(m)) = PADS.get() {
        for uuid in newly {
            m.rumble(Some(uuid), 0, 0, 0);
        }
    }
}
/// Whether a pad uuid is currently disabled (toggled off by the user).
pub fn is_controller_disabled(uuid: &str) -> bool {
    disabled_set().lock().unwrap().contains(uuid)
}

/// Per-session controller LOCK map: pad uuid (hex) -> the play/session id that has exclusively
/// claimed this pad in the egui overlay ("Bu oturuma kilitle"). While a uuid is present here, ONLY
/// the owning session forwards that pad to its host; an unlocked pad follows the focused session
/// (see play.rs's forward gate + `AppState::focused_session`). Mirrors the RUMBLE_LEVELS / DISABLED
/// lazily-initialised-Mutex pattern above. Empty on a single-session app (split mode off).
static CONTROLLER_SESSION_LOCK: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
fn lock_map() -> &'static Mutex<HashMap<String, u64>> {
    CONTROLLER_SESSION_LOCK.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Lock a controller (by uuid) to a session: only `play_id` forwards it from now on. Overwrites
/// any prior owner (a later "lock to THIS session" from another pane wins, matching the overlay's
/// optimistic toggle).
pub fn set_controller_lock(uuid: String, play_id: u64) {
    lock_map().lock().unwrap().insert(uuid, play_id);
}

/// Clear a controller's lock unconditionally (any owner). Used by the overlay's "unlock" toggle
/// after confirming this session owns it (see `controller_lock_owner`).
pub fn clear_controller_lock(uuid: &str) {
    lock_map().lock().unwrap().remove(uuid);
}

/// Drop EVERY lock owned by `play_id` — called on that session's teardown so a torn-down pane
/// never leaves a pad orphaned (locked to a dead session, forwarded by no one).
pub fn clear_session_locks(play_id: u64) {
    lock_map().lock().unwrap().retain(|_, owner| *owner != play_id);
    kbm_lock_map().lock().unwrap().retain(|_, owner| *owner != play_id);
}

/// Every controller lock (uuid → owning play id).
pub fn lock_snapshot() -> HashMap<String, u64> {
    lock_map().lock().unwrap().clone()
}

/// The session/play id that currently owns (has locked) this pad, or `None` if it's unlocked.
pub fn controller_lock_owner(uuid: &str) -> Option<u64> {
    lock_map().lock().unwrap().get(uuid).copied()
}

/// Per-session KEYBOARD/MOUSE lock map: a stable evdev device key -> the play/session id that has
/// claimed that physical keyboard or mouse for one split pane ("couch co-op": player A's kb+mouse
/// → pane 1, player B's → pane 2). The kbdhook routes a LOCKED device's input to its owner's
/// session; an UNLOCKED device follows the focused session exactly as before (so single-device /
/// unassigned behaviour is unchanged). Mirrors `CONTROLLER_SESSION_LOCK`. Empty off split.
static KBM_SESSION_LOCK: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
fn kbm_lock_map() -> &'static Mutex<HashMap<String, u64>> {
    KBM_SESSION_LOCK.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Lock a keyboard/mouse (by stable device key) to a session: only `play_id` receives its input.
pub fn set_kbm_lock(dev_key: String, play_id: u64) {
    kbm_lock_map().lock().unwrap().insert(dev_key, play_id);
}

/// Clear a keyboard/mouse device's lock unconditionally.
pub fn clear_kbm_lock(dev_key: &str) {
    kbm_lock_map().lock().unwrap().remove(dev_key);
}

/// The session that currently owns (has locked) this kb/mouse device, or `None` if unlocked.
pub fn kbm_lock_owner(dev_key: &str) -> Option<u64> {
    kbm_lock_map().lock().unwrap().get(dev_key).copied()
}

/// Any keyboard / mouse is locked to a session (Windows / macOS switch per-device routing on).
pub fn kbm_any_lock() -> bool {
    !kbm_lock_map().lock().unwrap().is_empty()
}

/// The vibration level (0..3) for a pad uuid, defaulting to medium (2) when unset.
fn rumble_level_for(uuid: &str) -> u32 {
    rumble_map().lock().unwrap().get(uuid).copied().unwrap_or(2) as u32
}

/// The vibration level (0..3) for a pad uuid (medium = 2 when unset), for the DualSense
/// passthrough (`ds5/client.rs`), which drives the motors itself.
pub fn rumble_level(uuid: &str) -> u8 {
    rumble_level_for(uuid) as u8
}

/// A pad's vibration level as a token ("off"/"weak"/"medium"/"strong") — the form the
/// overlay's `ctrls` line carries per pad and its seg-button highlight uses.
pub fn rumble_token_for(uuid: &str) -> &'static str {
    match rumble_map().lock().unwrap().get(uuid).copied().unwrap_or(2) {
        0 => "off",
        1 => "weak",
        3 => "strong",
        _ => "medium",
    }
}

/// The process-global SDL controller manager, started on first call. `None` if SDL's
/// gamepad subsystem can't initialize (then there's simply no controller input/rumble —
/// never fatal). The SDL thread then runs for the rest of the process.
pub fn manager() -> Option<&'static SdlPads> {
    PADS.get_or_init(spawn).as_ref()
}

fn spawn() -> Option<SdlPads> {
    let (rumble_tx, rumble_rx) = std::sync::mpsc::sync_channel::<RumbleCmd>(64);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
    let shared = Arc::new(Shared {
        pads: Mutex::new(Vec::new()),
        wake: Mutex::new(Vec::new()),
        wake_gen: AtomicU64::new(0),
    });
    let shared_thread = shared.clone();
    std::thread::Builder::new()
        .name("sdl-pads".into())
        .spawn(move || run(shared_thread, rumble_rx, ready_tx))
        .ok()?;
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(true) => Some(SdlPads { shared, rumble_tx }),
        _ => {
            tracing::warn!("controllers: SDL gamepad subsystem unavailable — no input/rumble");
            None
        }
    }
}

/// An opened SDL pad (lives only on the SDL thread — the raw pointer never crosses a
/// thread boundary).
struct OpenPad {
    ptr: *mut SDL_Gamepad,
    uuid: String,
    kind: GamepadKind,
    name: String,
    path: Option<std::ffi::CString>,
    wireless: bool,
    bt_addr: Option<u64>,
    /// The Y divisor SDL normalized this pad's touchpad with, which turns its contacts back
    /// into raw touchpad units (`None` = the pad has no touchpad).
    pad_height: Option<f64>,
}

/// The SDL thread body: init the gamepad subsystem, then run the Moonlight-style event loop
/// (block for an event, drain the queue, publish changed state, apply rumble) forever.
fn run(shared: Arc<Shared>, rumble_rx: Receiver<RumbleCmd>, ready: std::sync::mpsc::Sender<bool>) {
    unsafe {
        // Use SDL's own HID drivers for PlayStation pads (rumble where the evdev node has no
        // EV_FF). HIDAPI is on by default in SDL3; set it + the PS4/PS5 drivers explicitly.
        SDL_SetHint(SDL_HINT_JOYSTICK_HIDAPI, c"1".as_ptr());
        SDL_SetHint(SDL_HINT_JOYSTICK_HIDAPI_PS4, c"1".as_ptr());
        SDL_SetHint(SDL_HINT_JOYSTICK_HIDAPI_PS5, c"1".as_ptr());
        // GAMEPAD implies JOYSTICK + EVENTS; no SDL_INIT_VIDEO → safe off the main thread.
        if !SDL_InitSubSystem(SDL_INIT_GAMEPAD) {
            let _ = ready.send(false);
            return;
        }
    }
    let _ = ready.send(true);
    tracing::info!("controllers: SDL gamepad subsystem up (event-driven input + rumble)");

    let mut open: HashMap<u32, OpenPad> = HashMap::new();
    let mut last: HashMap<u32, (GamepadState, Option<TouchFrame>)> = HashMap::new();
    let mut ev: SDL_Event = unsafe { std::mem::zeroed() };
    let mut needs_refresh = true; // open already-connected pads on the first pass
    let mut battery_at = std::time::Instant::now();
    // The pad whose input changed last (see `RumbleCmd::nav`).
    let mut last_used: Option<String> = None;

    loop {
        // Block until a controller event arrives (0 CPU while waiting) or the timeout fires
        // (to service rumble). Then drain the whole queue — exactly Moonlight's loop shape.
        let got = unsafe { SDL_WaitEventTimeout(&mut ev, EVENT_WAIT_MS) };
        if got {
            loop {
                let t = unsafe { ev.r#type };
                if t == SDL_EVENT_GAMEPAD_ADDED.0
                    || t == SDL_EVENT_GAMEPAD_REMOVED.0
                    || t == SDL_EVENT_GAMEPAD_REMAPPED.0
                {
                    needs_refresh = true;
                }
                if !unsafe { SDL_PollEvent(&mut ev) } {
                    break;
                }
            }
        }

        let mut changed = false;
        if needs_refresh {
            refresh(&mut open);
            needs_refresh = false;
            last.retain(|inst, _| open.contains_key(inst));
            changed = true; // device set changed → reader rebuilds its list / disconnects
        }

        // Read each open pad and diff against the last published state.
        for (inst, p) in &open {
            // The touchpad is part of the diff, so a touch-only change also wakes the readers
            // (the forward loop dedups on GamepadState, so it sends nothing extra).
            let st = match ds5_override(p.path.as_ref()) {
                Some((st, touch)) => (st, p.pad_height.map(|_| touch)),
                None => unsafe { (read_state(p.ptr), p.pad_height.map(|h| read_touch(p.ptr, h))) },
            };
            if last.get(inst) != Some(&st) {
                // An existing pad's input changed: it is the one being used (the nav tick's
                // target). A newly opened pad's first read doesn't count.
                if last.contains_key(inst) {
                    last_used = Some(p.uuid.clone());
                }
                last.insert(*inst, st);
                changed = true;
            }
        }
        // Rebuild + publish the snapshot only when something changed, or every 2 s for the
        // battery level. Rebuilding it on every 8 ms pass (names/uuids cloned, battery queried,
        // lock taken) was ~6 % of the app's CPU on the Orange Pi with one pad connected.
        let battery_due = battery_at.elapsed() >= Duration::from_secs(2);
        if changed || battery_due {
            battery_at = std::time::Instant::now();
            let mut views: Vec<PadView> = Vec::with_capacity(open.len());
            for (inst, p) in &open {
                let Some((st, touch)) = last.get(inst).copied() else { continue };
                // Battery % (None for wired/unknown). Cheap cached getter.
                let battery = unsafe {
                    let mut pct: c_int = -1;
                    let _ = SDL_GetGamepadPowerInfo(p.ptr, &mut pct);
                    if pct >= 0 {
                        Some(pct.min(100) as u8)
                    } else {
                        None
                    }
                };
                views.push(PadView {
                    uuid: p.uuid.clone(),
                    kind: p.kind,
                    name: p.name.clone(),
                    state: st,
                    battery,
                    path: p.path.clone(),
                    touch,
                    wireless: p.wireless,
                    bt_addr: p.bt_addr,
                    player_index: unsafe { SDL_GetGamepadPlayerIndex(p.ptr) },
                });
            }
            views.sort_by(|a, b| a.uuid.cmp(&b.uuid));
            *shared.pads.lock().unwrap() = views;
        }

        if changed {
            shared.ping();
        }

        // Apply any pending rumble (the host's force-feedback), latest-wins coalesced.
        while let Ok(cmd) = rumble_rx.try_recv() {
            if cmd.nav {
                if let Some(u) = &last_used {
                    apply_rumble(&open, &RumbleCmd { guid: Some(u.clone()), nav: false, ..cmd });
                }
            } else {
                apply_rumble(&open, &cmd);
            }
        }
    }
}

/// Reconcile the open-pad map with SDL's current device list: open newly-attached pads,
/// close detached ones.
fn refresh(open: &mut HashMap<u32, OpenPad>) {
    let mut present: std::collections::HashSet<u32> = std::collections::HashSet::new();
    unsafe {
        let mut count: c_int = 0;
        let ids = SDL_GetGamepads(&mut count);
        if !ids.is_null() {
            for i in 0..count as isize {
                let id = *ids.offset(i);
                present.insert(id.0);
                if !open.contains_key(&id.0) {
                    let ptr = SDL_OpenGamepad(id);
                    if ptr.is_null() {
                        continue;
                    }
                    let guid = SDL_GetGamepadGUIDForID(id);
                    let uuid = guid_hex(&guid);
                    let (vid, pid) = vid_pid_from_sdl_guid(guid.data);
                    let kind = GamepadKind::from_vid_pid(vid, pid);
                    let name_ptr = SDL_GetGamepadName(ptr);
                    let name = if name_ptr.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(name_ptr).to_string_lossy().into_owned()
                    };
                    tracing::info!(instance = id.0, %uuid, ?kind, %name, "controllers: SDL opened pad");
                    let path_ptr = SDL_GetGamepadPath(ptr);
                    let path = (!path_ptr.is_null()).then(|| CStr::from_ptr(path_ptr).to_owned());
                    // SDL's HIDAPI drivers expose the DS4 / DualSense touchpad with both
                    // axes normalized to 0..1, Y by a per-model divisor (920 / 1070, not
                    // the raw 942 / 1080): undo exactly SDL's scale.
                    let pad_height = (SDL_GetNumGamepadTouchpads(ptr) > 0).then_some(
                        if kind == GamepadKind::Ds5 { SDL_DS5_Y_SCALE } else { SDL_DS4_Y_SCALE },
                    );
                    let wireless = SDL_GetGamepadConnectionState(ptr) == SDL_JOYSTICK_CONNECTION_WIRELESS;
                    let serial_ptr = SDL_GetGamepadSerial(ptr);
                    let bt_addr = if wireless && !serial_ptr.is_null() {
                        parse_bt_addr(&CStr::from_ptr(serial_ptr).to_string_lossy())
                    } else {
                        None
                    };
                    // Two identical pads (two DualSenses over Bluetooth, …) share one SDL
                    // GUID. Everything downstream keys pads by uuid (slot map, rumble, DS5
                    // client), so a shared key merged them into ONE forwarded pad. Give the
                    // later one a distinct, stable-ish key; the first keeps the bare GUID so
                    // its saved settings still apply.
                    let uuid = if open.values().any(|p| p.uuid == uuid) {
                        unique_uuid(&uuid, bt_addr, path.as_deref(), id.0, open)
                    } else {
                        uuid
                    };
                    open.insert(id.0, OpenPad { ptr, uuid, kind, name, path, wireless, bt_addr, pad_height });
                }
            }
            SDL_free(ids as *mut c_void);
        }
    }
    let gone: Vec<u32> = open
        .keys()
        .copied()
        .filter(|k| !present.contains(k))
        .collect();
    for k in gone {
        if let Some(p) = open.remove(&k) {
            tracing::info!(instance = k, name = %p.name, "controllers: SDL pad removed");
            unsafe { SDL_CloseGamepad(p.ptr) };
        }
    }
}

/// Read one pad's normalized [`GamepadState`]. SDL's stick Y is **down-positive**; our
/// `GamepadState` (and the host replay paths) are **up-positive**, so Y is negated here.
/// Triggers are SDL's `0..32767` → `0..255`.
unsafe fn read_state(gp: *mut SDL_Gamepad) -> GamepadState {
    let mut st = GamepadState::default();
    for (b, bit) in [
        (SDL_GAMEPAD_BUTTON_SOUTH, button::A),
        (SDL_GAMEPAD_BUTTON_EAST, button::B),
        (SDL_GAMEPAD_BUTTON_WEST, button::X),
        (SDL_GAMEPAD_BUTTON_NORTH, button::Y),
        (SDL_GAMEPAD_BUTTON_LEFT_SHOULDER, button::LB),
        (SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER, button::RB),
        (SDL_GAMEPAD_BUTTON_BACK, button::BACK),
        (SDL_GAMEPAD_BUTTON_START, button::START),
        (SDL_GAMEPAD_BUTTON_GUIDE, button::GUIDE),
        (SDL_GAMEPAD_BUTTON_LEFT_STICK, button::L3),
        (SDL_GAMEPAD_BUTTON_RIGHT_STICK, button::R3),
        (SDL_GAMEPAD_BUTTON_DPAD_UP, button::DPAD_UP),
        (SDL_GAMEPAD_BUTTON_DPAD_DOWN, button::DPAD_DOWN),
        (SDL_GAMEPAD_BUTTON_DPAD_LEFT, button::DPAD_LEFT),
        (SDL_GAMEPAD_BUTTON_DPAD_RIGHT, button::DPAD_RIGHT),
    ] {
        st.set(bit, SDL_GetGamepadButton(gp, b));
    }
    let neg = |v: i16| v.saturating_neg();
    let trig = |v: i16| ((v.max(0) as i32) >> 7).min(255) as u8;
    st.left_x = SDL_GetGamepadAxis(gp, SDL_GAMEPAD_AXIS_LEFTX);
    st.left_y = neg(SDL_GetGamepadAxis(gp, SDL_GAMEPAD_AXIS_LEFTY));
    st.right_x = SDL_GetGamepadAxis(gp, SDL_GAMEPAD_AXIS_RIGHTX);
    st.right_y = neg(SDL_GetGamepadAxis(gp, SDL_GAMEPAD_AXIS_RIGHTY));
    st.left_trigger = trig(SDL_GetGamepadAxis(gp, SDL_GAMEPAD_AXIS_LEFT_TRIGGER));
    st.right_trigger = trig(SDL_GetGamepadAxis(gp, SDL_GAMEPAD_AXIS_RIGHT_TRIGGER));
    st
}

/// Read touchpad 0's first two contacts and the pad click from SDL. `pad_height` is SDL's
/// Y divisor for this model; it turns the normalized Y back into raw units (X is 1920).
unsafe fn read_touch(gp: *mut SDL_Gamepad, pad_height: f64) -> TouchFrame {
    let mut t = TouchFrame::default();
    let n = SDL_GetNumGamepadTouchpadFingers(gp, 0).clamp(0, 2);
    for i in 0..n {
        let (mut down, mut x, mut y, mut pressure) = (false, 0f32, 0f32, 0f32);
        if SDL_GetGamepadTouchpadFinger(gp, 0, i, &mut down, &mut x, &mut y, &mut pressure) {
            t.fingers[i as usize] = finger_from_normalized(down, x, y, pad_height);
        }
    }
    t.click = SDL_GetGamepadButton(gp, SDL_GAMEPAD_BUTTON_TOUCHPAD);
    t
}

/// Drive one rumble command onto the right open pad: the GUID-matched pad (exact pad the
/// host addressed) first, else the `slot`-th open pad (stable by uuid).
fn apply_rumble(open: &HashMap<u32, OpenPad>, cmd: &RumbleCmd) {
    let target = cmd
        .guid
        .as_deref()
        .and_then(|g| open.values().find(|p| p.uuid == g))
        .or_else(|| {
            let mut pads: Vec<&OpenPad> = open.values().collect();
            pads.sort_by(|a, b| a.uuid.cmp(&b.uuid));
            pads.into_iter().nth(cmd.slot as usize)
        });
    let Some(pad) = target else {
        tracing::debug!(slot = cmd.slot, guid = ?cmd.guid, pads = open.len(), "rumble: no SDL pad for slot");
        return;
    };
    // The DualSense passthrough (`ds5::client`) drives this pad over raw HID: a second
    // writer fights it over the light bar and the Bluetooth sequence (`ds5/hid.rs`). Its
    // vibration test goes through the passthrough instead.
    if ds5_override(pad.path.as_ref()).is_some() {
        if cmd.test {
            crate::ds5::client::request_test_pulse(&pad.uuid);
        }
        return;
    }
    if let Some([r, g, b]) = cmd.led {
        let ok = unsafe { SDL_SetGamepadLED(pad.ptr, r, g, b) };
        tracing::debug!(name = %pad.name, r, g, b, ok, "SDL_SetGamepadLED");
        return;
    }
    // SDL takes 16-bit magnitudes; our wire carries 8-bit per motor → scale up.
    // Apply THIS pad's vibration-strength setting (level/3: off=×0, weak=×1/3, medium=×2/3,
    // strong=×1). "off" stops the motors outright (×0 → SDL_RumbleGamepad(0,0)).
    // A disabled pad neither forwards input nor rumbles: level 0, so the host's stop (and
    // any later command) still reaches SDL and ends a rumble already running.
    let lvl = if is_controller_disabled(&pad.uuid) {
        0
    } else {
        rumble_level_for(&pad.uuid)
    };
    let low = (((cmd.large as u32) << 8) * lvl / 3) as u16;
    let high = (((cmd.small as u32) << 8) * lvl / 3) as u16;
    let ok = unsafe { SDL_RumbleGamepad(pad.ptr, low, high, cmd.dur_ms.unwrap_or(RUMBLE_MS)) };
    tracing::debug!(slot = cmd.slot, name = %pad.name, large = cmd.large, small = cmd.small, lvl, ok, "rumble: SDL_RumbleGamepad");
}

/// A key for a pad whose SDL GUID `base` another open pad already uses: `base-<tag>`, the
/// tag from the Bluetooth address, else a hash of the HID path, else the SDL instance id.
fn unique_uuid(
    base: &str,
    bt_addr: Option<u64>,
    path: Option<&CStr>,
    instance: u32,
    open: &HashMap<u32, OpenPad>,
) -> String {
    let tag = match (bt_addr, path) {
        (Some(a), _) => format!("{a:012x}"),
        (None, Some(p)) => {
            // FNV-1a over the lowercased path: stable for the same port across runs.
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in p.to_bytes() {
                h = (h ^ b.to_ascii_lowercase() as u64).wrapping_mul(0x0100_0000_01b3);
            }
            format!("{h:016x}")
        }
        (None, None) => format!("i{instance}"),
    };
    let key = format!("{base}-{tag}");
    if open.values().any(|p| p.uuid == key) {
        format!("{base}-i{instance}")
    } else {
        key
    }
}

/// Lowercase-hex of an SDL GUID's 16 bytes — the stable device key (matches gilrs `uuid()`).
fn guid_hex(g: &SDL_GUID) -> String {
    g.data.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod ds5_tests {
    use super::*;

    #[test]
    fn ds5_report_maps_like_sdl() {
        let mut r = [0u8; 64];
        r[0] = 0x01;
        r[1..5].copy_from_slice(&[128, 0, 255, 128]);
        r[5] = 10;
        r[6] = 200;
        r[8] = 0x20 | 0x02; // cross + d-pad right
        r[9] = 0x20; // options
        r[10] = 0x01; // PS
        let st = ds5_usb_to_state(&r);
        assert_eq!(st.left_x, 0);
        assert!(st.left_y > 30_000, "stick pushed up = up-positive");
        assert!(st.right_x > 30_000);
        assert_eq!((st.left_trigger, st.right_trigger), (10, 200));
        assert!(st.is_pressed(button::A) && st.is_pressed(button::DPAD_RIGHT));
        assert!(st.is_pressed(button::START) && st.is_pressed(button::GUIDE));
        assert!(!st.is_pressed(button::DPAD_UP) && !st.is_pressed(button::B));
        r[8] = 0x08; // hat released
        assert_eq!(ds5_usb_to_state(&r).buttons & (button::DPAD_UP | button::DPAD_DOWN), 0);
    }
}

/// A Bluetooth address from a pad serial: 12 hex digits, with or without `:` / `-`
/// ("a0:5a:5c:12:34:56", "a05a5c123456"). Anything else (a USB serial) = None.
pub fn parse_bt_addr(serial: &str) -> Option<u64> {
    let hex: String = serial.chars().filter(|c| *c != ':' && *c != '-').collect();
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = u64::from_str_radix(&hex, 16).ok()?;
    (v != 0).then_some(v)
}

#[cfg(test)]
mod bt_addr_tests {
    use super::parse_bt_addr;

    #[test]
    fn parses_mac_forms_and_rejects_other_serials() {
        assert_eq!(parse_bt_addr("a0:5a:5c:12:34:56"), Some(0xa05a5c123456));
        assert_eq!(parse_bt_addr("A05A5C123456"), Some(0xa05a5c123456));
        assert_eq!(parse_bt_addr("00:00:00:00:00:00"), None);
        assert_eq!(parse_bt_addr("3032363030"), None);
        assert_eq!(parse_bt_addr(""), None);
    }
}
