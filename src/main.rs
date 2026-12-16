//! ZTab: a Windows-style Alt+Tab (Option+Tab) window switcher for macOS.
//!
//! Hold Option, press Tab to open the switcher showing every window (grouped by app),
//! keep pressing Tab / Shift+Tab (or arrows) to move, release Option to switch.
//! Click a tile with the mouse while holding Option to switch to it. Esc cancels.
//! Option+` opens the switcher for the frontmost app's windows only.
//!
//! Main-thread rule: nothing on the main thread may wait on another app, make an Accessibility
//! call, capture the screen or touch the disk. The keyboard event tap runs on its own
//! `ztab-tap` thread and queues its events to the main queue, so a busy main thread never holds
//! the keyboard; it only delays ZTab's reaction. The window list comes from the persistent
//! [`model::WindowModel`] (fed by background threads), thumbnails and icons load on background
//! queues, focusing runs on the [`windows::Focuser`] threads and the log is written by a logger
//! thread. A [`sysstate::StallDetector`] logs every main-thread stall. Background work
//! (first thumbnails, thumbnail cache clean-up, the model's safety-net rescans) pauses while
//! nobody can see the screen or the user is away, and the periodic timers slow down meanwhile.

mod health;
mod hotkey;
mod model;
mod reopen;
mod settings;
mod settings_window;
mod setup;
mod setup_window;
mod sysstate;
mod thumbs;
mod ui;
mod windows;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::rc::Rc;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchTime, GlobalQueueIdentifier};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSImage, NSMenu, NSMenuDelegate, NSMenuItem,
    NSStatusBar, NSStatusItem, NSVariableStatusItemLength, NSWorkspace,
    NSWorkspaceScreensDidSleepNotification, NSWorkspaceScreensDidWakeNotification,
    NSWorkspaceSessionDidBecomeActiveNotification, NSWorkspaceSessionDidResignActiveNotification,
};
use objc2_core_foundation::{CFAbsoluteTimeGetCurrent, CFRunLoop, CFRunLoopTimer, kCFRunLoopCommonModes};
use objc2_foundation::{NSDistributedNotificationCenter, NSNotification, NSNotificationName, NSOperationQueue, NSString, NSTimer};

use hotkey::{Binding, Hotkey, HotkeyEvent, HotkeyHandle, Mods, Which};
use model::{ModelEvent, OwnWindow, Snapshot, WindowModel};
use settings::{FirstLaunch, LoginApplied, Paths, Record, Settings, Writer};
use settings_window::{MsgKind, SettingsEvent, SettingsWindow};
use setup::{GrantAction, Perm, Polled, Primary};
use setup_window::{SetupEvent, SetupWindow};
use sysstate::{Activity, IconPrefetcher, SecureInput, StallDetector};
use thumbs::Thumbnailer;
use ui::{Switcher, Tile};
use windows::{FocusStage, Focuser, WinInfo};

/// Thumbnails are captured to fit this many points (2x pixels) — about the largest tile size.
const THUMB_MAX_W: f64 = 300.0;
const THUMB_MAX_H: f64 = 190.0;
/// Period of the activity tick: the pause decision (screen locked, user idle), dropping the
/// thumbnails of windows that are gone and capturing windows that have none.
const ACTIVITY_EVERY_S: f64 = 2.0;
/// First thumbnails (windows that have none) started per activity tick.
const FIRST_CAPTURE_BUDGET: usize = 3;
/// When the panel appears, windows whose thumbnail is missing or older than this are captured
/// (a quick tap that never shows the panel captures nothing).
const SHOW_CAPTURE_MAX_AGE: Duration = Duration::from_secs(3);
/// Timer slack macOS may use to coalesce ZTab's periodic wake-ups with others.
const TIMER_TOLERANCE_S: f64 = 0.5;
/// Watchdog period while ZTab runs normally.
const WATCHDOG_EVERY_S: f64 = 1.5;
/// While background work is paused, one timer does the watchdog and the activity read: every
/// `IDLE_TICK_S` while the user is idle (any ⌥Tab resumes at once), every `SCREEN_OFF_TICK_S`
/// while the screen is off (locked, displays asleep, session switched out), which notifications
/// normally end before the next tick.
const IDLE_TICK_S: f64 = 10.0;
const SCREEN_OFF_TICK_S: f64 = 30.0;
/// A window that became current is captured this long afterwards (unless a fresh thumbnail
/// exists), so a window minimized while focused (Cmd+M, no FocusLeft) still has a real image.
const FOCUSED_CAPTURE_AFTER: Duration = Duration::from_millis(1000);
const FOCUSED_CAPTURE_MAX_AGE: Duration = Duration::from_secs(3);
/// Main-thread stall detector: a unit of main-thread work longer than this is a stall. The
/// summary interval can be changed with `--stall-summary-s`; `--stall-period-ms` adds the probe
/// mode (see `sysstate::StallDetector`).
const STALL_THRESHOLD_MS: u64 = 50;
const STALL_SUMMARY_S: u64 = 600;
/// Status-bar symbols: normal, and while secure input keeps ⌥Tab from reaching ZTab.
const SYMBOL_NORMAL: &str = "rectangle.on.rectangle";
const SYMBOL_SECURE: &str = "lock.rectangle.on.rectangle";
/// The status menu item that opens the Set up window.
const SETUP_MENU_TITLE: &str = "Set Up ZTab…";
/// The Set up window's line, and the Settings window's message, after ZTab turned its login item
/// on at its first launch, or could not (see `State::first_launch_login`). The Set up line is one
/// line of the window's width; the Settings message (two lines) adds the error.
const LOGIN_NOTE_SETUP: &str = "ZTab will also start when you log in. To turn that off: ZTab's menu-bar icon → Settings…";
const LOGIN_NOTE_SETTINGS: &str = "ZTab turned this on at its first launch. Untick it to stop ZTab starting at login.";
const LOGIN_NOTE_SETUP_FAILED: &str = "ZTab could not turn on start at login; it tries again at its next launch.";

/// What the first-launch rule did with the login item in this run, shown until the user changes
/// the box (see `State::show_login_note`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum LoginNote {
    #[default]
    None,
    /// The login item was turned on.
    TurnedOn,
    /// The agent could not be written (the error): it stays off and the next launch tries again.
    Failed(String),
}

impl LoginNote {
    /// The Set up window's line.
    fn setup(&self) -> (&'static str, MsgKind) {
        match self {
            LoginNote::None => ("", MsgKind::Info),
            LoginNote::TurnedOn => (LOGIN_NOTE_SETUP, MsgKind::Info),
            LoginNote::Failed(_) => (LOGIN_NOTE_SETUP_FAILED, MsgKind::Error),
        }
    }

    /// The Settings window's message.
    fn settings(&self) -> (String, MsgKind) {
        match self {
            LoginNote::None => (String::new(), MsgKind::Info),
            LoginNote::TurnedOn => (LOGIN_NOTE_SETTINGS.to_string(), MsgKind::Info),
            LoginNote::Failed(e) => {
                (format!("ZTab could not turn on start at login by itself ({e}). It tries again at its next launch."), MsgKind::Error)
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Logging (written by a logger thread; the caller only stamps the time and queues the line)
// ---------------------------------------------------------------------------------------------

/// When the log reaches this size it is moved to `ztab.log.1` (replacing the previous one).
const LOG_MAX_BYTES: u64 = 1024 * 1024;

enum LogMsg {
    Line(f64, String),
    Flush(mpsc::SyncSender<()>),
}

fn log_path() -> String {
    std::env::var("HOME").unwrap_or_default() + "/Library/Logs/ztab.log"
}

fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn write_log_line(ts: f64, msg: &str) {
    let path = log_path();
    if std::fs::metadata(&path).map(|m| m.len() >= LOG_MAX_BYTES).unwrap_or(false) {
        let _ = std::fs::rename(&path, format!("{path}.1"));
    }
    // One write(2) per line on an O_APPEND file: a second ZTab process (a reopen request, a
    // takeover) logs at the same time, and `writeln!` on an unbuffered File issues one write
    // per formatted piece, which interleaved the two processes' lines.
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let line = format!("[{ts:.3}] {msg}\n");
        let _ = f.write_all(line.as_bytes());
    }
}

fn logger() -> &'static mpsc::Sender<LogMsg> {
    static TX: OnceLock<mpsc::Sender<LogMsg>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<LogMsg>();
        let spawned = std::thread::Builder::new().name("ztab-log".into()).spawn(move || {
            while let Ok(m) = rx.recv() {
                match m {
                    LogMsg::Line(ts, s) => write_log_line(ts, &s),
                    LogMsg::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        if spawned.is_err() {
            write_log_line(now_secs(), "logger thread failed to start; logging synchronously");
        }
        tx
    })
}

/// Queue one log line (any thread). The timestamp is taken here, at the call.
fn log(msg: &str) {
    let ts = now_secs();
    if logger().send(LogMsg::Line(ts, msg.to_string())).is_err() {
        write_log_line(ts, msg);
    }
    if std::env::var_os("ZTAB_STDERR").is_some() {
        eprintln!("{msg}");
    }
}

/// Wait (at most `timeout`) until every queued line is written. Call before exiting.
fn log_flush(timeout: Duration) {
    let (tx, rx) = mpsc::sync_channel(1);
    if logger().send(LogMsg::Flush(tx)).is_ok() {
        let _ = rx.recv_timeout(timeout);
    }
}

fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// When this process started (unix seconds, from the kernel), for the launch timeline.
fn process_start_secs() -> Option<f64> {
    static START: OnceLock<Option<f64>> = OnceLock::new();
    *START.get_or_init(|| {
        // SAFETY: proc_bsdinfo is plain old data; proc_pidinfo fills at most `size` bytes of it.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let n = unsafe {
            libc::proc_pidinfo(std::process::id() as i32, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        (n == size).then(|| info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6)
    })
}

/// Milliseconds since this process started ("?" when unknown), for launch log lines.
fn since_launch(at_unix: f64) -> String {
    process_start_secs().map(|s| format!("{:.0}", (at_unix - s) * 1000.0)).unwrap_or_else(|| "?".into())
}

/// Unix time of an `Instant` taken earlier (for the launch timeline).
fn unix_of(t: Instant) -> f64 {
    now_secs() - t.elapsed().as_secs_f64()
}

fn after_on_main(delay: Duration, f: impl FnOnce() + Send + 'static) {
    let when = DispatchTime::try_from(delay).unwrap_or(DispatchTime::NOW);
    let _ = DispatchQueue::main().after(when, f);
}

/// Main thread: run `f` on the main thread after `delay`, on time. `after_on_main` goes through
/// GCD, which lets a timer fire up to a tenth of its delay late to coalesce wake-ups (3–7 ms for
/// the 120 ms show delay); this is a main run-loop timer with no tolerance, in the common modes
/// (like the main queue).
fn after_on_main_exact(delay: Duration, f: impl FnOnce() + 'static) {
    let cell = RefCell::new(Some(f));
    let block = RcBlock::new(move |_t: *mut CFRunLoopTimer| {
        if let Some(f) = cell.borrow_mut().take() {
            f();
        }
    });
    let Some(rl) = CFRunLoop::main() else { return };
    // SAFETY: default allocator, a valid block (the timer copies it), a one-shot timer.
    let timer = unsafe { CFRunLoopTimer::with_handler(None, CFAbsoluteTimeGetCurrent() + delay.as_secs_f64(), 0.0, 0, 0, Some(&block)) };
    let Some(timer) = timer else { return };
    // SAFETY: zero tolerance is valid; kCFRunLoopCommonModes is a valid static.
    unsafe {
        timer.set_tolerance(0.0);
        rl.add_timer(Some(&timer), kCFRunLoopCommonModes);
    }
}

// ---------------------------------------------------------------------------------------------
// Switcher state
// ---------------------------------------------------------------------------------------------

struct State {
    mtm: MainThreadMarker,
    switcher: Switcher,
    thumbs: Thumbnailer,
    /// Since when each window has been on screen (see [`first_captures`]).
    on_screen_since: RefCell<HashMap<u32, Instant>>,
    icons: IconPrefetcher,
    /// Started once Accessibility is granted (or right away for the diagnostics modes).
    model: RefCell<Option<Rc<WindowModel>>>,
    model_ready_logged: Cell<bool>,
    /// "first ⌥Tab usable" was logged.
    usable_logged: Cell<bool>,
    /// Windows currently offered by the switcher (same order as the tiles).
    wins: RefCell<Vec<WinInfo>>,
    /// Tiles built for the current session but not shown yet (show is delayed).
    pending_tiles: RefCell<Option<Vec<Tile>>>,
    /// Tile indices whose app icon was not loaded yet when the session opened.
    icon_missing: RefCell<HashSet<usize>>,
    selected: Cell<usize>,
    /// MRU order of `wins` (indices), for the capture order when the panel appears.
    mru_order: RefCell<Vec<usize>>,
    /// Bumped every time a session opens or ends; stale async work compares against it.
    generation: Cell<u64>,
    /// True between Open and Commit/Cancel.
    active: Cell<bool>,
    /// When the current session opened (for the "panel shown" latency), and how long its Open
    /// waited between the event tap and the main thread.
    opened_at: Cell<Option<Instant>>,
    open_tap_ms: Cell<Option<f64>>,
    /// Thumbnails that landed while the current session's panel was up: (wid, ms after the
    /// Open), for the `panel hidden` line.
    session_landed: RefCell<Vec<(u32, f64)>>,
    /// The event tap (on its own `ztab-tap` thread) once installed, and whether an install is
    /// under way.
    hk_handle: Cell<Option<HotkeyHandle>>,
    hk_installing: Cell<bool>,
    /// Tap events handled here so far (compared with the tap's count by the watchdog).
    hk_handled: Cell<u64>,
    /// Tap session number of the current switcher session.
    tap_session: Cell<u64>,
    menu: RefCell<Option<MenuParts>>,
    install_failed_logged: Cell<bool>,
    /// Secure input state last shown in the menu (`None` = off).
    secure: RefCell<Option<SecureInput>>,
    /// Run-loop stall detector, plus the probe one with `--stall-period-ms`.
    stall: RefCell<Vec<StallDetector>>,
    /// Window switching (off the main thread).
    focuser: Focuser,
    /// Why background work is paused (None: running). See `update_pause`.
    paused: Cell<Option<&'static str>>,
    /// The current pause had a screen-off reason at some point (resuming rescans every app).
    pause_rescan: Cell<bool>,
    /// Latest session activity applied, and the slot the background reads fill.
    activity: Cell<Activity>,
    activity_slot: Arc<Mutex<ActivitySlot>>,
    /// The periodic timers and how they are set up (see `schedule_timers`).
    timers: RefCell<Vec<Retained<NSTimer>>>,
    timer_mode: Cell<Option<TimerMode>>,
    /// From NSWorkspace notifications.
    displays_asleep: Cell<bool>,
    session_active: Cell<bool>,
    /// Idle time after which background work pauses (`--idle-pause-s`, default 120 s).
    idle_limit_s: Cell<f64>,
    /// Last time the user opened the switcher (counts as input for the idle pause).
    user_active_at: Cell<Option<Instant>>,
    ws_observers: RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
    /// The settings in effect (the show delay is read at every Open; the shortcuts live in the
    /// tap, see `apply_settings`), where they are stored, and the thread that writes them.
    settings: RefCell<Settings>,
    paths: Paths,
    writer: Writer,
    /// The Settings window, built the first time it is opened, then kept.
    settings_win: RefCell<Option<Rc<SettingsWindow>>>,
    /// Start-at-login state last read from the agent file (None: not read yet).
    login_state: RefCell<Option<settings::LoginState>>,
    /// What the first-launch rule did with the login item at this launch (turned it on, or could
    /// not), until the user changes the box: the Set up and Settings windows say so (see
    /// `show_login_note`).
    login_note: RefCell<LoginNote>,
    /// The "Set up ZTab" window, built the first time it is shown, then kept.
    setup_win: RefCell<Option<Rc<SetupWindow>>>,
    /// ZTab's windows that were closed (Settings, Set up) and not shown since: never listed in
    /// the switcher, whatever AppKit's visibility says while a close is under way (a key change
    /// can arrive in the middle of it).
    own_closed: Cell<[bool; 2]>,
    setup: RefCell<SetupCtl>,
    /// The health check run when ZTab is opened by hand (see `health_check`).
    health: RefCell<HealthCtl>,
    /// The Settings window shows a health status: the login state read afterwards does not
    /// replace it with its warning (the status says it). Until the window closes.
    status_shown: Cell<bool>,
    /// When the window model was started (the health check notes a model not ready for long).
    model_started_at: Cell<Option<Instant>>,
}

/// What started a health check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trigger {
    /// A launch by hand (or after a health restart).
    Launch,
    /// The reopen event: the user opened this same copy again (Finder, Spotlight, `open`).
    Reopen,
    /// A second process (pid) asked through the socket: the same binary, or one that asked this
    /// one to stay (right after login, or a ZTab that lost its lock file handing over).
    Request(i32),
}

/// The health check's state (see `State::health_check`).
#[derive(Default)]
struct HealthCtl {
    /// A check is under way; `again` asks for another once it is done.
    running: bool,
    again: Option<Trigger>,
    /// The check under way shows its result even when all is well (one trigger was not quiet;
    /// see `health::Feedback`).
    show: bool,
    /// Re-runs while the tap was being installed.
    tap_waits: u32,
    /// This process comes from a health restart (its reason): no second restart for the tap.
    restarted_for: Option<String>,
    /// What this launch did that the first status shows (a takeover, a health restart).
    launch_notes: Vec<String>,
    /// `--inject-health tap` (tests): the tap counts as not responding.
    inject_tap: bool,
}

/// The Set up window's state (see `setup.rs`).
#[derive(Default)]
struct SetupCtl {
    /// "Grant…" clicks in this run: Accessibility, Screen Recording.
    clicks: [u32; 2],
    /// The newest status check (off the main thread, about every second while the window is
    /// open); when the window opens, what this process knows without asking (`setup_known`).
    last: Option<Polled>,
    /// A status check arrived since the window opened (`last` is from this opening).
    checked: bool,
    /// Screen Recording as this process saw it at launch (a later grant needs a restart).
    screen_at_launch: bool,
    /// Accessibility as this process saw it at launch.
    ax_at_launch: bool,
    /// This process comes from a setup restart made after Screen Recording was seen granted: it
    /// does not restart itself for Screen Recording again (see `setup::should_auto_restart`).
    restart_saw_screen: bool,
    /// The status checks' stop flag, while they run.
    poll_stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// The first check since the window opened was logged (later ones only when they differ).
    poll_logged: bool,
    /// The app in front before the window opened (the focus goes back to it when the window
    /// closes and there is no window model to pick the most recent window).
    prev_front: Option<i32>,
    /// A restart is under way.
    restarting: bool,
    /// Accessibility was granted while the window was open and the tap is not live yet.
    await_tap: bool,
}

thread_local! {
    static STATE: OnceCell<Rc<State>> = const { OnceCell::new() };
}

/// Session activity read on a background queue, for the main thread.
#[derive(Default)]
struct ActivitySlot {
    /// The newest read not applied yet.
    latest: Option<Activity>,
    /// What the main thread last applied, and the idle limit (to tell whether a read changes the
    /// pause decision).
    applied: Activity,
    idle_limit_s: f64,
}

impl ActivitySlot {
    /// Whether `a` may change the pause decision against what was applied.
    fn decisive(&self, a: &Activity) -> bool {
        let idle = |x: &Activity| x.idle_s >= self.idle_limit_s;
        a.locked != self.applied.locked || a.off_console != self.applied.off_console || idle(a) != idle(&self.applied)
    }
}

/// How the periodic timers run (see `State::schedule_timers`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimerMode {
    /// Watchdog every 1.5 s, refresh every 2 s.
    Normal,
    /// Paused, user idle: one combined tick every `IDLE_TICK_S`.
    Idle,
    /// Paused, screen off: one combined tick every `SCREEN_OFF_TICK_S`.
    ScreenOff,
}

fn state() -> Option<Rc<State>> {
    STATE.with(|s| s.get().cloned())
}

/// Keep the windows `keep` accepts; returns (windows, current, mru) re-indexed.
fn filter_snapshot(snap: Snapshot, keep: impl Fn(&WinInfo) -> bool) -> (Vec<WinInfo>, Option<usize>, Vec<usize>) {
    let mut map: Vec<Option<usize>> = vec![None; snap.windows.len()];
    let mut out = Vec::with_capacity(snap.windows.len());
    for (i, w) in snap.windows.into_iter().enumerate() {
        if keep(&w) {
            map[i] = Some(out.len());
            out.push(w);
        }
    }
    let current = snap.current.and_then(|c| map[c]);
    let mru = snap.mru.iter().filter_map(|&i| map[i]).collect();
    (out, current, mru)
}

/// Which window a session preselects, stepping through the switcher's own order (windows grouped
/// by app: the current app's windows first, most recent first with its minimized ones last, then
/// the other apps by their first window, i.e. their most recent open window; see
/// `model::order_mru`). Without Shift: the window
/// after the current one, so ⌥Tab goes through the current app's other windows before it reaches
/// the next app; with Shift: the one before it (wrapping to the last). With no current window
/// (desktop focus, or ⌥` in an app whose focused window is not listed): the first (Shift: the
/// last).
fn initial_selection(current: Option<usize>, n: usize, reverse: bool) -> Option<usize> {
    if n == 0 {
        return None;
    }
    Some(match (current, reverse) {
        (Some(c), false) => (c + 1) % n,
        (Some(c), true) => (c + n - 1) % n,
        (None, false) => 0,
        (None, true) => n - 1,
    })
}

impl State {
    fn model(&self) -> Option<Rc<WindowModel>> {
        self.model.borrow().clone()
    }

    /// Close the tap's session `session` (unless the tap has opened a newer one meanwhile).
    fn close_tap(&self, session: u64) {
        if let Some(h) = self.hk_handle.get() {
            h.close_session(session);
        }
    }

    /// Start the window model (once). Needs Accessibility to see anything but the CG list.
    fn ensure_model(&self, force: bool) {
        if self.model.borrow().is_some() || !(force || windows::ax_trusted()) {
            return;
        }
        self.adopt_model(WindowModel::start(self.mtm));
    }

    /// Take over a started window model (main() starts it before AppKit when it can).
    fn adopt_model(&self, m: Rc<WindowModel>) {
        if self.model.borrow().is_some() {
            return;
        }
        m.set_event_sink(Box::new(|e| {
            if let Some(st) = state() {
                st.on_model_event(e);
            }
        }));
        m.set_paused(self.paused.get().is_some(), false);
        *self.model.borrow_mut() = Some(m);
        self.model_started_at.set(Some(Instant::now()));
        log("window model started");
        // ZTab's windows already open (the Set up window, when Accessibility was granted while it
        // was open) are listed from now on.
        self.update_own_windows();
        self.schedule_timers();
        self.poll_model_ready(Instant::now());
    }

    /// Log once when the model has scanned every app, then prefetch every app icon.
    fn poll_model_ready(&self, started: Instant) {
        let Some(m) = self.model() else { return };
        self.check_usable();
        if m.ready() {
            self.model_ready_logged.set(true);
            let snap = m.snapshot();
            let pids: Vec<i32> = snap.windows.iter().map(|w| w.pid).collect();
            self.icons.prefetch(pids);
            log(&format!(
                "model ready after {:.0} ms ({} ms after process start): {} windows; {}",
                ms_since(started),
                since_launch(now_secs()),
                snap.windows.len(),
                m.stats()
            ));
            return;
        }
        if started.elapsed() > Duration::from_secs(30) {
            log(&format!("model not ready after 30 s: {}", m.stats()));
            self.model_ready_logged.set(true);
            return;
        }
        // Fine-grained during start-up (a cheap check under one lock), so the icons prefetch and
        // the log line are not held back by the poll.
        let every = if started.elapsed() < Duration::from_secs(2) { 5 } else { 50 };
        after_on_main(Duration::from_millis(every), move || {
            if let Some(st) = state() {
                st.poll_model_ready(started);
            }
        });
    }

    /// Log once when ⌥Tab first works: the tap is installed, the main thread runs, and the window
    /// model has a window list (with only some apps scanned so far, the switcher already lists
    /// every window from it).
    fn check_usable(&self) {
        if self.usable_logged.get() || self.hk_handle.get().is_none() || !self.model().is_some_and(|m| m.has_window_list()) {
            return;
        }
        self.usable_logged.set(true);
        log(&format!("first ⌥Tab usable {} ms after process start (tap live, main thread running, window list ready)", since_launch(now_secs())));
    }

    /// Start a switcher session. Returns false if there is nothing to show. `tap_ms`: how long the
    /// Open waited between the event tap and this call, for the log.
    fn open(&self, reverse: bool, same_app: bool, tap_ms: Option<f64>) -> bool {
        let t0 = Instant::now();
        let Some(model) = self.model() else {
            log("open: window model not running (Accessibility not granted?)");
            return false;
        };
        let gen_ = self.generation.get() + 1;
        self.generation.set(gen_);

        let snap = model.snapshot();
        let t_list = ms_since(t0);
        let active_pid = snap.active_pid.or_else(|| snap.current.map(|c| snap.windows[c].pid));
        let (list, current, mru) = if same_app {
            filter_snapshot(snap, |w| Some(w.pid) == active_pid)
        } else {
            filter_snapshot(snap, |_| true)
        };
        let Some(sel) = initial_selection(current, list.len(), reverse) else {
            log(&format!("open: no windows (same_app={same_app} active_pid={active_pid:?})"));
            return false;
        };

        let mut group = 0usize;
        let mut tiles = Vec::with_capacity(list.len());
        let mut missing = HashSet::new();
        for (i, w) in list.iter().enumerate() {
            if i > 0 && list[i - 1].pid != w.pid {
                group += 1;
            }
            let tile = self.make_tile(w, group, false);
            if tile.icon.is_none() {
                missing.insert(i);
            }
            tiles.push(tile);
        }

        // No capture here: a quick tap (the common case) never shows the panel, and its switch
        // must not compete with captures. `show_now` captures what is stale. The tile labels are
        // rendered off the main thread during the show delay (only those not cached).
        let t_labels = Instant::now();
        let labels = self.switcher.prefetch_labels(&tiles);
        let labels_ms = ms_since(t_labels);
        let mru_wids: Vec<String> = mru.iter().map(|&i| list[i].wid.to_string()).collect();
        let order_wids: Vec<String> = list.iter().map(|w| w.wid.to_string()).collect();
        let tap = tap_ms.map(|ms| format!(" tap_to_main_ms={ms:.1}")).unwrap_or_default();
        let delay = self.settings.borrow().show_delay_ms;
        log(&format!(
            "open: {} windows, current={current:?} selected={sel} wid={} (reverse={reverse}, same_app={same_app}) \
             active_pid={active_pid:?} mru={} order={} delay_ms={delay} list_ms={t_list:.2} labels_queued={labels} \
             labels_ms={labels_ms:.2} total_ms={:.2}{tap}",
            list.len(),
            list[sel].wid,
            mru_wids.join(","),
            order_wids.join(","),
            ms_since(t0)
        ));
        *self.wins.borrow_mut() = list;
        *self.pending_tiles.borrow_mut() = Some(tiles);
        *self.icon_missing.borrow_mut() = missing;
        self.selected.set(sel);
        self.active.set(true);
        self.schedule_timers();
        self.opened_at.set(Some(t0));
        self.open_tap_ms.set(tap_ms);
        self.session_landed.borrow_mut().clear();
        self.mru_order.replace(mru);

        // Show after the delay (Settings: 0-300 ms, default 120) so a quick Option+Tab just
        // flips windows; 0 shows it at once.
        if delay == 0 {
            self.show_now();
        } else {
            after_on_main_exact(Duration::from_millis(delay), move || {
                if let Some(st) = state()
                    && st.generation.get() == gen_
                {
                    st.show_now();
                }
            });
        }
        true
    }

    /// Launch: draw the panel once, invisibly, with the current windows (before the stall
    /// detector starts), so the first ⌥Tab does not pay the one-time setup (measured 80 ms of
    /// main-thread time on the first show otherwise).
    fn warm_up_panel(&self) {
        let Some(m) = self.model() else { return };
        if self.active.get() {
            return;
        }
        let t = Instant::now();
        let snap = m.snapshot();
        // Windows without a thumbnail yet get a placeholder bitmap, so the image path is warmed.
        let mut group = 0usize;
        let mut tiles: Vec<Tile> = Vec::with_capacity(snap.windows.len());
        for (i, w) in snap.windows.iter().enumerate() {
            if i > 0 && snap.windows[i - 1].pid != w.pid {
                group += 1;
            }
            tiles.push(self.make_tile(w, group, true));
        }
        let n = tiles.len();
        self.switcher.warm_up(tiles);
        log(&format!(
            "panel warm-up: {n} tiles, {:.1} ms (draw {:.1} ms; {})",
            ms_since(t),
            self.switcher.take_max_draw_ms(),
            self.switcher.layer_info()
        ));
        after_on_main(Duration::from_millis(200), || {
            if let Some(st) = state() {
                st.switcher.end_warm_up();
            }
        });
    }

    fn show_now(&self) {
        if !self.active.get() {
            return;
        }
        let Some(tiles) = self.pending_tiles.borrow_mut().take() else { return };
        let has_thumb: Vec<bool> = tiles.iter().map(|t| t.thumbnail.is_some()).collect();
        let t_show = Instant::now();
        self.switcher.show(tiles, self.selected.get());
        let show_ms = ms_since(t_show);
        self.capture_for_panel();
        // Panel frame in CG (top-left origin) coordinates, for diagnostics / e2e tests.
        let f = self.switcher.panel().frame();
        let primary_h = objc2_app_kit::NSScreen::screens(self.mtm).firstObject().map(|s| s.frame().size.height).unwrap_or(0.0);
        let (px, py) = (f.origin.x, primary_h - f.origin.y - f.size.height);
        let centers: Vec<String> = {
            let wins = self.wins.borrow();
            self.switcher
                .layout()
                .tiles
                .iter()
                .zip(wins.iter())
                .zip(has_thumb.iter())
                .map(|((r, w), t)| format!("{}:{:.0},{:.0}:{}", w.wid, px + r.cx(), py + r.cy(), u8::from(*t)))
                .collect()
        };
        let after = self.opened_at.get().map(ms_since).unwrap_or(0.0);
        log(&format!(
            "panel shown: cg_frame={} {} {} {} open_to_show_ms={after:.1} show_ms={show_ms:.1} ({}) thumbs={}/{} tiles={}",
            px,
            py,
            f.size.width,
            f.size.height,
            self.switcher.last_show_breakdown(),
            has_thumb.iter().filter(|t| **t).count(),
            has_thumb.len(),
            centers.join(";")
        ));
        // How long the main thread stays busy after ordering the panel in (the rest of this unit
        // of work, Core Animation's commit with the panel's first draw, anything queued behind),
        // whatever the stall threshold: the panel is on screen at the end of it.
        let (opened, tap_ms, delay) = (self.opened_at.get(), self.open_tap_ms.get(), self.settings.borrow().show_delay_ms);
        sysstate::when_main_idle(t_show, move |busy, longest| {
            let key = opened.map(|t| ms_since(t) + tap_ms.unwrap_or(0.0));
            let key = key.map(|k| format!(" key_to_settled_ms={k:.1} (after the {delay} ms delay: {:.1})", k - delay as f64)).unwrap_or_default();
            log(&format!("panel settled: main thread busy {busy:.1} ms after ordering it in (longest unit {longest:.1} ms){key}"));
        });
    }

    /// The panel is visible: capture, in the background, the windows whose thumbnail is missing
    /// or older than `SHOW_CAPTURE_MAX_AGE`: the selected one first, then in MRU order. Minimized
    /// windows and windows of hidden apps are skipped (they cannot be captured; their image is
    /// the one taken when they lost focus), and so are dialogs; windows that failed recently back
    /// off.
    fn capture_for_panel(&self) {
        let gen_ = self.generation.get();
        let wins = self.wins.borrow();
        let sel = self.selected.get();
        let order = self.mru_order.borrow();
        let wids = panel_captures(&wins, &order, sel);
        self.thumbs.capture_stale(wids, Some(SHOW_CAPTURE_MAX_AGE), THUMB_MAX_W, THUMB_MAX_H, gen_, |g, wid, img| {
            if let Some(st) = state() {
                st.on_thumbnail(g, wid, img);
            }
        });
    }

    fn on_thumbnail(&self, generation: u64, wid: u32, img: Retained<NSImage>) {
        if generation != self.generation.get() || !self.active.get() {
            return;
        }
        self.note_landed(wid);
        self.put_thumbnail(wid, img);
    }

    fn note_landed(&self, wid: u32) {
        let at = self.opened_at.get().map(ms_since).unwrap_or(0.0);
        self.session_landed.borrow_mut().push((wid, at));
    }

    /// A background capture (`refresh_stale` / `capture_one`) landed in the cache.
    fn on_thumb_update(&self, wid: u32) {
        if !self.active.get() {
            return;
        }
        self.note_landed(wid);
        if let Some(img) = self.thumbs.cached(wid) {
            self.put_thumbnail(wid, img);
        }
    }

    fn put_thumbnail(&self, wid: u32, img: Retained<NSImage>) {
        let Some(idx) = self.wins.borrow().iter().position(|w| w.wid == wid) else { return };
        // The bitmap behind it (the cache already holds this capture, or a newer one).
        let (img, cg) = match self.thumbs.cached_pair(wid) {
            Some((ns, cg)) => (ns, Some(cg)),
            None => (img, None),
        };
        if let Some(tiles) = self.pending_tiles.borrow_mut().as_mut() {
            if let Some(t) = tiles.get_mut(idx) {
                t.thumbnail = Some(img);
                t.thumb_cg = cg;
            }
            return;
        }
        self.switcher.set_thumbnail(idx, img, cg);
    }

    /// The tile of window `w` (app group `group`) with what is cached for it right now: icon,
    /// thumbnail (`placeholder`: a grey one when there is none, for the launch warm-up).
    fn make_tile(&self, w: &WinInfo, group: usize, placeholder: bool) -> Tile {
        let (thumbnail, thumb_cg) = match self.thumbs.cached_pair(w.wid) {
            Some((ns, cg)) => (Some(ns), Some(cg)),
            None if placeholder => (thumbs::placeholder_image(THUMB_MAX_W, THUMB_MAX_H * 0.6), None),
            None => (None, None),
        };
        let (_, _, bw, bh) = w.bounds;
        Tile {
            app_name: w.app_name.clone(),
            title: w.title.clone(),
            icon: self.icons.get(w.pid),
            icon_cg: self.icons.get_cg(w.pid),
            icon_reps: self.icons.get_cg_all(w.pid),
            thumbnail,
            thumb_cg,
            aspect: if bh > 0.0 { bw / bh } else { 1.6 },
            minimized: w.minimized,
            group,
        }
    }

    /// Icons finished loading off the main thread: fill in the tiles that had none.
    fn on_icons_ready(&self) {
        if !self.active.get() {
            return;
        }
        let missing: Vec<usize> = self.icon_missing.borrow().iter().copied().collect();
        for idx in missing {
            let Some(pid) = self.wins.borrow().get(idx).map(|w| w.pid) else { continue };
            let Some(icon) = self.icons.get(pid) else { continue };
            let icon_cg = self.icons.get_cg(pid);
            let icon_reps = self.icons.get_cg_all(pid);
            self.icon_missing.borrow_mut().remove(&idx);
            if let Some(tiles) = self.pending_tiles.borrow_mut().as_mut() {
                if let Some(t) = tiles.get_mut(idx) {
                    t.icon = Some(icon);
                    t.icon_cg = icon_cg;
                    t.icon_reps = icon_reps;
                }
                continue;
            }
            self.switcher.set_icon(idx, icon, icon_cg, icon_reps);
        }
    }

    fn select(&self, idx: usize) {
        self.selected.set(idx);
        if self.switcher.is_visible() {
            self.switcher.set_selected(idx);
        }
    }

    fn step(&self, delta: isize) {
        let n = self.wins.borrow().len() as isize;
        if n == 0 {
            return;
        }
        // Repeated Tab presses reveal the panel right away.
        self.show_now();
        let cur = self.selected.get() as isize;
        self.select((cur + delta).rem_euclid(n) as usize);
    }

    fn vertical(&self, down: bool) {
        self.show_now();
        if self.switcher.is_visible() {
            let idx = if down { self.switcher.index_below() } else { self.switcher.index_above() };
            self.select(idx);
        }
    }

    fn end_session(&self) {
        self.active.set(false);
        self.schedule_timers();
        let ended = self.generation.get();
        self.generation.set(ended + 1);
        // Captures the session queued but did not start are dropped (in-flight ones finish).
        self.thumbs.cancel_generation(ended);
        self.pending_tiles.borrow_mut().take();
        self.icon_missing.borrow_mut().clear();
        // A panel still in its launch warm-up (transparent) is ordered out by `end_warm_up`.
        if self.switcher.is_visible() {
            let t = Instant::now();
            self.switcher.hide();
            // Captures that landed while it was up (each made off the main thread, by
            // ScreenCaptureKit from the window server: a busy or stopped app is captured too).
            let landed: Vec<String> = self.session_landed.borrow_mut().drain(..).map(|(w, ms)| format!("{w}@{ms:.0}")).collect();
            let c = self.thumbs.stats();
            let (layer_sets, holding) = self.switcher.tree_stats();
            let (rendered, cached, cached_kb, pending) = self.switcher.label_stats();
            log(&format!(
                "panel hidden (hide {:.1} ms, slowest draw {:.1} ms) tile_layers={layer_sets} holding_images={holding} \
                 labels: rendered={rendered} cached={cached} ({cached_kb} KB) pending={pending} thumbs_landed=[{}] captures: \
                 started={} ok={} failed={} reclaimed={} in_flight={} queued={} peak_in_flight={} on_main_thread={}",
                ms_since(t),
                self.switcher.take_max_draw_ms(),
                landed.join(","),
                c.started,
                c.ok,
                c.failed,
                c.reclaimed,
                c.in_flight,
                c.queued,
                c.peak_in_flight,
                c.on_main
            ));
            // Keep mode: once the switch is under way, bring the transparent panel to the front of
            // its level again (a window of that level ordered in since would cover the next show).
            after_on_main(Duration::from_millis(50), || {
                if let Some(st) = state()
                    && !st.active.get()
                    && let Some(ms) = st.switcher.refront_if_kept()
                {
                    log(&format!("panel re-fronted (kept ordered in) in {ms:.2} ms"));
                }
            });
        }
    }

    /// `tap_ms`: how long the Commit waited between the event tap and this call (main-thread
    /// latency), for the log; `None` for a mouse click.
    fn commit(&self, tap_ms: Option<f64>) {
        if !self.active.get() {
            return;
        }
        let idx = self.selected.get();
        let w = self.wins.borrow().get(idx).cloned();
        if let Some(w) = &w {
            // The switch goes first: nothing below is needed for it, and hiding the panel is a
            // synchronous WindowServer request. Focusing talks to WindowServer and then to the
            // target app over AX (which can block for the AX timeout), so the Focuser does it on
            // its own threads; a newer commit replaces an older one that has not landed yet.
            self.focuser.focus(w.clone());
            if let Some(m) = self.model() {
                m.note_focused(w.wid);
            }
        }
        self.end_session();
        if let Some(w) = w {
            let tap = tap_ms.map(|ms| format!(" tap_to_main_ms={ms:.1}")).unwrap_or_default();
            log(&format!("commit: wid={} app={} title={:?}{tap}", w.wid, w.app_name, w.title));
        }
    }

    fn cancel(&self) {
        if self.active.get() {
            log("cancel");
        }
        self.end_session();
    }

    /// A tap event, on the main thread. `session`: the tap session it belongs to; `tap_ms`: how
    /// long it waited between the tap and this call.
    fn on_hotkey(&self, ev: HotkeyEvent, session: u64, tap_ms: f64) {
        if matches!(ev, HotkeyEvent::Open { .. } | HotkeyEvent::OpenSameApp { .. }) {
            // The user is here: resume background work now, not at the next activity read.
            self.note_user_active();
        }
        match ev {
            HotkeyEvent::Open { reverse } | HotkeyEvent::OpenSameApp { reverse } => {
                self.tap_session.set(session);
                let same_app = matches!(ev, HotkeyEvent::OpenSameApp { .. });
                if !self.open(reverse, same_app, Some(tap_ms)) {
                    self.close_tap(session);
                }
            }
            HotkeyEvent::Next => self.step(1),
            HotkeyEvent::Prev => self.step(-1),
            HotkeyEvent::Down => self.vertical(true),
            HotkeyEvent::Up => self.vertical(false),
            HotkeyEvent::Commit => self.commit(Some(tap_ms)),
            HotkeyEvent::Cancel => self.cancel(),
        }
    }

    fn on_click(&self, idx: usize) {
        if !self.active.get() {
            return;
        }
        self.selected.set(idx);
        self.commit(None);
        // The tap only closes itself on Option release / Return / Esc.
        self.close_tap(self.tap_session.get());
    }

    fn on_hover(&self, idx: usize) {
        if self.active.get() {
            self.select(idx);
        }
    }

    fn subrole(&self, wid: u32) -> Option<String> {
        self.model().and_then(|m| m.subrole(wid))
    }

    fn on_model_event(&self, e: ModelEvent) {
        match e {
            ModelEvent::FocusLeft { wid } => {
                let subrole = self.subrole(wid);
                if windows::is_capturable_subrole(subrole.as_deref()) {
                    // Still on screen: the moment to get a real image before it is covered or
                    // minimized.
                    self.thumbs.capture_one(wid);
                    log(&format!("model: focus left wid={wid} (capturing)"));
                } else {
                    log(&format!("model: focus left wid={wid} (not captured: {})", subrole.unwrap_or_default()));
                }
            }
            ModelEvent::Focused { wid } => {
                log(&format!("model: focused wid={wid} subrole={}", self.subrole(wid).as_deref().unwrap_or("?")));
                after_on_main(FOCUSED_CAPTURE_AFTER, move || {
                    // The subrole again first: an app may set it only after creating the window.
                    if let Some(m) = state().and_then(|st| st.model()) {
                        m.read_subrole(wid);
                    }
                });
            }
            ModelEvent::SubroleRead { wid } => {
                if windows::is_capturable_subrole(self.subrole(wid).as_deref()) {
                    self.thumbs.refresh_stale(&[wid], FOCUSED_CAPTURE_MAX_AGE, 1);
                }
            }
            ModelEvent::Minimized { wid } => log(&format!("model: minimized wid={wid}")),
            ModelEvent::Destroyed { wid } => self.thumbs.forget(wid),
            ModelEvent::AppLaunched { pid } => self.icons.prefetch([pid]),
            ModelEvent::AppTerminated { pid } => self.icons.forget(pid),
        }
    }

    /// Every couple of seconds: update the pause state, and while the switcher is closed and
    /// background work is not paused, drop cached thumbnails of windows that are gone and capture
    /// on-screen windows that have none yet (never focused, or the capture failed). A window that
    /// has a thumbnail is not captured here: that happens on focus changes and when the panel
    /// appears only.
    fn activity_tick(&self) {
        self.read_activity();
        if self.active.get() || self.paused.get().is_some() {
            return;
        }
        let Some(m) = self.model() else { return };
        let ready = m.ready();
        // Taken even when not ready: a snapshot also asks for rescans of windows the model misses.
        let snap = m.snapshot();
        if ready {
            // Only a complete list may evict (a partial one would drop live thumbnails).
            let all: Vec<u32> = snap.windows.iter().map(|w| w.wid).collect();
            self.thumbs.retain_only(&all);
        }
        let wait = |wid, pid| m.first_capture_wait(wid, pid);
        let first = first_captures(&snap.windows, wait, &mut self.on_screen_since.borrow_mut(), Instant::now());
        // No maximum age: only windows without any thumbnail.
        self.thumbs.refresh_stale(&first, Duration::MAX, FIRST_CAPTURE_BUDGET);
    }

    /// Apply the activity read the previous tick started, and start the next read. The read
    /// (WindowServer session dictionary, input idle time) runs on a background queue. Its result
    /// waits in a slot for the next tick, so it costs the main thread no extra wake-up, unless it
    /// changes the pause decision (screen locked or unlocked, the user went idle or came back):
    /// then it is applied at once.
    fn read_activity(&self) {
        self.apply_activity();
        let slot = self.activity_slot.clone();
        DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::Utility)).exec_async(move || {
            let a = objc2::rc::autoreleasepool(|_| sysstate::activity_now());
            let decisive = {
                let mut s = slot.lock().unwrap_or_else(|e| e.into_inner());
                s.latest = Some(a);
                s.decisive(&a)
            };
            if decisive {
                DispatchQueue::main().exec_async(|| {
                    if let Some(st) = state() {
                        st.apply_activity();
                    }
                });
            }
        });
    }

    /// Apply the newest background activity read, if any.
    fn apply_activity(&self) {
        let Some(mut a) = self.activity_slot.lock().unwrap_or_else(|e| e.into_inner()).latest.take() else { return };
        // The read may predate a ⌥Tab that `note_user_active` already counted.
        if let Some(t) = self.user_active_at.get() {
            a.idle_s = a.idle_s.min(t.elapsed().as_secs_f64());
        }
        self.set_activity(a);
    }

    fn set_activity(&self, a: Activity) {
        self.activity.set(a);
        {
            let mut s = self.activity_slot.lock().unwrap_or_else(|e| e.into_inner());
            s.applied = a;
            s.idle_limit_s = self.idle_limit_s.get();
        }
        self.update_pause();
    }

    /// The user just used ZTab: count them as present (resumes an idle pause at once). While
    /// paused for another reason, read the session state now (the screen cannot be locked if
    /// ⌥Tab reached ZTab, but a lock read can be up to a tick old).
    fn note_user_active(&self) {
        self.user_active_at.set(Some(Instant::now()));
        let mut a = self.activity.get();
        if a.idle_s > 0.0 {
            a.idle_s = 0.0;
            self.set_activity(a);
        }
        if self.paused.get().is_some() {
            self.read_activity();
        }
    }

    /// Pause or resume background work (first thumbnails and cache clean-up here, the model's
    /// safety-net rescans and periodic window-list refresh) from the latest activity read and the NSWorkspace state.
    fn update_pause(&self) {
        let reason = sysstate::pause_reason(&self.activity.get(), self.displays_asleep.get(), self.session_active.get(), self.idle_limit_s.get());
        if reason == self.paused.get() {
            return;
        }
        match reason {
            Some(r) => log(&format!("background work paused ({r})")),
            None => log("background work resumed"),
        }
        self.paused.set(reason);
        // The app threads followed notifications all along; only a pause during which the screen
        // was off (locked, displays asleep, session switched out) warrants rescanning every app.
        if reason.is_some_and(|r| r != sysstate::PAUSE_IDLE) {
            self.pause_rescan.set(true);
        }
        let rescan = reason.is_none() && self.pause_rescan.replace(false);
        if let Some(m) = self.model() {
            m.set_paused(reason.is_some(), rescan);
        }
        self.schedule_timers();
    }

    /// Set up the periodic timers for the current state: the 1.5 s watchdog and the 2 s activity
    /// tick while ZTab runs, or a single slow tick doing both while background work is paused (and
    /// the tap and the model are up and no session is open). Resuming restores them at once.
    fn schedule_timers(&self) {
        let installed = self.hk_handle.get().is_some() && self.model.borrow().is_some();
        let mode = match self.paused.get() {
            Some(r) if installed && !self.active.get() => {
                if r == sysstate::PAUSE_IDLE {
                    TimerMode::Idle
                } else {
                    TimerMode::ScreenOff
                }
            }
            _ => TimerMode::Normal,
        };
        if self.timer_mode.get() == Some(mode) {
            return;
        }
        for t in self.timers.borrow_mut().drain(..) {
            t.invalidate();
        }
        let make = |every: f64, tolerance: f64, f: fn(&State)| {
            let block = RcBlock::new(move |_t: NonNull<NSTimer>| {
                if let Some(st) = state() {
                    f(&st);
                }
            });
            // SAFETY: a repeating block timer on the current (main) run loop.
            let t = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(every, true, &block) };
            t.setTolerance(tolerance);
            t
        };
        let timers = match mode {
            TimerMode::Normal => vec![
                make(WATCHDOG_EVERY_S, TIMER_TOLERANCE_S, State::watchdog),
                make(ACTIVITY_EVERY_S, TIMER_TOLERANCE_S, State::activity_tick),
            ],
            TimerMode::Idle => vec![make(IDLE_TICK_S, 1.0, State::paused_tick)],
            TimerMode::ScreenOff => vec![make(SCREEN_OFF_TICK_S, 3.0, State::paused_tick)],
        };
        *self.timers.borrow_mut() = timers;
        if self.timer_mode.replace(Some(mode)).is_some() {
            log(&format!("timers: {mode:?}"));
        }
    }

    /// The single tick while background work is paused.
    fn paused_tick(&self) {
        self.watchdog();
        self.activity_tick();
    }

    /// Displays asleep / awake and session switched out / back (NSWorkspace notifications, main
    /// queue).
    fn install_workspace_observers(&self) {
        let nc = NSWorkspace::sharedWorkspace().notificationCenter();
        let queue = NSOperationQueue::mainQueue();
        // SAFETY: the notification names are valid static NSStrings exported by AppKit.
        let names: [(&NSNotificationName, u8); 4] = unsafe {
            [
                (NSWorkspaceScreensDidSleepNotification, 0),
                (NSWorkspaceScreensDidWakeNotification, 1),
                (NSWorkspaceSessionDidResignActiveNotification, 2),
                (NSWorkspaceSessionDidBecomeActiveNotification, 3),
            ]
        };
        let mut obs = self.ws_observers.borrow_mut();
        for (name, kind) in names {
            let block = RcBlock::new(move |_n: NonNull<NSNotification>| {
                let Some(st) = state() else { return };
                match kind {
                    0 => st.displays_asleep.set(true),
                    1 => st.displays_asleep.set(false),
                    2 => st.session_active.set(false),
                    _ => st.session_active.set(true),
                }
                st.update_pause();
                // The lock state may have changed meanwhile (a display wake shows the lock screen).
                st.read_activity();
            });
            // SAFETY: valid name, nil object, main queue (the block runs on the main thread).
            obs.push(unsafe { nc.addObserverForName_object_queue_usingBlock(Some(name), None, Some(&queue), &block) });
        }
        // Screen lock / unlock (posted by loginwindow): read the session state at once instead of
        // at the next tick, which is 30 s apart while the screen is off.
        let dnc = NSDistributedNotificationCenter::defaultCenter();
        for name in ["com.apple.screenIsLocked", "com.apple.screenIsUnlocked"] {
            let block = RcBlock::new(move |_n: NonNull<NSNotification>| {
                if let Some(st) = state() {
                    log(&format!("{name}"));
                    st.read_activity();
                }
            });
            let name = NSString::from_str(name);
            // SAFETY: valid name, nil object, main queue (the block runs on the main thread).
            obs.push(unsafe { dnc.addObserverForName_object_queue_usingBlock(Some(&name), None, Some(&queue), &block) });
        }
    }

    /// Install the event tap on its own thread (once Accessibility is granted). Its handler only
    /// queues each event to the main queue (FIFO), so a busy main thread delays ZTab's reaction
    /// but never the keyboard: the tap decides at once whether to swallow a key.
    fn try_install_hotkey(&self) {
        if self.hk_handle.get().is_some() || self.hk_installing.get() || !windows::ax_trusted() {
            return;
        }
        self.hk_installing.set(true);
        if let Err(e) = spawn_tap(self.settings.borrow().hotkeys) {
            self.hotkey_installed(Err(e), None);
        }
    }

    /// `live`: when the tap thread had the tap installed (for the launch timeline).
    fn hotkey_installed(&self, res: Result<HotkeyHandle, String>, live: Option<Instant>) {
        self.hk_installing.set(false);
        match res {
            Ok(h) => {
                // The shortcuts may have changed while the tap was being installed.
                h.set_bindings(self.settings.borrow().hotkeys);
                h.set_recording(self.settings_window().is_some_and(|w| w.is_recording()));
                let when = live
                    .map(|t| format!(" (tap live {} ms after process start, here {:.1} ms later)", since_launch(unix_of(t)), ms_since(t)))
                    .unwrap_or_default();
                log(&format!(
                    "hotkey installed ({:?}) on the ztab-tap thread: {} / {}{when}",
                    h.location(),
                    h.bindings().all.label(),
                    h.bindings().same_app.label()
                ));
                self.hk_handle.set(Some(h));
                self.refresh_menu();
                self.setup_tap_live();
                self.schedule_timers();
                self.check_usable();
            }
            Err(e) => {
                if !self.install_failed_logged.replace(true) {
                    log(&format!("hotkey install failed: {e}"));
                }
            }
        }
    }

    /// Periodic housekeeping: install the tap and start the model once Accessibility is
    /// granted, re-enable the tap if macOS disabled it, recover from a missed Option release,
    /// and follow secure input.
    fn watchdog(&self) {
        self.try_install_hotkey();
        self.ensure_model(false);
        if let Some(h) = self.hk_handle.get() {
            h.reenable();
            // The tap closed the session without an event for it (no known path does): end it,
            // but only once every event the tap emitted has been handled here, so a Commit still
            // queued behind a busy main thread is never pre-empted.
            if self.active.get() && !h.is_open() && self.hk_handled.get() == h.emitted() {
                log("watchdog: the tap is closed but a session is active; ending it");
                self.end_session();
            }
        }
        self.check_recording();
        self.check_secure_input();
    }

    /// Secure input (a password field, Terminal's Secure Keyboard Entry) hides every key from
    /// event taps, so ⌥Tab cannot work: say so in the menu and on the status icon.
    fn check_secure_input(&self) {
        let now = sysstate::secure_input();
        let prev = self.secure.borrow().clone();
        if now == prev {
            return;
        }
        match (&prev, &now) {
            (None, Some(s)) => log(&format!("secure input on (frontmost: {:?} pid {:?}); Option+Tab is paused by macOS", s.app_name, s.pid)),
            (Some(_), None) => log("secure input off"),
            (Some(a), Some(b)) if a.app_name != b.app_name && b.app_name.is_some() => {
                log(&format!("secure input still on (frontmost: {:?} pid {:?})", b.app_name, b.pid))
            }
            _ => {}
        }
        *self.secure.borrow_mut() = now;
        self.refresh_secure_ui();
    }

    fn refresh_secure_ui(&self) {
        let menu = self.menu.borrow();
        let Some(m) = menu.as_ref() else { return };
        let secure = self.secure.borrow();
        match secure.as_ref() {
            Some(s) => {
                let who = s.app_name.as_deref().map(|n| format!(" (frontmost: {n})")).unwrap_or_default();
                m.secure.setTitle(&NSString::from_str(&format!("⚠ Secure input is on{who} — ⌥Tab is paused by macOS")));
                m.secure.setHidden(false);
                m.secure_sep.setHidden(false);
            }
            None => {
                m.secure.setHidden(true);
                m.secure_sep.setHidden(true);
            }
        }
        if let Some(button) = m.item.button(self.mtm) {
            let img = if secure.is_some() { m.img_secure.as_ref().or(m.img_normal.as_ref()) } else { m.img_normal.as_ref() };
            if let Some(img) = img {
                button.setImage(Some(img));
            }
            button.setToolTip(Some(&NSString::from_str(if secure.is_some() {
                "ZTab — secure input is on: macOS is not delivering ⌥Tab"
            } else {
                "ZTab — Option+Tab window switcher"
            })));
        }
    }

    fn refresh_menu(&self) {
        let Some((ax_item, sc_item)) = self.menu.borrow().as_ref().map(|m| (m.ax.clone(), m.screen.clone())) else {
            return;
        };
        let ax = windows::ax_trusted();
        // Cached after the first positive answer (the raw preflight costs ~5 ms).
        let sc = thumbs::screen_capture_allowed();
        let hk = self.hk_handle.get().is_some();
        ax_item.setTitle(&NSString::from_str(if ax && hk {
            "✓ Accessibility"
        } else if ax {
            "✓ Accessibility (restart ZTab if ⌥Tab does not work)"
        } else {
            "✗ Accessibility: ⌥Tab is off"
        }));
        sc_item.setTitle(&NSString::from_str(if sc { "✓ Screen Recording" } else { "✗ Screen Recording: no thumbnails" }));
        self.check_secure_input();
    }
}

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

impl State {
    /// Make `s` the settings in effect: the shortcuts go to the tap (one atomic store), the show
    /// delay applies from the next Open, and the file is written on the settings thread.
    fn apply_settings(&self, s: Settings, why: &str) {
        let before = *self.settings.borrow();
        *self.settings.borrow_mut() = s;
        if before.hotkeys != s.hotkeys
            && let Some(h) = self.hk_handle.get()
        {
            h.set_bindings(s.hotkeys);
        }
        if before != s {
            log(&format!("settings: {why}: {}", s.describe()));
            self.writer.save(&self.paths, s, |p, _, r| match r {
                Ok(()) => log(&format!("settings: saved {}", p.settings_file.display())),
                Err(e) => log(&format!("settings: could not save {}: {e}", p.settings_file.display())),
            });
        }
    }

    fn settings_window(&self) -> Option<Rc<SettingsWindow>> {
        self.settings_win.borrow().clone()
    }

    /// The Settings window, built (hidden, without a WindowServer window yet) if it does not
    /// exist. Launch builds it during the warm-up, before the stall detector starts, so the first
    /// "Settings…" does not pay the ~35 ms of creating its controls.
    fn build_settings_window(&self, when: &str) -> Rc<SettingsWindow> {
        if let Some(w) = self.settings_window() {
            return w;
        }
        let t = Instant::now();
        let w = Rc::new(SettingsWindow::new(
            self.mtm,
            Rc::new(|e| {
                if let Some(st) = state() {
                    st.on_settings_event(e);
                }
            }),
        ));
        log(&format!("settings window built {when} in {:.1} ms", ms_since(t)));
        *self.settings_win.borrow_mut() = Some(w.clone());
        w
    }

    /// Menu "Settings…": build the window the first time, show the current values, bring it to
    /// the front (activate, then make it key).
    fn show_settings(&self) {
        // A health status, if any, is set again by its caller after this.
        self.status_shown.set(false);
        let win = self.build_settings_window("on first open");
        win.set_values(&self.settings.borrow());
        let (msg, kind) = self.login_note.borrow().settings();
        win.set_message(&msg, kind);
        win.set_login(self.login_state.borrow().as_ref().map(|s| s.checked()));
        self.refresh_login_state();
        let t = Instant::now();
        self.set_own_closed(OwnWin::Settings, false);
        win.show(self.mtm);
        self.icons.prefetch([std::process::id() as i32]);
        self.update_own_windows();
        log(&format!("settings window shown ({:.1} ms) wid={}", ms_since(t), win.window().windowNumber()));
        // An accessory app may be refused activation; then front the window like a switch does
        // (WindowServer request, then makeKeyAndOrderFront on this thread).
        after_on_main(Duration::from_millis(300), || {
            let Some(st) = state() else { return };
            let Some(win) = st.settings_window() else { return };
            let active = NSApplication::sharedApplication(st.mtm).isActive();
            let key = win.window().isKeyWindow();
            log(&format!("settings window: app active={active} key={key}"));
            if win.window().isVisible() && !(active && key)
                && let Some(w) = st.win_info_of(win.window(), settings_window::WINDOW_TITLE)
            {
                log("settings window: not frontmost after activate; fronting it through the focuser");
                st.focuser.focus(w);
            }
        });
    }

    /// Whether one of ZTab's windows was closed and not shown since (see `own_closed`).
    fn own_closed(&self, which: OwnWin) -> bool {
        self.own_closed.get()[which as usize]
    }

    fn set_own_closed(&self, which: OwnWin, closed: bool) {
        let mut v = self.own_closed.get();
        v[which as usize] = closed;
        self.own_closed.set(v);
    }

    /// ZTab's open windows (the Settings window, the Set up window) as switcher entries, each
    /// with whether it is the key window. A window closed since it was last shown is left out
    /// (`windowWillClose:` comes while it is still visible).
    fn own_win_infos(&self) -> Vec<(WinInfo, bool)> {
        let mut v = Vec::new();
        if !self.own_closed(OwnWin::Settings)
            && let Some(w) = self.settings_window().filter(|w| w.is_visible())
            && let Some(i) = self.win_info_of(w.window(), settings_window::WINDOW_TITLE)
        {
            v.push((i, w.window().isKeyWindow()));
        }
        if !self.own_closed(OwnWin::Setup)
            && let Some(w) = self.setup_window().filter(|w| w.is_visible())
            && let Some(i) = self.win_info_of(w.window(), setup_window::WINDOW_TITLE)
        {
            v.push((i, w.window().isKeyWindow()));
        }
        v
    }

    /// One of ZTab's own windows as a window to front (no Accessibility needed: the focuser
    /// fronts it through WindowServer and orders it in through `raise_own_window`).
    fn win_info_of(&self, w: &objc2_app_kit::NSWindow, title: &str) -> Option<WinInfo> {
        if w.windowNumber() <= 0 {
            return None;
        }
        let f = w.frame();
        let primary_h = objc2_app_kit::NSScreen::screens(self.mtm).firstObject().map(|s| s.frame().size.height).unwrap_or(0.0);
        Some(WinInfo {
            wid: w.windowNumber() as u32,
            pid: std::process::id() as i32,
            app_name: "ZTab".into(),
            bundle_id: Some(settings::AGENT_LABEL.into()),
            title: title.into(),
            bounds: (f.origin.x, primary_h - f.origin.y - f.size.height, f.size.width, f.size.height),
            minimized: w.isMiniaturized(),
            on_current_space: !w.isMiniaturized(),
            hidden_app: false,
            capturable: true,
            z_index: 0,
            ax: None,
        })
    }

    /// Tell the model about ZTab's own windows (shown / moved / minimized / key / closing), so
    /// the switcher lists them like any other window. The key one is read from AppKit, not taken
    /// from the event, so the two windows' key changes can arrive in any order.
    fn update_own_windows(&self) {
        let Some(m) = self.model() else { return };
        let infos = self.own_win_infos();
        let key = infos.iter().find(|(_, k)| *k).map(|(w, _)| w.wid);
        m.set_own_windows(
            infos
                .into_iter()
                .map(|(w, _)| OwnWindow { wid: w.wid, app_name: w.app_name, title: w.title, bounds: w.bounds, minimized: w.minimized })
                .collect(),
            key,
        );
    }

    /// Read the login agent's state on the settings thread, then show it: the box is ticked only
    /// when the agent starts this binary; an agent that starts another copy (the app was moved, a
    /// dev build) or a missing program is shown unticked, with a warning, and ticking the box
    /// points it at this binary.
    fn refresh_login_state(&self) {
        let paths = self.paths.clone();
        let program = settings::current_program();
        self.writer.run(move || {
            let ls = paths.login_state(&program);
            DispatchQueue::main().exec_async(move || {
                let Some(st) = state() else { return };
                if let Some(w) = st.settings_window() {
                    w.set_login(Some(ls.checked()));
                    // A health status shown meanwhile already says what the login item does.
                    if let Some(msg) = login_warning(&ls).filter(|_| !st.status_shown.get()) {
                        w.set_message(&msg, MsgKind::Warning);
                    }
                }
                if st.login_state.borrow().as_ref() != Some(&ls) && matches!(ls, settings::LoginState::Elsewhere { .. }) {
                    log(&format!("settings: start at login is {}", ls.describe()));
                }
                *st.login_state.borrow_mut() = Some(ls);
            });
        });
    }

    /// The checkbox: write or delete the agent file on the settings thread, then show the state
    /// read back from the file.
    fn set_login(&self, on: bool) {
        if let Some(w) = self.settings_window() {
            w.set_login(None);
        }
        // The user chose: the first-launch note is over, and ZTab never decides by itself again
        // (recorded as a line edit on the settings thread, after any save queued before; the
        // in-memory copy takes it now, so every later save keeps it).
        if self.login_note.replace(LoginNote::None) != LoginNote::None {
            self.show_login_note();
        }
        let s = *self.settings.borrow();
        let record = !s.login_item_offered || s.login_item_retry;
        if record {
            *self.settings.borrow_mut() = Record::Settled.apply(&s);
            log(&format!("settings: start at login chosen in Settings: recording {}", Record::Settled.describe()));
        }
        let paths = self.paths.clone();
        let program = settings::current_program();
        self.writer.run(move || {
            let r = paths.set_login_file(on, &program).map_err(|e| e.to_string());
            if record && let Err(e) = paths.record(Record::Settled) {
                log(&format!("settings: could not record the choice: {e}"));
            }
            let now = paths.login_state(&program);
            log(&format!(
                "settings: start at login {} -> {} ({}{}){}",
                if on { "on" } else { "off" },
                now.describe(),
                paths.agent_plist.display(),
                if paths.isolated { ", isolated" } else { "" },
                r.as_ref().err().map(|e| format!(" error: {e}")).unwrap_or_default()
            ));
            DispatchQueue::main().exec_async(move || {
                let Some(st) = state() else { return };
                if let Some(w) = st.settings_window() {
                    w.set_login(Some(now.checked()));
                    match (&r, login_warning(&now)) {
                        (Err(e), _) => w.set_message(&format!("Could not change the login item: {e}"), MsgKind::Error),
                        (Ok(()), Some(msg)) => w.set_message(&msg, MsgKind::Warning),
                        (Ok(()), None) if now.checked() => w.set_message("ZTab will start when you log in.", MsgKind::Info),
                        (Ok(()), None) => w.set_message("ZTab will not start at login.", MsgKind::Info),
                    }
                }
                *st.login_state.borrow_mut() = Some(now);
            });
        });
    }

    /// The first-launch rule at launch (see `settings::first_launch`): the evidence and the
    /// decision are a few `stat`s on the main thread (measured and logged; `prior` was taken
    /// before the log and the instance lock existed); the agent and the record are written on the
    /// settings thread, and the in-memory settings take the record from that result (a settled
    /// question, or a retry when the agent could not be written). No `launchctl`: launchd loads
    /// the agent at the next login, as when the box is ticked (this ZTab runs already). The Set up
    /// window (if it shows) and the Settings window say in this run that the login item was
    /// turned on, or could not be.
    ///
    /// A known race, left as it is: a settings save queued between the decision and the main
    /// thread's update (a user change within about a millisecond of launch, before any window can
    /// take one) writes the old in-memory flags over the record; the next launch then decides
    /// again from the evidence (the agent, or the traces of this run).
    fn first_launch_login(&self, prior: settings::PriorRun) {
        let (d, program, ms) = decide_first_launch(&self.paths, &self.settings.borrow(), prior);
        let iso = if self.paths.isolated { " [isolated]" } else { "" };
        let retry = if self.settings.borrow().login_item_retry { " (again: the last launch could not write the agent)" } else { "" };
        match &d {
            FirstLaunch::Settled => {
                log(&format!("login item: settled before (login_item_offered = true){iso}: not changed (checked in {ms:.2} ms)"));
                return;
            }
            FirstLaunch::NotInstalled(why) => {
                log(&format!("login item: not turned on by itself: this copy is {why} ({program}; checked in {ms:.2} ms)"));
                return;
            }
            FirstLaunch::RanBefore(signs) => log(&format!(
                "login item: ZTab ran before for this user{iso} (found {}): left as it is, recording that (checked in {ms:.2} ms)",
                signs.join(", ")
            )),
            FirstLaunch::TurnOn => {
                log(&format!("login item: first launch for this user{iso}: turning start at login on{retry} (checked in {ms:.2} ms)"))
            }
        }
        let paths = self.paths.clone();
        self.writer.run(move || {
            let a = paths.apply_first_launch(&d, &program);
            let now = paths.login_state(&program);
            log(&format!(
                "login item: {}{}; start at login is {} ({}){}",
                a.done.join("; "),
                if a.errors.is_empty() { String::new() } else { format!("; error: {}", a.errors.join("; ")) },
                now.describe(),
                paths.agent_plist.display(),
                match &a.login {
                    LoginApplied::TurnedOn if now.checked() => "; ZTab will start when the user logs in (Settings… can turn that off)",
                    LoginApplied::Failed(_) => "; not turned on: the next launch tries again",
                    _ => "",
                }
            ));
            DispatchQueue::main().exec_async(move || {
                let Some(st) = state() else { return };
                if let Some(r) = a.record {
                    let s = r.apply(&st.settings.borrow());
                    *st.settings.borrow_mut() = s;
                }
                let note = match a.login {
                    LoginApplied::TurnedOn if now.checked() => LoginNote::TurnedOn,
                    LoginApplied::Failed(e) => LoginNote::Failed(e),
                    _ => LoginNote::None,
                };
                if let Some(w) = st.settings_window() {
                    w.set_login(Some(now.checked()));
                }
                *st.login_state.borrow_mut() = Some(now);
                if note != LoginNote::None {
                    *st.login_note.borrow_mut() = note;
                    st.show_login_note();
                }
            });
        });
    }

    /// What the first-launch rule did at this launch (`login_note`), in the windows that are
    /// built: the Set up window's login line, the Settings window's message (when it is open).
    /// Cleared when the user changes the box.
    fn show_login_note(&self) {
        let note = self.login_note.borrow().clone();
        if let Some(w) = self.setup_window() {
            let (text, kind) = note.setup();
            w.set_login_note(text, kind);
            if w.is_visible() {
                log(&format!("login item: the Set up window's start-at-login line {}", if text.is_empty() { "cleared" } else { "shown" }));
            }
        }
        if note != LoginNote::None
            && let Some(w) = self.settings_window()
            && w.is_visible()
        {
            let (msg, kind) = note.settings();
            w.set_message(&msg, kind);
        }
    }

    /// The tap lets every key through while a recorder captures (and only then).
    fn set_tap_recording(&self, on: bool) {
        if let Some(h) = self.hk_handle.get()
            && h.is_recording() != on
        {
            h.set_recording(on);
            log(&format!("settings: shortcut recorder {}", if on { "capturing (tap passes every key)" } else { "stopped (tap active)" }));
        }
    }

    fn on_recorded(&self, which: Which, code: u16, mods: Mods) {
        let Some(win) = self.settings_window() else { return };
        let cur = *self.settings.borrow();
        let other = match which {
            Which::All => cur.hotkeys.same_app,
            Which::SameApp => cur.hotkeys.all,
        };
        let checked = Binding::from_recorded(code, mods).and_then(|b| hotkey::validate(which, b, other).map(|w| (b, w)));
        match checked {
            Err(msg) => {
                // Keep capturing: the user tries another combination (or presses Esc).
                log(&format!("settings: recorder refused keycode {code:#04x} {mods:?}: {msg}"));
                win.set_message(&msg, MsgKind::Error);
            }
            Ok((b, warning)) => {
                log(&format!("settings: recorder captured {} for {}", b.label(), which.describe()));
                let mut s = cur;
                match which {
                    Which::All => s.hotkeys.all = b,
                    Which::SameApp => s.hotkeys.same_app = b,
                }
                // The new shortcut is in the tap before the recorder stops and the tap resumes.
                self.apply_settings(s, &format!("recorded {} for {}", b.label(), which.describe()));
                win.set_values(&s);
                win.stop_recording();
                match warning {
                    Some(w) => win.set_message(&w, MsgKind::Warning),
                    None => win.set_message(&format!("{} is now the shortcut for {}.", b.label(), which.describe()), MsgKind::Info),
                }
            }
        }
    }

    fn on_settings_event(&self, e: SettingsEvent) {
        let Some(win) = self.settings_window() else { return };
        match e {
            SettingsEvent::Delay(ms) => {
                win.set_delay_label(ms);
                let s = Settings { show_delay_ms: ms, ..*self.settings.borrow() };
                self.apply_settings(s, "show delay");
            }
            SettingsEvent::Login(on) => self.set_login(on),
            SettingsEvent::Recorded(which, code, mods) => self.on_recorded(which, code, mods),
            SettingsEvent::Recording(_, _) => {
                win.set_message(if win.is_recording() { "Press the new shortcut (Esc cancels)." } else { "" }, MsgKind::Info);
                self.set_tap_recording(win.is_recording());
            }
            SettingsEvent::Restore => {
                win.stop_recording();
                let s = self.settings.borrow().restored();
                self.apply_settings(s, "restore defaults");
                win.set_values(&s);
                win.set_message(
                    &format!("Defaults restored: {} ms, {} and {}.", s.show_delay_ms, s.hotkeys.all.label(), s.hotkeys.same_app.label()),
                    MsgKind::Info,
                );
            }
            SettingsEvent::Key(key) => {
                if !key {
                    win.stop_recording();
                }
                self.update_own_windows();
            }
            SettingsEvent::Miniaturized(min) => {
                self.update_own_windows();
                if min {
                    // Like closing it: ZTab would stay active with no window to type into. (The
                    // window has no minimize button; this covers a minimize from elsewhere.)
                    self.focus_away(OwnWin::Settings, "minimized");
                }
            }
            SettingsEvent::Moved => self.update_own_windows(),
            SettingsEvent::Closing => {
                win.stop_recording();
                self.status_shown.set(false);
                let wid = win.window().windowNumber();
                self.set_own_closed(OwnWin::Settings, true);
                self.update_own_windows();
                if wid > 0 {
                    self.thumbs.forget(wid as u32);
                }
                self.focus_away(OwnWin::Settings, "closed");
            }
        }
    }

    /// One of ZTab's windows is closing or was minimized (`why`) while ZTab is the active app: an
    /// accessory app with no other window would keep the keyboard focus. When ZTab's other window
    /// is open it gets the focus; otherwise switch to the most recently used open window on the
    /// current Space (as closing a window does in any app), or, without the window model (no
    /// Accessibility yet), activate the app that was in front before the Set up window opened.
    fn focus_away(&self, which: OwnWin, why: &str) {
        if !NSApplication::sharedApplication(self.mtm).isActive() {
            return;
        }
        let name = which.name();
        match which {
            OwnWin::Settings => {
                if let Some(w) = self.setup_window().filter(|w| w.is_visible()) {
                    log(&format!("{name} {why}: the Set up window gets the focus"));
                    w.show(self.mtm);
                    return;
                }
            }
            OwnWin::Setup => {
                if let Some(w) = self.settings_window().filter(|w| w.is_visible() && !w.window().isMiniaturized()) {
                    log(&format!("{name} {why}: the Settings window gets the focus"));
                    w.show(self.mtm);
                    return;
                }
            }
        }
        let Some(m) = self.model() else {
            let prev = self.setup.borrow().prev_front;
            let app = prev.and_then(objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier);
            match app {
                Some(a) => {
                    let ok = a.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::empty());
                    log(&format!("{name} {why}: no window model; activating the app in front before (pid {}): {ok}", a.processIdentifier()));
                }
                None => log(&format!("{name} {why}: no window model and no app to give the focus to")),
            }
            return;
        };
        let snap = m.snapshot();
        let own = std::process::id() as i32;
        let target = snap.mru.iter().map(|&i| &snap.windows[i]).find(|w| w.pid != own && !w.minimized && !w.hidden_app && w.on_current_space);
        match target {
            Some(w) => {
                log(&format!("{name} {why}: focusing the most recent window wid={} app={}", w.wid, w.app_name));
                self.focuser.focus(w.clone());
                m.note_focused(w.wid);
            }
            None => log(&format!("{name} {why}: no window to focus")),
        }
    }

    /// Watchdog: a recorder must never leave the tap passing keys once it is not capturing in
    /// the key window any more.
    fn check_recording(&self) {
        let Some(h) = self.hk_handle.get() else { return };
        if !h.is_recording() {
            return;
        }
        let win = self.settings_window();
        let capturing = win.as_ref().is_some_and(|w| w.is_recording() && w.window().isKeyWindow());
        if !capturing {
            if let Some(w) = win {
                w.stop_recording();
            }
            h.set_recording(false);
            log("watchdog: no recorder is capturing in the key window; the tap is active again");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Set up window (permissions; see setup.rs)
// ---------------------------------------------------------------------------------------------

impl State {
    fn setup_window(&self) -> Option<Rc<SetupWindow>> {
        self.setup_win.borrow().clone()
    }

    /// What this process knows without asking macOS (no TCC call on the main thread): the tap or
    /// the window model only start with Accessibility (granted at launch, or since); Screen
    /// Recording as checked at launch.
    fn setup_known(&self) -> Polled {
        let ax = self.setup.borrow().ax_at_launch || self.hk_handle.get().is_some() || self.model.borrow().is_some();
        let screen = self.setup.borrow().screen_at_launch;
        Polled { ax, screen_here: screen, screen_child: None, ax_ms: 0.0, screen_ms: 0.0, child_ms: None }
    }

    /// Show the Set up window (`why`: for the log), building it the first time, and start the
    /// status checks. It never asks macOS for a permission by itself: only its buttons do.
    fn show_setup(&self, why: &str) {
        let t = Instant::now();
        let existing = self.setup_window();
        let built = existing.is_none();
        let win = existing.unwrap_or_else(|| {
            let w = Rc::new(SetupWindow::new(
                self.mtm,
                Rc::new(|e| {
                    if let Some(st) = state() {
                        st.on_setup_event(e);
                    }
                }),
            ));
            *self.setup_win.borrow_mut() = Some(w.clone());
            w
        });
        let build_ms = ms_since(t);
        let p = if win.is_visible() {
            let last = self.setup.borrow().last;
            last.unwrap_or_else(|| self.setup_known())
        } else {
            // A new opening: what this process knows without asking (an earlier opening's checks
            // may be minutes old) until this opening's first check arrives, milliseconds later.
            // The main button waits for that check.
            let me = std::process::id() as i32;
            let p = self.setup_known();
            let mut c = self.setup.borrow_mut();
            c.prev_front = NSWorkspace::sharedWorkspace().frontmostApplication().map(|a| a.processIdentifier()).filter(|&p| p != me);
            c.last = Some(p);
            c.checked = false;
            drop(c);
            win.set_primary_enabled(false);
            p
        };
        self.render_setup(&win, &p);
        let msg = if !p.ax {
            "Start with Accessibility: click Grant…, then turn on ZTab in System Settings."
        } else if !p.screen() {
            "⌥Tab works. Thumbnails are optional: Grant… turns them on. Skip Thumbnails (or closing) \
             stops this window from opening at launch."
        } else {
            "Everything is set up."
        };
        win.set_message(msg, MsgKind::Info);
        let (note, note_kind) = self.login_note.borrow().setup();
        win.set_login_note(note, note_kind);
        let t2 = Instant::now();
        self.set_own_closed(OwnWin::Setup, false);
        win.show(self.mtm);
        self.update_own_windows();
        log(&format!(
            "setup window shown ({why}): {} in {build_ms:.1} ms, shown in {:.1} ms, wid={}{}",
            if built { "built" } else { "reused" },
            ms_since(t2),
            win.window().windowNumber(),
            if note.is_empty() { "" } else { ", with the start-at-login line" }
        ));
        self.start_setup_poll();
        self.front_setup_later("shown");
    }

    /// An accessory app may be refused activation (at launch nothing was clicked; after a grant
    /// the user is in System Settings): 300 ms after `SetupWindow::show`, if ZTab is not active
    /// with the window key, front it like a switch does (WindowServer request, then ordered in on
    /// this thread).
    fn front_setup_later(&self, why: &'static str) {
        after_on_main(Duration::from_millis(300), move || {
            let Some(st) = state() else { return };
            let Some(win) = st.setup_window() else { return };
            let active = NSApplication::sharedApplication(st.mtm).isActive();
            let key = win.window().isKeyWindow();
            log(&format!("setup window ({why}): app active={active} key={key}"));
            if win.is_visible() && !(active && key)
                && let Some(w) = st.win_info_of(win.window(), setup_window::WINDOW_TITLE)
            {
                log("setup window: not frontmost after activate; fronting it through the focuser");
                st.focuser.focus(w);
            }
        });
    }

    /// A permission was just granted while the window is open: bring it back in front of System
    /// Settings, so the result (and the next step) is seen. Only on that change, never per check.
    fn refront_setup(&self, win: &SetupWindow, why: &'static str) {
        if !win.is_visible() {
            return;
        }
        log(&format!("setup window: {why}: bringing it to the front"));
        win.show(self.mtm);
        self.update_own_windows();
        self.front_setup_later(why);
    }

    /// Show `p` in the window: the rows, the buttons' titles and the main button.
    fn render_setup(&self, win: &SetupWindow, p: &Polled) {
        let (clicks, at_launch) = {
            let c = self.setup.borrow();
            (c.clicks, c.screen_at_launch)
        };
        win.set_ax(p.ax, setup::grant_title(clicks[0]));
        win.set_row(Perm::ScreenRecording, setup::screen_row(p.screen(), at_launch), setup::grant_title(clicks[1]));
        win.set_primary(setup::primary(p.ax, p.screen()));
    }

    fn on_setup_event(&self, e: SetupEvent) {
        let Some(win) = self.setup_window() else { return };
        match e {
            SetupEvent::Grant(perm) => {
                let i = match perm {
                    Perm::Accessibility => 0,
                    Perm::ScreenRecording => 1,
                };
                let before = {
                    let mut c = self.setup.borrow_mut();
                    c.clicks[i] += 1;
                    c.clicks[i] - 1
                };
                let name = perm.name();
                let requested = self.settings.borrow().screen_recording_requested;
                match setup::grant_action(perm, before, requested) {
                    GrantAction::Request => {
                        if perm == Perm::ScreenRecording && !requested {
                            // macOS shows this dialog once per app: later runs open the page.
                            let s = Settings { screen_recording_requested: true, ..*self.settings.borrow() };
                            self.apply_settings(s, "asked macOS for Screen Recording");
                        }
                        // The request APIs talk to tccd and can take a while: never on this thread.
                        log(&format!("setup: Grant {name}: asking macOS (its dialog lists ZTab and offers Open System Settings)"));
                        let spawned = std::thread::Builder::new().name("ztab-setup-request".into()).spawn(move || {
                            let t = Instant::now();
                            let granted = match perm {
                                Perm::Accessibility => setup::request_accessibility(),
                                Perm::ScreenRecording => setup::request_screen_recording(),
                            };
                            log(&format!("setup: {name} request returned granted={granted} after {:.1} ms", ms_since(t)));
                        });
                        if let Err(e) = spawned {
                            log(&format!("setup: could not start the request thread: {e}; opening System Settings instead"));
                            setup::open_pane(perm);
                        }
                        win.set_message(
                            &format!(
                                "In macOS's dialog, click Open System Settings, then turn on ZTab under {name}. \
                                 No dialog? Click Open System Settings… here."
                            ),
                            MsgKind::Info,
                        );
                    }
                    GrantAction::OpenPane => {
                        log(&format!("setup: Grant {name}: opening System Settings ({})", perm.pane_url()));
                        setup::open_pane(perm);
                        win.set_message(
                            &format!(
                                "System Settings › Privacy & Security › {name}: turn on ZTab. \
                                 Not in the list? Click + and choose ZTab in Applications."
                            ),
                            MsgKind::Info,
                        );
                    }
                }
                let last = self.setup.borrow().last;
                self.render_setup(&win, &last.unwrap_or_else(|| self.setup_known()));
            }
            SetupEvent::Restart => self.restart_for_setup("Restart ZTab clicked"),
            SetupEvent::Key(_) | SetupEvent::Moved => self.update_own_windows(),
            SetupEvent::Primary => {
                let kind = win.primary();
                log(&format!("setup window: {} clicked", kind.title()));
                if kind == Primary::SkipThumbnails && !self.settings.borrow().skip_screen_recording {
                    let s = Settings { skip_screen_recording: true, ..*self.settings.borrow() };
                    self.apply_settings(s, "Skip Thumbnails (Set up window)");
                }
                win.close();
            }
            SetupEvent::Closing => {
                self.stop_setup_poll();
                // Closed (not through the main button) with Accessibility on and Screen Recording
                // off, as this opening's checks saw it: the same as Skip Thumbnails, so it does
                // not open at every launch for a permission the user did not give.
                let (checked, restarting) = {
                    let c = self.setup.borrow();
                    (c.checked.then_some(c.last).flatten(), c.restarting)
                };
                if !restarting && setup::skip_on_close(checked.as_ref()) && !self.settings.borrow().skip_screen_recording {
                    let s = Settings { skip_screen_recording: true, ..*self.settings.borrow() };
                    self.apply_settings(s, "Set up window closed without Screen Recording (as Skip Thumbnails)");
                }
                log("setup window closed");
                self.set_own_closed(OwnWin::Setup, true);
                self.update_own_windows();
                let wid = win.window().windowNumber();
                if wid > 0 {
                    self.thumbs.forget(wid as u32);
                }
                self.focus_away(OwnWin::Setup, "closed");
            }
        }
    }

    /// Check the permissions about every second on a `ztab-setup-poll` thread while the window
    /// is open (see `setup::poll`); each result is handled on the main thread.
    fn start_setup_poll(&self) {
        if self.setup.borrow().poll_stop.is_some() {
            return;
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let mut c = self.setup.borrow_mut();
            c.poll_stop = Some(stop.clone());
            c.poll_logged = false;
        }
        let exe = std::env::current_exe().unwrap_or_default();
        let spawned = std::thread::Builder::new().name("ztab-setup-poll".into()).spawn(move || {
            let mut first = true;
            while !stop.load(Ordering::SeqCst) {
                let p = setup::poll(&exe, std::mem::replace(&mut first, false));
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                DispatchQueue::main().exec_async(move || {
                    if let Some(st) = state() {
                        st.on_setup_poll(p);
                    }
                });
                for _ in 0..10 {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        if let Err(e) = spawned {
            log(&format!("setup: could not start the status checks: {e}"));
            self.setup.borrow_mut().poll_stop = None;
            if let Some(w) = self.setup_window() {
                w.set_primary_enabled(true);
            }
        }
    }

    fn stop_setup_poll(&self) {
        if let Some(stop) = self.setup.borrow_mut().poll_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
    }

    /// A status check: show it; Accessibility granted starts the tap and the window model now;
    /// Screen Recording granted after launch restarts ZTab (once).
    fn on_setup_poll(&self, p: Polled) {
        if self.setup.borrow().poll_stop.is_none() {
            return; // the window closed meanwhile
        }
        let (prev, logged) = {
            let mut c = self.setup.borrow_mut();
            c.checked = true;
            (c.last.replace(p), std::mem::replace(&mut c.poll_logged, true))
        };
        if !logged || prev.is_none_or(|q| !q.same_state(&p)) {
            log(&format!(
                "setup: accessibility={} screen_recording={} (this process {}, helper process {}); checked off the main thread in {:.1} / {:.1} / {} ms",
                p.ax,
                p.screen(),
                p.screen_here,
                p.screen_child.map(|b| b.to_string()).unwrap_or_else(|| "not asked".into()),
                p.ax_ms,
                p.screen_ms,
                p.child_ms.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into())
            ));
        }
        let Some(win) = self.setup_window() else { return };
        self.render_setup(&win, &p);
        win.set_primary_enabled(true);
        let ax_flipped = p.ax && prev.is_some_and(|q| !q.ax);
        if p.ax && (ax_flipped || self.hk_handle.get().is_none() || self.model.borrow().is_none()) {
            if ax_flipped {
                log("setup: Accessibility granted: starting the tap and the window model");
                self.setup.borrow_mut().await_tap = self.hk_handle.get().is_none();
                // "⌥Tab works" is said once the tap is live (`hotkey_installed`); if it is not
                // after a few seconds, point at Restart ZTab.
                after_on_main(Duration::from_secs(4), || {
                    let Some(st) = state() else { return };
                    if st.hk_handle.get().is_none()
                        && let Some(w) = st.setup_window().filter(|w| w.is_visible())
                    {
                        log("setup: Accessibility is granted but the tap is not live after 4 s");
                        w.set_message("Accessibility is on, but ⌥Tab did not start. Click Restart ZTab.", MsgKind::Warning);
                    }
                });
            }
            self.try_install_hotkey();
            self.ensure_model(false);
            self.refresh_menu();
        }
        let (at_launch, restart_saw_screen, restarting) = {
            let c = self.setup.borrow();
            (c.screen_at_launch, c.restart_saw_screen, c.restarting)
        };
        if restarting {
            return;
        }
        let screen_flipped = p.screen() && !prev.is_some_and(|q| q.screen());
        if setup::should_auto_restart(&p, at_launch, restart_saw_screen) {
            win.set_message("Screen Recording is on: restarting ZTab so that it can use it…", MsgKind::Info);
            self.restart_for_setup("Screen Recording was granted");
        } else if p.screen() && !at_launch && restart_saw_screen && screen_flipped {
            win.set_message(
                "Screen Recording is on, but macOS has not given it to this ZTab yet. Click Restart ZTab.",
                MsgKind::Warning,
            );
            self.refront_setup(&win, "Screen Recording granted");
        } else if ax_flipped {
            win.set_message(
                if self.hk_handle.get().is_some() { self.ax_works_message(&p) } else { "Accessibility is on: starting ⌥Tab…" },
                MsgKind::Info,
            );
            self.refront_setup(&win, "Accessibility granted");
        }
    }

    fn ax_works_message(&self, p: &Polled) -> &'static str {
        if p.screen() { "Accessibility is on: ⌥Tab works now." } else { "Accessibility is on: ⌥Tab works now. Thumbnails are optional." }
    }

    /// The tap went live: say so in the Set up window when it is waiting for it.
    fn setup_tap_live(&self) {
        if !std::mem::replace(&mut self.setup.borrow_mut().await_tap, false) {
            return;
        }
        let Some(w) = self.setup_window().filter(|w| w.is_visible()) else { return };
        let Some(p) = self.setup.borrow().last else { return };
        w.set_message(self.ax_works_message(&p), MsgKind::Info);
    }

    /// Restart ZTab (see `setup::relaunch_plan`): the new ZTab opens the window again (marker).
    /// Off the main thread: the marker, the plan and launchctl or the helper.
    fn restart_for_setup(&self, why: &str) {
        self.restart_self(why, None, None);
    }

    /// What a restart runs: `$XPC_SERVICE_NAME` for `setup::relaunch_plan` and the arguments.
    /// Isolated through $ZTAB_SETTINGS_DIR (the restarted ZTab does not inherit it): kept isolated
    /// with the flag, and never restarted through the (user's) login agent.
    fn restart_args(&self) -> (Option<String>, Vec<String>) {
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        let mut xpc = std::env::var("XPC_SERVICE_NAME").ok();
        if self.paths.isolated {
            xpc = None;
            if !args.iter().any(|a| a == "--settings-dir")
                && let Some(dir) = self.paths.settings_file.parent()
            {
                args.push("--settings-dir".into());
                args.push(dir.to_string_lossy().into_owned());
            }
        }
        (xpc, args)
    }

    /// The stall watcher restarts ZTab when its main thread has been stuck in one unit of work
    /// for `after` and still is a second later (`sysstate::StallDetector::escalate`): the reopen
    /// event of a ZTab opened again while stuck lands on that stuck thread, and nothing else
    /// would end it. The restarted ZTab shows its status, saying it restarted and why. After
    /// such a restart it does not restart for this again within `WEDGE_REPEAT_GUARD_S`.
    fn arm_wedge_watchdog(&self, after: Duration) {
        let (xpc, args) = self.restart_args();
        let exe = std::env::current_exe().map(|p| std::fs::canonicalize(&p).unwrap_or(p)).unwrap_or_default();
        let fallback_exe = Some(std::path::PathBuf::from(&reopen::identity().stable));
        let w = setup::WedgeRestart { xpc, exe, fallback_exe, args, marker: health::marker_path(), log, flush: flush_log };
        let action = Box::new(move |blocked: Duration| {
            let at = WEDGE_RESTARTED_AT_MS.load(Ordering::SeqCst);
            let ago_s = now_ms().saturating_sub(at) as f64 / 1000.0;
            if at > 0 && ago_s < WEDGE_REPEAT_GUARD_S {
                log(&format!(
                    "wedge: the main thread has been stuck for {:.1} s; not restarting: this ZTab comes from a restart for that {ago_s:.0} s ago",
                    blocked.as_secs_f64()
                ));
                return;
            }
            setup::wedge_restart(&w, blocked, now_secs());
        });
        // The run-loop detector comes first (`start_stall_detector`); a probe one cannot escalate.
        let armed = self.stall.borrow().first().is_some_and(|d| d.escalate(after, WEDGE_CONFIRM, action));
        log(&format!(
            "wedge watchdog: {} (main thread stuck in one unit of work for {:.0} s, and still {} ms later: ZTab restarts itself)",
            if armed { "armed" } else { "not armed (no run-loop stall detector)" },
            after.as_secs_f64(),
            WEDGE_CONFIRM.as_millis()
        ));
    }

    /// Restart ZTab: for the Set up window (`health` None: its marker makes the new ZTab open
    /// that window again), or for a health check (`health`: the reason; its marker makes the new
    /// ZTab show its status, saying why it restarted, and keeps it from restarting again for the
    /// tap). Isolated settings stay isolated and never go through the user's login agent.
    /// `exe`: start this binary (the path ZTab is opened by, when another binary was installed
    /// there) instead of this process's own (which an upgrade may have removed).
    fn restart_self(&self, why: &str, health: Option<String>, exe: Option<std::path::PathBuf>) {
        if std::mem::replace(&mut self.setup.borrow_mut().restarting, true) {
            return;
        }
        if health.is_none()
            && let Some(w) = self.setup_window()
        {
            w.set_message("Restarting ZTab…", MsgKind::Info);
        }
        let (xpc, args) = self.restart_args();
        // Whether Screen Recording was seen granted: then the new ZTab does not restart itself
        // for it again (see `setup::should_auto_restart`).
        let screen_seen = self.setup.borrow().last.is_some_and(|p| p.screen());
        let who = if health.is_some() { "health" } else { "setup" };
        log(&format!("{who}: restarting ZTab ({why}); XPC_SERVICE_NAME={xpc:?}; screen recording seen={screen_seen}"));
        let spawned = std::thread::Builder::new().name("ztab-restart".into()).spawn(move || {
            let uid = unsafe { libc::getuid() };
            let exe = exe.unwrap_or_else(|| std::env::current_exe().map(|p| std::fs::canonicalize(&p).unwrap_or(p)).unwrap_or_default());
            let marker = match &health {
                None => setup::write_marker(&setup::marker_path(), now_secs(), screen_seen),
                Some(reason) => health::write_marker(&health::marker_path(), now_secs(), reason),
            };
            if let Err(e) = marker {
                log(&format!("{who}: could not write the restart marker: {e}"));
            }
            let flush = || log_flush(Duration::from_millis(500));
            let exit = || DispatchQueue::main().exec_async(|| exit_now(0));
            if setup::relaunch_then_exit(xpc.as_deref(), uid, &exe, &args, who, log, &flush, &exit).is_ok() {
                return;
            }
            DispatchQueue::main().exec_async(|| {
                let Some(st) = state() else { return };
                st.setup.borrow_mut().restarting = false;
                let msg = "ZTab could not restart itself (see ~/Library/Logs/ztab.log). Quit it and open it again.";
                if let Some(w) = st.setup_window().filter(|w| w.is_visible()) {
                    w.set_message(msg, MsgKind::Error);
                }
                if let Some(w) = st.settings_window().filter(|w| w.is_visible()) {
                    w.set_message(msg, MsgKind::Error);
                }
            });
        });
        if let Err(e) = spawned {
            log(&format!("setup: could not start the restart thread: {e}"));
            self.setup.borrow_mut().restarting = false;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Opened by hand: the health check and its status (see health.rs, reopen.rs)
// ---------------------------------------------------------------------------------------------

/// The health check's tap probe: how long the tap thread gets to answer.
const TAP_PROBE_WAIT: Duration = Duration::from_millis(500);
/// The main thread stuck in one unit of work this long (`--wedge-restart-s`; 0: never), and still
/// [`WEDGE_CONFIRM`] later: ZTab restarts itself (`State::arm_wedge_watchdog`). The longest
/// real stall in the logs so far is about 0.1 s; tests inject up to 9 s.
const WEDGE_RESTART_S: f64 = 15.0;
const WEDGE_CONFIRM: Duration = Duration::from_secs(1);
/// After a restart for a stuck main thread, the restarted ZTab does not restart for that again
/// for this long (no restart loop when it gets stuck at once again).
const WEDGE_REPEAT_GUARD_S: f64 = 600.0;
/// When this process was started by a restart for a stuck main thread (unix ms; 0: it was not).
static WEDGE_RESTARTED_AT_MS: AtomicU64 = AtomicU64::new(0);

/// Write out the log (a restart off the main thread, before it ends this process).
fn flush_log() {
    log_flush(Duration::from_millis(500));
}

/// The listener's self-check found that another ZTab holds the instance lock now and answers
/// (this one lost its lock file): quit, so that one ZTab runs.
fn quit_for_holder(why: &str) {
    log(&format!("reopen: {why}"));
    DispatchQueue::main().exec_async(|| exit_now(0));
}
/// Re-runs of the check while the tap is being installed (every 500 ms).
const TAP_START_WAITS: u32 = 6;

impl State {
    /// ZTab was opened by hand (`trigger`): check that everything works, fix what can be fixed
    /// and show the result (the Settings window with a status line, or the Set up window when a
    /// permission is missing), or restart once when the event tap does not work. The checks that
    /// can block (permissions, the tap thread, the login agent, the lock and socket files) run
    /// off the main thread; this only reads ZTab's own state. While a switcher session is open it
    /// waits (250 ms at a time), so it never comes between the user and ⌥Tab. `quiet` (right after
    /// login): everything is checked and repaired the same, but a window opens only when something
    /// is wrong or was fixed (`health::worth_showing`).
    fn health_check(&self, trigger: Trigger, quiet: bool) {
        if self.active.get() {
            log(&format!("health ({trigger:?}): postponed (switcher open)"));
            after_on_main(Duration::from_millis(250), move || {
                if let Some(st) = state() {
                    st.health_check(trigger, quiet);
                }
            });
            return;
        }
        {
            let mut h = self.health.borrow_mut();
            if h.running {
                h.again = Some(trigger);
                h.show |= !quiet;
                log(&format!("health ({trigger:?}): a check is under way; it shows its result{}", if h.show { "" } else { " if something is wrong" }));
                return;
            }
            h.running = true;
            h.show = !quiet;
        }
        // What the watchdog does every 1.5 s, done now: the tap and the window model start once
        // Accessibility is granted.
        self.try_install_hotkey();
        let hk = self.hk_handle.get();
        let installing = self.hk_installing.get();
        let model = match self.model() {
            None => health::Model::NotStarted,
            Some(m) if m.ready() => health::Model::Ready { windows: m.snapshot().windows.len() },
            Some(_) => health::Model::Starting { secs: self.model_started_at.get().map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0) },
        };
        let longest_stall_ms = self.stall.borrow().iter().map(|d| d.stalls().1).fold(0.0, f64::max);
        let secure_input = self.secure.borrow().as_ref().map(|s| s.app_name.clone());
        let skip_screen = self.settings.borrow().skip_screen_recording;
        let (screen_at_launch, restart_saw_screen) = {
            let c = self.setup.borrow();
            (c.screen_at_launch, c.restart_saw_screen)
        };
        let (restarted_by_health, launch_notes, inject_tap) = {
            let h = self.health.borrow();
            (h.restarted_for.is_some(), h.launch_notes.clone(), h.inject_tap)
        };
        // The login agent on the settings thread (in order with the checkbox's writes): pointed
        // at this copy when it starts another one, only if it is on and this copy is installed.
        let (ltx, lrx) = mpsc::sync_channel::<health::Login>(1);
        let paths = self.paths.clone();
        let program = settings::current_program();
        self.writer.run(move || {
            let state = paths.login_state(&program);
            let placement = settings::install_placement(&program, settings::read_only_volume(&program));
            let login = match (health::login_repair(&state, placement), state) {
                (health::LoginRepair::Repoint, settings::LoginState::Elsewhere { program: from, exists }) => {
                    match paths.set_login_file(true, &program) {
                        Ok(()) => {
                            log(&format!(
                                "health: start at login started {from} ({}); {} now starts {program}",
                                if exists { "another copy" } else { "a removed copy" },
                                paths.agent_plist.display()
                            ));
                            health::Login::Repointed { from, existed: exists }
                        }
                        Err(e) => health::Login::RepointFailed { from, error: e.to_string() },
                    }
                }
                (health::LoginRepair::Leave(why), settings::LoginState::Elsewhere { program, exists }) => {
                    health::Login::LeftElsewhere { program, exists, why }
                }
                (_, settings::LoginState::On) => health::Login::On,
                _ => health::Login::Off,
            };
            let _ = ltx.send(login);
        });
        let exe = std::env::current_exe().unwrap_or_default();
        let t = Instant::now();
        let spawned = std::thread::Builder::new().name("ztab-health".into()).spawn(move || {
            let polled = setup::poll(&exe, true);
            let tap = if !polled.ax {
                health::Tap::NoAccess
            } else if let Some(h) = hk {
                match h.probe(TAP_PROBE_WAIT) {
                    _ if inject_tap => health::Tap::Installed { was_enabled: true, enabled: true, responsive: false },
                    None => health::Tap::Installed { was_enabled: false, enabled: false, responsive: false },
                    Some(true) => health::Tap::Installed { was_enabled: true, enabled: true, responsive: true },
                    Some(false) => {
                        h.reenable();
                        std::thread::sleep(Duration::from_millis(200));
                        let now = h.probe(TAP_PROBE_WAIT);
                        health::Tap::Installed { was_enabled: false, enabled: now == Some(true), responsive: now.is_some() }
                    }
                }
            } else if installing {
                health::Tap::Starting
            } else {
                health::Tap::Missing
            };
            let (lock, socket) = reopen::check_ipc();
            if matches!(lock, reopen::LockCheck::OtherHolder(_))
                && let Some(pid) = reopen::yield_to_holder(&reopen::Ipc::user(), true, quiet, log)
            {
                // This ZTab lost its lock file and another one runs with the lock: that one shows
                // its status; this one quits, so that one ZTab runs.
                log(&format!("health ({trigger:?}): another ZTab (pid {pid}) holds the instance lock now and shows its status: quitting"));
                DispatchQueue::main().exec_async(|| exit_now(0));
                return;
            }
            let login = lrx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|_| {
                log("health: the login agent was not checked within 3 s (settings thread busy)");
                health::Login::Off
            });
            let inputs = health::Inputs {
                ax: polled.ax,
                screen_now: polled.screen(),
                screen_at_launch,
                skip_screen,
                restart_saw_screen,
                tap,
                restarted_by_health,
                replaced: reopen::replaced_on_disk(reopen::identity()),
                secure_input,
                model,
                longest_stall_ms,
                login,
                lock,
                socket,
                launch_notes,
            };
            let plan = health::plan(&inputs);
            let ms = ms_since(t);
            DispatchQueue::main().exec_async(move || {
                if let Some(st) = state() {
                    st.apply_health(trigger, inputs, plan, ms);
                }
            });
        });
        if let Err(e) = spawned {
            log(&format!("health: could not start the check thread: {e}"));
            self.health.borrow_mut().running = false;
            self.show_settings();
        }
    }

    /// Carry out a health plan (main thread): log it, start what is not running, then restart,
    /// or show the Set up window or the status.
    fn apply_health(&self, trigger: Trigger, inputs: health::Inputs, plan: health::Plan, ms: f64) {
        log(&format!("health ({trigger:?}): {} (checked off the main thread in {ms:.0} ms)", health::describe(&inputs)));
        let again = {
            let mut h = self.health.borrow_mut();
            h.running = false;
            let again = h.again.take();
            let show = h.show;
            if inputs.tap == health::Tap::Starting && h.tap_waits < TAP_START_WAITS {
                h.tap_waits += 1;
                drop(h);
                log("health: the tap is being installed; checking again in 500 ms");
                after_on_main(Duration::from_millis(500), move || {
                    if let Some(st) = state() {
                        st.health_check(trigger, !show);
                    }
                });
                return;
            }
            if self.active.get() {
                drop(h);
                // ⌥Tab was pressed meanwhile: show nothing now; check again after the session.
                log("health: a switcher session opened meanwhile; checking again after it");
                self.health_check(trigger, !show);
                return;
            }
            h.tap_waits = 0;
            if !show && !health::worth_showing(&plan) {
                // Quiet (right after login): all is well, nothing to show. The launch notes stay
                // for the next status.
                drop(h);
                if plan.start_model {
                    self.ensure_model(false);
                }
                log(&format!(
                    "health ({trigger:?}): quiet check (right after login): nothing wrong, nothing fixed: no window (notes: {:?})",
                    plan.notes
                ));
                return;
            }
            // The notes of this launch are shown once.
            h.launch_notes.clear();
            again
        };
        if plan.start_model {
            self.ensure_model(false);
        }
        log(&format!(
            "health: plan: ui={:?} restart={:?} fixed={:?} problems={:?} notes={:?}",
            plan.ui, plan.restart, plan.fixed, plan.problems, plan.notes
        ));
        match &plan.restart {
            Some(health::Restart::ScreenRecording) => {
                // Seen granted (the new ZTab does not restart for it again); the Set up window
                // reopens there with the result.
                self.setup.borrow_mut().last = Some(setup::Polled {
                    ax: inputs.ax,
                    screen_here: false,
                    screen_child: Some(true),
                    ax_ms: 0.0,
                    screen_ms: 0.0,
                    child_ms: None,
                });
                self.restart_for_setup(&format!("opened by hand ({trigger:?}): Screen Recording was granted after launch"));
                return;
            }
            Some(health::Restart::Tap(why)) => {
                self.show_status(&plan);
                self.restart_self(&format!("opened by hand ({trigger:?}): {why}"), Some(why.clone()), None);
                return;
            }
            Some(health::Restart::Replaced(path)) => {
                self.show_status(&plan);
                let why = format!("another ZTab binary was installed at {path}");
                self.restart_self(&format!("opened by hand ({trigger:?}): {why}"), Some(why), Some(std::path::PathBuf::from(path)));
                return;
            }
            None => {}
        }
        match plan.ui {
            health::Ui::Setup(why) => self.show_setup(&format!("opened by hand ({trigger:?}): {why}")),
            health::Ui::Settings => self.show_status(&plan),
        }
        if let Some(t) = again
            && t != trigger
        {
            log(&format!("health: another check was asked for meanwhile ({t:?}); its window is open already"));
        }
    }

    /// The Settings window with the health status as its message (and the first-launch note).
    fn show_status(&self, plan: &health::Plan) {
        let b = self.settings.borrow().hotkeys.all;
        let shortcut = format!("hold {} and press {}", b.hold.symbol(), hotkey::key_name(b.key));
        let (mut msg, warn) = health::message(plan, &shortcut);
        let (note, _) = self.login_note.borrow().settings();
        if !note.is_empty() {
            msg = format!("{msg} {note}");
        }
        self.show_settings();
        self.status_shown.set(true);
        if let Some(w) = self.settings_window() {
            w.set_message(&msg, if warn { MsgKind::Warning } else { MsgKind::Info });
        }
        log(&format!("health: status shown in the Settings window ({}): {msg}", if warn { "warning" } else { "info" }));
    }
}

/// A second ZTab asks through the socket (listener thread): handled on the main thread; the
/// listener answers the second process only once this block ran (a wedged main thread does not
/// answer, and is then replaced).
fn on_reopen_request(req: reopen::Request, resp: reopen::Responder) {
    DispatchQueue::main().exec_async(move || {
        let id = reopen::identity();
        let status = reopen::server_status(&id.binid, &req);
        let st = state();
        let deferred = st.as_ref().is_some_and(|s| s.active.get());
        let main_ms = resp.received.elapsed().as_secs_f64() * 1000.0;
        let reply = reopen::Reply {
            pid: id.pid,
            exe: id.exe.clone(),
            binid: id.binid.clone(),
            version: id.version.clone(),
            status,
            main_ms,
            deferred,
        };
        if !resp.reply(reply) {
            log(&format!("reopen: the request of pid {} reached the main thread after {main_ms:.0} ms, too late: it takes over", req.pid));
            return;
        }
        if req.probe {
            log(&format!("reopen: pid {} asked as a probe (ztab --reopen-check): answered {status:?} in {main_ms:.1} ms; nothing done", req.pid));
            return;
        }
        log(&format!(
            "reopen: ZTab {} (pid {}, {}) was opened and asked this one: {} (main thread took it in {main_ms:.1} ms{})",
            req.version,
            req.pid,
            req.exe,
            match (status, req.quiet) {
                (reopen::Status::Show, false) if reopen::same_binary(&id.binid, &req.binid) => "the same binary: checking and showing the status",
                (reopen::Status::Show, false) => "another binary that asked this one to stay: checking and showing the status",
                (reopen::Status::Show, true) =>
                    "opened right after login: checking quietly (a window only if something is wrong or was fixed)",
                (reopen::Status::Quitting, _) => "another binary: quitting so that it takes over",
                (reopen::Status::Staying, _) => "another binary, dry run: this ZTab would quit; it stays",
            },
            if deferred { "; a switcher session is open" } else { "" }
        ));
        match status {
            reopen::Status::Show => {
                if let Some(st) = st {
                    st.health_check(Trigger::Request(req.pid), req.quiet);
                }
            }
            reopen::Status::Quitting => after_on_main(Duration::from_millis(300), || exit_now(0)),
            reopen::Status::Staying => {}
        }
    });
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ZTabAppDelegate"]
    #[ivars = ()]
    struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        /// The user opened this copy again while it runs (Finder, Spotlight, Launchpad, `open`):
        /// macOS activates ZTab and sends this. Always checked; right after login (where it may
        /// be a login item rather than the user) quietly: a window only if something is wrong or
        /// was fixed.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _app: &NSApplication, visible: bool) -> bool {
            let since = reopen::secs_since_login();
            let ev = current_apple_event();
            let quiet = reopen::just_logged_in(since) || ev.as_ref().is_some_and(|e| e.login_item);
            log(&format!(
                "reopen: opened again (reopen event {}; visible windows: {visible}){}",
                ev.as_ref().map(|e| e.describe()).unwrap_or_else(|| "?".into()),
                if quiet {
                    format!(
                        ": {:.0} s after login, maybe a login item: checking quietly (a window only if something is wrong or was fixed)",
                        since.unwrap_or(0.0)
                    )
                } else {
                    String::new()
                }
            ));
            if let Some(st) = state() {
                st.health_check(Trigger::Reopen, quiet);
            }
            false
        }

        /// The launch's `oapp` event is the current Apple event here: whether a login item (or a
        /// service) started ZTab (`keyAELaunchedAsLogInItem`), for the launch status
        /// (`launch_status`).
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, n: &NSNotification) {
            let ev = current_apple_event();
            let default_launch = launch_is_default(n);
            log(&format!(
                "launch event: {} (NSApplicationLaunchIsDefaultLaunchKey={})",
                ev.as_ref().map(|e| e.describe()).unwrap_or_else(|| "none".into()),
                default_launch.map(|b| b.to_string()).unwrap_or_else(|| "absent".into())
            ));
            LAUNCH_EVENT.with(|c| c.set(Some(ev.is_some_and(|e| e.login_item))));
        }

        #[unsafe(method(applicationSupportsSecureRestorableState:))]
        fn secure_restorable_state(&self, _app: &NSApplication) -> bool {
            true
        }
    }
);

impl AppDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

/// AppleEvents.h / AERegistry.h.
const AE_OPEN_APPLICATION: u32 = u32::from_be_bytes(*b"oapp");
const KEY_AE_PROP_DATA: u32 = u32::from_be_bytes(*b"prdt");
const KEY_AE_LAUNCHED_AS_LOGIN_ITEM: u32 = u32::from_be_bytes(*b"lgit");
const KEY_AE_LAUNCHED_AS_SERVICE_ITEM: u32 = u32::from_be_bytes(*b"svit");

/// The Apple event being handled (main thread), as far as the launch rules need it.
struct AeInfo {
    class: u32,
    id: u32,
    /// `keyAEPropData`'s enum code, if the event has one.
    prop: Option<u32>,
    /// An `oapp` event marked `keyAELaunchedAsLogInItem` or `keyAELaunchedAsServiceItem` (as its
    /// `keyAEPropData`, or as a parameter of its own).
    login_item: bool,
}

fn fourcc(v: u32) -> String {
    v.to_be_bytes().iter().map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '?' }).collect()
}

impl AeInfo {
    fn describe(&self) -> String {
        format!(
            "{}/{}{}{}",
            fourcc(self.class),
            fourcc(self.id),
            self.prop.map(|p| format!(" prdt={}", fourcc(p))).unwrap_or_default(),
            if self.login_item { " (a login item)" } else { "" }
        )
    }
}

/// `NSAppleEventManager.currentAppleEvent` (main thread: the event AppKit is handling).
fn current_apple_event() -> Option<AeInfo> {
    let ev = objc2_foundation::NSAppleEventManager::sharedAppleEventManager().currentAppleEvent()?;
    // SAFETY: NSAppleEventDescriptor's eventClass / eventID (AEEventClass, AEEventID: FourCharCode)
    // and paramDescriptorForKeyword: (AEKeyword -> NSAppleEventDescriptor, nullable), as in
    // objc2-foundation's generated bindings (gated behind a feature this crate does not enable).
    let class: u32 = unsafe { msg_send![&*ev, eventClass] };
    let id: u32 = unsafe { msg_send![&*ev, eventID] };
    let param = |k: u32| -> Option<Retained<objc2_foundation::NSAppleEventDescriptor>> { unsafe { msg_send![&*ev, paramDescriptorForKeyword: k] } };
    let prop = param(KEY_AE_PROP_DATA).map(|d| d.enumCodeValue());
    let marked = |k: u32| prop == Some(k) || param(k).is_some();
    let login_item = id == AE_OPEN_APPLICATION && (marked(KEY_AE_LAUNCHED_AS_LOGIN_ITEM) || marked(KEY_AE_LAUNCHED_AS_SERVICE_ITEM));
    Some(AeInfo { class, id, prop, login_item })
}

/// `NSApplicationLaunchIsDefaultLaunchKey` of the did-finish-launching notification (for the log).
fn launch_is_default(n: &NSNotification) -> Option<bool> {
    let info = n.userInfo()?;
    // SAFETY: objectForKey: on an NSDictionary with an NSString key; boolValue on the NSNumber it
    // holds for this key.
    let v: Option<Retained<AnyObject>> = unsafe { msg_send![&*info, objectForKey: objc2_app_kit::NSApplicationLaunchIsDefaultLaunchKey] };
    v.map(|v| unsafe { msg_send![&*v, boolValue] })
}

thread_local! {
    /// What `applicationDidFinishLaunching` read from the launch event: whether a login item
    /// started ZTab (`None` until then).
    static LAUNCH_EVENT: Cell<Option<bool>> = const { Cell::new(None) };
}

/// The launch's status check (`feedback`, see `health::Feedback`), once
/// `applicationDidFinishLaunching` has read the launch event, which may say a login item started
/// ZTab (it waits for that up to 2 s, 100 ms at a time).
fn launch_status(delay: Duration, feedback: health::Feedback, health_restart: bool, tries: u32) {
    launch_step(delay, "launch status", move |st| {
        let f = match LAUNCH_EVENT.with(|c| c.get()) {
            None if tries < 20 => {
                launch_status(Duration::from_millis(100), feedback, health_restart, tries + 1);
                return;
            }
            None => {
                log("launch: no launch event within 2 s; going by how ZTab was started");
                feedback
            }
            Some(login_item) => health::feedback_for_launch_event(feedback, login_item, health_restart),
        };
        match f {
            health::Feedback::None => log("launch: the launch event says a login item started ZTab: no status window"),
            health::Feedback::Show => st.health_check(Trigger::Launch, false),
            health::Feedback::IfProblems => st.health_check(Trigger::Launch, true),
        }
    });
}

thread_local! {
    /// NSApplication keeps its delegate weakly.
    static APP_DELEGATE: OnceCell<Retained<AppDelegate>> = const { OnceCell::new() };
}

/// The first-launch rule's inputs and answer for this binary (see `settings::first_launch`):
/// the answer, the program a login agent would start (`settings::current_program`, a Homebrew keg
/// named by its stable `opt` path) and the milliseconds it took (a few `stat`s and a `statfs`).
fn decide_first_launch(paths: &Paths, s: &Settings, prior: settings::PriorRun) -> (FirstLaunch, String, f64) {
    let t = Instant::now();
    let program = settings::current_program();
    let placement = settings::install_placement(&program, settings::read_only_volume(&program));
    let d = settings::first_launch(&paths.first_launch_evidence(s, prior), placement);
    (d, program, ms_since(t))
}

/// `ztab --first-launch-check [--settings-dir <dir>]` (tests, diagnostics): the first-launch rule
/// as a launch runs it (the same evidence, decision and writes), without the GUI and without the
/// single-instance lock, so it runs beside a running ZTab. It writes only in the isolated mode;
/// for the user's own settings it only says what a launch would do. Prints the answer, the login
/// item and the record; exit 0 (1: a write failed). It writes no log line: a log it created would
/// itself count as a sign that ZTab ran before.
fn first_launch_check(paths: &Paths, prior: settings::PriorRun) -> i32 {
    let (loaded, _, _) = paths.load();
    let ev = paths.first_launch_evidence(&loaded, prior);
    let (d, program, ms) = decide_first_launch(paths, &loaded, prior);
    println!("first launch: {d:?} (program {program}; evidence {ev:?}; decided in {ms:.3} ms)");
    let mut code = 0;
    if paths.isolated {
        let a = paths.apply_first_launch(&d, &program);
        println!(
            "applied: login item {:?}; record {:?}; {}",
            a.login,
            a.record,
            if a.done.is_empty() { "nothing to do".to_string() } else { a.done.join("; ") }
        );
        if !a.errors.is_empty() {
            println!("error: {}", a.errors.join("; "));
            code = 1;
        }
    } else {
        println!("dry run: --first-launch-check never changes the user's own settings or login item");
    }
    println!(
        "start at login: {} ({}){}",
        paths.login_state(&program).describe(),
        paths.agent_plist.display(),
        paths.login_program().map(|p| format!(" program {p}")).unwrap_or_default()
    );
    let after = paths.load().0;
    println!(
        "settings: login_item_offered = {} login_item_retry = {} ({})",
        after.login_item_offered,
        after.login_item_retry,
        paths.settings_file.display()
    );
    code
}

/// The Settings window's warning for a login agent that would not start this ZTab.
fn login_warning(state: &settings::LoginState) -> Option<String> {
    match state {
        settings::LoginState::Elsewhere { program, exists } => Some(format!(
            "The login item starts {}{}, not this ZTab. Tick the box to start this one at login.",
            if program.is_empty() { "an unknown program" } else { program },
            if *exists { "" } else { " (missing)" }
        )),
        _ => None,
    }
}

/// ZTab's own windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnWin {
    Settings = 0,
    Setup = 1,
}

impl OwnWin {
    fn name(self) -> &'static str {
        match self {
            OwnWin::Settings => "settings window",
            OwnWin::Setup => "setup window",
        }
    }
}

/// A switch to one of ZTab's own windows (the Settings window, or the Set up window when it is
/// fronted after being shown) was fronted (raise thread): order it in on the main thread.
fn raise_own_window(wid: u32) {
    DispatchQueue::main().exec_async(move || {
        let Some(st) = state() else { return };
        let settings = st.settings_window().map(|w| objc2::Message::retain(w.window()));
        let setup = st.setup_window().map(|w| objc2::Message::retain(w.window()));
        let Some(w) = settings.into_iter().chain(setup).find(|w| w.windowNumber() > 0 && w.windowNumber() as u32 == wid) else {
            return;
        };
        if w.isMiniaturized() {
            w.deminiaturize(None);
        }
        NSApplication::sharedApplication(st.mtm).activate();
        w.makeKeyAndOrderFront(None);
    });
}

/// A tap event, queued to the main thread by the tap's handler.
/// Start the event tap on its own `ztab-tap` thread with these shortcuts. Needs nothing else of
/// ZTab (main() calls it before AppKit starts up): every event is queued to the main queue, and
/// so is the result (`State::hotkey_installed`), which the main thread handles once it runs.
fn spawn_tap(bindings: hotkey::Bindings) -> Result<(), String> {
    let handler: hotkey::Handler = Box::new(|ev: HotkeyEvent, session: u64| {
        let at = Instant::now();
        DispatchQueue::main().exec_async(move || hotkey_on_main(ev, session, at));
    });
    Hotkey::spawn(handler, bindings, |res| {
        // On the tap thread: the tap is live from here on (keys are queued to the main queue
        // until the main thread gets to them).
        let live = Instant::now();
        DispatchQueue::main().exec_async(move || {
            if let Some(st) = state() {
                st.hotkey_installed(res, Some(live));
            }
        });
    })
}

fn hotkey_on_main(ev: HotkeyEvent, session: u64, at: Instant) {
    let Some(st) = state() else { return };
    st.hk_handled.set(st.hk_handled.get() + 1);
    // A panic must never unwind into the dispatch queue (that aborts the process).
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.on_hotkey(ev, session, ms_since(at))));
    if r.is_err() {
        log(&format!("panic while handling {ev:?}; session closed"));
        st.close_tap(session);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.end_session()));
    }
}

fn icons_ready() {
    if let Some(st) = state() {
        st.on_icons_ready();
    }
}

// ---------------------------------------------------------------------------------------------
// Status bar menu
// ---------------------------------------------------------------------------------------------

struct MenuParts {
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    _target: Retained<MenuTarget>,
    /// Status lines (disabled items).
    ax: Retained<NSMenuItem>,
    screen: Retained<NSMenuItem>,
    secure: Retained<NSMenuItem>,
    secure_sep: Retained<NSMenuItem>,
    img_normal: Option<Retained<NSImage>>,
    img_secure: Option<Retained<NSImage>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ZTabMenuTarget"]
    #[ivars = ()]
    struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    unsafe impl NSMenuDelegate for MenuTarget {
        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, _menu: &NSMenu) {
            if let Some(st) = state() {
                let t = Instant::now();
                st.refresh_menu();
                log(&format!("status menu opened (refresh {:.1} ms)", ms_since(t)));
            }
        }
    }

    impl MenuTarget {
        #[unsafe(method(openSetup:))]
        fn open_setup(&self, _sender: Option<&AnyObject>) {
            if let Some(st) = state() {
                st.show_setup("status menu");
            }
        }

        #[unsafe(method(openSettings:))]
        fn open_settings_window(&self, _sender: Option<&AnyObject>) {
            if let Some(st) = state() {
                st.show_settings();
            }
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            log("quit from menu");
            log_flush(Duration::from_millis(300));
            let mtm = MainThreadMarker::from(self);
            NSApplication::sharedApplication(mtm).terminate(None);
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

fn menu_item(mtm: MainThreadMarker, title: &str, action: Option<Sel>, key: &str, target: &MenuTarget) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            action,
            &NSString::from_str(key),
        )
    };
    if action.is_some() {
        unsafe { item.setTarget(Some(target)) };
    }
    item
}

fn symbol(name: &str) -> Option<Retained<NSImage>> {
    let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), Some(&NSString::from_str("ZTab")));
    match &img {
        Some(i) => i.setTemplate(true),
        None => log(&format!("SF Symbol {name:?} not found")),
    }
    img
}

fn build_status_item(mtm: MainThreadMarker) -> MenuParts {
    let target = MenuTarget::new(mtm);
    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    let img_normal = symbol(SYMBOL_NORMAL);
    let img_secure = symbol(SYMBOL_SECURE);
    if let Some(button) = item.button(mtm) {
        if let Some(img) = &img_normal {
            button.setImage(Some(img));
        } else {
            button.setTitle(&NSString::from_str("⌥⇥"));
        }
        button.setToolTip(Some(&NSString::from_str("ZTab — Option+Tab window switcher")));
    }

    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    let secure = menu_item(mtm, "⚠ Secure input is on — ⌥Tab is paused by macOS", None, "", &target);
    secure.setEnabled(false);
    secure.setHidden(true);
    menu.addItem(&secure);
    let secure_sep = NSMenuItem::separatorItem(mtm);
    secure_sep.setHidden(true);
    menu.addItem(&secure_sep);
    let header = menu_item(mtm, "ZTab — hold ⌥ and press Tab", None, "", &target);
    header.setEnabled(false);
    menu.addItem(&header);
    let hint = menu_item(mtm, "⌥` cycles windows of the current app", None, "", &target);
    hint.setEnabled(false);
    menu.addItem(&hint);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    // Permission status lines (the menu's delegate refreshes them when it opens) and the Set up
    // window, which grants them.
    let ax = menu_item(mtm, "Accessibility", None, "", &target);
    ax.setEnabled(false);
    menu.addItem(&ax);
    let screen = menu_item(mtm, "Screen Recording", None, "", &target);
    screen.setEnabled(false);
    menu.addItem(&screen);
    let setup_item = menu_item(mtm, SETUP_MENU_TITLE, Some(sel!(openSetup:)), "", &target);
    menu.addItem(&setup_item);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let settings_item = menu_item(mtm, "Settings…", Some(sel!(openSettings:)), ",", &target);
    menu.addItem(&settings_item);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let quit = menu_item(mtm, "Quit ZTab", Some(sel!(quit:)), "q", &target);
    menu.addItem(&quit);
    menu.setDelegate(Some(objc2::runtime::ProtocolObject::from_ref(&*target)));
    item.setMenu(Some(&menu));

    MenuParts { item, menu, _target: target, ax, screen, secure, secure_sep, img_normal, img_secure }
}

/// Lay the status menu out once, with every item visible, so the text measuring and font loading
/// of its first opening happen at launch and not while the user clicks the icon.
fn warm_up_menu(parts: &MenuParts) {
    let t = Instant::now();
    let was_hidden = (parts.secure.isHidden(), parts.secure_sep.isHidden());
    parts.secure.setHidden(false);
    parts.secure_sep.setHidden(false);
    parts.menu.update();
    let size = parts.menu.size();
    parts.secure.setHidden(was_hidden.0);
    parts.secure_sep.setHidden(was_hidden.1);
    log(&format!("status menu warm-up: {:.1} ms ({:.0}x{:.0})", ms_since(t), size.width, size.height));
}

// ---------------------------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------------------------

fn make_state(mtm: MainThreadMarker, paths: Paths, settings: Settings) -> Rc<State> {
    let switcher = Switcher::new(
        mtm,
        Box::new(|idx| {
            if let Some(st) = state() {
                st.on_click(idx);
            }
        }),
        Box::new(|idx| {
            if let Some(st) = state() {
                st.on_hover(idx);
            }
        }),
    );
    // The panel is a tree of Core Animation layers (nothing rasterised on this thread but small
    // label bitmaps), in sRGB like every bitmap it shows (no colour conversion in the commit; see
    // `thumbs::srgb`), and stays ordered in, transparent, between sessions (no window ordering
    // when ⌥Tab opens it). See ui.rs. `ZTAB_PANEL_MODE` (a `--panel-bench` variant name such as
    // `draw` or `tree+rgba8`) overrides it, for measurements.
    let mode = std::env::var("ZTAB_PANEL_MODE").ok().and_then(|s| BenchVariant::parse(&s)).unwrap_or(PANEL_MODE);
    switcher.set_layer_tree(mode.layers);
    switcher.set_keep_ordered_in(mode.keep);
    switcher.set_backing_8bit(mode.rgba8);
    let thumbs = Thumbnailer::new();
    thumbs.set_thumb_size(THUMB_MAX_W, THUMB_MAX_H);
    thumbs.set_on_update(|wid| {
        if let Some(st) = state() {
            st.on_thumb_update(wid);
        }
    });
    let st = Rc::new(State {
        mtm,
        switcher,
        thumbs,
        icons: IconPrefetcher::new(mtm, Some(icons_ready)),
        model: RefCell::new(None),
        model_ready_logged: Cell::new(false),
        usable_logged: Cell::new(false),
        wins: RefCell::new(Vec::new()),
        pending_tiles: RefCell::new(None),
        icon_missing: RefCell::new(HashSet::new()),
        selected: Cell::new(0),
        generation: Cell::new(0),
        active: Cell::new(false),
        opened_at: Cell::new(None),
        open_tap_ms: Cell::new(None),
        session_landed: RefCell::new(Vec::new()),
        hk_handle: Cell::new(None),
        hk_installing: Cell::new(false),
        hk_handled: Cell::new(0),
        tap_session: Cell::new(0),
        menu: RefCell::new(None),
        install_failed_logged: Cell::new(false),
        secure: RefCell::new(None),
        stall: RefCell::new(Vec::new()),
        focuser: Focuser::new(|w, stage, ms| match stage {
            FocusStage::Fronted { ok } => log(&format!("focus: wid={} fronted ok={ok} after {ms:.1} ms", w.wid)),
            FocusStage::Superseded => log(&format!("focus: wid={} skipped: a newer switch replaced it", w.wid)),
            FocusStage::Raised(what) => log(&format!("focus: wid={} {what} after {ms:.1} ms", w.wid)),
            FocusStage::Late => log(&format!("focus: wid={} AX write returned after a newer switch started; checking the newest one", w.wid)),
            FocusStage::Refront { stale_wid, refronted: true } => {
                log(&format!("focus: wid={} re-fronted: wid={stale_wid} came out on top after its late AX write ({ms:.1} ms after the switch)", w.wid))
            }
            FocusStage::Refront { stale_wid, refronted: false } => {
                log(&format!("focus: wid={} kept: the late AX write of wid={stale_wid} did not put it on top", w.wid))
            }
        }),
        paused: Cell::new(None),
        pause_rescan: Cell::new(false),
        activity: Cell::new(Activity::default()),
        activity_slot: Arc::new(Mutex::new(ActivitySlot::default())),
        timers: RefCell::new(Vec::new()),
        on_screen_since: RefCell::new(HashMap::new()),
        timer_mode: Cell::new(None),
        displays_asleep: Cell::new(false),
        session_active: Cell::new(true),
        idle_limit_s: Cell::new(sysstate::IDLE_PAUSE_S),
        user_active_at: Cell::new(None),
        ws_observers: RefCell::new(Vec::new()),
        mru_order: RefCell::new(Vec::new()),
        settings: RefCell::new(settings),
        paths,
        writer: Writer::new(log),
        settings_win: RefCell::new(None),
        login_state: RefCell::new(None),
        login_note: RefCell::new(LoginNote::None),
        setup_win: RefCell::new(None),
        own_closed: Cell::new([true, true]),
        setup: RefCell::new(SetupCtl::default()),
        health: RefCell::new(HealthCtl::default()),
        status_shown: Cell::new(false),
        model_started_at: Cell::new(None),
    });
    STATE.with(|s| {
        let _ = s.set(st.clone());
    });
    st
}

/// `ztab --dump-windows <file>`: write the one-shot window list (verification aid; blocking).
fn dump_windows(path: &str) {
    let list = windows::list_windows();
    let mut out = format!(
        "ax_trusted={} screen_recording={} count={}\n",
        windows::ax_trusted(),
        windows::screen_recording_granted(),
        list.len()
    );
    for w in &list {
        out += &format!(
            "wid={} pid={} app={:?} bundle={:?} title={:?} z={} min={} space={} hidden={} bounds={:?}\n",
            w.wid, w.pid, w.app_name, w.bundle_id, w.title, w.z_index, w.minimized, w.on_current_space, w.hidden_app, w.bounds
        );
    }
    let _ = std::fs::write(path, out);
}

/// Run `f` on the main queue once the model is ready (or after `timeout`).
fn when_model_ready(started: Instant, timeout: Duration, f: fn(&Rc<State>, bool)) {
    let Some(st) = state() else { return };
    let ready = st.model().is_some_and(|m| m.ready());
    if ready || started.elapsed() > timeout {
        f(&st, ready);
        return;
    }
    after_on_main(Duration::from_millis(25), move || when_model_ready(started, timeout, f));
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

static DIAG_PATH: OnceLock<String> = OnceLock::new();

fn exit_now(code: i32) -> ! {
    log_flush(Duration::from_millis(500));
    std::process::exit(code);
}

/// `ztab --dump-model <file>`: start the window model, wait until it is ready, write its
/// snapshot (verification aid).
fn dump_model(st: &Rc<State>, ready: bool) {
    let m = st.model().expect("model started");
    let s = m.snapshot();
    let mut out = format!(
        "ready={ready} ax_trusted={} count={} current={:?} active_pid={:?}\nmru={:?}\nstats: {}\n",
        windows::ax_trusted(),
        s.windows.len(),
        s.current,
        s.active_pid,
        s.mru,
        m.stats()
    );
    for (i, w) in s.windows.iter().enumerate() {
        out += &format!(
            "[{i}] wid={} pid={} app={:?} title={:?} z={} min={} space={} hidden={} ax={} bounds={:?}\n",
            w.wid, w.pid, w.app_name, w.title, w.z_index, w.minimized, w.on_current_space, w.hidden_app, w.has_ax(), w.bounds
        );
    }
    let _ = std::fs::write(DIAG_PATH.get().map(String::as_str).unwrap_or("/dev/stdout"), out);
    exit_now(0);
}

/// `ztab --snapshot <png>`: open the switcher with the real windows, wait for thumbnails,
/// render it to a PNG, exit (verification aid).
fn snapshot_png(st: &Rc<State>, _ready: bool) {
    let path = DIAG_PATH.get().cloned().unwrap_or_else(|| "ztab-snapshot.png".into());
    if !st.open(false, false, None) {
        let _ = std::fs::write(&path, b"");
        exit_now(2);
    }
    st.show_now();
    after_on_main(Duration::from_millis(1500), move || {
        let st = state().unwrap();
        let ok = st.switcher.snapshot_png(&path);
        log(&format!("snapshot {path}: {ok}"));
        exit_now(if ok { 0 } else { 1 });
    });
}

/// One measured show of `--panel-bench`.
struct BenchShow {
    variant: usize,
    screen: usize,
    first_on_screen: bool,
    gap_before_ms: u64,
    show_ms: f64,
    busy_ms: Option<f64>,
    longest_ms: Option<f64>,
}

/// How the real switcher panel is shown (see `make_state`).
const PANEL_MODE: BenchVariant = BenchVariant { layers: true, keep: true, per_display: false, rgba8: true, nofill: false };

/// A way of showing the panel that `--panel-bench` compares.
#[derive(Clone, Copy, Debug)]
struct BenchVariant {
    layers: bool,
    keep: bool,
    per_display: bool,
    rgba8: bool,
    nofill: bool,
}

impl BenchVariant {
    fn parse(s: &str) -> Option<BenchVariant> {
        let mut v = BenchVariant { layers: false, keep: false, per_display: false, rgba8: false, nofill: false };
        for part in s.split('+') {
            match part {
                "v0" | "draw" => {}
                "tree" | "layers" => v.layers = true,
                "keep" => v.keep = true,
                "perdisplay" => v.per_display = true,
                "rgba8" => v.rgba8 = true,
                "nofill" => v.nofill = true,
                _ => return None,
            }
        }
        Some(v)
    }
    fn name(&self) -> String {
        let mut parts = vec![if self.layers { "tree" } else { "draw" }];
        for (on, n) in [(self.keep, "keep"), (self.per_display, "perdisplay"), (self.rgba8, "rgba8"), (self.nofill, "nofill")] {
            if on {
                parts.push(n);
            }
        }
        parts.join("+")
    }
}

/// `ztab --label-check <out>`: diagnostics (posts no input; the panel stays transparent, as in
/// the launch warm-up). Renders two tile labels with this process in the light appearance, then
/// switches this process (only) to the dark one and renders them again, and writes the text
/// colour of each pass: tile labels must follow the panel's appearance (light text when dark).
fn label_check(phase: u32, mut lines: Vec<String>) {
    let Some(st) = state() else { return };
    let app = NSApplication::sharedApplication(st.mtm);
    let name = |dark: bool| {
        // SAFETY: AppKit-provided appearance name statics.
        unsafe { if dark { objc2_app_kit::NSAppearanceNameDarkAqua } else { objc2_app_kit::NSAppearanceNameAqua } }
    };
    let own = std::process::id() as i32;
    let reps = st.icons.get_cg_all(own);
    let tiles = || -> Vec<Tile> {
        (0..2)
            .map(|i| Tile {
                app_name: "Check".into(),
                title: format!("Label colour check {i} WWWW, a long title that must be truncated at the end"),
                aspect: 1.6,
                icon_cg: reps.first().cloned(),
                icon_reps: reps.clone(),
                ..Default::default()
            })
            .collect()
    };
    let next = move |phase: u32, lines: Vec<String>, ms: u64| {
        let lines = Mutex::new(lines);
        after_on_main(Duration::from_millis(ms), move || label_check(phase, lines.into_inner().unwrap_or_default()));
    };
    match phase {
        // This process's icon first (for the label's small icon), at most 1 s.
        p @ 50..=70 => {
            if st.icons.get_cg_all(own).is_empty() && p < 70 {
                next(p + 1, lines, 50);
            } else {
                next(0, lines, 0);
            }
        }
        // Light, then dark: set the app's appearance and show (transparently) once it applied.
        0 | 2 => {
            let dark = phase == 2;
            st.switcher.end_warm_up();
            app.setAppearance(objc2_app_kit::NSAppearance::appearanceNamed(name(dark)).as_deref());
            next(phase + 1, lines, 300);
        }
        1 | 3 => {
            st.switcher.warm_up(tiles());
            next(if phase == 1 { 100 } else { 200 }, lines, 0);
        }
        // Wait (up to 2 s) for the label to land, then read its text colour.
        p if p >= 100 => {
            let base = if p >= 200 { 3 } else { 1 };
            let tries = p % 100;
            let (img, dark_pal) = st.switcher.label_image(0);
            match img {
                None if tries < 40 => next(p + 1, lines, 50),
                _ => {
                    let lum = img.as_deref().and_then(text_luminance);
                    let path = DIAG_PATH.get().cloned().unwrap_or_default();
                    if let Some(i) = img.as_deref() {
                        ui::write_png(i, &format!("{path}.{}.png", if base == 1 { "light" } else { "dark" }));
                    }
                    let effective = app.effectiveAppearance().name().to_string();
                    lines.push(format!(
                        "pass={} app_appearance={effective} palette_dark={dark_pal} label_rendered={} text_luminance={}",
                        if base == 1 { "light" } else { "dark" },
                        img.is_some(),
                        lum.map(|l| format!("{l:.2}")).unwrap_or_else(|| "none".into())
                    ));
                    if base == 1 {
                        next(2, lines, 100);
                    } else {
                        st.switcher.end_warm_up();
                        let lum_of = |pass: &str| {
                            lines.iter().find(|l| l.contains(&format!("pass={pass} "))).and_then(|l| l.rsplit("text_luminance=").next()?.parse::<f64>().ok())
                        };
                        let ok = matches!((lum_of("light"), lum_of("dark")), (Some(a), Some(b)) if a < 0.35 && b > 0.65);
                        lines.push(format!("RESULT {}", if ok { "PASS" } else { "FAIL" }));
                        let path = DIAG_PATH.get().cloned().unwrap_or_else(|| "/dev/stdout".into());
                        let _ = std::fs::write(&path, lines.join("\n") + "\n");
                        exit_now(0);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Mean brightness (0 dark – 1 light) of the most opaque pixels of `img`: its text.
fn text_luminance(img: &objc2_core_graphics::CGImage) -> Option<f64> {
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo};
    let (w, h) = (CGImage::width(Some(img)), CGImage::height(Some(img)));
    // SAFETY: CoreGraphics-provided constant.
    let cs = CGColorSpace::with_name(Some(unsafe { objc2_core_graphics::kCGColorSpaceSRGB }))?;
    let mut buf = vec![0u8; w * h * 4];
    let info = CGImageAlphaInfo::PremultipliedLast.0;
    // SAFETY: `buf` is w*h*4 bytes, rows of w*4 bytes, and outlives the context.
    let ctx = unsafe { CGBitmapContextCreate(buf.as_mut_ptr().cast(), w, h, 8, w * 4, Some(&cs), info)? };
    CGContext::draw_image(Some(&ctx), CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64)), Some(img));
    drop(ctx);
    // The text only: right of the small icon (18 pt + 5 pt gap, at most 2x).
    let text_px: Vec<&[u8]> = buf.chunks_exact(4).enumerate().filter(|(i, _)| i % w >= 50).map(|(_, p)| p).collect();
    // The most opaque pixels are the text's cores (its colour may be translucent itself).
    let max_a = text_px.iter().map(|p| p[3]).max().unwrap_or(0);
    let (mut sum, mut n) = (0.0, 0usize);
    for px in text_px {
        let a = f64::from(px[3]);
        if max_a > 0 && a >= 0.8 * f64::from(max_a) {
            sum += (f64::from(px[0]) + f64::from(px[1]) + f64::from(px[2])) / 3.0 / a;
            n += 1;
        }
    }
    (n > 0).then(|| sum / n as f64)
}

struct Bench {
    out: String,
    screens: Vec<Retained<objc2_app_kit::NSScreen>>,
    variants: Vec<BenchVariant>,
    /// Per variant: one panel per screen (per-display variants) or one for all.
    panels: Vec<Vec<Rc<Switcher>>>,
    tiles: Vec<Tile>,
    /// (variant, screen, wait before the show in ms).
    plan: Vec<(usize, usize, u64)>,
    hold_ms: u64,
    shows: Vec<Rc<RefCell<BenchShow>>>,
    header: String,
}

/// `ztab --panel-bench <out> [--bench-variants v0,layers,keep,layers+keep,layers+keep+perdisplay]
/// [--bench-rounds n] [--bench-gap-ms ms] [--bench-hold-ms ms] [--bench-long-gap-s s]
/// [--bench-no-thumbs] [--bench-no-warmup] [--bench-snapshot png]`: diagnostics (runs beside a
/// running ZTab, posts no input). Compares ways of showing the switcher (`draw`: thumbnails drawn
/// in `drawRect:`; `layers`: thumbnail layers; `keep`: panel kept ordered in between sessions;
/// `perdisplay`: one panel per display), interleaved in one process so they see the same system
/// load: per round, per display, each variant shows the panel with every window (held `hold_ms`,
/// `gap_ms` between shows; then once more per variant after `long_gap_s`). Writes, per show, how
/// long ordering it in took and how long the main thread stayed busy afterwards (Core
/// Animation's commit and the first draw).
fn panel_bench(st: &Rc<State>, _ready: bool) {
    let args: Vec<String> = std::env::args().collect();
    let num = |name: &str, d: u64| arg_value(&args, name).and_then(|v| v.parse().ok()).unwrap_or(d);
    let (rounds, gap_ms, hold_ms, long_gap_s) =
        (num("--bench-rounds", 3), num("--bench-gap-ms", 700), num("--bench-hold-ms", 300), num("--bench-long-gap-s", 0));
    let variants: Vec<BenchVariant> = arg_value(&args, "--bench-variants")
        .unwrap_or_else(|| "v0,layers,keep,layers+keep,layers+keep+perdisplay".into())
        .split(',')
        .filter_map(BenchVariant::parse)
        .collect();
    let no_thumbs = args.iter().any(|a| a == "--bench-no-thumbs");
    let no_warmup = args.iter().any(|a| a == "--bench-no-warmup");
    start_stall_detector(st, None, STALL_SUMMARY_S, STALL_THRESHOLD_MS);
    let Some(m) = st.model() else { exit_now(2) };
    // Capture every window now (the real app has thumbnails from focus changes and refreshes).
    let wids: Vec<u32> = m.snapshot().windows.iter().filter(|w| !w.minimized && !w.hidden_app).map(|w| w.wid).collect();
    if !no_thumbs {
        st.thumbs.capture(wids, THUMB_MAX_W, THUMB_MAX_H, 0, |_, _, _| {});
    }
    after_on_main(Duration::from_secs(5), move || {
        let st = state().unwrap();
        let snap = st.model().unwrap().snapshot();
        let mut group = 0usize;
        let mut tiles = Vec::new();
        for (i, w) in snap.windows.iter().enumerate() {
            if i > 0 && snap.windows[i - 1].pid != w.pid {
                group += 1;
            }
            let mut t = st.make_tile(w, group, false);
            if no_thumbs {
                (t.thumbnail, t.thumb_cg) = (None, None);
            }
            tiles.push(t);
        }
        let screens: Vec<Retained<objc2_app_kit::NSScreen>> = objc2_app_kit::NSScreen::screens(st.mtm).iter().collect();
        let panels: Vec<Vec<Rc<Switcher>>> = variants
            .iter()
            .map(|v| {
                (0..if v.per_display { screens.len() } else { 1 })
                    .map(|_| {
                        let p = Switcher::new(st.mtm, Box::new(|_| {}), Box::new(|_| {}));
                        p.set_layer_tree(v.layers);
                        p.set_keep_ordered_in(v.keep);
                        p.set_backing_8bit(v.rgba8);
                        p.set_skip_fills(v.nofill);
                        Rc::new(p)
                    })
                    .collect()
            })
            .collect();
        let mut plan: Vec<(usize, usize, u64)> = Vec::new();
        for r in 0..rounds as usize {
            for k in 0..screens.len() {
                for j in 0..variants.len() {
                    // Rotate the order each round so no variant always goes first.
                    plan.push(((j + r) % variants.len(), k, gap_ms));
                }
            }
        }
        if long_gap_s > 0 {
            for j in 0..variants.len() {
                plan.push((j, 0, if j == 0 { long_gap_s * 1000 } else { gap_ms }));
            }
        }
        let header = format!(
            "panel bench: {} tiles ({} with thumbnails), {} screens {:?}, variants {:?}, warmup={} rounds={rounds} gap_ms={gap_ms} \
             hold_ms={hold_ms} long_gap_s={long_gap_s} load={}",
            tiles.len(),
            tiles.iter().filter(|t| t.thumbnail.is_some()).count(),
            screens.len(),
            screens.iter().map(|s| (s.frame().origin.x, s.backingScaleFactor())).collect::<Vec<_>>(),
            variants.iter().map(BenchVariant::name).collect::<Vec<_>>(),
            !no_warmup,
            load_average()
        );
        log(&header);
        if !no_warmup {
            // Like the real launch: warm up once (on each display's own panel when per display).
            for (v, ps) in variants.iter().zip(panels.iter()) {
                if v.per_display {
                    for (p, s) in ps.iter().zip(screens.iter()) {
                        p.warm_up_on(tiles.clone(), Some(s));
                    }
                } else {
                    ps[0].warm_up(tiles.clone());
                }
            }
        }
        let bench = Rc::new(RefCell::new(Bench {
            out: DIAG_PATH.get().cloned().unwrap_or_else(|| "/dev/stdout".into()),
            screens,
            variants,
            panels,
            tiles,
            plan,
            hold_ms,
            shows: Vec::new(),
            header,
        }));
        let b2 = bench.clone();
        after_on_main_local(Duration::from_millis(300), move || {
            for ps in &b2.borrow().panels {
                for p in ps {
                    p.end_warm_up();
                }
            }
            bench_step(b2.clone(), 0);
        });
    });
}

/// The 1-minute load average (a busy machine makes every window-server request slower).
fn load_average() -> String {
    let mut l = [0f64; 3];
    // SAFETY: valid buffer of 3 doubles.
    let n = unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    if n >= 1 { format!("{:.1}", l[0]) } else { "?".into() }
}

fn bench_step(bench: Rc<RefCell<Bench>>, i: usize) {
    let Some(&(variant, screen, wait)) = bench.borrow().plan.get(i) else {
        // Let the last show's measurement land, then (with `--bench-snapshot <png>`) capture the
        // panel as the window server shows it (one tile marked minimized), then write the results.
        let png = arg_value(&std::env::args().collect::<Vec<_>>(), "--bench-snapshot");
        after_on_main_local(Duration::from_millis(500), move || match png {
            Some(png) => bench_snapshot(bench, png),
            None => bench_finish(&bench),
        });
        return;
    };
    let b2 = bench.clone();
    after_on_main_local(Duration::from_millis(wait), move || {
        let (panel, scr, tiles, hold) = {
            let b = b2.borrow();
            let ps = &b.panels[variant];
            let panel = ps[if ps.len() > 1 { screen } else { 0 }].clone();
            (panel, b.screens[screen].clone(), b.tiles.clone(), b.hold_ms)
        };
        let first = !b2.borrow().shows.iter().any(|s| {
            let s = s.borrow();
            s.screen == screen && s.variant == variant
        });
        let t = Instant::now();
        panel.show_on(tiles, 0, Some(&scr));
        let show = Rc::new(RefCell::new(BenchShow {
            variant,
            screen,
            first_on_screen: first,
            gap_before_ms: wait,
            show_ms: ms_since(t),
            busy_ms: None,
            longest_ms: None,
        }));
        let s2 = show.clone();
        sysstate::when_main_idle(t, move |busy, longest| {
            let mut s = s2.borrow_mut();
            s.busy_ms = Some(busy);
            s.longest_ms = Some(longest);
        });
        b2.borrow_mut().shows.push(show);
        let b3 = b2.clone();
        after_on_main_local(Duration::from_millis(hold), move || {
            panel.hide();
            bench_step(b3, i + 1);
        });
    });
}

fn bench_snapshot(bench: Rc<RefCell<Bench>>, png: String) {
    let (panel, scr, mut tiles) = {
        let b = bench.borrow();
        (b.panels[0][0].clone(), b.screens[0].clone(), b.tiles.clone())
    };
    if let Some(t) = tiles.iter_mut().find(|t| t.thumbnail.is_some()) {
        t.minimized = true;
    }
    panel.show_on(tiles, 0, Some(&scr));
    after_on_main_local(Duration::from_millis(600), move || {
        let st = state().unwrap();
        let f = panel.panel().frame();
        let wid = panel.panel().windowNumber() as u32;
        // Blocking (up to 1.5 s): acceptable here, the measurements are done.
        let ok = st.thumbs.capture_sync(wid, f.size.width, f.size.height).is_some_and(|img| {
            // SAFETY: null proposed rect, no context or hints.
            let cg = unsafe { img.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) };
            cg.and_then(|cg| {
                let rep = objc2_app_kit::NSBitmapImageRep::initWithCGImage(objc2_app_kit::NSBitmapImageRep::alloc(), &cg);
                // SAFETY: empty properties dictionary.
                unsafe { rep.representationUsingType_properties(objc2_app_kit::NSBitmapImageFileType::PNG, &objc2_foundation::NSDictionary::new()) }
            })
            .is_some_and(|d| d.writeToFile_atomically(&NSString::from_str(&png), true))
        });
        log(&format!("panel bench snapshot {png}: {ok}"));
        panel.hide();
        bench_finish(&bench);
    });
}

fn bench_finish(bench: &Rc<RefCell<Bench>>) {
    let b = bench.borrow();
    let mut out = format!("{} load_at_end={}\n", b.header, load_average());
    let n = b.variants.len();
    let (mut first, mut repeat): (Vec<Vec<f64>>, Vec<Vec<f64>>) = (vec![Vec::new(); n], vec![Vec::new(); n]);
    for (i, s) in b.shows.iter().enumerate() {
        let s = s.borrow();
        let x = b.screens[s.screen].frame().origin.x;
        out += &format!(
            "show {i} {} screen={} (x={x}) first_on_screen={} gap_before_ms={} show_ms={:.2} busy_ms={} longest_unit_ms={}\n",
            b.variants[s.variant].name(),
            s.screen,
            s.first_on_screen,
            s.gap_before_ms,
            s.show_ms,
            s.busy_ms.map(|v| format!("{v:.1}")).unwrap_or("?".into()),
            s.longest_ms.map(|v| format!("{v:.1}")).unwrap_or("?".into())
        );
        if let Some(v) = s.busy_ms {
            if s.first_on_screen { first[s.variant].push(v) } else { repeat[s.variant].push(v) }
        }
    }
    let med = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        if v.is_empty() {
            "n=0".to_string()
        } else {
            format!("n={} median={:.1} p90={:.1} max={:.1}", v.len(), v[v.len() / 2], v[((v.len() - 1) as f64 * 0.9).round() as usize], v[v.len() - 1])
        }
    };
    for j in 0..n {
        out += &format!(
            "variant {}: busy_ms first show on a screen: {}; repeat shows: {} [{}]\n",
            b.variants[j].name(),
            med(&mut first[j]),
            med(&mut repeat[j]),
            b.panels[j][0].layer_info()
        );
    }
    let _ = std::fs::write(&b.out, out);
    log("panel bench done");
    exit_now(0);
}

/// `after_on_main` for closures that are not `Send` (main thread only).
fn after_on_main_local(delay: Duration, f: impl FnOnce() + 'static) {
    let cell = std::cell::RefCell::new(Some(f));
    let block = RcBlock::new(move |_t: NonNull<NSTimer>| {
        if let Some(f) = cell.borrow_mut().take() {
            f();
        }
    });
    // SAFETY: the block lives as long as the timer retains it; one-shot timer on the main run loop.
    let _ = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(delay.as_secs_f64(), false, &block) };
}

/// The run-loop stall detector (no cost while the main thread sleeps), plus the probe detector
/// when `probe_period_ms` is given (`--stall-period-ms`, for tests).
fn start_stall_detector(st: &State, probe_period_ms: Option<u64>, summary_s: u64, threshold_ms: u64) {
    let threshold = Duration::from_millis(threshold_ms.max(1));
    let summary = Some(Duration::from_secs(summary_s.max(1)));
    let mut v = st.stall.borrow_mut();
    if let Some(rl) = CFRunLoop::main() {
        v.push(StallDetector::observe(&rl, threshold, summary, stall_log));
    }
    if let Some(p) = probe_period_ms {
        v.push(StallDetector::start_with_summary(Duration::from_millis(p.max(1)), threshold, summary, stall_log));
    }
}

/// Unix time (ms) up to which every unit of main-thread work counts as launch work: the first
/// second of the run loop (set when it starts).
static LAUNCH_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// Unix time (ms) when the last deferred launch step (`launch_step`) finished.
static LAUNCH_STEP_END_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    (now_secs() * 1000.0) as u64
}

/// The stall detectors' log. A unit of main-thread work above the threshold that is launch work
/// (it ended in the run loop's first second, or a deferred launch step ran in it) is logged as
/// `launch work on the main thread: <ms> ms (…)`, every other one as `main thread stall: …`. Both
/// are real waits for an event that arrives meanwhile (a ⌥Tab pressed during launch work is acted
/// on when it ends); the wording keeps `main thread stall` for ZTab in use.
fn stall_log(s: &str) {
    if let Some(rest) = s.strip_prefix("main thread stall: ") {
        let d = rest.split(' ').next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let now = now_ms();
        let step_end = LAUNCH_STEP_END_MS.load(Ordering::SeqCst);
        if now <= LAUNCH_UNTIL_MS.load(Ordering::SeqCst) || (step_end > 0 && now.saturating_sub(step_end) <= d + 20) {
            log(&format!("launch work on the main thread: {rest}"));
            return;
        }
    }
    log(s);
}

/// A deferred launch step, `delay` from now on the main thread. While a switcher session is open
/// it waits (250 ms at a time), so a ⌥Tab during launch is not held up by work that can wait.
fn launch_step<F: Fn(&State) + Send + Copy + 'static>(delay: Duration, name: &'static str, f: F) {
    after_on_main(delay, move || {
        let Some(st) = state() else { return };
        if st.active.get() {
            log(&format!("launch: {name} postponed (switcher open)"));
            launch_step(Duration::from_millis(250), name, f);
            return;
        }
        f(&st);
        LAUNCH_STEP_END_MS.store(now_ms(), Ordering::SeqCst);
    });
}

/// Launch timeline: (phase, unix time) marks, logged once the run loop is about to start.
struct Timeline(Vec<(&'static str, f64)>);

impl Timeline {
    fn mark(&mut self, what: &'static str) {
        self.0.push((what, now_secs()));
    }
    fn line(&self) -> String {
        let marks: Vec<String> = self.0.iter().map(|(w, t)| format!("{w}={}", since_launch(*t))).collect();
        format!("launch timeline (ms after process start): {}", marks.join(" "))
    }
}

fn main() {
    let mut timeline = Timeline(Vec::new());
    timeline.mark("main");
    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    let args: Vec<String> = std::env::args().collect();

    // Internal: the Set up window's Screen Recording check in a fresh process (exit code 0:
    // granted). Before anything else (no log, no instance lock).
    if args.iter().any(|a| a == "--screen-status") {
        std::process::exit(if windows::screen_recording_granted() { 0 } else { 1 });
    }
    // This binary as it is now (another copy, or a file replaced at this path later, differs).
    let _ = reopen::identity();
    // Opening ZTab while it runs (see reopen.rs): the self-test in a scratch directory (and its
    // child), and the dry run against the running ZTab. No log, no instance lock.
    if let Some(i) = args.iter().position(|a| a == "--reopen-selftest-server") {
        let (Some(dir), Some(mode)) = (args.get(i + 1), args.get(i + 2)) else { std::process::exit(2) };
        reopen::selftest_server(std::path::Path::new(dir), mode);
    }
    if let Some(dir) = arg_value(&args, "--reopen-selftest") {
        std::process::exit(reopen::selftest(std::path::Path::new(&dir)));
    }
    if args.iter().any(|a| a == "--reopen-check") {
        std::process::exit(reopen::reopen_check(&reopen::Ipc::user()));
    }

    if let Some(i) = args.iter().position(|a| a == "--dump-windows") {
        dump_windows(args.get(i + 1).map(String::as_str).unwrap_or("/dev/stdout"));
        return;
    }

    // Settings location: the user's, or `--settings-dir <dir>` / $ZTAB_SETTINGS_DIR (tests).
    let paths = Paths::from_args(&args);
    // Traces of an earlier run for the first-launch rule, before this run makes them: nothing
    // has logged yet (the first line creates the log) and the instance lock (its file) is not
    // taken yet. Three `stat`s.
    let prior = settings::PriorRun::capture(std::path::Path::new(&log_path()));

    // Command line: the login item (scripts/install.sh --login runs `ztab --set-login on`).
    if let Some(v) = arg_value(&args, "--set-login") {
        let on = match v.as_str() {
            "on" | "true" | "1" => true,
            "off" | "false" | "0" => false,
            _ => {
                eprintln!("usage: ztab --set-login on|off [--settings-dir <dir>] [--program <path>]");
                std::process::exit(2);
            }
        };
        let program = arg_value(&args, "--program").unwrap_or_else(settings::current_program);
        match settings::cli_set_login(&paths, on, &program) {
            Ok(line) => {
                println!("{line}");
                log(&format!("--set-login {v}: {line} (program {program})"));
                exit_now(0);
            }
            Err(e) => {
                eprintln!("ztab --set-login {v}: {e}");
                log(&format!("--set-login {v} failed: {e}"));
                exit_now(1);
            }
        }
    }
    if args.iter().any(|a| a == "--login-status") {
        // Relative to this binary: "on" only when the agent starts it.
        let state = paths.login_state(&settings::current_program());
        println!(
            "start at login: {} ({}){}",
            state.describe(),
            paths.agent_plist.display(),
            paths.login_program().map(|p| format!(" program {p}")).unwrap_or_default()
        );
        std::process::exit(match state {
            settings::LoginState::On => 0,
            settings::LoginState::Off => 1,
            settings::LoginState::Elsewhere { .. } => 3,
        });
    }

    if args.iter().any(|a| a == "--first-launch-check") {
        // No log line (see `first_launch_check`), so nothing to flush.
        std::process::exit(first_launch_check(&paths, prior));
    }

    let diag = ["--snapshot", "--dump-model", "--panel-bench", "--label-check"].iter().any(|f| args.iter().any(|a| a == f));
    // One ZTab at a time, whatever settings it uses (the diagnostics modes run beside it). A ZTab
    // opened by hand while another runs asks it to check itself and show its status, or replaces
    // it (another binary, or one that does not answer); right after login it asks quietly; one
    // started by launchd or a script just exits (see reopen.rs).
    let launch_kind = reopen::launch_kind(std::env::var("XPC_SERVICE_NAME").ok().as_deref(), &args, reopen::secs_since_login());
    let mut launch_notes: Vec<String> = Vec::new();
    if !diag {
        let ipc = reopen::Ipc::user();
        let mut held = reopen::take_lock(&ipc);
        if held && reopen::someone_listens(&ipc) {
            // A ZTab whose lock file was removed (the temporary directory is cleaned up) still runs.
            log(&format!(
                "reopen: the instance lock was free, but a ZTab listens on {} (its lock file was removed?): it is the running one",
                ipc.socket.display()
            ));
            reopen::release_lock();
            held = false;
        }
        if !held {
            let dry_run = reopen::dry_run(&args, std::env::var("ZTAB_TAKEOVER").ok().as_deref());
            match reopen::second_instance(&ipc, launch_kind, dry_run, log) {
                reopen::Second::Exit => {
                    log_flush(Duration::from_millis(300));
                    return;
                }
                reopen::Second::Continue(note) => launch_notes.push(note),
            }
        }
        if let Err(e) = reopen::serve(&ipc, Arc::new(on_reopen_request), log, quit_for_holder) {
            log(&format!("reopen: not listening ({e}): a second ZTab opened by hand cannot ask this one"));
        }
    }

    // A tiny file: read here (well under a millisecond) so the tap starts with the right shortcuts.
    let t_settings = Instant::now();
    let (loaded, notes, existed) = paths.load();
    let settings_ms = ms_since(t_settings);

    timeline.mark("settings");

    // Login start: first what the first ⌥Tab needs, each on its own thread, so both work while
    // AppKit starts up below: the event tap (it needs only the shortcuts) and the window model
    // (its background thread enumerates the apps and reads the window list; the per-app threads
    // start once the main run loop runs). Everything else comes after, and what the first switch
    // does not need (status menu, icons, panel and Settings warm-ups, the capture pipeline)
    // waits until the run loop is up.
    let trusted = !diag && windows::ax_trusted();
    // The window-server connection is made here, on the main thread, before any other thread
    // talks to the window server (AppKit adopts it below).
    let _ = windows::main_cid();
    timeline.mark("connection");
    let early_tap = trusted && spawn_tap(loaded.hotkeys).is_ok();
    timeline.mark("tap_spawned");
    let early_model = trusted.then(|| WindowModel::start(mtm));
    timeline.mark("model_started");

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    // ZTab's login agent starts it at login (when the user wants that): never macOS's own relaunch
    // of the apps that ran at logout, which would start it when start at login is off and show
    // up as an argument-free launch right after login (Apple's recommended use for apps that
    // launchd starts: once, never paired with enableRelaunchOnLogin).
    app.disableRelaunchOnLogin();
    // Opening this copy again while it runs (the reopen event): the health check.
    APP_DELEGATE.with(|d| {
        let d = d.get_or_init(|| AppDelegate::new(mtm));
        app.setDelegate(Some(ProtocolObject::from_ref(&**d)));
    });
    timeline.mark("nsapp");

    let st = make_state(mtm, paths, loaded);
    windows::set_own_window_raiser(raise_own_window);
    st.hk_installing.set(early_tap);
    if let Some(m) = early_model {
        st.adopt_model(m);
    }
    timeline.mark("state");

    if let Some(path) = arg_value(&args, "--label-check") {
        let _ = DIAG_PATH.set(path);
        label_check(50, Vec::new());
        app.run();
        return;
    }
    for (flag, f) in [("--snapshot", snapshot_png as fn(&Rc<State>, bool)), ("--dump-model", dump_model), ("--panel-bench", panel_bench)] {
        if args.iter().any(|a| a == flag) {
            let path = arg_value(&args, flag).unwrap_or_else(|| "/dev/stdout".into());
            let _ = DIAG_PATH.set(path);
            st.ensure_model(true);
            when_model_ready(Instant::now(), Duration::from_secs(10), f);
            app.run();
            return;
        }
    }

    let probe_period: Option<u64> = arg_value(&args, "--stall-period-ms").and_then(|v| v.parse().ok());
    let stall_summary = arg_value(&args, "--stall-summary-s").and_then(|v| v.parse().ok()).unwrap_or(STALL_SUMMARY_S);
    let stall_threshold = arg_value(&args, "--stall-threshold-ms").and_then(|v| v.parse().ok()).unwrap_or(STALL_THRESHOLD_MS);
    if let Some(s) = arg_value(&args, "--idle-pause-s").and_then(|v| v.parse::<f64>().ok()) {
        st.idle_limit_s.set(s.max(1.0));
    }
    // One preflight (it costs a few ms of main-thread time), cached from here on when granted.
    let screen_granted = thumbs::screen_capture_allowed();
    log(&format!(
        "starting pid={} ({} ms after process start) ax={} screen={screen_granted} stall_probe_period_ms={probe_period:?} idle_pause_s={}",
        std::process::id(),
        since_launch(now_secs()),
        windows::ax_trusted(),
        st.idle_limit_s.get()
    ));
    log(&format!(
        "settings: {}{} ({}, read in {settings_ms:.2} ms): {}",
        st.paths.settings_file.display(),
        if st.paths.isolated { " [isolated]" } else { "" },
        if existed { "loaded" } else { "no file: defaults" },
        st.settings.borrow().describe()
    ));
    for n in notes {
        log(&format!("settings: {n}"));
    }
    // Start at login on the very first launch (after the diagnostics modes returned above, and
    // only in the ZTab that holds the instance lock).
    st.first_launch_login(prior);

    // Permissions are only checked here, never requested (no system dialog at launch): when one
    // is missing the Set up window opens, and its buttons ask macOS (see setup.rs). It also opens
    // for `--setup-window` and after a restart it made (marker file).
    let reopen = setup::take_marker(&setup::marker_path(), now_secs());
    if let Some(r) = reopen {
        log(&format!("setup: started by a setup restart (screen recording seen granted before it: {})", r.screen_seen));
    }
    {
        let mut c = st.setup.borrow_mut();
        c.screen_at_launch = screen_granted;
        c.ax_at_launch = trusted;
        c.restart_saw_screen = reopen.is_some_and(|r| r.screen_seen);
    }
    let setup_reason = setup::launch_reason(
        trusted,
        screen_granted,
        st.settings.borrow().skip_screen_recording,
        args.iter().any(|a| a == "--setup-window"),
        reopen.is_some(),
    );
    if let Some(why) = setup_reason {
        log(&format!("setup: the Set up window opens at launch: {why}"));
        launch_step(Duration::from_millis(150), "setup window", move |st| st.show_setup(why));
    }
    // Opened by hand (or restarted by a health check): check and show the status once ZTab is up;
    // right after login without arguments: checked, shown only when something is wrong or was
    // fixed; started by a login item (its launch event says so): nothing (see `launch_status`).
    let health_restart = health::take_marker(&health::marker_path(), now_secs());
    if let Some(r) = &health_restart {
        log(&format!("health: started by a health restart ({r})"));
        launch_notes.push(format!("ZTab restarted itself ({r})"));
        if setup::is_wedge_reason(r) {
            // Not again for a while (see `arm_wedge_watchdog`).
            WEDGE_RESTARTED_AT_MS.store(now_ms(), Ordering::SeqCst);
        }
    }
    {
        let mut h = st.health.borrow_mut();
        h.restarted_for = health_restart.clone();
        h.launch_notes = launch_notes;
        h.inject_tap = arg_value(&args, "--inject-health").as_deref() == Some("tap");
    }
    let feedback = health::launch_feedback(launch_kind, setup_reason.is_some(), health_restart.is_some());
    if diag {
        // Never (the diagnostics modes returned above).
    } else if feedback != health::Feedback::None {
        log(&format!(
            "launch: {launch_kind:?}: {} once ZTab is up (unless its launch event says a login item started it)",
            if feedback == health::Feedback::Show {
                "the status is shown"
            } else {
                "checked quietly (a window only if something is wrong or was fixed: maybe a login item)"
            }
        ));
        launch_status(Duration::from_millis(500), feedback, health_restart.is_some(), 0);
    } else {
        log(&format!(
            "launch: {launch_kind:?}: no status window{}",
            if setup_reason.is_some() { " (the Set up window opens)" } else { "" }
        ));
    }
    st.install_workspace_observers();
    // No-ops when they were started above (Accessibility granted).
    st.try_install_hotkey();
    st.ensure_model(false);
    st.schedule_timers();
    timeline.mark("observers");

    // The status item and its menu (a few ms of AppKit work, nothing the first switch needs):
    // right after the run loop's first turns, when the tap and the model are up.
    // Each deferred step waits while a switcher session is open (`launch_step`).
    let menu_warmup = !args.iter().any(|a| a == "--no-menu-warmup");
    launch_step(Duration::from_millis(60), "status item", move |st| {
        let t = Instant::now();
        *st.menu.borrow_mut() = Some(build_status_item(st.mtm));
        if menu_warmup && let Some(m) = st.menu.borrow().as_ref() {
            warm_up_menu(m);
        }
        st.refresh_menu();
        st.refresh_secure_ui();
        log(&format!("status item built in {:.1} ms ({} ms after process start)", ms_since(t), since_launch(now_secs())));
    });
    // The capture pipeline (a ScreenCaptureKit content fetch, off the main thread) once the
    // window model has its first window list, so the two do not compete for the window server.
    launch_step(Duration::from_millis(300), "capture warm-up", |st| st.thumbs.warm_up());
    launch_step(Duration::from_millis(400), "panel warm-up", |st| st.warm_up_panel());
    launch_step(Duration::from_millis(700), "settings window", |st| {
        st.build_settings_window("at launch");
    });
    // The detectors run from the first turn of the run loop: launch work is logged too, as such
    // (`stall_log`).
    LAUNCH_UNTIL_MS.store(now_ms() + 1000, Ordering::SeqCst);
    start_stall_detector(&st, probe_period, stall_summary, stall_threshold);
    // A main thread stuck in one unit of work: restart from the watcher's thread (0: never).
    let wedge_s = arg_value(&args, "--wedge-restart-s").and_then(|v| v.parse::<f64>().ok()).unwrap_or(WEDGE_RESTART_S);
    if wedge_s > 0.0 {
        st.arm_wedge_watchdog(Duration::from_secs_f64(wedge_s));
    } else {
        log("wedge watchdog: off (--wedge-restart-s 0)");
    }
    // Verification aid: block the main thread once, so the stall detectors can be checked in the
    // real app (`--inject-stall-ms 150` must log one stall of about 150 ms), `--inject-stall-at-s`
    // (default 3) after launch.
    if let Some(ms) = arg_value(&args, "--inject-stall-ms").and_then(|v| v.parse::<u64>().ok()) {
        let at = arg_value(&args, "--inject-stall-at-s").and_then(|v| v.parse::<f64>().ok()).unwrap_or(3.0);
        after_on_main(Duration::from_secs_f64(at.max(0.0)), move || {
            log(&format!("injecting a {ms} ms main-thread stall"));
            std::thread::sleep(Duration::from_millis(ms));
        });
    }

    timeline.mark("run_loop");
    log(&timeline.line());
    app.run();
}

/// The windows to capture when the panel appears: the selected one (`sel`) first, then in MRU
/// order (`order`), without those that are minimized or whose app is hidden (there is nothing on
/// screen to capture) and those that are never captured (dialogs).
fn panel_captures(wins: &[WinInfo], order: &[usize], sel: usize) -> Vec<u32> {
    std::iter::once(sel)
        .chain(order.iter().copied().filter(|&i| i != sel))
        .filter_map(|i| wins.get(i))
        .filter(|w| w.capturable && !w.minimized && !w.hidden_app)
        .map(|w| w.wid)
        .collect()
}

/// The on-screen windows that may get their first thumbnail in the background now: those on screen
/// for as long as `wait` (window id, pid) says, `None` being never. `seen`: since when each window
/// has been on screen, kept between calls.
fn first_captures(
    wins: &[WinInfo],
    wait: impl Fn(u32, i32) -> Option<Duration>,
    seen: &mut HashMap<u32, Instant>,
    now: Instant,
) -> Vec<u32> {
    let on_screen: Vec<&WinInfo> =
        wins.iter().filter(|w| w.capturable && w.on_current_space && !w.minimized && !w.hidden_app).collect();
    seen.retain(|wid, _| on_screen.iter().any(|w| w.wid == *wid));
    on_screen
        .into_iter()
        .filter(|w| {
            let since = *seen.entry(w.wid).or_insert(now);
            wait(w.wid, w.pid).is_some_and(|d| now.duration_since(since) >= d)
        })
        .map(|w| w.wid)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(wid: u32, pid: i32) -> WinInfo {
        WinInfo {
            wid,
            pid,
            app_name: String::new(),
            bundle_id: None,
            title: String::new(),
            bounds: (0.0, 0.0, 100.0, 100.0),
            minimized: false,
            on_current_space: true,
            hidden_app: false,
            capturable: true,
            z_index: 0,
            ax: None,
        }
    }

    #[test]
    fn selection_rules() {
        // Next window in the switcher's order (current app's windows first), wrapping.
        assert_eq!(initial_selection(Some(0), 3, false), Some(1));
        assert_eq!(initial_selection(Some(2), 3, false), Some(0));
        assert_eq!(initial_selection(None, 3, false), Some(0));
        // Single window: stays on it.
        assert_eq!(initial_selection(Some(0), 1, false), Some(0));
        assert_eq!(initial_selection(Some(0), 1, true), Some(0));
        // Shift: the one before (the last one from the first).
        assert_eq!(initial_selection(Some(0), 3, true), Some(2));
        assert_eq!(initial_selection(Some(2), 3, true), Some(1));
        assert_eq!(initial_selection(None, 3, true), Some(2));
        assert_eq!(initial_selection(None, 0, false), None);
        assert_eq!(initial_selection(None, 0, true), None);
    }

    #[test]
    fn quick_tap_goes_through_the_current_apps_windows_before_the_next_app() {
        // Model order: app 2 (current 21, then 22), then app 1 (10, 11). MRU: 21, 10, 22, 11.
        let snap = Snapshot {
            windows: vec![win(21, 2), win(22, 2), win(10, 1), win(11, 1)],
            current: Some(0),
            mru: vec![0, 2, 1, 3],
            active_pid: Some(2),
        };
        let (w, cur, _) = filter_snapshot(snap, |_| true);
        let sel = initial_selection(cur, w.len(), false).unwrap();
        assert_eq!(w[sel].wid, 22, "the app's other window, not the more recently used window of app 1");
        // From the app's last window the next step is the next app.
        assert_eq!(w[initial_selection(Some(1), w.len(), false).unwrap()].wid, 10);
    }

    /// A snapshot ordered the way the model orders it (`model::order_mru`); `used`: (wid, seq),
    /// higher = more recent.
    fn ordered(wins: Vec<WinInfo>, current: Option<u32>, used: &[(u32, u64)], active_pid: Option<i32>) -> Snapshot {
        let cur = current.map(|c| wins.iter().position(|w| w.wid == c).unwrap());
        let used: std::collections::HashMap<u32, u64> = used.iter().copied().collect();
        let (windows, current, mru) = model::order_mru(wins, cur, &used, &std::collections::HashMap::new());
        Snapshot { windows, current, mru, active_pid }
    }

    /// The window a quick tap (Shift: `reverse`) switches to, over all windows or only the active
    /// app's (⌥`).
    fn quick_tap(snap: Snapshot, same_app: bool, reverse: bool) -> Option<u32> {
        let active = snap.active_pid;
        let (w, cur, _) = if same_app { filter_snapshot(snap, |w| Some(w.pid) == active) } else { filter_snapshot(snap, |_| true) };
        initial_selection(cur, w.len(), reverse).map(|i| w[i].wid)
    }

    fn minimized(mut w: WinInfo) -> WinInfo {
        w.minimized = true;
        w
    }

    #[test]
    fn quick_tap_prefers_the_current_apps_windows_over_more_recent_apps() {
        // A1 current; B1 (another app) used after A2.
        let wins = || vec![win(1, 10), win(2, 10), win(5, 20)];
        let used = [(5, 9), (2, 8)];
        assert_eq!(quick_tap(ordered(wins(), Some(1), &used, Some(10)), false, false), Some(2));
        // From A2 the toggle goes back to A1 (A1 is now the app's most recent other window).
        assert_eq!(quick_tap(ordered(wins(), Some(2), &[(5, 8), (1, 9)], Some(10)), false, false), Some(1));
        // An app with one window: the next app's most recent window.
        assert_eq!(quick_tap(ordered(wins(), Some(5), &[(1, 9), (2, 8)], Some(20)), false, false), Some(1));
        // The order: all of A's windows, then B: stepping on from A's last window reaches B.
        let s = ordered(wins(), Some(1), &used, Some(10));
        assert_eq!(s.windows.iter().map(|w| w.wid).collect::<Vec<_>>(), vec![1, 2, 5]);
        assert_eq!(initial_selection(Some(1), 3, false).map(|i| s.windows[i].wid), Some(5));
        // Shift: the last window of the list (the least recently used app's last window).
        assert_eq!(quick_tap(ordered(vec![win(1, 10), win(2, 10), win(5, 20), win(6, 20)], Some(1), &[(5, 9), (2, 8), (6, 7)], Some(10)), false, true), Some(6));
    }

    #[test]
    fn quick_tap_reaches_the_apps_minimized_windows_after_its_open_ones() {
        // A1 current, A2 minimized (used most recently), A3 open, B1 another app.
        let used = [(2, 9), (5, 8), (3, 7)];
        let s = ordered(vec![win(1, 10), minimized(win(2, 10)), win(3, 10), win(5, 20)], Some(1), &used, Some(10));
        assert_eq!(s.windows.iter().map(|w| w.wid).collect::<Vec<_>>(), vec![1, 3, 2, 5]);
        assert_eq!(quick_tap(s, false, false), Some(3), "the app's open window first");
        // Only a minimized other window: it is still the app's next window, before the next app.
        let s = ordered(vec![win(1, 10), minimized(win(2, 10)), win(5, 20)], Some(1), &[(5, 9), (2, 8)], Some(10));
        assert_eq!(quick_tap(s, false, false), Some(2));
        // From a single-window app: the next app is the one whose open window was used most
        // recently (C1), not B, whose most recent window B1 is minimized and whose open B2 is old.
        let s = ordered(vec![win(1, 10), minimized(win(21, 20)), win(31, 30), win(22, 20)], Some(1), &[(21, 9), (31, 8), (22, 7)], Some(10));
        assert_eq!(quick_tap(s, false, false), Some(31));
    }

    #[test]
    fn quick_tap_without_a_current_window_or_from_a_single_window_app() {
        // Desktop focus (no current window): the most recent window, its app's group first.
        let wins = || vec![win(1, 10), win(2, 10), win(5, 20)];
        let s = ordered(wins(), None, &[(5, 9), (1, 8), (2, 7)], Some(30));
        assert_eq!(s.windows.iter().map(|w| w.wid).collect::<Vec<_>>(), vec![5, 1, 2]);
        assert_eq!(quick_tap(s, false, false), Some(5));
        // ⌥` with the active app's focused window not listed: the app's most recent window.
        assert_eq!(quick_tap(ordered(wins(), None, &[(5, 9), (2, 8), (1, 7)], Some(10)), true, false), Some(2));
        // ⌥` from A1: the app's other window, never another app's.
        assert_eq!(quick_tap(ordered(wins(), Some(1), &[(5, 9), (2, 8)], Some(10)), true, false), Some(2));
        // ZTab's own Settings window (its app's only window) current: the next app's most recent
        // window.
        let own = std::process::id() as i32;
        let s = ordered(vec![win(99, own), win(1, 10), win(2, 10)], Some(99), &[(2, 9), (1, 8)], Some(own));
        assert_eq!(quick_tap(s, false, false), Some(2));
    }

    #[test]
    fn panel_captures_the_selected_window_first_then_by_recent_use() {
        let hidden = WinInfo { hidden_app: true, ..win(4, 30) };
        let wins = vec![win(1, 10), win(2, 10), minimized(win(3, 20)), hidden, win(5, 40)];
        assert_eq!(panel_captures(&wins, &[0, 4, 3, 2, 1], 1), vec![2, 1, 5]);
    }

    #[test]
    fn panel_never_captures_a_dialog_even_when_selected() {
        let dialog = WinInfo { capturable: false, ..win(2, 10) };
        let wins = vec![win(1, 10), dialog, win(5, 20)];
        assert_eq!(panel_captures(&wins, &[0, 1, 2], 1), vec![1, 5]);
    }

    #[test]
    fn first_capture_only_of_settled_windows_that_are_on_screen() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let hidden = WinInfo { hidden_app: true, ..win(3, 30) };
        let elsewhere = WinInfo { on_current_space: false, ..win(4, 30) };
        let dialog = WinInfo { capturable: false, ..win(5, 40) };
        let wins = vec![win(1, 10), minimized(win(2, 20)), hidden, elsewhere, dialog, win(6, 50), win(7, 60)];
        // 6: its app's Accessibility does not answer. 7: its subrole is not known yet.
        let wait = |wid: u32, _| match wid {
            6 => Some(Duration::from_secs(10)),
            7 => None,
            _ => Some(Duration::from_secs(3)),
        };
        let mut seen = HashMap::new();
        assert!(first_captures(&wins, wait, &mut seen, at(0)).is_empty(), "just opened");
        assert!(first_captures(&wins, wait, &mut seen, at(2)).is_empty());
        assert_eq!(first_captures(&wins, wait, &mut seen, at(4)), vec![1]);
        assert_eq!(first_captures(&wins, wait, &mut seen, at(10)), vec![1, 6]);
    }

    #[test]
    fn first_capture_wait_starts_again_when_a_window_comes_back() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let wait = |_, _| Some(Duration::from_secs(3));
        let mut seen = HashMap::new();
        first_captures(&[win(1, 10)], wait, &mut seen, at(0));
        assert!(first_captures(&[minimized(win(1, 10))], wait, &mut seen, at(4)).is_empty());
        assert!(seen.is_empty());
        assert!(first_captures(&[win(1, 10)], wait, &mut seen, at(6)).is_empty(), "being restored");
        assert_eq!(first_captures(&[win(1, 10)], wait, &mut seen, at(9)), vec![1]);
    }

    #[test]
    fn same_app_filter_reindexes() {
        let snap = Snapshot {
            windows: vec![win(10, 1), win(11, 1), win(20, 2), win(21, 2), win(22, 2)],
            current: Some(3),
            mru: vec![3, 0, 4, 1, 2],
            active_pid: Some(2),
        };
        let (w, cur, mru) = filter_snapshot(snap, |w| w.pid == 2);
        assert_eq!(w.iter().map(|w| w.wid).collect::<Vec<_>>(), vec![20, 21, 22]);
        assert_eq!(cur, Some(1));
        assert_eq!(mru, vec![1, 2, 0]);
        assert_eq!(initial_selection(cur, w.len(), false), Some(2));
        // Filter that drops the current window.
        let snap = Snapshot { windows: vec![win(10, 1), win(20, 2)], current: Some(0), mru: vec![0, 1], active_pid: Some(2) };
        let (w, cur, mru) = filter_snapshot(snap, |w| w.pid == 2);
        assert_eq!((w.len(), cur, mru), (1, None, vec![0]));
    }
}
