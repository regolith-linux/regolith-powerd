//! `org.gnome.ScreenSaver` for the Wayland session.
//!
//! GNOME components and applications use this interface to follow and drive
//! the lock screen: gnome-session and xdg-desktop-portal-gtk follow
//! `ActiveChanged`, password managers such as KeePassXC lock their databases
//! on it, and `xdg-screensaver lock` calls `Lock`. In the X11 session
//! gnome-flashback provides it. In the sway session nothing did, and the
//! activatable service that the gnome-shell package installs exits at once
//! outside GNOME Shell.
//!
//! The lock screen itself stays where it is: swayidle starts it on idle, on
//! suspend and on logind's `Lock` signal, and the lock key starts it
//! directly. This module follows it instead:
//!
//! - The screen counts as locked while a known lock screen process of this
//!   user runs on this session's Wayland display. logind's `LockedHint` is
//!   set on every change, however the lock screen was started. A lock screen
//!   of another session of the same user (a second sway on another VT) does
//!   not count.
//! - `Lock` asks logind to lock the session, which is what `loginctl
//!   lock-session` does; swayidle then starts the lock screen.
//! - logind's `Unlock` signal (`loginctl unlock-session`) unlocks: the lock
//!   screen gets the signal on which it unlocks and exits.
//!
//! The screen saver is active, as in gnome-flashback and GNOME Shell, while
//! the screen is locked or the outputs are blanked: by swayidle's idle blank,
//! which tells this module through a private interface (see
//! [`idle_command`]), or by `SetActive(true)`. `ActiveChanged` is emitted on
//! every change between inactive and active, and `GetActiveTime` counts from
//! the first of these causes. The blank ends on input (swayidle's resume
//! command, or a user-active watch on `org.gnome.Mutter.IdleMonitor`, which
//! also sees input that a swayidle started during the blank does not), on
//! `SetActive(false)` and on `SimulateUserActivity`.
//!
//! - `SetActive(true)` blanks the outputs at once. It locks the screen
//!   `lock-delay` seconds later, through logind, if `lock-enabled` is set and
//!   the lockdown setting `disable-lock-screen` is not, and the screen saver
//!   is still active then.
//! - `SetActive(false)` and `SimulateUserActivity` turn the outputs back on
//!   and drop a pending lock. They never unlock. On an unlocked screen the
//!   idle count starts over too (the daemon restarts swayidle).
//!
//! The rest of the daemon follows the lock state through a [`LockWatch`]: a
//! GNOME idle inhibitor only counts while the screen is unlocked (see
//! [`crate::session`]).

use glib::g_log;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::export::futures_util::{future, stream, StreamExt};
use zbus::fdo::{self, RequestNameFlags};
use zbus::zvariant::OwnedObjectPath;
use zbus::{dbus_interface, dbus_proxy, Connection, SignalContext};

const NAME: &str = "org.gnome.ScreenSaver";
const PATH: &str = "/org/gnome/ScreenSaver";

/// The private interface through which swayidle reports its idle blank.
const IDLE_PATH: &str = "/org/regolith/powerd/ScreenSaverIdle";
const IDLE_INTERFACE: &str = "org.regolith.powerd.ScreenSaverIdle";

/// Lock screens, and the signal on which each unlocks and exits. gtklock is
/// the session's default (`wm.program.lock_sway`); it unlocks on SIGTERM.
/// swaylock, the usual replacement, unlocks on SIGUSR1. A lock screen that
/// dies without unlocking leaves the session locked behind sway's fallback
/// screen, so each must get its own signal.
const LOCKERS: &[(&str, &str)] = &[("gtklock", "TERM"), ("swaylock", "USR1")];

/// How often the lock screen is looked for.
const POLL: Duration = Duration::from_secs(1);

#[dbus_proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait LoginManager {
    fn get_session(&self, session_id: &str) -> zbus::Result<OwnedObjectPath>;
}

#[dbus_proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1"
)]
trait LoginSession {
    fn lock(&self) -> zbus::Result<()>;
    fn set_locked_hint(&self, locked: bool) -> zbus::Result<()>;
    #[dbus_proxy(signal)]
    fn unlock(&self) -> zbus::Result<()>;
}

/// This daemon's idle monitor (see [`crate::idle_monitor`]), which tells
/// when the user comes back.
#[dbus_proxy(
    interface = "org.gnome.Mutter.IdleMonitor",
    default_service = "org.gnome.Mutter.IdleMonitor",
    default_path = "/org/gnome/Mutter/IdleMonitor/Core"
)]
trait IdleMonitor {
    fn add_user_active_watch(&self) -> zbus::Result<u32>;
    fn remove_watch(&self, id: u32) -> zbus::Result<()>;
    #[dbus_proxy(signal)]
    fn watch_fired(&self, id: u32) -> zbus::Result<()>;
}

/// A lock screen, by process name, and the signal that makes it unlock.
#[derive(Clone)]
pub struct Locker {
    pub name: String,
    pub unlock_signal: String,
}

/// Shell commands that turn the outputs off and on.
pub struct Outputs {
    /// Blank the outputs, as the idle blank does
    pub off: String,
    /// Undo that
    pub on: String,
    /// Turn the outputs on whatever turned them off (the idle blank or the
    /// lock screen's, see [`crate::blank_while_locked_commands`]), for a wake
    /// that is not undoing the screen saver's own blank on an unlocked screen
    pub wake_on: String,
}

/// Where and how often to look for which lock screens, and the Wayland
/// display they must run on (see `session_display`); how to blank the
/// outputs, and when `SetActive(true)` locks.
pub struct Config {
    pub display: Option<Vec<u8>>,
    pub proc_root: PathBuf,
    pub lockers: Vec<Locker>,
    pub interval: Duration,
    pub outputs: Outputs,
    /// How long after `SetActive(true)` the screen locks, None if it doesn't
    pub lock_after: fn() -> Option<Duration>,
    /// When `SetActive(false)` or `SimulateUserActivity` last started the
    /// idle count over on an unlocked screen, in clock ticks since boot (0:
    /// never, or the swayidle restart for it failed). A swayidle started
    /// before then is being replaced; `Current` tells it so (see
    /// [`crate::SWAYIDLE_SINCE_RESET`]).
    pub idle_reset_at: Arc<AtomicU64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            display: session_display(),
            proc_root: PathBuf::from("/proc"),
            lockers: LOCKERS
                .iter()
                .map(|(name, unlock_signal)| Locker {
                    name: name.to_string(),
                    unlock_signal: unlock_signal.to_string(),
                })
                .collect(),
            interval: POLL,
            outputs: Outputs {
                off: crate::idle_off_cmd(),
                on: crate::idle_on_cmd(),
                wake_on: crate::forced_wake_cmd(),
            },
            lock_after: lock_after_settings,
            idle_reset_at: Arc::default(),
        }
    }
}

/// Clock ticks since boot, the unit of process start times in /proc.
fn ticks_since_boot() -> Option<u64> {
    let uptime = fs::read_to_string("/proc/uptime").ok()?;
    let secs: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (tick > 0).then_some((secs * tick as f64) as u64)
}

/// When the screen saver locks the screen after it turned on: `lock-delay`
/// seconds later, if `lock-enabled` is set and the lockdown setting
/// `disable-lock-screen` is not, as in gnome-flashback.
fn lock_after_settings() -> Option<Duration> {
    let screensaver = crate::ScreensaverSettings::new();
    let lockdown = crate::LockdownSettings::new();
    (screensaver.lock_enabled() && !lockdown.disable_lock_screen())
        .then(|| Duration::from_secs(screensaver.lock_delay().into()))
}

/// Shell command for swayidle that tells this module about its idle blank:
/// `call` is `Blanked` or `Unblanked`.
pub fn idle_command(call: &str) -> String {
    format!("busctl --user call {NAME} {IDLE_PATH} {IDLE_INTERFACE} {call} >/dev/null 2>&1 || true")
}

/// When the screen was locked, while it is.
type LockedSince = Arc<Mutex<Option<Instant>>>;

/// The screen saver's state.
#[derive(Default)]
struct State {
    /// When the screen was locked, while it is
    locked_since: Option<Instant>,
    /// The outputs are blanked by the idle blank or `SetActive(true)`
    blanked: bool,
    /// When the screen saver turned on, while it is on
    active_since: Option<Instant>,
    /// How many times the screen saver turned off: a delayed lock goes ahead
    /// only if it didn't since it was set up.
    deactivations: u64,
}

impl State {
    fn active(&self) -> bool {
        self.locked_since.is_some() || self.blanked
    }
}

/// The state, shared by the D-Bus interfaces and the threads that follow the
/// lock screen and the user, and what follows from its changes.
#[derive(Clone)]
struct Saver {
    state: Arc<Mutex<State>>,
    /// `ActiveChanged` values, in order, for the thread that emits them
    announce: mpsc::Sender<bool>,
    /// Shell commands for the outputs, in order, for the thread that runs
    /// them
    commands: mpsc::Sender<String>,
    /// Whether to watch for the user's return, for [`follow_user`]
    watch: async_channel::Sender<bool>,
    /// Asks the daemon to start the idle count over
    idle_reset: Option<async_channel::Sender<()>>,
    on: String,
    off: String,
    wake_on: String,
    lock_after: fn() -> Option<Duration>,
    idle_reset_at: Arc<AtomicU64>,
}

impl Saver {
    /// Change the state through `f`. A change between inactive and active
    /// is announced, and a change of the blank starts or stops watching for
    /// the user. Commands `f` sends run in the order of the changes.
    fn update<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let mut state = self.state.lock().unwrap();
        let (active, blanked) = (state.active(), state.blanked);
        let result = f(&mut state);
        if state.active() != active {
            state.active_since = state.active().then(Instant::now);
            if active {
                state.deactivations += 1;
            }
            let _ = self.announce.send(state.active());
        }
        if state.blanked != blanked {
            let _ = self.watch.try_send(state.blanked);
        }
        result
    }

    fn run(&self, command: &str) {
        let _ = self.commands.send(command.to_string());
    }

    /// `SetActive(true)`: blank the outputs, and lock later if the settings
    /// say so. Nothing changes while the screen saver is already active.
    fn activate(&self, session: &LoginSessionProxy<'static>) {
        let activated = self.update(|state| {
            if state.active() {
                return None;
            }
            state.blanked = true;
            self.run(&self.off);
            Some(state.deactivations)
        });
        let Some(deactivations) = activated else {
            return;
        };
        let Some(delay) = (self.lock_after)() else {
            return;
        };
        let (state, session) = (self.state.clone(), session.clone());
        thread::spawn(move || {
            thread::sleep(delay);
            // Deciding and asking logind are one step under the state's
            // mutex: a SetActive(false) or SimulateUserActivity either comes
            // first and drops the lock, or waits until it was asked for.
            // Nothing that answers the call needs the state: logind is on the
            // system bus connection, which serves nothing of this module, and
            // the other users of the state never wait on that connection while
            // they hold it.
            let state = state.lock().unwrap();
            if state.deactivations == deactivations && state.locked_since.is_none() {
                if let Err(e) = zbus::block_on(session.lock()) {
                    g_log!(glib::LogLevel::Warning, "Cannot lock the session: {e}");
                }
            }
        });
    }

    /// `SetActive(false)` and `SimulateUserActivity`: the outputs come back
    /// on and a pending lock is dropped, but the screen stays locked. On an
    /// unlocked screen the idle count starts over.
    fn deactivate(&self) {
        let locked = self.update(|state| {
            let blanked = std::mem::take(&mut state.blanked);
            let locked = state.locked_since.is_some();
            // The outputs always come back on, as input would bring them
            // back: one command either way. Only the screen saver's own blank
            // on an unlocked screen is undone as such. Otherwise the lock
            // state and the blank flag can't tell what turned them off: the
            // lock screen's blank, whose mark comes only after the outputs
            // are off, or one left behind by a lock that ended with no input.
            if blanked && !locked {
                self.run(&self.on);
            } else {
                self.run(&self.wake_on);
            }
            // A lock set up before, still waiting, goes too.
            state.deactivations += 1;
            // Before this returns, and in memory only (no file to wait on):
            // the running swayidle's timeouts, which count from before now,
            // may fire until its restart replaces it, and must then do
            // nothing (see [`crate::SWAYIDLE_SINCE_RESET`]).
            if !locked && self.idle_reset.is_some() {
                if let Some(now) = ticks_since_boot() {
                    self.idle_reset_at.store(now, Ordering::SeqCst);
                }
            }
            locked
        });
        if !locked {
            if let Some(reset) = &self.idle_reset {
                let _ = reset.try_send(());
            }
        }
    }

    /// The user came back: a blank ends.
    fn user_active(&self) {
        self.update(|state| {
            if std::mem::take(&mut state.blanked) {
                self.run(&self.on);
            }
        });
    }
}

/// Whether, and since when, the screen is locked, for the rest of the daemon.
/// [`start`] keeps it current, and sends a wake-up through the channel from
/// [`LockWatch::new`] whenever it changes.
#[derive(Clone)]
pub struct LockWatch {
    since: LockedSince,
    changed: async_channel::Sender<()>,
}

impl LockWatch {
    /// A watch that starts from whether a lock screen of this session (see
    /// [`find_lockers`]) runs right now, so that a daemon started on a locked
    /// screen knows it from the start (counting the lock from then), and the
    /// receiving end of its change wake-ups.
    pub fn new() -> (Self, async_channel::Receiver<()>) {
        let config = Config::default();
        let locked = !find_lockers(
            &config.proc_root,
            current_uid(),
            config.display.as_deref(),
            &config.lockers,
        )
        .is_empty();
        let (changed, changes) = async_channel::bounded(1);
        let watch = Self {
            since: Arc::new(Mutex::new(locked.then(Instant::now))),
            changed,
        };
        (watch, changes)
    }

    /// When the screen was locked (as far as this daemon knows), while it is.
    pub fn locked_since(&self) -> Option<Instant> {
        *self.since.lock().unwrap()
    }

    #[cfg(test)]
    fn is_locked(&self) -> bool {
        self.locked_since().is_some()
    }

    /// Record the lock state; a change wakes the receiver. Never blocks: a
    /// wake-up already queued covers this change too, as the receiver reads
    /// the state itself.
    fn set(&self, locked: bool) {
        let changed = {
            let mut since = self.since.lock().unwrap();
            let changed = since.is_some() != locked;
            if changed {
                *since = locked.then(Instant::now);
            }
            changed
        };
        if changed {
            let _ = self.changed.try_send(());
        }
    }
}

struct ScreenSaver {
    saver: Saver,
    session: LoginSessionProxy<'static>,
}

#[dbus_interface(name = "org.gnome.ScreenSaver")]
impl ScreenSaver {
    async fn lock(&self) -> fdo::Result<()> {
        self.session
            .lock()
            .await
            .map_err(|e| fdo::Error::Failed(format!("Cannot lock the session: {e}")))
    }

    fn get_active(&self) -> bool {
        self.saver.state.lock().unwrap().active()
    }

    /// Seconds since the screen saver turned on, 0 when it is off.
    fn get_active_time(&self) -> u32 {
        self.saver
            .state
            .lock()
            .unwrap()
            .active_since
            .map_or(0, |since| since.elapsed().as_secs() as u32)
    }

    /// Turning the screen saver on blanks the outputs (and locks later, see
    /// [`Saver::activate`]). Turning it off brings them back, but only the
    /// lock screen itself can unlock.
    fn set_active(&self, value: bool) {
        if value {
            self.saver.activate(&self.session);
        } else {
            self.saver.deactivate();
        }
    }

    fn show_message(&self, _summary: &str, _body: &str, _icon: &str) {}

    fn simulate_user_activity(&self) {
        self.saver.deactivate();
    }

    #[dbus_interface(signal)]
    async fn active_changed(ctxt: &SignalContext<'_>, new_value: bool) -> zbus::Result<()>;
}

/// What swayidle calls when its idle blank turns the outputs off and when
/// its resume command turns them back on (see [`idle_command`]).
struct IdleBlank {
    saver: Saver,
}

#[dbus_interface(name = "org.regolith.powerd.ScreenSaverIdle")]
impl IdleBlank {
    fn blanked(&self) {
        self.saver.update(|state| state.blanked = true);
    }

    fn unblanked(&self) {
        self.saver.update(|state| state.blanked = false);
    }

    /// Whether a swayidle started at `started` (clock ticks since boot) is
    /// the current one: not started before the last idle reset, which
    /// restarts it (see [`crate::SWAYIDLE_SINCE_RESET`]).
    fn current(&self, started: u64) -> bool {
        started >= self.saver.idle_reset_at.load(Ordering::SeqCst)
    }
}

/// Watch for the user's return through the idle monitor while `watch` says
/// so, and end the blank then. swayidle's resume command does that too, but
/// a swayidle started during the blank (after a crash, say) never fired its
/// timeout, so it runs no resume command.
fn follow_user(session: Connection, saver: Saver, watch: async_channel::Receiver<bool>) {
    enum Event {
        Watch(bool),
        Fired(u32),
    }
    thread::spawn(move || {
        zbus::block_on(async {
            let monitor = IdleMonitorProxy::new(&session).await?;
            let fired = monitor.receive_watch_fired().await?.filter_map(|signal| {
                future::ready(signal.args().ok().map(|args| Event::Fired(args.id)))
            });
            let mut events = std::pin::pin!(stream::select(watch.map(Event::Watch), fired));
            let mut current = None;
            while let Some(event) = events.next().await {
                match event {
                    Event::Watch(true) if current.is_none() => {
                        current = monitor
                            .add_user_active_watch()
                            .await
                            .map_err(|e| {
                                g_log!(
                                    glib::LogLevel::Warning,
                                    "Cannot watch for the user's return: {e}"
                                )
                            })
                            .ok();
                    }
                    Event::Watch(false) => {
                        if let Some(id) = current.take() {
                            let _ = monitor.remove_watch(id).await;
                        }
                    }
                    Event::Fired(id) if current == Some(id) => {
                        current = None;
                        saver.user_active();
                    }
                    _ => {}
                }
            }
            Ok::<_, zbus::Error>(())
        })
        .unwrap_or_else(|e| {
            g_log!(
                glib::LogLevel::Warning,
                "Cannot follow the user's return: {e}"
            )
        })
    });
}

/// The uid this daemon runs as.
fn current_uid() -> u32 {
    fs::metadata("/proc/self").map_or(u32::MAX, |m| m.uid())
}

/// The Wayland display of this daemon's session: its `WAYLAND_DISPLAY`,
/// which sway sets for everything it starts, the lock screen included.
fn session_display() -> Option<Vec<u8>> {
    std::env::var_os("WAYLAND_DISPLAY")
        .map(|display| display.into_vec())
        .filter(|display| !display.is_empty())
}

/// The value of `name` in `environ`, the NUL-separated variables of
/// /proc/<pid>/environ.
fn env_value<'e>(environ: &'e [u8], name: &str) -> Option<&'e [u8]> {
    environ
        .split(|&b| b == 0)
        .find_map(|var| var.strip_prefix(name.as_bytes())?.strip_prefix(b"="))
}

/// Running processes of `uid` that are one of `lockers` and run on the
/// Wayland display `display`: their `WAYLAND_DISPLAY` is the same. The same
/// user may run several sessions, each with its own lock screen. Without a
/// display to tell them apart, every lock screen of `uid` counts. Zombies (a
/// lock screen that exited but was not reaped yet) are not running.
fn find_lockers<'l>(
    proc_root: &Path,
    uid: u32,
    display: Option<&[u8]>,
    lockers: &'l [Locker],
) -> Vec<(u32, &'l Locker)> {
    let Ok(entries) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            if entry.metadata().ok()?.uid() != uid {
                return None;
            }
            let comm = fs::read_to_string(entry.path().join("comm")).ok()?;
            let locker = lockers
                .iter()
                .find(|l| l.name == comm.trim_end_matches('\n'))?;
            // The state follows the parenthesised name in /proc/<pid>/stat.
            let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
            let state = stat.rsplit_once(')')?.1.split_whitespace().next()?;
            if state == "Z" {
                return None;
            }
            if let Some(display) = display {
                let environ = fs::read(entry.path().join("environ")).ok()?;
                env_value(&environ, "WAYLAND_DISPLAY").filter(|&d| d == display)?;
            }
            Some((pid, locker))
        })
        .collect()
}

/// Ask a lock screen to unlock.
fn unlock(pid: u32, locker: &Locker) {
    let pid = pid.to_string();
    let signal = format!("-{}", locker.unlock_signal);
    if let Err(e) = Command::new("kill").args([&signal, &pid]).status() {
        g_log!(glib::LogLevel::Warning, "Cannot unlock {pid}: {e}");
    }
}

/// [`serve_watched`] without a [`LockWatch`].
#[cfg(test)]
pub fn serve(
    session: &Connection,
    system: &Connection,
    config: Config,
    idle_reset: Option<async_channel::Sender<()>>,
) -> zbus::Result<()> {
    serve_watched(session, system, config, None, idle_reset)
}

/// Run each shell command from `commands` in turn, in a thread of its own.
fn run_commands(commands: mpsc::Receiver<String>) {
    thread::spawn(move || {
        for command in commands {
            if let Err(e) = Command::new("sh").arg("-c").arg(&command).status() {
                g_log!(glib::LogLevel::Warning, "Cannot run {command}: {e}");
            }
        }
    });
}

/// Emit `ActiveChanged` on `session` for each value from `values`, in
/// order, in a thread of its own.
fn announce(session: Connection, values: mpsc::Receiver<bool>) {
    thread::spawn(move || {
        let Ok(ctxt) = SignalContext::new(&session, PATH) else {
            return;
        };
        for active in values {
            if let Err(e) = zbus::block_on(ScreenSaver::active_changed(&ctxt, active)) {
                g_log!(
                    glib::LogLevel::Warning,
                    "Cannot announce the screen saver state: {e}"
                );
            }
        }
    });
}

/// Provide `org.gnome.ScreenSaver` on `session`, for the login session that
/// logind's `auto` resolves to on `system`, keeping `watch` (if any) current
/// with the lock state. Starting the idle count over is asked for through
/// `idle_reset`. Only returns if that cannot be set up; later D-Bus errors
/// are logged.
fn serve_watched(
    session: &Connection,
    system: &Connection,
    config: Config,
    watch: Option<LockWatch>,
    idle_reset: Option<async_channel::Sender<()>>,
) -> zbus::Result<()> {
    let Config {
        display,
        proc_root,
        lockers,
        interval,
        outputs,
        lock_after,
        idle_reset_at,
    } = config;
    let (announce_tx, announce_rx) = mpsc::channel();
    let (commands_tx, commands_rx) = mpsc::channel();
    let (watch_tx, watch_rx) = async_channel::unbounded();
    let saver = Saver {
        state: Arc::default(),
        announce: announce_tx,
        commands: commands_tx,
        watch: watch_tx,
        idle_reset,
        on: outputs.on,
        off: outputs.off,
        wake_on: outputs.wake_on,
        lock_after,
        idle_reset_at,
    };
    announce(session.clone(), announce_rx);
    run_commands(commands_rx);
    follow_user(session.clone(), saver.clone(), watch_rx);

    let login = zbus::block_on(async {
        let path = LoginManagerProxy::new(system)
            .await?
            .get_session("auto")
            .await?;
        let login = LoginSessionProxy::builder(system)
            .path(path)?
            .build()
            .await?;
        let iface = ScreenSaver {
            saver: saver.clone(),
            session: login.clone(),
        };
        session.object_server().at(PATH, iface).await?;
        session
            .object_server()
            .at(
                IDLE_PATH,
                IdleBlank {
                    saver: saver.clone(),
                },
            )
            .await?;
        // gnome-shell's activatable service may already hold the name if
        // something asked for it early; it gives the name up as soon as it
        // finds no GNOME Shell. Queue up behind it instead of failing.
        session
            .request_name_with_flags(NAME, RequestNameFlags::ReplaceExisting.into())
            .await?;
        Ok::<_, zbus::Error>(login)
    })?;

    let uid = current_uid();
    let mut unlocks = zbus::block_on(login.receive_unlock())?;
    let (unlock_root, unlock_display, unlock_lockers) =
        (proc_root.clone(), display.clone(), lockers.clone());
    thread::spawn(move || {
        zbus::block_on(async {
            while unlocks.next().await.is_some() {
                let display = unlock_display.as_deref();
                for (pid, locker) in find_lockers(&unlock_root, uid, display, &unlock_lockers) {
                    unlock(pid, locker);
                }
            }
        })
    });

    loop {
        let locked = !find_lockers(&proc_root, uid, display.as_deref(), &lockers).is_empty();
        let changed = saver.update(|state| {
            let changed = state.locked_since.is_some() != locked;
            if changed {
                state.locked_since = locked.then(Instant::now);
            }
            // Before GetActive can answer with the new state, so that what
            // follows a lock (a stay-awake request, say) finds it recorded.
            // Every round, not only on a change here: the watch may start
            // from a lock screen that was gone before the first look.
            if let Some(watch) = &watch {
                watch.set(locked);
            }
            changed
        });
        if changed {
            zbus::block_on(login.set_locked_hint(locked)).unwrap_or_else(|e| {
                g_log!(
                    glib::LogLevel::Warning,
                    "Cannot announce the lock state: {e}"
                )
            });
        }
        thread::sleep(interval);
    }
}

/// Provide `org.gnome.ScreenSaver` on the user's buses for the lifetime of
/// the daemon, from a thread of its own, keeping `watch` current and asking
/// for the idle count to start over through `idle_reset`.
pub fn start(
    watch: LockWatch,
    idle_reset: async_channel::Sender<()>,
    idle_reset_at: Arc<AtomicU64>,
) {
    thread::spawn(move || {
        let result = zbus::block_on(async {
            Ok::<_, zbus::Error>((Connection::session().await?, Connection::system().await?))
        })
        .and_then(|(session, system)| {
            serve_watched(
                &session,
                &system,
                Config {
                    idle_reset_at,
                    ..Config::default()
                },
                Some(watch),
                Some(idle_reset),
            )
        });
        if let Err(e) = result {
            g_log!(
                glib::LogLevel::Warning,
                "org.gnome.ScreenSaver unavailable: {e}"
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Stdio};

    const SESSION_PATH: &str = "/org/freedesktop/login1/session/_31";
    /// The Wayland display of the session under test, and of its lock screens.
    const TEST_DISPLAY: &str = "rpd-test-display";

    #[test]
    fn finds_running_lockers_of_the_user_only() {
        let root = std::env::temp_dir().join(format!("powerd-proc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let process = |pid: &str, comm: &str, state: &str| {
            let dir = root.join(pid);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
            fs::write(dir.join("stat"), format!("{pid} ({comm}) {state} 1 2 3\n")).unwrap();
            fs::write(dir.join("environ"), "WAYLAND_DISPLAY=wayland-1\0").unwrap();
        };
        process("100", "gtklock", "S");
        process("101", "swaylock", "R");
        process("102", "gtklock", "Z");
        process("103", "foot", "S");
        process("104", "my (gtklock)", "S");
        fs::create_dir_all(root.join("self")).unwrap();
        let lockers = Config::default().lockers;

        let display = Some(&b"wayland-1"[..]);
        let mut found: Vec<(u32, &str)> = find_lockers(&root, current_uid(), display, &lockers)
            .into_iter()
            .map(|(pid, locker)| (pid, locker.unlock_signal.as_str()))
            .collect();
        found.sort();
        assert_eq!(found, vec![(100, "TERM"), (101, "USR1")]);
        let other_uid = current_uid().wrapping_add(1);
        assert!(find_lockers(&root, other_uid, display, &lockers).is_empty());
        assert!(find_lockers(&root.join("missing"), current_uid(), display, &lockers).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn finds_the_lockers_of_this_wayland_display_only() {
        let root = std::env::temp_dir().join(format!("powerd-proc-env-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let process = |pid: &str, environ: Option<&str>| {
            let dir = root.join(pid);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("comm"), "gtklock\n").unwrap();
            fs::write(dir.join("stat"), format!("{pid} (gtklock) S 1 2 3\n")).unwrap();
            if let Some(environ) = environ {
                fs::write(dir.join("environ"), environ.replace(' ', "\0")).unwrap();
            }
        };
        // Lock screens of two sway sessions of the same user, on wayland-1
        // and wayland-2, one without WAYLAND_DISPLAY, and one whose
        // environment cannot be read.
        process("200", Some("HOME=/home/u WAYLAND_DISPLAY=wayland-1 "));
        process("201", Some("WAYLAND_DISPLAY=wayland-2 HOME=/home/u "));
        process("202", Some("HOME=/home/u DISPLAY=:0 "));
        process(
            "203",
            Some("WAYLAND_DISPLAY_OLD=wayland-1 WAYLAND_DISPLAY=/run/user/1000/wayland-1 "),
        );
        process("204", None);
        let lockers = Config::default().lockers;
        let found = |display: Option<&str>| {
            let mut pids: Vec<u32> =
                find_lockers(&root, current_uid(), display.map(str::as_bytes), &lockers)
                    .into_iter()
                    .map(|(pid, _)| pid)
                    .collect();
            pids.sort();
            pids
        };

        assert_eq!(found(Some("wayland-1")), vec![200]);
        assert_eq!(found(Some("wayland-2")), vec![201]);
        assert_eq!(found(Some("/run/user/1000/wayland-1")), vec![203]);
        // A daemon without a display of its own counts them all, as before.
        assert_eq!(found(None), vec![200, 201, 202, 203, 204]);
        assert!(found(Some("wayland-3")).is_empty());
        assert!(found(Some("")).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lock_watch_wakes_only_on_changes() {
        let (changed, changes) = async_channel::bounded(1);
        let watch = LockWatch {
            since: LockedSince::default(),
            changed,
        };
        watch.set(false);
        assert!(changes.try_recv().is_err());
        watch.set(true);
        assert!(watch.is_locked());
        // The lock counts from when it was first seen, not from every look.
        let since = watch.locked_since();
        watch.set(true);
        assert_eq!(watch.locked_since(), since);
        assert_eq!(changes.try_recv(), Ok(()));
        // Changes while a wake-up is queued neither block nor queue another:
        // the receiver reads the latest state.
        watch.set(false);
        watch.set(true);
        assert_eq!(changes.try_recv(), Ok(()));
        assert!(changes.try_recv().is_err());
        assert!(watch.is_locked());
    }

    struct Bus(Child);

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A private bus that stands in for both the system and session bus.
    fn private_bus() -> (Bus, String) {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon is needed to run this test");
        let mut address = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        (Bus(child), address.trim().to_string())
    }

    /// What the stand-in logind was asked to do.
    #[derive(Default)]
    struct LoginLog {
        locks: usize,
        hints: Vec<bool>,
    }

    struct FakeManager;

    #[dbus_interface(name = "org.freedesktop.login1.Manager")]
    impl FakeManager {
        fn get_session(&self, session_id: &str) -> OwnedObjectPath {
            assert_eq!(session_id, "auto");
            OwnedObjectPath::try_from(SESSION_PATH).unwrap()
        }
    }

    /// A login session whose `Lock` starts the lock screen, as swayidle's
    /// `lock` hook does. The lock screens are not reaped until the test
    /// ends, so they linger as zombies once they exit.
    struct FakeSession {
        log: Arc<Mutex<LoginLog>>,
        locker: PathBuf,
        children: Arc<Mutex<Vec<Child>>>,
    }

    #[dbus_interface(name = "org.freedesktop.login1.Session")]
    impl FakeSession {
        fn lock(&self) {
            self.log.lock().unwrap().locks += 1;
            let child = Command::new(&self.locker)
                .env("WAYLAND_DISPLAY", TEST_DISPLAY)
                .spawn()
                .unwrap();
            self.children.lock().unwrap().push(child);
        }

        fn set_locked_hint(&self, locked: bool) {
            self.log.lock().unwrap().hints.push(locked);
        }

        #[dbus_interface(signal)]
        async fn unlock(ctxt: &SignalContext<'_>) -> zbus::Result<()>;
    }

    #[dbus_proxy(
        interface = "org.gnome.ScreenSaver",
        default_service = "org.gnome.ScreenSaver",
        default_path = "/org/gnome/ScreenSaver"
    )]
    trait Client {
        fn lock(&self) -> zbus::Result<()>;
        fn get_active(&self) -> zbus::Result<bool>;
        fn get_active_time(&self) -> zbus::Result<u32>;
        fn set_active(&self, value: bool) -> zbus::Result<()>;
        fn simulate_user_activity(&self) -> zbus::Result<()>;
        #[dbus_proxy(signal)]
        fn active_changed(&self, new_value: bool) -> zbus::Result<()>;
    }

    /// swayidle's side of the idle blank.
    #[dbus_proxy(
        interface = "org.regolith.powerd.ScreenSaverIdle",
        default_service = "org.gnome.ScreenSaver",
        default_path = "/org/regolith/powerd/ScreenSaverIdle"
    )]
    trait Swayidle {
        fn blanked(&self) -> zbus::Result<()>;
        fn unblanked(&self) -> zbus::Result<()>;
        fn current(&self, started: u64) -> zbus::Result<bool>;
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Output commands that append `off`, `on` and `wake-on` to the file
    /// `log`, one per line.
    fn logged_outputs(log: &Path) -> Outputs {
        let line = |what: &str| format!("echo {what} >> '{}'", log.display());
        Outputs {
            off: line("off"),
            on: line("on"),
            wake_on: line("wake-on"),
        }
    }

    /// The lines of `log` (see [`logged_outputs`]).
    fn outputs_log(log: &Path) -> Vec<String> {
        fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn follows_the_lock_screen_and_locks_and_unlocks_through_logind() {
        let (_bus, address) = private_bus();
        let dir = std::env::temp_dir().join(format!("powerd-locker-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // A lock screen that unlocks on SIGTERM, as gtklock does, and ignores
        // SIGUSR1, which swaylock uses. The name keeps a real lock screen of
        // the same user out of the test.
        let locker = dir.join("rpd-test-lock");
        fs::write(
            &locker,
            "#!/bin/sh\ntrap 'exit 0' TERM\ntrap '' USR1\ni=0\nwhile [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done\n",
        )
        .unwrap();
        fs::set_permissions(&locker, fs::Permissions::from_mode(0o755)).unwrap();

        let log = Arc::new(Mutex::new(LoginLog::default()));
        let children = Arc::new(Mutex::new(Vec::new()));
        let login = zbus::block_on(async {
            zbus::ConnectionBuilder::address(address.as_str())?
                .name("org.freedesktop.login1")?
                .serve_at("/org/freedesktop/login1", FakeManager)?
                .serve_at(
                    SESSION_PATH,
                    FakeSession {
                        log: log.clone(),
                        locker: locker.clone(),
                        children: children.clone(),
                    },
                )?
                .build()
                .await
        })
        .unwrap();

        // Something holds the name first, as gnome-shell's activatable
        // service does when it is started early.
        let early = zbus::block_on(async {
            let conn = zbus::ConnectionBuilder::address(address.as_str())?
                .build()
                .await?;
            conn.request_name(NAME).await?;
            Ok::<_, zbus::Error>(conn)
        })
        .unwrap();

        let outputs = dir.join("outputs");
        let reset_at = Arc::new(AtomicU64::new(0));
        let server_address = address.clone();
        let server_outputs = logged_outputs(&outputs);
        let server_reset_at = reset_at.clone();
        thread::spawn(move || {
            // Separate session and system connections, as in the daemon.
            zbus::block_on(async {
                let connect = || zbus::ConnectionBuilder::address(server_address.as_str());
                Ok::<_, zbus::Error>((connect()?.build().await?, connect()?.build().await?))
            })
            .and_then(|(session, system)| {
                serve(
                    &session,
                    &system,
                    Config {
                        display: Some(TEST_DISPLAY.as_bytes().to_vec()),
                        proc_root: PathBuf::from("/proc"),
                        lockers: vec![Locker {
                            name: "rpd-test-lock".to_string(),
                            unlock_signal: "TERM".to_string(),
                        }],
                        interval: Duration::from_millis(100),
                        outputs: server_outputs,
                        lock_after: || Some(Duration::from_millis(300)),
                        idle_reset_at: server_reset_at,
                    },
                    None,
                )
            })
            .unwrap();
        });

        let client_conn = zbus::block_on(async {
            zbus::ConnectionBuilder::address(address.as_str())?
                .build()
                .await
        })
        .unwrap();
        let client = zbus::block_on(ClientProxy::new(&client_conn)).unwrap();
        let mut changes = zbus::block_on(client.receive_active_changed()).unwrap();
        // Wait (bounded) for the lock state, then for the signal announcing it.
        let expect = |changes: &mut ActiveChangedStream<'_>, locked: bool| {
            wait_until(if locked { "the lock" } else { "the unlock" }, || {
                zbus::block_on(client.get_active()).unwrap() == locked
            });
            let announced = zbus::block_on(changes.next())
                .unwrap()
                .args()
                .unwrap()
                .new_value;
            assert_eq!(announced, locked, "ActiveChanged");
        };

        // The earlier owner keeps the name until it goes away.
        let dbus = zbus::block_on(fdo::DBusProxy::new(&client_conn)).unwrap();
        let owner = || {
            zbus::block_on(dbus.get_name_owner(NAME.try_into().unwrap()))
                .map(|o| o.to_string())
                .ok()
        };
        thread::sleep(Duration::from_millis(300));
        let early_name = early.unique_name().map(|n| n.to_string());
        assert_eq!(owner(), early_name);
        drop(early);
        wait_until("the name", || owner().is_some() && owner() != early_name);
        assert!(!zbus::block_on(client.get_active()).unwrap());
        assert_eq!(zbus::block_on(client.get_active_time()).unwrap(), 0);

        // Lock goes through logind, which starts the lock screen.
        zbus::block_on(client.lock()).unwrap();
        expect(&mut changes, true);
        assert_eq!(log.lock().unwrap().locks, 1);
        wait_until("LockedHint", || log.lock().unwrap().hints == [true]);

        // logind's Unlock (loginctl unlock-session) ends the lock screen.
        let ctxt = SignalContext::new(&login, SESSION_PATH).unwrap();
        zbus::block_on(FakeSession::unlock(&ctxt)).unwrap();
        expect(&mut changes, false);
        wait_until("LockedHint", || log.lock().unwrap().hints == [true, false]);

        // SetActive(true) blanks at once and locks lock-delay later, without
        // a second ActiveChanged; SetActive(false) turns the outputs back on
        // but does not unlock.
        zbus::block_on(client.set_active(true)).unwrap();
        expect(&mut changes, true);
        wait_until("the blank", || outputs_log(&outputs) == ["off"]);
        assert_eq!(log.lock().unwrap().locks, 1);
        wait_until("the delayed lock", || log.lock().unwrap().locks == 2);
        wait_until("LockedHint", || {
            log.lock().unwrap().hints == [true, false, true]
        });
        // On the locked screen the outputs come on through the lock
        // screen's own command, whatever turned them off.
        zbus::block_on(client.set_active(false)).unwrap();
        wait_until("the outputs", || {
            outputs_log(&outputs) == ["off", "wake-on"]
        });
        thread::sleep(Duration::from_millis(300));
        assert!(zbus::block_on(client.get_active()).unwrap());
        assert_eq!(log.lock().unwrap().locks, 2);
        assert_eq!(outputs_log(&outputs), ["off", "wake-on"]);
        // The idle count goes on on the locked screen: no idle reset.
        assert_eq!(reset_at.load(Ordering::SeqCst), 0);

        // A lock screen started some other way (the lock key, swayidle's
        // timeout) is followed too, and so is its end.
        zbus::block_on(FakeSession::unlock(&ctxt)).unwrap();
        expect(&mut changes, false);
        let mut direct = Command::new(&locker)
            .env("WAYLAND_DISPLAY", TEST_DISPLAY)
            .spawn()
            .unwrap();
        expect(&mut changes, true);
        direct.kill().unwrap();
        direct.wait().unwrap();
        expect(&mut changes, false);
        wait_until("LockedHint", || {
            log.lock().unwrap().hints == [true, false, true, false, true, false]
        });

        // The lock screen of another session of the same user, on its own
        // Wayland display, neither locks this session nor gets its unlock.
        let mut other = Command::new(&locker)
            .env("WAYLAND_DISPLAY", "rpd-test-other-display")
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(500));
        assert!(
            !zbus::block_on(client.get_active()).unwrap(),
            "another display's lock screen counted"
        );
        zbus::block_on(client.lock()).unwrap();
        expect(&mut changes, true);
        zbus::block_on(FakeSession::unlock(&ctxt)).unwrap();
        expect(&mut changes, false);
        thread::sleep(Duration::from_millis(300));
        assert!(
            other.try_wait().unwrap().is_none(),
            "another display's lock screen was unlocked"
        );
        wait_until("LockedHint", || log.lock().unwrap().hints.len() == 8);
        assert_eq!(log.lock().unwrap().hints[6..], [true, false]);
        other.kill().unwrap();
        other.wait().unwrap();

        for mut child in children.lock().unwrap().drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_blank_counts_as_active_and_ends_on_activity() {
        let (_bus, address) = private_bus();
        let dir = std::env::temp_dir().join(format!("powerd-blank-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Mutex::new(LoginLog::default()));
        let _login = zbus::block_on(async {
            zbus::ConnectionBuilder::address(address.as_str())?
                .name("org.freedesktop.login1")?
                .serve_at("/org/freedesktop/login1", FakeManager)?
                .serve_at(
                    SESSION_PATH,
                    FakeSession {
                        log: log.clone(),
                        locker: PathBuf::from("true"),
                        children: Arc::default(),
                    },
                )?
                .build()
                .await
        })
        .unwrap();

        let outputs = dir.join("outputs");
        let server_outputs = logged_outputs(&outputs);
        let (reset, resets) = async_channel::unbounded();
        let reset_at = Arc::new(AtomicU64::new(0));
        let server_reset_at = reset_at.clone();
        let server_address = address.clone();
        thread::spawn(move || {
            zbus::block_on(async {
                let connect = || zbus::ConnectionBuilder::address(server_address.as_str());
                Ok::<_, zbus::Error>((connect()?.build().await?, connect()?.build().await?))
            })
            .and_then(|(session, system)| {
                serve(
                    &session,
                    &system,
                    Config {
                        display: Some(TEST_DISPLAY.as_bytes().to_vec()),
                        proc_root: PathBuf::from("/proc"),
                        lockers: Vec::new(),
                        interval: Duration::from_millis(100),
                        outputs: server_outputs,
                        // Locking turned off
                        lock_after: || None,
                        idle_reset_at: server_reset_at,
                    },
                    Some(reset),
                )
            })
            .unwrap();
        });

        let conn = zbus::block_on(
            zbus::ConnectionBuilder::address(address.as_str())
                .unwrap()
                .build(),
        )
        .unwrap();
        let client = zbus::block_on(ClientProxy::new(&conn)).unwrap();
        let swayidle = zbus::block_on(SwayidleProxy::new(&conn)).unwrap();
        let mut changes = zbus::block_on(client.receive_active_changed()).unwrap();
        wait_until("the service", || {
            zbus::block_on(client.get_active()).is_ok()
        });
        let active = || zbus::block_on(client.get_active()).unwrap();
        let active_time = || zbus::block_on(client.get_active_time()).unwrap();
        let mut next_change = || {
            zbus::block_on(changes.next())
                .unwrap()
                .args()
                .unwrap()
                .new_value
        };

        // swayidle's blank, then its resume: one change each way, and the
        // time counts from the blank.
        assert!(!active());
        zbus::block_on(swayidle.blanked()).unwrap();
        assert!(active());
        assert!(next_change());
        assert_eq!(active_time(), 0);
        thread::sleep(Duration::from_millis(1100));
        zbus::block_on(swayidle.blanked()).unwrap();
        assert_eq!(active_time(), 1);
        zbus::block_on(swayidle.unblanked()).unwrap();
        assert!(!active());
        assert_eq!(active_time(), 0);
        assert!(!next_change());
        // swayidle turned the outputs off and on itself.
        assert!(outputs_log(&outputs).is_empty());
        // No reset yet: every swayidle is the current one.
        assert_eq!(reset_at.load(Ordering::SeqCst), 0);
        assert!(zbus::block_on(swayidle.current(0)).unwrap());

        // SetActive(true) blanks; again changes nothing. SimulateUserActivity
        // brings the outputs back and starts the idle count over: the reset
        // is in force before the call returns, and a swayidle started before
        // it is no longer the current one.
        zbus::block_on(client.set_active(true)).unwrap();
        zbus::block_on(client.set_active(true)).unwrap();
        assert!(active());
        assert!(next_change());
        let before = ticks_since_boot().unwrap();
        zbus::block_on(client.simulate_user_activity()).unwrap();
        let recorded = reset_at.load(Ordering::SeqCst);
        assert!(recorded >= before && recorded <= ticks_since_boot().unwrap());
        assert!(!zbus::block_on(swayidle.current(recorded - 1)).unwrap());
        assert!(zbus::block_on(swayidle.current(recorded)).unwrap());
        assert!(zbus::block_on(swayidle.current(recorded + 1)).unwrap());
        assert!(!active());
        assert!(!next_change());
        wait_until("the outputs", || outputs_log(&outputs) == ["off", "on"]);
        assert_eq!(resets.try_recv(), Ok(()));
        assert!(resets.try_recv().is_err());

        // The same with SetActive(false), after an idle blank this time.
        zbus::block_on(swayidle.blanked()).unwrap();
        assert!(next_change());
        zbus::block_on(client.set_active(false)).unwrap();
        assert!(!active());
        assert!(!next_change());
        wait_until("the outputs", || {
            outputs_log(&outputs) == ["off", "on", "on"]
        });
        assert_eq!(resets.try_recv(), Ok(()));
        // Without a blank of its own, both wake calls still bring the outputs
        // back, whatever turned them off, and start the idle count over, with
        // no change announced.
        zbus::block_on(client.simulate_user_activity()).unwrap();
        assert!(!active());
        wait_until("the outputs", || {
            outputs_log(&outputs) == ["off", "on", "on", "wake-on"]
        });
        assert_eq!(resets.try_recv(), Ok(()));
        zbus::block_on(client.set_active(false)).unwrap();
        assert!(!active());
        assert_eq!(active_time(), 0);
        wait_until("the outputs", || {
            outputs_log(&outputs) == ["off", "on", "on", "wake-on", "wake-on"]
        });
        assert_eq!(resets.try_recv(), Ok(()));
        // The next change announced is the next blank's.
        zbus::block_on(swayidle.blanked()).unwrap();
        assert!(next_change());
        zbus::block_on(swayidle.unblanked()).unwrap();
        assert!(!next_change());
        thread::sleep(Duration::from_millis(300));
        assert_eq!(outputs_log(&outputs).len(), 5);
        assert!(resets.try_recv().is_err());
        // Locking is off: logind was never asked to lock.
        assert_eq!(log.lock().unwrap().locks, 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}
