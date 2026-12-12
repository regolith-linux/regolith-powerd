//! The lid-close safety timer of gnome-settings-daemon's power plugin, for
//! the sway session.
//!
//! sway runs `regolith-sway-clamshell LID_CLOSE` when the lid closes, and
//! powerd keeps logind from acting on the lid itself. A laptop closed on a
//! dock and then undocked gets no new lid event, so nothing ever suspended or
//! locked it, and every output stayed off, the panel included. As GNOME does,
//! powerd follows the lid (logind's `LidClosed`, on machines whose UPower
//! reports a lid), the session (gnome-session's `SessionIsActive` and
//! `InhibitedActions`) and sway's outputs:
//!
//! - once a closed laptop of an active session has had no external output
//!   for [`SAFETY_DELAY`], the lid-close action runs as if the lid had just
//!   closed, or, when the session inhibits suspend, the session's lock. The
//!   lid closing itself is left to sway's lid binding, which runs the same
//!   command, and so is a situation that already holds when the daemon
//!   starts or when UPower starts reporting a lid;
//! - while the lid is closed, the laptop panel follows the external outputs:
//!   it is enabled when the last one goes, and disabled again when one
//!   appears. With clamshell mode turned off the panel is left alone;
//! - sway and logind may be restarted under the session. A countdown cut
//!   short by a restart starts over once the world can be seen again, and a
//!   situation that has had its run gets no second one.

use glib::g_log;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use zbus::export::futures_util::{future, pin_mut, stream, StreamExt};
use zbus::{dbus_proxy, Connection};

/// How long a closed laptop may stay undocked before the lid-close action
/// runs: gnome-settings-daemon's lid close safety timeout.
pub const SAFETY_DELAY: Duration = Duration::from_secs(8);

/// Connector name prefixes of laptop panels, as `regolith-sway-clamshell`
/// looks for them.
const PANEL_PREFIXES: [&str; 3] = ["eDP", "LVDS", "DSI"];

/// The command sway's lid binding runs, and its argument.
const LID_CLOSE_COMMAND: &str = "regolith-sway-clamshell";
const LID_CLOSE_ARG: &str = "LID_CLOSE";

/// The session's lock, as `regolith-sway-clamshell` finds it.
const LOCK_RESOURCE: &str = "wm.program.lock_sway";
const DEFAULT_LOCK: &str = "regolith-sway-gtklock";

/// gnome-session's `GSM_INHIBITOR_FLAG_SUSPEND`.
const INHIBIT_SUSPEND: u32 = 1 << 2;

const LOGIND: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const UPOWER: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const SESSION_MANAGER: &str = "org.gnome.SessionManager";
const SESSION_MANAGER_PATH: &str = "/org/gnome/SessionManager";

/// sway sends an output event for every output configuration change, without
/// saying what changed; the outputs are read again after each burst, and once
/// more this long after it, in case the event came before sway's list did.
const FOLLOW_UP: Duration = Duration::from_millis(250);

/// How often a lost sway is looked for again.
const RECONNECT_DELAY: Duration = Duration::from_millis(200);

/// A property that could not be read while its service is on the bus is
/// read again this often, this many times, before it is given up on.
const RETRY_DELAY: Duration = Duration::from_millis(200);
const RETRIES: u32 = 25;

#[dbus_proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait LidSwitch {
    #[dbus_proxy(property)]
    fn lid_closed(&self) -> zbus::Result<bool>;
}

#[dbus_proxy(
    interface = "org.freedesktop.UPower",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower"
)]
trait LidPresence {
    #[dbus_proxy(property)]
    fn lid_is_present(&self) -> zbus::Result<bool>;
}

#[dbus_proxy(
    interface = "org.gnome.SessionManager",
    default_service = "org.gnome.SessionManager",
    default_path = "/org/gnome/SessionManager"
)]
trait SessionState {
    #[dbus_proxy(property)]
    fn session_is_active(&self) -> zbus::Result<bool>;

    #[dbus_proxy(property)]
    fn inhibited_actions(&self) -> zbus::Result<u32>;
}

/// The laptop panel, as found among sway's outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Panel {
    pub name: String,
    pub enabled: bool,
}

/// sway's outputs as this module sees them: the laptop panel, if one is
/// identified, and the names of every other output, enabled or not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outputs {
    pub panel: Option<Panel>,
    pub externals: Vec<String>,
}

impl Outputs {
    /// Sort sway's outputs (name, enabled) into the panel and the externals.
    /// The panel is the output named `configured` when that is not empty,
    /// otherwise the first output on a laptop panel connector.
    pub fn sort(outputs: &[(String, bool)], configured: &str) -> Self {
        let panel_name = if configured.is_empty() {
            default_panel(outputs)
        } else {
            Some(configured.to_string())
        };
        let mut sorted = Outputs::default();
        for (name, enabled) in outputs {
            if Some(name) == panel_name.as_ref() && sorted.panel.is_none() {
                sorted.panel = Some(Panel {
                    name: name.clone(),
                    enabled: *enabled,
                });
            } else {
                sorted.externals.push(name.clone());
            }
        }
        sorted
    }
}

/// The first output on a laptop panel connector, if any.
fn default_panel(outputs: &[(String, bool)]) -> Option<String> {
    outputs
        .iter()
        .map(|(name, _)| name)
        .find(|name| PANEL_PREFIXES.iter().any(|p| name.starts_with(p)))
        .cloned()
}

/// The clamshell resources: `wm.clamshell.display` (empty when unset) and
/// whether `wm.clamshell.enabled` allows switching the panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resources {
    pub display: String,
    pub clamshell: bool,
}

impl Default for Resources {
    fn default() -> Self {
        Resources {
            display: String::new(),
            clamshell: true,
        }
    }
}

/// One reading of sway's outputs (name, enabled), with the clamshell
/// resources read alongside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub outputs: Vec<(String, bool)>,
    pub resources: Resources,
}

/// The command to run when the countdown runs out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Run {
    LidClose,
    Lock,
}

/// What the tracker asks its owner to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    EnablePanel(String),
    DisablePanel(String),
    /// Call [`Tracker::timer_fired`] with this generation after
    /// [`SAFETY_DELAY`].
    StartTimer(u64),
    Run(Run),
}

/// What made the observed situation change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// The lid closed, or opened.
    Lid,
    /// UPower started or stopped reporting a lid.
    LidPresence,
    Session,
    Outputs,
    /// A source that had been lost (sway, logind) can be read again, and
    /// shows no lid movement.
    Reconnect,
}

/// The current, or last seen, continuous period of the undocked-closed
/// situation. It outlives the loss of a source: while sway or logind is
/// away the situation cannot be seen, but it has not been seen to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Period {
    /// The situation is not in effect.
    #[default]
    None,
    /// It began in a way that starts no countdown: the lid closing, or it
    /// was there at start.
    Exempt,
    /// Its countdown of this generation runs.
    Pending(u64),
    /// Its countdown was cut short by the loss of a source.
    Interrupted,
    /// It has had its run.
    Ran,
}

/// The safety timer's state machine, free of I/O. Every input is the latest
/// known value of one source, `None` while it is unknown; nothing is decided
/// until all of them have been known once, and that first complete picture
/// is the start state.
#[derive(Debug, Default)]
pub struct Tracker {
    lid_present: Option<bool>,
    lid_closed: Option<bool>,
    /// The last lid state logind reported, kept while logind is away.
    last_lid: Option<bool>,
    session_active: Option<bool>,
    inhibited: bool,
    outputs: Option<Vec<(String, bool)>>,
    resources: Resources,
    started: bool,
    period: Period,
    generation: u64,
    /// What panel tracking last called for while the panel may be switched:
    /// on once the last external went, off once one arrived (or the panel
    /// was retargeted, or clamshell mode turned on, with an external there).
    panel_goal: Option<bool>,
    /// The last panel switch asked for (name, enabled) that no reading has
    /// yet shown to agree with `panel_goal`.
    switched: Option<(String, bool)>,
}

impl Tracker {
    fn sorted(&self) -> Option<Outputs> {
        self.outputs
            .as_ref()
            .map(|outputs| Outputs::sort(outputs, &self.resources.display))
    }

    /// Whether the lid is closed on a machine that has one, the session is
    /// active and no external output is left: `None` while that cannot be
    /// told because a source is unknown.
    fn undocked_closed(&self) -> Option<bool> {
        let sorted = self.sorted();
        let facts = [
            self.lid_present,
            self.lid_closed,
            self.session_active,
            sorted.map(|o| o.externals.is_empty()),
        ];
        if facts.contains(&Some(false)) {
            Some(false)
        } else if facts.contains(&None) {
            None
        } else {
            Some(true)
        }
    }

    /// Whether the panel may be switched: the lid of a machine that has one
    /// is closed, and clamshell mode is on.
    fn may_switch(&self) -> bool {
        self.started
            && self.lid_present == Some(true)
            && self.lid_closed == Some(true)
            && self.resources.clamshell
    }

    /// Switch `panel` to `enabled` unless it already is.
    fn switch(&mut self, panel: Panel, enabled: bool) -> Option<Action> {
        if panel.enabled == enabled {
            return None;
        }
        self.switched = Some((panel.name.clone(), enabled));
        Some(if enabled {
            Action::EnablePanel(panel.name)
        } else {
            Action::DisablePanel(panel.name)
        })
    }

    /// Bring the panel in line with the externals, as after a reconnect.
    fn reconcile(&mut self) -> Option<Action> {
        if !self.may_switch() {
            return None;
        }
        let sorted = self.sorted()?;
        let panel = sorted.panel?;
        let undocked = sorted.externals.is_empty();
        self.panel_goal = Some(undocked);
        self.switch(panel, undocked)
    }

    /// The panel switch called for by going from the outputs and resources
    /// of `old` to the current ones.
    ///
    /// A reading is taken some time before it is acted on, so the one that
    /// shows the last external gone (or one arriving) may predate the
    /// daemon's own previous switch, and show the panel as that switch is
    /// about to undo. Until a reading shows the panel as panel tracking
    /// last called for, a reading that shows the effect of the daemon's own
    /// last switch instead is answered by switching the panel back.
    fn follow(&mut self, old: &Outputs, old_clamshell: bool) -> Option<Action> {
        if !self.may_switch() {
            return None;
        }
        let new = self.sorted()?;
        let panel = new.panel?;
        let undocked = new.externals.is_empty();
        let last_gone = !old.externals.is_empty() && undocked;
        let appeared = new.externals.iter().any(|n| !old.externals.contains(n));
        let retargeted = old.panel.as_ref().map(|p| &p.name) != Some(&panel.name);
        let clamshell_on = !old_clamshell;
        if last_gone || ((appeared || retargeted || clamshell_on) && !undocked) {
            self.panel_goal = Some(undocked);
            return self.switch(panel, undocked);
        }
        let own = self.switched.as_ref() == Some(&(panel.name.clone(), panel.enabled));
        match self.panel_goal {
            Some(goal) if own && goal == undocked => {
                if panel.enabled == goal {
                    self.switched = None;
                    None
                } else {
                    self.switch(panel, goal)
                }
            }
            _ => None,
        }
    }

    /// UPower's `LidIsPresent`; `false` while UPower is not on the bus. A
    /// lid that comes to be reported is like a start: a situation already
    /// in effect then starts no countdown.
    pub fn set_lid_present(&mut self, present: bool) -> Vec<Action> {
        self.change(Cause::LidPresence, |t| t.lid_present = Some(present))
    }

    /// logind's `LidClosed`; `None` while logind is not on the bus.
    pub fn set_lid_closed(&mut self, closed: Option<bool>) -> Vec<Action> {
        let Some(closed) = closed else {
            return self.change(Cause::Lid, |t| t.lid_closed = None);
        };
        let returning = self.lid_closed.is_none() && self.last_lid == Some(closed);
        let cause = if returning {
            Cause::Reconnect
        } else {
            Cause::Lid
        };
        let mut actions = self.change(cause, |t| {
            t.lid_closed = Some(closed);
            t.last_lid = Some(closed);
        });
        if returning {
            actions.splice(0..0, self.reconcile());
        }
        actions
    }

    /// gnome-session's `SessionIsActive`; `true` while it is not on the bus.
    pub fn set_session_active(&mut self, active: bool) -> Vec<Action> {
        self.change(Cause::Session, |t| t.session_active = Some(active))
    }

    /// gnome-session's `InhibitedActions`; `0` while it is not on the bus.
    pub fn set_inhibited_actions(&mut self, actions: u32) {
        self.inhibited = actions & INHIBIT_SUSPEND != 0;
    }

    /// A new reading of sway's outputs, or `None` when sway is gone.
    pub fn set_reading(&mut self, reading: Option<Reading>) -> Vec<Action> {
        let Some(reading) = reading else {
            return self.change(Cause::Outputs, |t| t.outputs = None);
        };
        let old = self.sorted();
        let old_clamshell = self.resources.clamshell;
        let cause = if old.is_some() || !self.started {
            Cause::Outputs
        } else {
            Cause::Reconnect
        };
        self.outputs = Some(reading.outputs);
        self.resources = reading.resources;
        let switch = match &old {
            Some(old) => self.follow(old, old_clamshell),
            None => self.reconcile(),
        };
        let mut actions: Vec<Action> = switch.into_iter().collect();
        actions.extend(self.decide(cause));
        actions
    }

    /// The clamshell resources read again, with the outputs unchanged.
    pub fn set_resources(&mut self, resources: Resources) -> Vec<Action> {
        let old = self.sorted();
        let old_clamshell = self.resources.clamshell;
        self.resources = resources;
        let mut actions: Vec<Action> = old
            .as_ref()
            .and_then(|old| self.follow(old, old_clamshell))
            .into_iter()
            .collect();
        actions.extend(self.decide(Cause::Outputs));
        actions
    }

    /// Whether the countdown of `generation` is the one that runs.
    pub fn timer_pending(&self, generation: u64) -> bool {
        self.period == Period::Pending(generation)
    }

    /// The countdown of `generation` ran out.
    pub fn timer_fired(&mut self, generation: u64) -> Vec<Action> {
        if !self.timer_pending(generation) || self.undocked_closed() != Some(true) {
            return Vec::new();
        }
        self.period = Period::Ran;
        if self.inhibited {
            vec![Action::Run(Run::Lock)]
        } else {
            vec![Action::Run(Run::LidClose)]
        }
    }

    fn change(&mut self, cause: Cause, apply: impl FnOnce(&mut Self)) -> Vec<Action> {
        apply(self);
        self.decide(cause)
    }

    /// Re-evaluate the situation after an input changed because of `cause`.
    /// Only the period in progress matters, not the previous reading: it
    /// carries over the times a source was away.
    fn decide(&mut self, cause: Cause) -> Vec<Action> {
        if !self.may_switch() {
            // Panel tracking starts afresh the next time it may switch.
            self.panel_goal = None;
            self.switched = None;
        }
        let now = self.undocked_closed();
        if !self.started {
            // The start state: whatever holds now was there before the
            // daemon, and sway's lid binding may already have acted on it.
            self.started = self.lid_present.is_some()
                && self.lid_closed.is_some()
                && self.session_active.is_some()
                && self.outputs.is_some();
            if self.started && now == Some(true) {
                self.period = Period::Exempt;
            }
            return Vec::new();
        }
        match now {
            Some(false) => self.period = Period::None,
            None => {
                if let Period::Pending(_) = self.period {
                    self.period = Period::Interrupted;
                }
            }
            Some(true) => match self.period {
                Period::Exempt | Period::Pending(_) | Period::Ran => {}
                Period::None if matches!(cause, Cause::Lid | Cause::LidPresence) => {
                    self.period = Period::Exempt;
                }
                Period::None | Period::Interrupted => {
                    self.generation += 1;
                    self.period = Period::Pending(self.generation);
                    return vec![Action::StartTimer(self.generation)];
                }
            },
        }
        Vec::new()
    }
}

enum Event {
    LidPresent(bool),
    Lid(Option<bool>),
    Session(bool),
    Inhibited(u32),
    /// A reading of sway's outputs, or `None` when sway is gone.
    Outputs(Option<Reading>),
    Timer(u64),
}

/// Read a resource as `regolith-sway-clamshell` does, with `trawlcat`.
fn resource(key: &str, default: &str) -> String {
    Command::new("trawlcat")
        .args([key, default])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|| default.to_string())
}

/// Read the clamshell resources; `default_display` is what the display
/// resource falls back to, as in `regolith-sway-clamshell`.
fn read_resources(default_display: &str) -> Resources {
    let display = resource("wm.clamshell.display", default_display);
    Resources {
        display: if display.is_empty() {
            default_display.to_string()
        } else {
            display
        },
        clamshell: resource("wm.clamshell.enabled", "true") != "false",
    }
}

/// The sway instance currently followed: its IPC socket, for the panel
/// switches and for the commands run.
#[derive(Clone, Default)]
struct Sway(Arc<Mutex<Option<PathBuf>>>);

impl Sway {
    fn get(&self) -> Option<PathBuf> {
        self.0.lock().ok().and_then(|socket| socket.clone())
    }

    fn set(&self, socket: Option<PathBuf>) {
        if let Ok(mut current) = self.0.lock() {
            *current = socket;
        }
    }

    fn connect(&self) -> swayipc::Fallible<swayipc::Connection> {
        match self.get() {
            Some(socket) => Ok(UnixStream::connect(socket)?.into()),
            None => swayipc::Connection::new(),
        }
    }
}

/// The IPC sockets a sway may be listening on: the one in the environment,
/// then every `sway-ipc.*.sock` of the runtime directory, newest first. The
/// one in the environment belongs to the sway the daemon was started under,
/// which may since have been replaced.
fn sway_sockets() -> Vec<PathBuf> {
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("sway-ipc.") && name.ends_with(".sock") {
                found.push((modified(&entry.path()), entry.path()));
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    let mut sockets: Vec<PathBuf> = ["SWAYSOCK", "I3SOCK"]
        .iter()
        .filter_map(|var| std::env::var_os(var).map(PathBuf::from))
        .collect();
    for (_, path) in found {
        if !sockets.contains(&path) {
            sockets.push(path);
        }
    }
    sockets
}

fn modified(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn read_outputs(sway: &mut swayipc::Connection) -> swayipc::Fallible<Reading> {
    let outputs: Vec<(String, bool)> = sway
        .get_outputs()?
        .into_iter()
        .map(|o| (o.name, o.active))
        .collect();
    let resources = read_resources(&default_panel(&outputs).unwrap_or_default());
    Ok(Reading { outputs, resources })
}

fn ipc_message(kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut msg = b"i3-ipc".to_vec();
    msg.extend((payload.len() as u32).to_ne_bytes());
    msg.extend(kind.to_ne_bytes());
    msg.extend(payload);
    msg
}

/// Read one sway IPC message: its type and payload.
fn read_message(stream: &mut UnixStream) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0u8; 14];
    stream.read_exact(&mut header)?;
    if &header[..6] != b"i3-ipc" {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not sway IPC"));
    }
    let len = u32::from_ne_bytes(header[6..10].try_into().unwrap()) as usize;
    let kind = u32::from_ne_bytes(header[10..14].try_into().unwrap());
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    Ok((kind, payload))
}

/// Wait up to `timeout` (forever with `None`) for `stream` to be readable.
fn readable(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = timeout.map_or(-1, |t| t.as_millis() as libc::c_int);
    loop {
        // SAFETY: one valid pollfd, owned by this frame.
        let ready = unsafe { libc::poll(&mut fd, 1, timeout) };
        if ready >= 0 {
            return Ok(ready > 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Subscribe to the output events of the sway listening on `socket`.
fn subscribe(socket: &Path) -> io::Result<UnixStream> {
    let mut events = UnixStream::connect(socket)?;
    events.write_all(&ipc_message(2, br#"["output"]"#))?;
    let (_, reply) = read_message(&mut events)?;
    if !String::from_utf8_lossy(&reply).contains("true") {
        return Err(io::Error::other("sway refused the subscription"));
    }
    Ok(events)
}

/// Find a sway that answers, and subscribe to its output events.
fn find_sway() -> io::Result<(PathBuf, UnixStream)> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no sway IPC socket found");
    for socket in sway_sockets() {
        match subscribe(&socket) {
            Ok(events) => return Ok((socket, events)),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Send sway's outputs to `send` at start and after every change, until the
/// connection to sway ends. The swayipc crate has no output event, so the
/// subscription speaks the IPC protocol itself.
fn follow_outputs(
    socket: &Path,
    mut events: UnixStream,
    send: &async_channel::Sender<Event>,
) -> io::Result<()> {
    let mut sway: swayipc::Connection = UnixStream::connect(socket)?.into();
    let send_outputs = |sway: &mut swayipc::Connection| -> io::Result<()> {
        let reading = read_outputs(sway).map_err(io::Error::other)?;
        send.try_send(Event::Outputs(Some(reading)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "daemon gone"))
    };
    send_outputs(&mut sway)?;
    let mut follow_up = false;
    loop {
        if readable(&events, follow_up.then_some(FOLLOW_UP))? {
            read_message(&mut events)?;
            // One reading for a burst of events.
            while readable(&events, Some(Duration::ZERO))? {
                read_message(&mut events)?;
            }
            follow_up = true;
        } else {
            follow_up = false;
        }
        send_outputs(&mut sway)?;
    }
}

/// Follow sway's outputs for the lifetime of the daemon, through restarts
/// of sway: a lost sway is reported, then looked for again.
fn watch_outputs(sway: Sway, send: async_channel::Sender<Event>) {
    let mut warned = false;
    let mut connected = false;
    while !send.is_closed() {
        match find_sway() {
            Ok((socket, events)) => {
                sway.set(Some(socket.clone()));
                connected = true;
                warned = false;
                let result = follow_outputs(&socket, events, &send);
                if let Err(e) = result {
                    g_log!(
                        glib::LogLevel::Message,
                        "Lost sway's outputs for the lid safety timer: {e}"
                    );
                }
            }
            Err(e) => {
                if !warned {
                    g_log!(
                        glib::LogLevel::Warning,
                        "Cannot follow sway's outputs for the lid safety timer: {e}"
                    );
                    warned = true;
                }
            }
        }
        if connected {
            connected = false;
            sway.set(None);
            if send.try_send(Event::Outputs(None)).is_err() {
                return;
            }
        }
        std::thread::sleep(RECONNECT_DELAY);
    }
}

async fn has_owner(dbus: &zbus::fdo::DBusProxy<'_>, name: &str) -> bool {
    match zbus::names::BusName::try_from(name) {
        Ok(name) => dbus.name_has_owner(name).await.unwrap_or(false),
        Err(_) => false,
    }
}

/// Follow a property of `service` on `bus`, sending each reading through
/// `make`, with `None` while nobody owns the service name. A reading that
/// fails while the service is there keeps the last value and is tried again
/// shortly: the name may be owned before its object exists.
async fn follow_property<T, F, Fut>(
    bus: &Connection,
    service: &'static str,
    path: &'static str,
    read: F,
    make: fn(Option<T>) -> Event,
    send: &async_channel::Sender<Event>,
) -> zbus::Result<()>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = zbus::Result<T>>,
{
    let properties = zbus::fdo::PropertiesProxy::builder(bus)
        .destination(service)?
        .path(path)?
        .build()
        .await?;
    let dbus = zbus::fdo::DBusProxy::new(bus).await?;
    // Subscribe before reading, so that a change in between is not lost.
    let changes = properties.receive_properties_changed().await?.map(|_| ());
    let owners = dbus
        .receive_name_owner_changed_with_args(&[(0, service)])
        .await?
        .map(|_| ());
    let mut updates = stream::select(changes, owners);
    let mut retries = 0;
    loop {
        let value = if !has_owner(&dbus, service).await {
            Some(None)
        } else {
            read().await.ok().map(Some)
        };
        match value {
            Some(value) => {
                retries = 0;
                if send.send(make(value)).await.is_err() {
                    return Ok(());
                }
            }
            None if retries < RETRIES => {
                retries += 1;
                let next = updates.next();
                let delay = glib::timeout_future(RETRY_DELAY);
                pin_mut!(next, delay);
                if let future::Either::Left((None, _)) = future::select(next, delay).await {
                    return Ok(());
                }
                continue;
            }
            None => retries = 0,
        }
        if updates.next().await.is_none() {
            return Ok(());
        }
    }
}

/// Run `follow` on a fresh connection to the bus `connect` opens, again
/// after every failure, until the daemon goes away.
async fn keep_following<C, CF, W, WF>(
    what: &str,
    connect: C,
    follow: W,
    send: &async_channel::Sender<Event>,
) where
    C: Fn() -> CF,
    CF: std::future::Future<Output = zbus::Result<Connection>>,
    W: Fn(Connection) -> WF,
    WF: std::future::Future<Output = zbus::Result<()>>,
{
    loop {
        let result = match connect().await {
            Ok(bus) => follow(bus).await,
            Err(e) => Err(e),
        };
        if send.is_closed() {
            return;
        }
        if let Err(e) = result {
            g_log!(glib::LogLevel::Warning, "Cannot follow {what}: {e}");
        }
        glib::timeout_future(Duration::from_secs(5)).await;
    }
}

async fn follow_lid(send: async_channel::Sender<Event>) {
    let follow = |system: Connection| {
        let send = send.clone();
        async move {
            let lid = LidSwitchProxy::builder(&system)
                .cache_properties(zbus::CacheProperties::No)
                .build()
                .await?;
            // Without a login manager the lid state is unknown until it
            // comes back.
            let read = || lid.lid_closed();
            follow_property(&system, LOGIND, LOGIND_PATH, read, Event::Lid, &send).await
        }
    };
    keep_following("the lid", Connection::system, follow, &send).await
}

async fn follow_lid_presence(send: async_channel::Sender<Event>) {
    let follow = |system: Connection| {
        let send = send.clone();
        async move {
            let upower = LidPresenceProxy::builder(&system)
                .cache_properties(zbus::CacheProperties::No)
                .build()
                .await?;
            // Without UPower the machine counts as having no lid.
            let read = || upower.lid_is_present();
            let make = |present: Option<bool>| Event::LidPresent(present.unwrap_or(false));
            follow_property(&system, UPOWER, UPOWER_PATH, read, make, &send).await
        }
    };
    keep_following("whether there is a lid", Connection::system, follow, &send).await
}

async fn follow_session(send: async_channel::Sender<Event>) {
    let follow = |session: Connection| {
        let send = send.clone();
        async move {
            let manager = SessionStateProxy::builder(&session)
                .cache_properties(zbus::CacheProperties::No)
                .build()
                .await?;
            // Without a session manager the session counts as active.
            let read = || manager.session_is_active();
            let make = |active: Option<bool>| Event::Session(active.unwrap_or(true));
            follow_property(
                &session,
                SESSION_MANAGER,
                SESSION_MANAGER_PATH,
                read,
                make,
                &send,
            )
            .await
        }
    };
    keep_following("the session's activity", Connection::session, follow, &send).await
}

async fn follow_inhibitions(send: async_channel::Sender<Event>) {
    let follow = |session: Connection| {
        let send = send.clone();
        async move {
            let manager = SessionStateProxy::builder(&session)
                .cache_properties(zbus::CacheProperties::No)
                .build()
                .await?;
            // Without a session manager nothing is inhibited.
            let read = || manager.inhibited_actions();
            let make = |actions: Option<u32>| Event::Inhibited(actions.unwrap_or(0));
            follow_property(
                &session,
                SESSION_MANAGER,
                SESSION_MANAGER_PATH,
                read,
                make,
                &send,
            )
            .await
        }
    };
    keep_following(
        "the session's inhibitions",
        Connection::session,
        follow,
        &send,
    )
    .await
}

fn sway_command(sway: &Sway, command: &str) {
    let result = sway
        .connect()
        .and_then(|mut sway| sway.run_command(command));
    let failure = match result {
        Ok(outcomes) => outcomes
            .into_iter()
            .find_map(|o| o.err())
            .map(|e| e.to_string()),
        Err(e) => Some(e.to_string()),
    };
    if let Some(e) = failure {
        g_log!(glib::LogLevel::Warning, "sway refused '{command}': {e}");
    }
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The lock command: `wm.program.lock_sway`, split into words as the
/// clamshell script's shell does.
fn lock_command() -> Vec<String> {
    let words: Vec<String> = resource(LOCK_RESOURCE, DEFAULT_LOCK)
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if words.is_empty() {
        vec![DEFAULT_LOCK.to_string()]
    } else {
        words
    }
}

/// Start `argv` without waiting for it; the child is reaped in a thread of
/// its own. After a sway restart it is told the new sway's socket.
fn spawn(sway: &Sway, argv: &[String]) {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    if let Some(socket) = sway.get() {
        command.env("SWAYSOCK", socket);
    }
    match command.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => g_log!(
            glib::LogLevel::Warning,
            "Cannot run {}: {e}",
            argv.join(" ")
        ),
    }
}

fn run_action(sway: &Sway, run: Run) {
    let argv = match run {
        Run::LidClose => {
            g_log!(
                glib::LogLevel::Message,
                "The lid is closed and no external output is left: running the lid close action"
            );
            vec![LID_CLOSE_COMMAND.to_string(), LID_CLOSE_ARG.to_string()]
        }
        Run::Lock => {
            g_log!(
                glib::LogLevel::Message,
                "The lid is closed and no external output is left, but suspend is inhibited: locking the session"
            );
            lock_command()
        }
    };
    spawn(sway, &argv);
}

async fn run(
    sway: Sway,
    events: async_channel::Receiver<Event>,
    send: async_channel::Sender<Event>,
) {
    let mut tracker = Tracker::default();
    while let Ok(event) = events.recv().await {
        let actions = match event {
            Event::LidPresent(present) => tracker.set_lid_present(present),
            Event::Lid(closed) => tracker.set_lid_closed(closed),
            Event::Session(active) => tracker.set_session_active(active),
            Event::Inhibited(actions) => {
                tracker.set_inhibited_actions(actions);
                Vec::new()
            }
            Event::Outputs(reading) => tracker.set_reading(reading),
            Event::Timer(generation) if tracker.timer_pending(generation) => {
                // The resources are looked up once more before acting: the
                // panel they name may have changed since the last output
                // event.
                let default = tracker
                    .outputs
                    .as_deref()
                    .and_then(default_panel)
                    .unwrap_or_default();
                let mut actions = tracker.set_resources(read_resources(&default));
                actions.extend(tracker.timer_fired(generation));
                actions
            }
            Event::Timer(_) => Vec::new(),
        };
        for action in actions {
            match action {
                Action::EnablePanel(name) => {
                    sway_command(&sway, &format!("output {} enable", quoted(&name)))
                }
                Action::DisablePanel(name) => {
                    sway_command(&sway, &format!("output {} disable", quoted(&name)))
                }
                Action::StartTimer(generation) => {
                    let send = send.clone();
                    glib::spawn_future_local(async move {
                        glib::timeout_future(SAFETY_DELAY).await;
                        let _ = send.send(Event::Timer(generation)).await;
                    });
                }
                Action::Run(what) => run_action(&sway, what),
            }
        }
    }
}

/// Start the lid safety timer for the lifetime of the daemon.
pub fn start() {
    let (send, events) = async_channel::unbounded();
    let sway = Sway::default();
    let outputs = send.clone();
    let watched = sway.clone();
    std::thread::spawn(move || watch_outputs(watched, outputs));
    glib::spawn_future_local(follow_lid(send.clone()));
    glib::spawn_future_local(follow_lid_presence(send.clone()));
    glib::spawn_future_local(follow_session(send.clone()));
    glib::spawn_future_local(follow_inhibitions(send.clone()));
    glib::spawn_future_local(run(sway, events, send));
}

#[cfg(test)]
mod tests {
    use super::*;

    const ON: Resources = Resources {
        display: String::new(),
        clamshell: true,
    };

    fn res(display: &str, clamshell: bool) -> Resources {
        Resources {
            display: display.to_string(),
            clamshell,
        }
    }

    /// A reading of `outputs` (name, enabled) with `resources`.
    fn reading(outputs: &[(&str, bool)], resources: Resources) -> Option<Reading> {
        Some(Reading {
            outputs: outputs.iter().map(|(n, e)| (n.to_string(), *e)).collect(),
            resources,
        })
    }

    fn on(outputs: &[(&str, bool)]) -> Option<Reading> {
        reading(outputs, ON)
    }

    fn started(lid: bool, outputs: &[(&str, bool)]) -> Tracker {
        let mut t = Tracker::default();
        assert!(t.set_lid_present(true).is_empty());
        assert!(t.set_lid_closed(Some(lid)).is_empty());
        assert!(t.set_session_active(true).is_empty());
        assert!(t.set_reading(on(outputs)).is_empty());
        t
    }

    /// Lid closed while docked, panel off: the clamshell situation.
    fn docked_closed() -> Tracker {
        let mut t = started(false, &[("eDP-1", true), ("DP-1", true)]);
        assert!(t.set_lid_closed(Some(true)).is_empty());
        assert!(t
            .set_reading(on(&[("eDP-1", false), ("DP-1", true)]))
            .is_empty());
        t
    }

    /// [`docked_closed`], then undocked: the countdown of generation 1 runs.
    fn undocked() -> Tracker {
        let mut t = docked_closed();
        assert_eq!(
            t.set_reading(on(&[("eDP-1", false)])),
            vec![Action::EnablePanel("eDP-1".into()), Action::StartTimer(1)]
        );
        assert!(t.set_reading(on(&[("eDP-1", true)])).is_empty());
        t
    }

    #[test]
    fn sorts_outputs_by_name_and_connector() {
        let list = [
            ("HDMI-A-1".to_string(), true),
            ("eDP-1".to_string(), false),
            ("DP-2".to_string(), false),
        ];
        let sorted = |panel: Option<(&str, bool)>, externals: &[&str]| Outputs {
            panel: panel.map(|(name, enabled)| Panel {
                name: name.to_string(),
                enabled,
            }),
            externals: externals.iter().map(|s| s.to_string()).collect(),
        };
        assert_eq!(
            Outputs::sort(&list, ""),
            sorted(Some(("eDP-1", false)), &["HDMI-A-1", "DP-2"])
        );
        assert_eq!(
            Outputs::sort(&list, "DP-2"),
            sorted(Some(("DP-2", false)), &["HDMI-A-1", "eDP-1"])
        );
        assert_eq!(
            Outputs::sort(&list, "LVDS-1"),
            sorted(None, &["HDMI-A-1", "eDP-1", "DP-2"])
        );
        let plain = [("HEADLESS-1".to_string(), true)];
        assert_eq!(Outputs::sort(&plain, ""), sorted(None, &["HEADLESS-1"]));
    }

    #[test]
    fn undocking_a_closed_laptop_enables_the_panel_and_runs_once() {
        let mut t = undocked();
        assert_eq!(t.timer_fired(1), vec![Action::Run(Run::LidClose)]);
        assert!(t.timer_fired(1).is_empty());
        assert!(t.set_reading(on(&[("eDP-1", true)])).is_empty());
    }

    #[test]
    fn an_external_output_appearing_stops_the_timer_and_the_panel() {
        let mut t = undocked();
        let actions = t.set_reading(on(&[("eDP-1", true), ("DP-3", true)]));
        assert_eq!(actions, vec![Action::DisablePanel("eDP-1".into())]);
        assert!(t.timer_fired(1).is_empty());
        // Clamshell mode off: the panel stays on.
        let mut t = undocked();
        let off = res("", false);
        assert!(t
            .set_reading(reading(&[("eDP-1", true), ("DP-3", true)], off))
            .is_empty());
    }

    #[test]
    fn clamshell_mode_off_leaves_the_panel_off_but_still_runs() {
        let mut t = docked_closed();
        let actions = t.set_reading(reading(&[("eDP-1", false)], res("", false)));
        assert_eq!(actions, vec![Action::StartTimer(1)]);
        assert_eq!(t.timer_fired(1), vec![Action::Run(Run::LidClose)]);
    }

    #[test]
    fn the_delay_starts_over_each_time() {
        let mut t = undocked();
        t.set_reading(on(&[("eDP-1", true), ("DP-3", true)]));
        t.set_reading(on(&[("eDP-1", false), ("DP-3", true)]));
        let actions = t.set_reading(on(&[("eDP-1", false)]));
        assert_eq!(
            actions,
            vec![Action::EnablePanel("eDP-1".into()), Action::StartTimer(2)]
        );
        assert!(t.timer_fired(1).is_empty());
        assert_eq!(t.timer_fired(2), vec![Action::Run(Run::LidClose)]);
    }

    #[test]
    fn the_lid_closing_and_the_start_state_never_start_the_timer() {
        let mut t = started(false, &[("eDP-1", true)]);
        assert!(t.set_lid_closed(Some(true)).is_empty());
        assert!(t.set_reading(on(&[("eDP-1", true)])).is_empty());
        // Already undocked and closed at start.
        let mut t = Tracker::default();
        t.set_lid_closed(Some(true));
        t.set_reading(on(&[("eDP-1", true)]));
        t.set_session_active(true);
        assert!(t.set_lid_present(true).is_empty());
        assert!(t.set_reading(on(&[("eDP-1", true)])).is_empty());
    }

    #[test]
    fn session_activity_gates_the_timer() {
        let mut t = docked_closed();
        t.set_session_active(false);
        assert_eq!(
            t.set_reading(on(&[("eDP-1", false)])),
            vec![Action::EnablePanel("eDP-1".into())]
        );
        assert_eq!(t.set_session_active(true), vec![Action::StartTimer(1)]);
        assert!(t.set_session_active(false).is_empty());
        assert!(t.timer_fired(1).is_empty());
    }

    #[test]
    fn the_lid_opening_cancels_and_leaves_outputs_alone() {
        let mut t = undocked();
        assert!(t.set_lid_closed(Some(false)).is_empty());
        assert!(t.timer_fired(1).is_empty());
        assert!(t
            .set_reading(on(&[("eDP-1", true), ("DP-4", true)]))
            .is_empty());
        assert!(t.set_reading(on(&[("eDP-1", false)])).is_empty());
    }

    #[test]
    fn suspend_inhibited_at_expiry_locks_instead() {
        let mut t = undocked();
        t.set_inhibited_actions(INHIBIT_SUSPEND | 8);
        assert_eq!(t.timer_fired(1), vec![Action::Run(Run::Lock)]);
        assert!(t.timer_fired(1).is_empty());
        // Lifted before expiry: the lid-close action.
        let mut t = undocked();
        t.set_inhibited_actions(INHIBIT_SUSPEND);
        t.set_inhibited_actions(8);
        assert_eq!(t.timer_fired(1), vec![Action::Run(Run::LidClose)]);
    }

    #[test]
    fn a_sway_restart_restarts_a_pending_countdown() {
        let mut t = undocked();
        assert!(t.set_reading(None).is_empty());
        assert!(t.timer_fired(1).is_empty());
        assert_eq!(
            t.set_reading(on(&[("eDP-1", true)])),
            vec![Action::StartTimer(2)]
        );
        assert_eq!(t.timer_fired(2), vec![Action::Run(Run::LidClose)]);
        // After the run, a restart brings no second one.
        assert!(t.set_reading(None).is_empty());
        assert!(t.set_reading(on(&[("eDP-1", true)])).is_empty());
    }

    #[test]
    fn a_sway_restart_reapplies_the_panel_and_starts_new_situations() {
        // Docked across the restart: quiet, the panel goes off again.
        let mut t = docked_closed();
        t.set_reading(None);
        assert_eq!(
            t.set_reading(on(&[("eDP-1", true), ("DP-1", true)])),
            vec![Action::DisablePanel("eDP-1".into())]
        );
        // Undocked while sway was away: counted from the first reading.
        let mut t = docked_closed();
        t.set_reading(None);
        assert_eq!(
            t.set_reading(on(&[("eDP-1", false)])),
            vec![Action::EnablePanel("eDP-1".into()), Action::StartTimer(1)]
        );
        // A start state stays exempt across a restart.
        let mut t = started(true, &[("eDP-1", true)]);
        t.set_reading(None);
        assert!(t.set_reading(on(&[("eDP-1", true)])).is_empty());
    }

    #[test]
    fn logind_leaving_interrupts_and_its_return_restarts() {
        let mut t = undocked();
        assert!(t.set_lid_closed(None).is_empty());
        assert!(t.timer_fired(1).is_empty());
        assert_eq!(t.set_lid_closed(Some(true)), vec![Action::StartTimer(2)]);
        assert_eq!(t.timer_fired(2), vec![Action::Run(Run::LidClose)]);
        t.set_lid_closed(None);
        assert!(t.set_lid_closed(Some(true)).is_empty());
        // The lid found closed after having been open: the lid closing.
        let mut t = started(false, &[("eDP-1", true)]);
        t.set_lid_closed(None);
        assert!(t.set_lid_closed(Some(true)).is_empty());
        assert!(t.set_reading(on(&[("eDP-1", true)])).is_empty());
    }

    #[test]
    fn no_lid_means_no_action_and_no_switching() {
        let mut t = docked_closed();
        assert!(t.set_lid_present(false).is_empty());
        assert!(t.set_reading(on(&[("eDP-1", false)])).is_empty());
        assert!(t
            .set_reading(on(&[("eDP-1", false), ("DP-2", true)]))
            .is_empty());
        // A lid appearing is like a start: a situation in effect is exempt,
        // later ones are covered.
        assert!(t.set_reading(on(&[("eDP-1", false)])).is_empty());
        assert!(t.set_lid_present(true).is_empty());
        assert!(t
            .set_reading(on(&[("eDP-1", false), ("DP-2", true)]))
            .is_empty());
        assert_eq!(
            t.set_reading(on(&[("eDP-1", false)])),
            vec![Action::EnablePanel("eDP-1".into()), Action::StartTimer(1)]
        );
        assert!(t.set_lid_present(false).is_empty());
        assert!(t.timer_fired(1).is_empty());
    }

    #[test]
    fn the_resources_are_live() {
        // Retargeted to another existing output while docked: it goes off.
        let mut t = docked_closed();
        let list = [("eDP-1", false), ("DP-1", true), ("DP-2", true)];
        t.set_reading(on(&list));
        assert_eq!(
            t.set_reading(reading(&list, res("DP-2", true))),
            vec![Action::DisablePanel("DP-2".into())]
        );
        // Retargeted to a missing output during the countdown: the old
        // panel, still on, is an external; the countdown ends.
        let mut t = undocked();
        assert!(t.set_resources(res("eDP-9", true)).is_empty());
        assert!(t.timer_fired(1).is_empty());
        // Clamshell mode turned on while docked with the panel on.
        let mut t = docked_closed();
        let list = [("eDP-1", true), ("DP-1", true)];
        assert!(t.set_reading(reading(&list, res("", false))).is_empty());
        assert_eq!(
            t.set_reading(on(&list)),
            vec![Action::DisablePanel("eDP-1".into())]
        );
    }

    #[test]
    fn a_reading_from_before_the_daemons_own_switch_is_undone() {
        // The plug's switch-off is still on its way when the unplug is read:
        // that reading shows the panel on, so nothing is switched, and the
        // next one shows the switch-off landed. The panel comes back on.
        let mut t = undocked();
        assert_eq!(
            t.set_reading(on(&[("eDP-1", true), ("DP-3", true)])),
            vec![Action::DisablePanel("eDP-1".into())]
        );
        assert_eq!(
            t.set_reading(on(&[("eDP-1", true)])),
            vec![Action::StartTimer(2)]
        );
        assert_eq!(
            t.set_reading(on(&[("eDP-1", false)])),
            vec![Action::EnablePanel("eDP-1".into())]
        );
        assert!(t.set_reading(on(&[("eDP-1", false)])).is_empty());
        assert!(t.set_reading(on(&[("eDP-1", true)])).is_empty());
        assert_eq!(t.timer_fired(2), vec![Action::Run(Run::LidClose)]);
        // The other way round: the unplug's switch-on lands after the plug
        // was read with the panel still off. The panel goes back off.
        let mut t = docked_closed();
        assert_eq!(
            t.set_reading(on(&[("eDP-1", false)])),
            vec![Action::EnablePanel("eDP-1".into()), Action::StartTimer(1)]
        );
        assert!(t
            .set_reading(on(&[("eDP-1", false), ("DP-3", true)]))
            .is_empty());
        assert_eq!(
            t.set_reading(on(&[("eDP-1", true), ("DP-3", true)])),
            vec![Action::DisablePanel("eDP-1".into())]
        );
        assert!(t
            .set_reading(on(&[("eDP-1", false), ("DP-3", true)]))
            .is_empty());
        assert!(t.timer_fired(1).is_empty());
    }

    #[test]
    fn panel_changes_made_by_others_are_left_alone() {
        // Once a reading has shown the daemon's switch landed, a later
        // change of the panel by someone else stays as it is.
        let mut t = undocked();
        assert!(t.set_reading(on(&[("eDP-1", false)])).is_empty());
        let mut t = docked_closed();
        assert!(t
            .set_reading(on(&[("eDP-1", true), ("DP-1", true)]))
            .is_empty());
        // The lid opening ends panel tracking: a switch of the daemon's
        // still unconfirmed then is not undone after the lid closes again.
        let mut t = docked_closed();
        t.set_reading(on(&[("eDP-1", false)]));
        assert!(t
            .set_reading(on(&[("eDP-1", false), ("DP-3", true)]))
            .is_empty());
        assert!(t.set_lid_closed(Some(false)).is_empty());
        assert!(t.set_lid_closed(Some(true)).is_empty());
        assert!(t
            .set_reading(on(&[("eDP-1", true), ("DP-3", true)]))
            .is_empty());
    }
}
