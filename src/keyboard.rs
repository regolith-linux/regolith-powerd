//! The keyboard backlight for the Wayland session.
//!
//! In the X11 session gnome-settings-daemon's power plugin offers the
//! keyboard backlight on the session bus, as
//! `org.gnome.SettingsDaemon.Power.Keyboard`: GNOME Settings shows its
//! Keyboard Brightness slider only when it finds that interface. The plugin
//! also dims the keyboard with the screen, turns it off with the screen and
//! brings it back at the next input. In the sway session nothing did any of
//! that. This module does, and it also turns the keyboard off while the lid
//! is closed and while the machine sleeps, which the plugin leaves to the
//! firmware:
//!
//! - It owns `org.gnome.SettingsDaemon.Power` and serves the keyboard
//!   interface for the backlight UPower drives (`KbdBacklight` on the system
//!   bus), following UPower as it comes, goes and restarts.
//! - swayidle runs the idle actions. The commands that dim the screen, turn
//!   it off and bring it back call the private
//!   `org.regolith.powerd.KeyboardIdle` interface on the same name (see
//!   [`idle_command`]), which dims the keyboard, turns it off and restores
//!   the level it had when the idle period started.
//! - UPower's `LidIsClosed` and logind's `PrepareForSleep` hold the keyboard
//!   off while the lid is closed or the machine sleeps, and give back the
//!   level it would have had otherwise. A sleep delay inhibitor keeps the
//!   machine awake until the keyboard is off, and a backlight picked up
//!   while the lid is closed or the machine sleeps starts off.

use crate::logind::{self, LogindProxy};
use gio::prelude::*;
use glib::g_log;
use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use zbus::export::futures_util::{
    future::{self, BoxFuture, Either, FutureExt, Shared},
    lock::Mutex as AsyncMutex,
    StreamExt,
};
use zbus::names::{BusName, InterfaceName, MemberName, OwnedUniqueName};
use zbus::zvariant::{OwnedFd, OwnedValue, Value};
use zbus::{
    dbus_interface, dbus_proxy, fdo, CacheProperties, Connection, DBusError, DispatchResult,
    Interface, Message, MessageStream, MessageType, ObjectServer, SignalContext,
};

const NAME: &str = "org.gnome.SettingsDaemon.Power";
const PATH: &str = "/org/gnome/SettingsDaemon/Power";
const INTERFACE: &str = "org.gnome.SettingsDaemon.Power.Keyboard";
const IDLE_PATH: &str = "/org/regolith/powerd/KeyboardIdle";
const IDLE_INTERFACE: &str = "org.regolith.powerd.KeyboardIdle";
const UPOWER: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const LOGIN1: &str = "org.freedesktop.login1";
const POWER_SCHEMA: &str = "org.gnome.settings-daemon.plugins.power";
const IDLE_BRIGHTNESS_KEY: &str = "idle-brightness";

/// Sources of the changes this daemon makes, in `BrightnessChanged`. The
/// methods' sources are their names.
const SOURCE_INITIAL: &str = "initial value";
const SOURCE_PROPERTY: &str = "set property";
const SOURCE_IDLE: &str = "idle";
const SOURCE_LID: &str = "lid";
const SOURCE_SUSPEND: &str = "suspend";
/// The longest a swayidle restart during an idle period waits for the input
/// watch to be armed (see [`swayidle_stopping`]): the watch's one-second
/// timeout, with room for a slow start.
const WATCH_ARMING: Duration = Duration::from_secs(3);

#[dbus_proxy(
    interface = "org.freedesktop.UPower.KbdBacklight",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower/KbdBacklight"
)]
trait KbdBacklight {
    // `GetBrightness` and `SetBrightness` are called through `call_method`,
    // for the serial of the reply (see [`State::serial`]).
    fn get_max_brightness(&self) -> zbus::Result<i32>;
    #[dbus_proxy(signal)]
    fn brightness_changed_with_source(&self, value: i32, source: String) -> zbus::Result<()>;
}

#[dbus_proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait Sleep {
    #[dbus_proxy(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

/// The percentage of `max` that `level` is, rounded to the nearest
/// (gnome-settings-daemon's `ABS_TO_PERCENTAGE`). `max` is positive.
fn percentage(level: i32, max: i32) -> i32 {
    let (level, max) = (i64::from(level), i64::from(max));
    ((max / 2 + level * 100) / max) as i32
}

/// The level that is `percentage` of `max`, rounded to the nearest
/// (gnome-settings-daemon's `PERCENTAGE_TO_ABS`).
fn level(percentage: i32, max: i32) -> i32 {
    ((i64::from(percentage) * i64::from(max) + 50) / 100) as i32
}

/// How far `StepUp` and `StepDown` move the level: a twentieth of the range,
/// or one level when there are fewer than twenty.
fn step(max: i32) -> i32 {
    if max < 20 {
        1
    } else {
        max / 20
    }
}

/// How many levels the steps reach, off included.
fn steps(max: i32) -> i32 {
    max / step(max) + 1
}

/// A backlight's range and level, as UPower last reported it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Levels {
    level: i32,
    max: i32,
}

/// A change to announce on the session bus, as one `PropertiesChanged`
/// with the new `Brightness` and the new `Steps`, whichever it has, and,
/// with a source, `BrightnessChanged` for the new `Brightness`.
#[derive(Debug, PartialEq)]
struct Announcement {
    brightness: Option<i32>,
    steps: Option<i32>,
    source: Option<String>,
}

/// A level this daemon asked UPower for. Until the reply comes, every
/// change UPower signals to exactly this level is the request's, whatever
/// source UPower gives it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pending {
    /// Tells the request apart from the others outstanding.
    id: u64,
    level: i32,
    /// The source to announce it with.
    source: &'static str,
    /// Whether UPower signalled the change the request asked for, or a
    /// change of a request sent after it: the level is no longer on its
    /// way, but the request still owns the changes to it.
    signalled: bool,
    /// Whether a change from elsewhere came after the request: it is not
    /// what the next change starts from any more.
    superseded: bool,
    /// The serial of UPower's message that read back the level after the
    /// reply, when the request could not be settled by it: the signals
    /// that tell what happened before the reply come before it.
    overtaken_at: Option<u32>,
}

/// Where the idle period is, as far as swayidle told.
#[derive(Debug, Clone, Copy, PartialEq)]
enum IdlePhase {
    /// The screen is dimmed, and the keyboard with it to this percentage.
    Dimmed(i32),
    /// The screen is off, and the keyboard with it.
    Off,
}

/// What holds the keyboard off whatever else happens.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Hold {
    /// The lid is closed.
    Lid,
    /// The machine is about to sleep, or sleeping.
    Sleep,
}

impl Hold {
    fn source(self) -> &'static str {
        match self {
            Hold::Lid => SOURCE_LID,
            Hold::Sleep => SOURCE_SUSPEND,
        }
    }
}

/// What is known of the keyboard backlight.
///
/// The announcements are queued while the state is locked, so they go out
/// in the order the changes were taken in.
struct State {
    levels: Option<Levels>,
    upower: Option<KbdBacklightProxy<'static>>,
    /// The serial of UPower's message the level was last taken from. UPower
    /// numbers its messages in the order it sends them, so a change signal
    /// with a lower number tells of an older level: one that a later read
    /// has overtaken, or that came before the level was read.
    serial: u32,
    /// The levels this daemon is asking UPower for, in the order it asked.
    /// UPower signals each change before it replies, with the source it
    /// gives a change from any client; when the signal is handled first, it
    /// is told apart by this, and so is any other change to a requested
    /// level before the reply. Several can be outstanding: a reply can take
    /// long, and nothing waits for it.
    pending: Vec<Pending>,
    /// Numbers the requests.
    requests: u64,
    /// Counts the backlights taken up and lost. A reply from a backlight
    /// that is not the current one any more tells nothing.
    generation: u64,
    /// The level the keyboard last went dark from, through `Toggle`, a
    /// `Brightness` write, another client or the hardware.
    lit_before_dark: Option<i32>,
    /// The level when the current idle period started. It outlives UPower
    /// going away and coming back, so that the restore still happens.
    idle_from: Option<i32>,
    idle: Option<IdlePhase>,
    /// While swayidle is being stopped it brings the screen back, but the
    /// user is not: its restore is not one for the keyboard.
    swayidle_stopping: bool,
    /// Whether the lid of UPower's root object is closed. It is UPower's
    /// to tell, so it goes with UPower.
    lid_closed: bool,
    /// Whether logind said the machine is about to sleep, and has not said
    /// it woke up yet.
    asleep: bool,
    /// Whether the keyboard has been switched off for the lid or sleep.
    /// This trails `lid_closed` and `asleep` until the switch is made (see
    /// [`Backlight::follow_holds`]).
    holding: bool,
    /// The source of the last change of whether the keyboard is to be held
    /// off.
    hold_source: &'static str,
    /// While the lid or sleep holds the keyboard off, the level it comes
    /// back to: the one it had, as the idle period changes it meanwhile.
    held: Option<i32>,
    announcements: async_channel::Sender<Announcement>,
}

impl State {
    fn new(announcements: async_channel::Sender<Announcement>) -> Self {
        Self {
            levels: None,
            upower: None,
            serial: 0,
            pending: Vec::new(),
            requests: 0,
            generation: 0,
            lit_before_dark: None,
            idle_from: None,
            idle: None,
            swayidle_stopping: false,
            lid_closed: false,
            asleep: false,
            holding: false,
            hold_source: SOURCE_LID,
            held: None,
            announcements,
        }
    }

    /// The `Brightness` property: -1 without a backlight.
    fn brightness(&self) -> i32 {
        self.levels.map_or(-1, |l| percentage(l.level, l.max))
    }

    /// The `Steps` property: 0 without a backlight.
    fn steps(&self) -> i32 {
        self.levels.map_or(0, |l| steps(l.max))
    }

    /// Whether the lid or sleep is to hold the keyboard off.
    fn held_off(&self) -> bool {
        self.lid_closed || self.asleep
    }

    /// Whether `hold` is to hold the keyboard off.
    fn holds(&self, hold: Hold) -> bool {
        match hold {
            Hold::Lid => self.lid_closed,
            Hold::Sleep => self.asleep,
        }
    }

    /// The lid closed or opened, or the machine is about to sleep or woke
    /// up. Returns whether that changes whether the keyboard is to be held
    /// off.
    fn set_hold(&mut self, hold: Hold, on: bool) -> bool {
        let was = self.held_off();
        match hold {
            Hold::Lid => self.lid_closed = on,
            Hold::Sleep => self.asleep = on,
        }
        let changed = was != self.held_off();
        if changed {
            self.hold_source = hold.source();
        }
        changed
    }

    /// The level the idle period gives a backlight picked up at `level` of
    /// `max`: off once the screen is off, no brighter than the idle
    /// brightness while dimmed. An idle period that started without a
    /// backlight restores `level` at the next input.
    fn idle_level(&mut self, level: i32, max: i32) -> i32 {
        if self.idle.is_some() {
            self.idle_from.get_or_insert(level);
        }
        match self.idle {
            Some(IdlePhase::Off) => 0,
            Some(IdlePhase::Dimmed(percent)) => self::level(percent.clamp(0, 100), max).min(level),
            None => level,
        }
    }

    /// Ask UPower for `level`, to be announced with `source`. Returns the
    /// request's id.
    fn asking(&mut self, level: i32, source: &'static str) -> u64 {
        self.requests += 1;
        self.pending.push(Pending {
            id: self.requests,
            level,
            source,
            signalled: false,
            superseded: false,
            overtaken_at: None,
        });
        self.requests
    }

    /// The level a new change starts from: the one this daemon last asked
    /// for while that is still on its way and nothing from elsewhere came
    /// since, else the current one.
    fn target(&self, levels: Levels) -> Levels {
        match self
            .pending
            .iter()
            .rev()
            .find(|p| !p.signalled && !p.superseded && p.overtaken_at.is_none())
        {
            Some(pending) => Levels {
                level: pending.level,
                ..levels
            },
            None => levels,
        }
    }

    /// The request `id` failed: UPower did not take it.
    fn failed(&mut self, id: u64) {
        self.pending.retain(|p| p.id != id);
    }

    fn announce(&self, announcement: Announcement) {
        let _ = self.announcements.try_send(announcement);
    }

    /// Take up a backlight at `levels`, read from UPower's message `serial`,
    /// served by `upower`. `held` is the level the lid or sleep holds back,
    /// when the backlight was switched off for them at once.
    fn picked_up(
        &mut self,
        levels: Levels,
        serial: u32,
        upower: Option<KbdBacklightProxy<'static>>,
        held: Option<i32>,
    ) {
        let steps_before = self.steps();
        self.levels = Some(levels);
        self.serial = serial;
        self.upower = upower;
        self.pending.clear();
        self.generation += 1;
        self.lit_before_dark = None;
        self.holding = held.is_some();
        self.held = held;
        if self.steps() != steps_before {
            self.announce(Announcement {
                brightness: None,
                steps: Some(self.steps()),
                source: None,
            });
        }
        self.announce(Announcement {
            brightness: Some(self.brightness()),
            steps: None,
            source: Some(SOURCE_INITIAL.to_owned()),
        });
    }

    /// The backlight went away, or UPower with it. The idle period and
    /// sleep go on regardless; the lid is the next UPower's to tell, and
    /// the next backlight is switched off at pick-up if it is to be held
    /// off.
    fn lost(&mut self) {
        self.lid_closed = false;
        self.unreadable();
    }

    /// UPower is still there, but its `GetBrightness` failed: there is no
    /// backlight until it signals a change and can be read again, when it
    /// is taken up anew (see [`follow_upower`]). UPower still tells of the
    /// lid, and the next backlight is switched off at pick-up if it is to
    /// be held off.
    fn unreadable(&mut self) {
        let had_one = self.levels.take().is_some();
        self.upower = None;
        self.pending.clear();
        self.generation += 1;
        self.lit_before_dark = None;
        self.holding = false;
        self.held = None;
        if had_one {
            self.announce(Announcement {
                brightness: Some(-1),
                steps: Some(0),
                source: None,
            });
        }
    }

    /// Take `level` from UPower's message `serial` as the current one,
    /// unless a later message was taken already, and announce it with
    /// `source` if that changes the percentage. `remember` tells whether
    /// going dark this way is one `Toggle` brings back from.
    fn take(&mut self, level: i32, source: &str, serial: u32, remember: bool) {
        let Some(levels) = self.levels.as_mut() else {
            return;
        };
        if serial <= self.serial {
            return;
        }
        self.serial = serial;
        if remember && levels.level > 0 && level == 0 {
            self.lit_before_dark = Some(levels.level);
        }
        let before = percentage(levels.level, levels.max);
        levels.level = level;
        let after = percentage(level, levels.max);
        if before != after {
            self.announce(Announcement {
                brightness: Some(after),
                steps: None,
                source: Some(source.to_owned()),
            });
        }
    }

    /// UPower signalled, in its message `serial`, a change to `level` from
    /// `source`.
    fn changed(&mut self, level: i32, source: &str, serial: u32) {
        // Signalled after the read that followed the request's reply: the
        // request is over.
        self.pending
            .retain(|p| !matches!(p.overtaken_at, Some(read) if serial > read));
        // UPower takes this daemon's requests in the order they were sent:
        // the first one still on its way to this level is the one this
        // signal tells of, and the ones before it have been signalled
        // already, or never will be. Which source UPower gives does not
        // matter.
        let mine = match self
            .pending
            .iter()
            .position(|p| !p.signalled && p.level == level)
        {
            Some(at) => {
                for pending in &mut self.pending[..=at] {
                    pending.signalled = true;
                }
                Some(self.pending[at].source)
            }
            // A request whose change was signalled already still owns the
            // changes back to its level until its reply: the latest such.
            None => self
                .pending
                .iter()
                .rev()
                .find(|p| p.level == level)
                .map(|p| p.source),
        };
        match mine {
            Some(mine) => self.take(level, mine, serial, remembers(mine)),
            None => {
                // Another client's or the hardware's: the next change starts
                // from it, not from where this daemon's requests were going,
                // unless a later read overtook it already.
                if self.levels.is_some() && serial > self.serial {
                    for pending in &mut self.pending {
                        pending.superseded = true;
                    }
                }
                self.take(level, source, serial, true);
            }
        }
    }

    /// This daemon asked for `asked` in request `id`, to be announced with
    /// `source`, and then read back `level` in UPower's message `serial`.
    /// The reply to the request itself proves nothing: a change from
    /// elsewhere may have overtaken it. A level other than the one asked
    /// for is left to UPower's signals, which come before the read and tell
    /// who changed it; so is the level while other requests of this daemon
    /// are on their way, as their signals tell their sources. Either way the
    /// request owns no change signalled after this read.
    fn read_back(&mut self, id: u64, asked: i32, source: &'static str, level: i32, serial: u32) {
        let alone = self
            .pending
            .iter()
            .all(|p| p.id == id || p.signalled || p.overtaken_at.is_some());
        if level == asked && alone {
            self.pending.retain(|p| p.id != id);
            self.take(level, source, serial, remembers(source));
        } else if let Some(pending) = self.pending.iter_mut().find(|p| p.id == id) {
            pending.overtaken_at = Some(serial);
        }
    }
}

/// Whether going dark through this daemon's change with `source` is one
/// `Toggle` brings back from: a `Toggle` or a `Brightness` write, but not
/// the steps, the idle handling, the lid or sleep.
fn remembers(source: &str) -> bool {
    source == "Toggle" || source == SOURCE_PROPERTY
}

/// The serial number of a message.
fn serial(message: &Message) -> u32 {
    message
        .primary_header()
        .serial_num()
        .copied()
        .unwrap_or_default()
}

/// The error for a request while there is no keyboard backlight.
fn no_backlight() -> fdo::Error {
    fdo::Error::Failed("No keyboard backlight".to_owned())
}

/// The percentage a `Brightness` write asks for.
fn requested_brightness(value: &Value<'_>) -> fdo::Result<i32> {
    match value {
        Value::I32(value) if (0..=100).contains(value) => Ok(*value),
        Value::I32(value) => Err(fdo::Error::InvalidArgs(format!(
            "Brightness {value} is not between 0 and 100"
        ))),
        _ => Err(fdo::Error::InvalidArgs(
            "Brightness is an int32 percentage".to_owned(),
        )),
    }
}

/// What the idle handling asks of the keyboard.
#[derive(Debug, Clone, Copy, PartialEq)]
enum IdleAction {
    /// The screen dims: dim the keyboard to this percentage, unless it is
    /// dimmer already.
    Dim(i32),
    /// The idle brightness setting changed to this percentage: while
    /// dimmed, dim to it, unless the keyboard is dimmer already.
    Redim(i32),
    /// The screen turns off: turn the keyboard off.
    Off,
    /// The user is back: restore the level from the start of the idle
    /// period.
    Restore,
}

impl IdleAction {
    /// Follow the action in `state`, for a backlight at `levels`. Returns
    /// the level to go to. While the lid or sleep holds the keyboard off,
    /// the idle period works on the level it comes back to instead, and
    /// the keyboard stays where it is, except that the screen turning off
    /// switches off a keyboard a request relit during the hold.
    fn apply(self, state: &mut State, levels: Levels) -> i32 {
        let held_off = state.holding;
        let current = if held_off {
            *state.held.get_or_insert(levels.level)
        } else {
            levels.level
        };
        let dim = |percent: i32| level(percent.clamp(0, 100), levels.max).min(current);
        let next = match self {
            IdleAction::Dim(percent) => {
                state.idle_from.get_or_insert(current);
                state.idle = Some(IdlePhase::Dimmed(percent));
                dim(percent)
            }
            IdleAction::Redim(percent) => match state.idle {
                Some(IdlePhase::Dimmed(_)) => {
                    state.idle = Some(IdlePhase::Dimmed(percent));
                    dim(percent)
                }
                _ => current,
            },
            IdleAction::Off => {
                state.idle_from.get_or_insert(current);
                state.idle = Some(IdlePhase::Off);
                0
            }
            IdleAction::Restore => {
                state.idle = None;
                state.idle_from.take().unwrap_or(current)
            }
        };
        if !held_off {
            next
        } else {
            state.held = Some(next);
            if self == IdleAction::Off {
                0
            } else {
                levels.level
            }
        }
    }

    /// Follow the action without a backlight: only where the idle period is.
    fn note(self, state: &mut State) {
        match self {
            IdleAction::Dim(percent) => state.idle = Some(IdlePhase::Dimmed(percent)),
            IdleAction::Redim(percent) => {
                if let Some(IdlePhase::Dimmed(_)) = state.idle {
                    state.idle = Some(IdlePhase::Dimmed(percent));
                }
            }
            IdleAction::Off => state.idle = Some(IdlePhase::Off),
            IdleAction::Restore => {
                state.idle = None;
                state.idle_from = None;
            }
        }
    }
}

/// Send `SetBrightness(level)` to `upower`, and return the reply to come.
/// The request is on its way when this returns; the reply can take long,
/// and whoever waits for it holds up nothing else.
async fn send_level(
    upower: &KbdBacklightProxy<'static>,
    level: i32,
) -> zbus::Result<BoxFuture<'static, zbus::Result<()>>> {
    let connection = upower.connection().clone();
    let request = Message::method(
        connection.unique_name(),
        Some(upower.destination()),
        upower.path(),
        Some(upower.interface()),
        "SetBrightness",
        &(level,),
    )?;
    // Listen before sending, so that the reply is not missed.
    let mut messages = MessageStream::from(&connection);
    let serial = connection.send_message(request).await?;
    Ok(async move {
        while let Some(message) = messages.next().await {
            let message = message?;
            if message.reply_serial() != Some(serial) {
                continue;
            }
            match message.message_type() {
                MessageType::MethodReturn => return Ok(()),
                MessageType::Error => return Err(zbus::Error::from(message)),
                _ => {}
            }
        }
        Err(zbus::Error::Failure("The system bus went away".to_owned()))
    }
    .boxed())
}

/// A change this daemon sent UPower, whose reply is still to come.
struct Request {
    id: u64,
    generation: u64,
    level: i32,
    source: &'static str,
    upower: KbdBacklightProxy<'static>,
    reply: BoxFuture<'static, zbus::Result<()>>,
}

/// What became of a change: nothing to do, at this percentage, or sent.
enum Sent {
    Already(i32),
    Request(Request),
}

/// The reply to the switch for the lid or sleep last sent, for whoever
/// needs the keyboard switched before going on.
type HoldSwitch = Shared<BoxFuture<'static, ()>>;

/// A swayidle that only watches for the user coming back (see
/// [`Backlight::watch_for_input`]).
struct InputWatch {
    child: Child,
    /// Tells this watch's `Watching` call from an earlier watch's.
    token: u64,
    /// Whether its timeout has fired, so that the next input makes it call
    /// `Returned`.
    armed: bool,
}

/// Numbers the input watches.
static WATCH_TOKENS: AtomicU64 = AtomicU64::new(0);

/// The keyboard backlight's state, shared by the D-Bus objects, the UPower,
/// lid and sleep followers and swayidle's restarts.
#[derive(Clone)]
struct Backlight {
    state: Arc<Mutex<State>>,
    /// Sends this daemon's changes one at a time, in the order they are
    /// chosen, each starting from the level the one before asks for. It is
    /// never held while waiting for UPower to reply.
    changes: Arc<AsyncMutex<()>>,
    /// The last switch for the lid or sleep (see [`Backlight::follow_holds`]).
    hold_switch: Arc<Mutex<Option<HoldSwitch>>>,
    /// The input watch of the current idle period (see
    /// [`Backlight::watch_for_input`]). Its lock is taken after the
    /// state's, never before.
    input_watch: Arc<Mutex<Option<InputWatch>>>,
}

impl Backlight {
    fn new(announcements: async_channel::Sender<Announcement>) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::new(announcements))),
            changes: Arc::new(AsyncMutex::new(())),
            hold_switch: Arc::new(Mutex::new(None)),
            input_watch: Arc::new(Mutex::new(None)),
        }
    }

    /// A `Brightness` write of `percent`.
    async fn write(&self, percent: i32) -> fdo::Result<()> {
        self.change(SOURCE_PROPERTY, |_, levels| level(percent, levels.max))
            .await
            .map(|_| ())
    }

    /// Ask UPower for the level `choose` picks from the current levels, to
    /// be announced with `source`. Returns the new percentage.
    async fn change(
        &self,
        source: &'static str,
        choose: impl FnOnce(&mut State, Levels) -> i32 + Send,
    ) -> fdo::Result<i32> {
        let sent = {
            let _in_order = self.changes.lock().await;
            self.send(source, false, choose).await?
        };
        match sent {
            Sent::Already(percent) => Ok(percent),
            Sent::Request(request) => self.clone().finish(request).await,
        }
    }

    /// Pick the level for [`Backlight::change`] and send it, for a caller
    /// that holds `changes`. The levels `choose` gets are the ones the
    /// changes sent before leave. With `settle`, the level is sent also
    /// when one of those changes asks for it already, unless UPower is
    /// there already: the reply to this one then tells when it is.
    async fn send(
        &self,
        source: &'static str,
        settle: bool,
        choose: impl FnOnce(&mut State, Levels) -> i32 + Send,
    ) -> fdo::Result<Sent> {
        let (upower, level, id, generation) = {
            let mut state = self.state.lock().unwrap();
            let (Some(now), Some(upower)) = (state.levels, state.upower.clone()) else {
                return Err(no_backlight());
            };
            let levels = state.target(now);
            let level = choose(&mut state, levels).clamp(0, levels.max);
            if level == levels.level && !(settle && level != now.level) {
                return Ok(Sent::Already(percentage(level, levels.max)));
            }
            let id = state.asking(level, source);
            (upower, level, id, state.generation)
        };
        match send_level(&upower, level).await {
            Ok(reply) => Ok(Sent::Request(Request {
                id,
                generation,
                level,
                source,
                upower,
                reply,
            })),
            Err(e) => {
                self.state.lock().unwrap().failed(id);
                Err(fdo::Error::Failed(format!(
                    "Cannot set the keyboard backlight: {e}"
                )))
            }
        }
    }

    /// Wait for UPower's reply to `request`, and read the level back.
    /// Returns the new percentage.
    async fn finish(self, request: Request) -> fdo::Result<i32> {
        let Request {
            id,
            generation,
            level,
            source,
            upower,
            reply,
        } = request;
        let current = |state: &State| state.generation == generation;
        if let Err(e) = reply.await {
            let mut state = self.state.lock().unwrap();
            if current(&state) {
                state.failed(id);
            }
            return Err(fdo::Error::Failed(format!(
                "Cannot set the keyboard backlight: {e}"
            )));
        }
        let read = upower.call_method("GetBrightness", &()).await;
        let mut state = self.state.lock().unwrap();
        if !current(&state) {
            // UPower went away or restarted meanwhile.
            return match state.levels {
                Some(_) => Ok(state.brightness()),
                None => Err(no_backlight()),
            };
        }
        let read = read.and_then(|reply| Ok((reply.body::<i32>()?, serial(&reply))));
        match read {
            Ok((now, serial)) => {
                state.read_back(id, level, source, now, serial);
                Ok(state.brightness())
            }
            Err(e) => {
                state.unreadable();
                Err(fdo::Error::Failed(format!(
                    "Cannot read the keyboard backlight: {e}"
                )))
            }
        }
    }

    /// Like [`Backlight::change`], but returns once the change is on its
    /// way: the reply and the read-back are followed on the main context
    /// meanwhile, and UPower's signals announce the change.
    async fn dispatch(
        &self,
        source: &'static str,
        choose: impl FnOnce(&mut State, Levels) -> i32 + Send,
    ) -> fdo::Result<()> {
        let sent = {
            let _in_order = self.changes.lock().await;
            self.send(source, false, choose).await?
        };
        if let Sent::Request(request) = sent {
            let backlight = self.clone();
            glib::MainContext::default().spawn(async move {
                let _ = backlight.finish(request).await;
            });
        }
        Ok(())
    }

    /// Follow the idle period. Without a backlight there is nothing to set.
    /// swayidle waits for its commands, so this returns once the change is
    /// on its way, not when UPower replies: a reply that takes long must
    /// not keep swayidle from telling that the user is back.
    async fn idle(&self, action: IdleAction) -> fdo::Result<()> {
        if action == IdleAction::Restore && self.state.lock().unwrap().swayidle_stopping {
            return Ok(());
        }
        self.follow_idle(action).await
    }

    /// The input watch (see [`Backlight::watch_for_input`]) saw the user
    /// come back. Unlike swayidle's own resume commands, this is never one
    /// of a swayidle being stopped: the watch keeps running through a
    /// restart, and the input it sees then is the user's.
    async fn returned(&self) -> fdo::Result<()> {
        self.follow_idle(IdleAction::Restore).await
    }

    /// Follow the idle period, for [`Backlight::idle`] and
    /// [`Backlight::returned`].
    async fn follow_idle(&self, action: IdleAction) -> fdo::Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            if state.levels.is_none() {
                action.note(&mut state);
                drop(state);
                if action == IdleAction::Restore {
                    self.stop_watching_for_input();
                }
                return Ok(());
            }
        }
        let result = self
            .dispatch(SOURCE_IDLE, |state, levels| action.apply(state, levels))
            .await;
        match action {
            IdleAction::Restore => self.stop_watching_for_input(),
            IdleAction::Dim(_) | IdleAction::Off => self.watch_if_idle(),
            IdleAction::Redim(_) => {}
        }
        result
    }

    /// The lid closed or opened, or the machine is about to sleep or woke
    /// up: note it, and switch the keyboard (see
    /// [`Backlight::follow_holds`]). Returns once the keyboard is as the
    /// lid and sleep want it, also when an earlier switch was still due.
    async fn hold(&self, hold: Hold, on: bool) {
        if let Some(switch) = self.switch_hold(hold, on).await {
            switch.await;
        }
    }

    /// Like [`Backlight::hold`], but returns once the switch is on its way,
    /// with the switch to wait for to know the keyboard is as the lid and
    /// sleep want it.
    async fn switch_hold(&self, hold: Hold, on: bool) -> Option<HoldSwitch> {
        let began = {
            let mut state = self.state.lock().unwrap();
            let was = state.holds(hold);
            state.set_hold(hold, on);
            on && !was
        };
        // UPower tells the lid with every change of its other properties:
        // only a lid that was open closes.
        self.follow_holds(began.then_some(hold)).await
    }

    /// Hold the keyboard off while the lid is closed or the machine sleeps,
    /// and give back the level it would have had otherwise once neither
    /// does. Switches go out in turn with the other changes, so this
    /// switches to whatever holds when its turn comes. `closed` is the
    /// hold that just began, if one did: when the other one holds the
    /// keyboard off already, a request may have lit it meanwhile, and it
    /// goes off again for this one, still to come back to the level from
    /// before the other began. Returns the switch that brings the keyboard
    /// there: the one sent, or without a switch to make, the one before. It
    /// is followed on the main context whether or not anyone waits for it.
    async fn follow_holds(&self, closed: Option<Hold>) -> Option<HoldSwitch> {
        let _in_order = self.changes.lock().await;
        let (held_off, holding, source, closed) = {
            let state = self.state.lock().unwrap();
            (
                state.held_off(),
                state.holding,
                state.hold_source,
                closed.filter(|&hold| state.holds(hold)),
            )
        };
        let sent = match (held_off, holding, closed) {
            (true, false, _) => {
                self.send(source, false, |state, levels| {
                    state.holding = true;
                    state.held = Some(levels.level);
                    0
                })
                .await
            }
            (false, true, _) => {
                self.send(source, false, |state, levels| {
                    state.holding = false;
                    state.held.take().unwrap_or(levels.level)
                })
                .await
            }
            (true, true, Some(hold)) => {
                // The switch before switched the keyboard off. While its
                // reply is still to come and nothing sent since asks for
                // more than 0, that reply tells when the keyboard is off.
                // Once it came, a 0 still on its way is a request's, whose
                // reply no switch waits for: this one sends its own.
                let before = self.hold_switch.lock().unwrap().clone();
                let settle = !matches!(&before, Some(s) if s.peek().is_none());
                match self.send(hold.source(), settle, |_, _| 0).await {
                    Ok(Sent::Already(_)) => return before,
                    sent => sent,
                }
            }
            _ => return self.hold_switch.lock().unwrap().clone(),
        };
        // Without a backlight this fails, and there is nothing to hold.
        let switch = match sent {
            Ok(Sent::Request(request)) => {
                Some(self.clone().finish(request).map(|_| ()).boxed().shared())
            }
            Ok(Sent::Already(_)) | Err(_) => None,
        };
        if let Some(switch) = &switch {
            *self.hold_switch.lock().unwrap() = Some(switch.clone());
            glib::MainContext::default().spawn(switch.clone());
        }
        switch
    }

    /// While the keyboard is dimmed or off for an idle period, watch for
    /// the user coming back (see [`Backlight::watch_for_input`]): from the
    /// start of the period, or from when the backlight came during it.
    fn watch_if_idle(&self) {
        let state = self.state.lock().unwrap();
        if state.idle.is_some() && state.levels.is_some() {
            self.watch_for_input();
        }
    }

    /// Watch for the user coming back from the idle period with a second
    /// swayidle, unless one already does. swayidle is restarted when its
    /// settings change, and a new one has not seen the idle period start,
    /// so it does not tell when the user comes back; the watch keeps
    /// running through the restart and does.
    ///
    /// A swayidle only tells of input after its timeout has fired, so the
    /// watch's fires after a second and calls `Watching`: from then on the
    /// next input makes it call `Returned`. Input before that only starts
    /// its second again. The watch starts with the idle period, or when
    /// the backlight comes during it, while the idle period's swayidle
    /// still tells of that input, and a restart waits until the watch is
    /// armed (see [`swayidle_stopping`]).
    fn watch_for_input(&self) {
        let mut watch = self.input_watch.lock().unwrap();
        if let Some(current) = watch.as_mut() {
            if matches!(current.child.try_wait(), Ok(None)) {
                return;
            }
        }
        let token = WATCH_TOKENS.fetch_add(1, Ordering::Relaxed) + 1;
        let armed = idle_command(&format!("Watching t {token}"));
        let mut command = Command::new("swayidle");
        command
            .args(["timeout", "1", &armed, "resume", &idle_command("Returned")])
            .stdin(Stdio::null());
        // It keeps none of this daemon's fds, such as the sleep delay lock
        // (the idle period's swayidle, which systemd starts, has none of
        // them to begin with).
        // SAFETY: the closure only makes system calls, as is allowed
        // between fork and exec.
        unsafe {
            command.pre_exec(|| {
                close_inherited_fds_on_exec();
                Ok(())
            });
        }
        *watch = command
            .spawn()
            .map_err(|e| {
                g_log!(
                    glib::LogLevel::Warning,
                    "Cannot watch for input to restore the keyboard backlight: {e}"
                )
            })
            .ok()
            .map(|child| InputWatch {
                child,
                token,
                armed: false,
            });
    }

    /// The input watch numbered `token` is armed.
    fn watching(&self, token: u64) {
        if let Some(watch) = self.input_watch.lock().unwrap().as_mut() {
            if watch.token == token {
                watch.armed = true;
            }
        }
    }

    /// Whether input from now on is told by the input watch, or there is no
    /// watch to wait for: none started, or it is gone.
    fn input_watched(&self) -> bool {
        match self.input_watch.lock().unwrap().as_mut() {
            Some(watch) => watch.armed || !matches!(watch.child.try_wait(), Ok(None)),
            None => true,
        }
    }

    fn stop_watching_for_input(&self) {
        if let Some(mut watch) = self.input_watch.lock().unwrap().take() {
            let _ = watch.child.kill();
            let _ = watch.child.wait();
        }
    }

    /// Take up the keyboard backlight UPower serves as `owner`. Returns
    /// what came of it (see [`PickUp`]), or None if UPower went away
    /// meanwhile. It waits for nothing of the backlight it may replace: a
    /// reply from that one can be outstanding for long.
    async fn pick_up(
        &self,
        system: &Connection,
        owner: &OwnedUniqueName,
    ) -> zbus::Result<Option<PickUp>> {
        let upower = KbdBacklightProxy::builder(system)
            .destination(owner.clone().into_inner())?
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        // Subscribe before reading, so that a change in between is not lost.
        let mut changes = upower.receive_brightness_changed_with_source().await?;
        let Ok(max) = upower.get_max_brightness().await else {
            return Ok(Some(PickUp::Unreadable(changes)));
        };
        let Ok(reply) = upower.call_method("GetBrightness", &()).await else {
            return Ok(Some(PickUp::Unreadable(changes)));
        };
        let (Ok(mut level), mut serial) = (reply.body::<i32>(), serial(&reply)) else {
            return Ok(Some(PickUp::Unreadable(changes)));
        };
        if max <= 0 {
            return Ok(Some(PickUp::Unreadable(changes)));
        }
        // A level outside the range is not one: start at full brightness.
        let valid = if (0..=max).contains(&level) {
            level
        } else {
            max
        };
        // With the lid closed, or asleep, the keyboard starts off, as if
        // the lid had closed or the machine had gone to sleep right now,
        // holding back the level the idle period would give it. During an
        // idle period it starts at the level the period gives it. The
        // backlight is taken up once it is at the level that is due when
        // it is taken up; the idle period, the lid or sleep may change that
        // while the level is set.
        //
        // UPower signals a change before it replies, and the reply can take
        // long: the backlight is taken up at the signal, and the reply is
        // followed meanwhile. Without a signal, the reply and a read after
        // it tell the level.
        let mut replies = Vec::new();
        let mut attempts = 0;
        loop {
            attempts += 1;
            let start = {
                let mut state = self.state.lock().unwrap();
                let held_off = state.held_off();
                let comes_back = state.idle_level(valid, max);
                let start = if held_off { 0 } else { comes_back };
                if start == level || attempts > 3 {
                    state.picked_up(
                        Levels { level, max },
                        serial,
                        Some(upower),
                        held_off.then_some(comes_back),
                    );
                    drop(state);
                    // During an idle period the keyboard is dimmed or off
                    // from now on, and comes back when the user does.
                    self.watch_if_idle();
                    for reply in replies {
                        glib::MainContext::default().spawn(async move {
                            let _ = reply.await;
                        });
                    }
                    return Ok(Some(PickUp::Taken(changes)));
                }
                start
            };
            let mut reply = send_level(&upower, start).await?;
            let read_at = serial;
            let signalled = async {
                while let Some(change) = changes.next().await {
                    let changed = self::serial(&change);
                    if changed > read_at && change.args().is_ok_and(|a| *a.value() == start) {
                        return Some(changed);
                    }
                }
                None
            };
            let replied = match future::select(std::pin::pin!(signalled), &mut reply).await {
                Either::Left((Some(changed), _)) => {
                    (level, serial) = (start, changed);
                    None
                }
                // UPower went away.
                Either::Left((None, _)) => return Ok(None),
                Either::Right((replied, _)) => Some(replied),
            };
            match replied {
                None => replies.push(reply),
                Some(replied) => {
                    replied?;
                    let read = upower.call_method("GetBrightness", &()).await;
                    let Ok((now, read_at)) =
                        read.and_then(|reply| Ok((reply.body::<i32>()?, self::serial(&reply))))
                    else {
                        return Ok(Some(PickUp::Unreadable(changes)));
                    };
                    (level, serial) = (now.clamp(0, max), read_at);
                }
            }
        }
    }

    fn lost(&self) {
        self.state.lock().unwrap().lost();
    }
}

/// What came of looking for UPower's backlight (see
/// [`Backlight::pick_up`]), with the stream of its changes.
enum PickUp {
    /// The backlight is taken up.
    Taken(BrightnessChangedWithSourceStream<'static>),
    /// There is none to take up now: no `KbdBacklight` object, a level or
    /// range that cannot be read, or a range of nothing. A change it
    /// signals tells when to look again.
    Unreadable(BrightnessChangedWithSourceStream<'static>),
}

/// The backlight once [`run`] serves it, for swayidle's restarts.
static BACKLIGHT: OnceLock<Backlight> = OnceLock::new();

/// swayidle is to be stopped for a restart. Stopping it makes it run its
/// resume commands, which bring the screen back, but the user is not back,
/// so the keyboard stays as the idle period left it. Returns once swayidle
/// can be stopped: during an idle period it is what tells when the user
/// comes back until the input watch is armed (see
/// [`Backlight::watch_for_input`]), so this waits for that, and for the
/// commands swayidle (process `swayidle`) runs to finish, for at most
/// [`WATCH_ARMING`]. From then on its restore is not the user's.
pub async fn swayidle_stopping(swayidle: u32) {
    let Some(backlight) = BACKLIGHT.get() else {
        return;
    };
    // The watch normally runs already, from the start of the idle period
    // or from when the backlight came during it; one that is gone is
    // started again.
    backlight.watch_if_idle();
    let deadline = Instant::now() + WATCH_ARMING;
    loop {
        let watched = {
            let mut state = backlight.state.lock().unwrap();
            if state.idle.is_none() {
                state.swayidle_stopping = true;
                return;
            }
            backlight.input_watched()
        };
        // The watch tells of input after it is armed. Input before that
        // made swayidle run its resume commands, which can still be on
        // their way: their restore is the user's.
        if (watched && !runs_a_command(swayidle)) || Instant::now() >= deadline {
            backlight.state.lock().unwrap().swayidle_stopping = true;
            return;
        }
        glib::timeout_future(Duration::from_millis(20)).await;
    }
}

/// Whether process `pid` has a child that has not exited: swayidle, which
/// runs with `-w`, waits for each of its commands in a child.
fn runs_a_command(pid: u32) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    let parent = pid.to_string();
    processes.flatten().any(|process| {
        let Ok(stat) = std::fs::read_to_string(process.path().join("stat")) else {
            return false;
        };
        // After the command name, in parentheses: the state and the parent.
        let mut fields = stat
            .rsplit_once(')')
            .map_or("", |(_, rest)| rest)
            .split_whitespace();
        let (state, ppid) = (fields.next(), fields.next());
        ppid == Some(parent.as_str()) && state != Some("Z") && state != Some("X")
    })
}

/// swayidle (re)started. During an idle period the new one did not see the
/// period start, so it does not tell when the user comes back: the input
/// watch does. With a backlight it is running already (see
/// [`swayidle_stopping`]); without one, it starts now too, so that it tells
/// of the user coming back if a backlight comes during the period.
pub fn swayidle_started() {
    if let Some(backlight) = BACKLIGHT.get() {
        let mut state = backlight.state.lock().unwrap();
        state.swayidle_stopping = false;
        if state.idle.is_some() {
            backlight.watch_for_input();
        }
    }
}

/// Let the input watch's swayidle (see [`Backlight::watch_for_input`]) keep
/// only its standard streams.
///
/// It is started at any time, while other threads receive file descriptors
/// that are not close-on-exec, such as the logind inhibitor locks zbus
/// hands over. A copy of the sleep delay lock there would make every
/// suspend wait out logind's `InhibitDelayMaxSec`. Runs in the child,
/// between fork and exec, so it only makes system calls.
fn close_inherited_fds_on_exec() {
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
    // SAFETY: close_range(2) and fcntl(2) only change fd flags.
    unsafe {
        if libc::syscall(
            libc::SYS_close_range,
            3,
            libc::c_uint::MAX,
            CLOSE_RANGE_CLOEXEC,
        ) != 0
        {
            // Kernels before 5.11
            for fd in 3..1024 {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
        }
    }
}

/// `org.gnome.SettingsDaemon.Power.Keyboard`, as gnome-settings-daemon's
/// power plugin provides it: the methods, the properties' values and the
/// signal. [`Keyboard`] serves it, with its own handling of writes.
struct KeyboardService {
    backlight: Backlight,
}

#[dbus_interface(name = "org.gnome.SettingsDaemon.Power.Keyboard")]
impl KeyboardService {
    /// The level as a percentage of the maximum, -1 without a backlight.
    #[dbus_interface(property)]
    fn brightness(&self) -> i32 {
        self.backlight.state.lock().unwrap().brightness()
    }

    /// Never called: [`Keyboard`] takes the writes (it is here for the
    /// introspection data).
    #[dbus_interface(property)]
    async fn set_brightness(&mut self, value: i32) -> fdo::Result<()> {
        self.backlight
            .write(requested_brightness(&Value::from(value))?)
            .await
    }

    /// How many levels the steps reach, 0 without a backlight.
    #[dbus_interface(property)]
    fn steps(&self) -> i32 {
        self.backlight.state.lock().unwrap().steps()
    }

    async fn step_up(&self) -> fdo::Result<i32> {
        self.backlight
            .change("StepUp", |_, l| l.level.saturating_add(step(l.max)))
            .await
    }

    async fn step_down(&self) -> fdo::Result<i32> {
        self.backlight
            .change("StepDown", |_, l| l.level - step(l.max))
            .await
    }

    /// Turn a lit keyboard off, and an unlit one on again at the level it
    /// last went dark from, or at full brightness.
    async fn toggle(&self) -> fdo::Result<i32> {
        self.backlight
            .change("Toggle", |state, l| {
                if l.level > 0 {
                    0
                } else {
                    state.lit_before_dark.unwrap_or(l.max)
                }
            })
            .await
    }

    #[dbus_interface(signal, name = "BrightnessChanged")]
    async fn announce_brightness(
        ctxt: &SignalContext<'_>,
        brightness: i32,
        source: &str,
    ) -> zbus::Result<()>;
}

/// The keyboard interface on the bus: [`KeyboardService`], except for
/// `Brightness` writes.
///
/// For a property written through `dbus_interface`, zbus sends a
/// `PropertiesChanged` of its own after the setter, also when nothing
/// changed, so a change would be announced twice. And a setter that takes
/// `&mut self` locks the whole interface, after every call and write still
/// in progress, and before every one after it: a refused write, and the
/// reads behind it, would wait for a write that waits for UPower. So every
/// write runs alongside the readers, is announced like every change, and
/// fails with its own D-Bus error (see [`setter_error`]).
struct Keyboard {
    service: KeyboardService,
}

#[zbus::export::async_trait::async_trait]
impl Interface for Keyboard {
    fn name() -> InterfaceName<'static> {
        KeyboardService::name()
    }

    async fn get(&self, property_name: &str) -> Option<fdo::Result<OwnedValue>> {
        self.service.get(property_name).await
    }

    async fn get_all(&self) -> HashMap<String, OwnedValue> {
        self.service.get_all().await
    }

    fn set<'call>(
        &'call self,
        property_name: &'call str,
        value: &'call Value<'_>,
        ctxt: &'call SignalContext<'_>,
    ) -> DispatchResult<'call> {
        if property_name != "Brightness" {
            return self.service.set(property_name, value, ctxt);
        }
        let backlight = self.service.backlight.clone();
        let percent = requested_brightness(value);
        DispatchResult::Async(Box::pin(async move {
            match percent {
                Ok(percent) => backlight.write(percent).await,
                Err(e) => Err(e),
            }
            .map_err(setter_error)
        }))
    }

    async fn set_mut(
        &mut self,
        property_name: &str,
        value: &Value<'_>,
        ctxt: &SignalContext<'_>,
    ) -> Option<fdo::Result<()>> {
        if property_name != "Brightness" {
            return self.service.set_mut(property_name, value, ctxt).await;
        }
        Some(match requested_brightness(value) {
            Ok(percent) => self.service.backlight.write(percent).await,
            Err(e) => Err(e),
        })
    }

    fn call<'call>(
        &'call self,
        server: &'call ObjectServer,
        connection: &'call Connection,
        msg: &'call Message,
        name: MemberName<'call>,
    ) -> DispatchResult<'call> {
        self.service.call(server, connection, msg, name)
    }

    fn call_mut<'call>(
        &'call mut self,
        server: &'call ObjectServer,
        connection: &'call Connection,
        msg: &'call Message,
        name: MemberName<'call>,
    ) -> DispatchResult<'call> {
        self.service.call_mut(server, connection, msg, name)
    }

    fn introspect_to_writer(&self, writer: &mut dyn std::fmt::Write, level: usize) {
        self.service.introspect_to_writer(writer, level)
    }
}

/// `error` as the error of a setter that does not take `&mut self`. zbus
/// answers a `Set` with such a setter's error under its own name
/// (`org.freedesktop.zbus.Error`), except for an error that came as a D-Bus
/// error reply, whose name it keeps. So the error goes as one.
fn setter_error(error: fdo::Error) -> zbus::Error {
    let reply = Message::method(None::<&str>, None::<&str>, PATH, None::<&str>, "Set", &())
        .and_then(|call| match error.description() {
            Some(description) => {
                Message::method_error(None::<&str>, &call, error.name(), &description)
            }
            None => Message::method_error(None::<&str>, &call, error.name(), &()),
        });
    match reply {
        Ok(reply) => zbus::Error::from(Arc::new(reply)),
        Err(_) => zbus::Error::from(error),
    }
}

/// What swayidle calls, through [`idle_command`].
struct KeyboardIdle {
    backlight: Backlight,
    /// `idle-brightness`, kept current from the settings. The idle dim
    /// reads it here rather than from swayidle's command, so swayidle's
    /// config doesn't change with it, as the screen's dim through
    /// org.gnome.Shell.Brightness doesn't.
    idle_brightness: Arc<AtomicI32>,
}

#[dbus_interface(name = "org.regolith.powerd.KeyboardIdle")]
impl KeyboardIdle {
    /// Dim to `idle-brightness`.
    async fn dim(&self) -> fdo::Result<()> {
        let percentage = self.idle_brightness.load(Ordering::SeqCst);
        self.backlight.idle(IdleAction::Dim(percentage)).await
    }

    async fn off(&self) -> fdo::Result<()> {
        self.backlight.idle(IdleAction::Off).await
    }

    async fn restore(&self) -> fdo::Result<()> {
        self.backlight.idle(IdleAction::Restore).await
    }

    /// The input watch's restore (see [`Backlight::returned`]).
    async fn returned(&self) -> fdo::Result<()> {
        self.backlight.returned().await
    }

    /// The input watch numbered `token` is armed (see
    /// [`Backlight::watch_for_input`]).
    async fn watching(&self, token: u64) {
        self.backlight.watching(token);
    }
}

/// Shell command for swayidle that calls `call` (a `KeyboardIdle` method
/// and its busctl arguments, say `Watching t 1`). It is a single line, and
/// always succeeds, so it can be joined with other commands by `;` and
/// doesn't change their outcome: without a keyboard backlight, or without
/// the service, the screen goes on as before.
pub fn idle_command(call: &str) -> String {
    format!("busctl --user call {NAME} {IDLE_PATH} {IDLE_INTERFACE} {call} >/dev/null 2>&1 || true")
}

/// Send the announcements on `session`, in order.
async fn announce(session: Connection, announcements: async_channel::Receiver<Announcement>) {
    let Ok(ctxt) = SignalContext::new(&session, PATH) else {
        return;
    };
    while let Ok(announcement) = announcements.recv().await {
        let brightness = announcement.brightness.map(Value::from);
        let steps = announcement.steps.map(Value::from);
        let mut changed = HashMap::new();
        if let Some(brightness) = &brightness {
            changed.insert("Brightness", brightness);
        }
        if let Some(steps) = &steps {
            changed.insert("Steps", steps);
        }
        let result = async {
            fdo::Properties::properties_changed(
                &ctxt,
                InterfaceName::from_static_str_unchecked(INTERFACE),
                &changed,
                &[],
            )
            .await?;
            if let (Some(brightness), Some(source)) =
                (announcement.brightness, &announcement.source)
            {
                KeyboardService::announce_brightness(&ctxt, brightness, source).await?;
            }
            Ok::<_, zbus::Error>(())
        }
        .await;
        if let Err(e) = result {
            g_log!(
                glib::LogLevel::Warning,
                "Cannot announce the keyboard brightness: {e}"
            );
        }
    }
}

/// The lid as UPower's root object reports it.
#[derive(Debug, Default, Clone, Copy)]
struct Lid {
    present: bool,
    closed: bool,
}

impl Lid {
    fn closed(self) -> bool {
        self.present && self.closed
    }

    /// Take in changed root properties.
    fn update(&mut self, changed: &HashMap<&str, Value<'_>>) {
        if let Some(Value::Bool(present)) = changed.get("LidIsPresent") {
            self.present = *present;
        }
        if let Some(Value::Bool(closed)) = changed.get("LidIsClosed") {
            self.closed = *closed;
        }
    }
}

/// Read a boolean property of UPower's root object; false if it can't be.
async fn read_root_flag(root: &fdo::PropertiesProxy<'_>, name: &str) -> bool {
    root.get(InterfaceName::from_static_str_unchecked(UPOWER), name)
        .await
        .ok()
        .and_then(|value| bool::try_from(value).ok())
        .unwrap_or(false)
}

/// Read the lid's state from UPower's root object.
async fn read_lid(root: &fdo::PropertiesProxy<'_>) -> Lid {
    Lid {
        present: read_root_flag(root, "LidIsPresent").await,
        closed: read_root_flag(root, "LidIsClosed").await,
    }
}

/// What happened on the system bus while following a backlight.
enum Event {
    UPowerChanged,
    Gone,
    Level(i32, String, u32),
    /// Whether the lid is closed now.
    Lid(bool),
    Nothing,
}

/// Follow UPower's keyboard backlight on `system`: take it up whenever
/// UPower appears or restarts, track its changes and the lid, and drop it
/// when UPower goes away. A backlight that cannot be read, at pick-up or
/// later, is taken up again at the next change it signals.
async fn follow_upower(system: &Connection, backlight: &Backlight) -> zbus::Result<()> {
    let dbus = fdo::DBusProxy::new(system).await?;
    // Subscribe before looking for UPower, so that it is not missed in
    // between.
    let mut owners = dbus
        .receive_name_owner_changed_with_args(&[(0, UPOWER)])
        .await?;
    loop {
        let followed = match dbus.get_name_owner(BusName::try_from(UPOWER)?).await {
            Ok(owner) => async {
                let root = fdo::PropertiesProxy::builder(system)
                    .destination(owner.clone().into_inner())?
                    .path(UPOWER_PATH)?
                    .cache_properties(CacheProperties::No)
                    .build()
                    .await?;
                let lid_changes = root.receive_properties_changed().await?;
                // The lid as this UPower finds it decides whether the
                // backlight starts off.
                let lid = read_lid(&root).await;
                backlight.state.lock().unwrap().lid_closed = lid.closed();
                Ok::<_, zbus::Error>(match backlight.pick_up(system, &owner).await? {
                    Some(PickUp::Taken(changes)) => Ok((changes, lid, lid_changes)),
                    Some(PickUp::Unreadable(changes)) => Err(Some(changes)),
                    None => Err(None),
                })
            }
            .await
            .unwrap_or_else(|e| {
                g_log!(
                    glib::LogLevel::Warning,
                    "Cannot read the keyboard backlight: {e}"
                );
                Err(None)
            }),
            Err(_) => Err(None),
        };
        let (mut changes, mut lid, mut lid_changes) = match followed {
            Ok(followed) => followed,
            Err(changes) => {
                backlight.lost();
                // Look again when UPower changes hands, or when the
                // backlight that could not be read signals a change.
                let looked_again = match changes {
                    Some(mut changes) => {
                        match future::select(owners.next(), changes.next()).await {
                            Either::Left((owner, _)) => Some(owner.is_some()),
                            Either::Right((Some(_), _)) => Some(true),
                            Either::Right((None, _)) => None,
                        }
                    }
                    None => None,
                };
                let go_on = match looked_again {
                    Some(go_on) => go_on,
                    None => owners.next().await.is_some(),
                };
                if !go_on {
                    return Ok(());
                }
                continue;
            }
        };
        loop {
            let event = match future::select(
                owners.next(),
                future::select(changes.next(), lid_changes.next()),
            )
            .await
            {
                Either::Left((Some(_), _)) => Event::UPowerChanged,
                Either::Left((None, _)) => return Ok(()),
                Either::Right((Either::Left((Some(change), _)), _)) => match change.args() {
                    Ok(args) => Event::Level(*args.value(), args.source().clone(), serial(&change)),
                    Err(_) => Event::Nothing,
                },
                Either::Right((Either::Right((Some(signal), _)), _)) => match signal.args() {
                    Ok(args) if args.interface_name().as_str() == UPOWER => {
                        lid.update(args.changed_properties());
                        Event::Lid(lid.closed())
                    }
                    _ => Event::Nothing,
                },
                Either::Right((Either::Left((None, _)), _))
                | Either::Right((Either::Right((None, _)), _)) => Event::Gone,
            };
            match event {
                Event::UPowerChanged => break,
                Event::Gone => {
                    backlight.lost();
                    if owners.next().await.is_none() {
                        return Ok(());
                    }
                    break;
                }
                Event::Level(level, source, serial) => {
                    let unreadable = {
                        let mut state = backlight.state.lock().unwrap();
                        if state.levels.is_some() {
                            state.changed(level, &source, serial);
                        }
                        state.levels.is_none()
                    };
                    // A read failed since the pick-up (see
                    // [`Backlight::finish`]), and the backlight signals a
                    // change: take it up again.
                    if unreadable {
                        break;
                    }
                }
                // The switch waits for UPower's reply, and UPower's signals
                // must be followed meanwhile.
                Event::Lid(closed) => {
                    let backlight = backlight.clone();
                    glib::spawn_future_local(async move {
                        backlight.hold(Hold::Lid, closed).await;
                    });
                }
                Event::Nothing => {}
            }
        }
    }
}

/// A delay inhibitor for sleep: logind lets the machine sleep only once
/// every such lock is released, or its delay is up. It is close-on-exec:
/// a copy in swayidle or a command it runs would keep the machine awake
/// until the delay is up.
async fn sleep_delay(login: &LogindProxy<'_>) -> Option<OwnedFd> {
    login
        .Inhibit(
            "sleep",
            logind::WHO,
            "Switching the keyboard backlight off before sleep",
            "delay",
        )
        .await
        .map(logind::close_on_exec)
        .map_err(|e| {
            g_log!(
                glib::LogLevel::Warning,
                "Cannot delay sleep for the keyboard backlight: {e}"
            )
        })
        .ok()
}

/// Follow logind's announcements of sleep on `system`. The keyboard goes
/// off before the machine sleeps: a delay inhibitor is held until it is
/// off, and taken again on waking up, or when logind (re)starts.
async fn follow_sleep(system: &Connection, backlight: &Backlight) -> zbus::Result<()> {
    let dbus = fdo::DBusProxy::new(system).await?;
    let mut owners = dbus
        .receive_name_owner_changed_with_args(&[(0, LOGIN1)])
        .await?;
    let sleep = SleepProxy::builder(system)
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let mut sleeps = sleep.receive_prepare_for_sleep().await?;
    let login = LogindProxy::builder(system)
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let mut delay = sleep_delay(&login).await;
    loop {
        match future::select(sleeps.next(), owners.next()).await {
            Either::Left((Some(signal), _)) => {
                let Ok(args) = signal.args() else {
                    continue;
                };
                // Nothing here waits for UPower to reply: the next
                // announcement is followed while a switch is outstanding.
                if *args.start() {
                    let switch = backlight.switch_hold(Hold::Sleep, true).await;
                    // The machine may sleep once the keyboard is off. A
                    // wake-up meanwhile takes a lock of its own.
                    if let Some(lock) = delay.take() {
                        if let Some(switch) = switch {
                            glib::spawn_future_local(async move {
                                switch.await;
                                drop(lock);
                            });
                        }
                    }
                } else {
                    if delay.is_none() {
                        delay = sleep_delay(&login).await;
                    }
                    backlight.switch_hold(Hold::Sleep, false).await;
                }
            }
            Either::Right((Some(owner), _)) => {
                // A lock is logind's; a new logind holds none of the old.
                delay = None;
                if owner.args().is_ok_and(|args| args.new_owner().is_some()) {
                    delay = sleep_delay(&login).await;
                }
            }
            Either::Left((None, _)) | Either::Right((None, _)) => return Ok(()),
        }
    }
}

/// Run `follow` on a system-bus connection for the lifetime of the daemon,
/// connecting again 5 seconds after it fails.
async fn on_system_bus<F>(what: &str, backlight: Backlight, follow: F)
where
    F: for<'a> Fn(
        &'a Connection,
        &'a Backlight,
    )
        -> std::pin::Pin<Box<dyn std::future::Future<Output = zbus::Result<()>> + 'a>>,
{
    loop {
        let result = async {
            let system = Connection::system().await?;
            follow(&system, &backlight).await
        }
        .await;
        if let Err(e) = result {
            g_log!(glib::LogLevel::Warning, "Cannot follow {what}: {e}");
        }
        glib::timeout_future(Duration::from_secs(5)).await;
    }
}

/// Serve the keyboard backlight on the user's session bus for the lifetime
/// of the daemon.
pub async fn run() {
    let (send, announcements) = async_channel::unbounded();
    let backlight = BACKLIGHT.get_or_init(|| Backlight::new(send)).clone();
    // GSettings only signals changes of a key that has been read.
    let power = gio::Settings::new(POWER_SCHEMA);
    let idle_brightness = Arc::new(AtomicI32::new(power.int(IDLE_BRIGHTNESS_KEY)));
    let served = async {
        let session = Connection::session().await?;
        session
            .object_server()
            .at(
                PATH,
                Keyboard {
                    service: KeyboardService {
                        backlight: backlight.clone(),
                    },
                },
            )
            .await?;
        session
            .object_server()
            .at(
                IDLE_PATH,
                KeyboardIdle {
                    backlight: backlight.clone(),
                    idle_brightness: idle_brightness.clone(),
                },
            )
            .await?;
        session.request_name(NAME).await?;
        Ok::<_, zbus::Error>(session)
    }
    .await;
    let session = match served {
        Ok(session) => session,
        Err(e) => {
            g_log!(
                glib::LogLevel::Warning,
                "The keyboard backlight service is unavailable: {e}"
            );
            return;
        }
    };
    glib::spawn_future_local(announce(session, announcements));

    // A new idle brightness applies at once while the screen is dimmed,
    // and to the next dim.
    let redim = backlight.clone();
    power.connect_changed(Some(IDLE_BRIGHTNESS_KEY), move |settings, key| {
        let (backlight, percent) = (redim.clone(), settings.int(key));
        idle_brightness.store(percent, Ordering::SeqCst);
        glib::spawn_future_local(async move {
            let _ = backlight.idle(IdleAction::Redim(percent)).await;
        });
    });

    glib::spawn_future_local(on_system_bus(
        "the sleep announcements",
        backlight.clone(),
        |system, backlight| Box::pin(follow_sleep(system, backlight)),
    ));
    on_system_bus("the keyboard backlight", backlight, |system, backlight| {
        Box::pin(async move {
            let result = follow_upower(system, backlight).await;
            backlight.lost();
            result
        })
    })
    .await;
    drop(power);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The source UPower gives the change a client makes with
    /// `SetBrightness`, this daemon's own as well as anybody else's.
    const UPOWER_CLIENT_SOURCE: &str = "external";

    #[test]
    fn conversions_follow_gnome() {
        // (level, max) -> percentage
        for ((lvl, max), pct) in [
            ((0, 3), 0),
            ((1, 3), 33),
            ((2, 3), 67),
            ((3, 3), 100),
            ((100, 255), 39),
            ((112, 255), 44),
            ((243, 255), 95),
            ((0, 1), 0),
            ((1, 1), 100),
        ] {
            assert_eq!(percentage(lvl, max), pct, "{lvl} of {max}");
        }
        // (percentage, max) -> level
        for ((pct, max), lvl) in [
            ((50, 255), 128),
            ((98, 255), 250),
            ((30, 3), 1),
            ((30, 255), 77),
            ((49, 1), 0),
            ((50, 1), 1),
            ((100, 1000), 1000),
            ((0, 1000), 0),
        ] {
            assert_eq!(level(pct, max), lvl, "{pct}% of {max}");
        }
        // max -> (step, steps)
        for (max, (stp, stps)) in [
            (1, (1, 2)),
            (3, (1, 4)),
            (19, (1, 20)),
            (20, (1, 21)),
            (39, (1, 40)),
            (40, (2, 21)),
            (101, (5, 21)),
            (255, (12, 22)),
        ] {
            assert_eq!((step(max), steps(max)), (stp, stps), "max {max}");
        }
    }

    fn state() -> (State, async_channel::Receiver<Announcement>) {
        let (send, recv) = async_channel::unbounded();
        let mut state = State::new(send);
        state.picked_up(Levels { level: 1, max: 10 }, 10, None, None);
        (state, recv)
    }

    fn announced(recv: &async_channel::Receiver<Announcement>) -> Vec<(i32, Option<String>)> {
        std::iter::from_fn(|| recv.try_recv().ok())
            .filter_map(|a| Some((a.brightness?, a.source)))
            .collect()
    }

    fn change(value: i32, source: &str) -> (i32, Option<String>) {
        (value, Some(source.to_owned()))
    }

    #[test]
    fn picking_up_and_losing_are_announced() {
        let (mut state, recv) = state();
        let steps = |steps| Announcement {
            brightness: None,
            steps: Some(steps),
            source: None,
        };
        let initial = |brightness| Announcement {
            brightness: Some(brightness),
            steps: None,
            source: Some(SOURCE_INITIAL.to_owned()),
        };
        assert_eq!(recv.try_recv().unwrap(), steps(11));
        assert_eq!(recv.try_recv().unwrap(), initial(10));
        state.lost();
        assert_eq!((state.brightness(), state.steps()), (-1, 0));
        assert_eq!(
            recv.try_recv().unwrap(),
            Announcement {
                brightness: Some(-1),
                steps: Some(0),
                source: None
            }
        );
        // Nothing to lose any more.
        state.lost();
        assert!(recv.try_recv().is_err());
        // Every pick-up is announced, with the new steps.
        state.picked_up(Levels { level: 6, max: 20 }, 20, None, None);
        assert_eq!(recv.try_recv().unwrap(), steps(21));
        assert_eq!(recv.try_recv().unwrap(), initial(30));
        assert!(recv.try_recv().is_err());
    }

    #[test]
    fn an_unreadable_backlight_is_gone_but_the_lid_is_not() {
        let (mut state, recv) = state();
        state.set_hold(Hold::Lid, true);
        state.holding = true;
        state.held = Some(1);
        state.asking(5, SOURCE_PROPERTY);
        announced(&recv);
        let generation = state.generation;
        state.unreadable();
        assert_eq!((state.brightness(), state.steps()), (-1, 0));
        assert!(state.lid_closed && !state.holding && state.pending.is_empty());
        assert_eq!(state.held, None);
        assert_eq!(state.generation, generation + 1);
        assert_eq!(announced(&recv), [(-1, None)]);
        // A change UPower signals meanwhile brings nothing back.
        state.changed(4, "internal", 50);
        assert_eq!(state.brightness(), -1);
        assert!(recv.try_recv().is_err());
    }

    #[test]
    fn a_backlight_picked_up_while_held_off_starts_off() {
        let (mut state, recv) = state();
        state.set_hold(Hold::Lid, true);
        state.holding = true;
        state.held = Some(1);
        announced(&recv);
        // UPower goes away: the lid is the next one's to tell, sleep is not.
        state.set_hold(Hold::Sleep, true);
        state.lost();
        assert!(!state.lid_closed && state.asleep && !state.holding);
        assert_eq!(state.held, None);
        assert_eq!(announced(&recv), [(-1, None)]);
        // Picked up asleep, switched off at once, with 6 to come back to.
        state.picked_up(Levels { level: 0, max: 10 }, 30, None, Some(6));
        assert!(state.holding);
        assert_eq!(state.held, Some(6));
        assert_eq!(announced(&recv), [change(0, SOURCE_INITIAL)]);
        // During an idle period it comes back as the idle period has it,
        // and input restores the level it was picked up at.
        assert_eq!(state.idle_level(8, 10), 8);
        state.idle = Some(IdlePhase::Dimmed(30));
        assert_eq!(state.idle_level(8, 10), 3);
        assert_eq!(state.idle_level(2, 10), 2);
        state.idle = Some(IdlePhase::Off);
        assert_eq!(state.idle_level(8, 10), 0);
        assert_eq!(state.idle_from, Some(8));
    }

    #[test]
    fn own_changes_are_announced_with_their_source_once() {
        let (mut state, recv) = state();
        announced(&recv);
        // UPower's signal handled before the read-back...
        let id = state.asking(2, "StepUp");
        state.changed(2, UPOWER_CLIENT_SOURCE, 11);
        state.read_back(id, 2, "StepUp", 2, 13);
        // ...and after it.
        let id = state.asking(3, "StepUp");
        state.read_back(id, 3, "StepUp", 3, 16);
        state.changed(3, UPOWER_CLIENT_SOURCE, 14);
        assert_eq!(
            announced(&recv),
            [change(20, "StepUp"), change(30, "StepUp")]
        );
        assert_eq!(state.brightness(), 30);
    }

    #[test]
    fn a_change_from_elsewhere_overtakes_the_reply() {
        let (mut state, recv) = state();
        announced(&recv);
        // A write of 8 is signalled, the hardware changes to 3 before the
        // reply, and the read after the reply finds 3.
        let id = state.asking(8, SOURCE_PROPERTY);
        state.changed(8, UPOWER_CLIENT_SOURCE, 11);
        state.changed(3, "internal", 12);
        state.read_back(id, 8, SOURCE_PROPERTY, 3, 14);
        assert_eq!(
            announced(&recv),
            [change(80, SOURCE_PROPERTY), change(30, "internal")]
        );
        assert_eq!(state.brightness(), 30);
        // The read finds the hardware's level before its signal is handled:
        // the signal tells who changed it.
        let id = state.asking(5, SOURCE_PROPERTY);
        state.changed(5, UPOWER_CLIENT_SOURCE, 15);
        state.read_back(id, 5, SOURCE_PROPERTY, 6, 18);
        assert_eq!(state.brightness(), 50);
        state.changed(6, "internal", 16);
        assert_eq!(
            announced(&recv),
            [change(50, SOURCE_PROPERTY), change(60, "internal")]
        );
        assert_eq!(state.brightness(), 60);
        // The read comes before both signals.
        let id = state.asking(0, SOURCE_LID);
        state.read_back(id, 0, SOURCE_LID, 3, 22);
        state.changed(0, UPOWER_CLIENT_SOURCE, 19);
        state.changed(3, "internal", 20);
        assert_eq!(
            announced(&recv),
            [change(0, SOURCE_LID), change(30, "internal")]
        );
        // A request whose own signal never came is not mistaken for a
        // later change to the same level.
        let id = state.asking(9, "Toggle");
        state.read_back(id, 9, "Toggle", 3, 24);
        state.changed(9, UPOWER_CLIENT_SOURCE, 25);
        assert_eq!(announced(&recv), [change(90, UPOWER_CLIENT_SOURCE)]);
        assert!(state.pending.is_empty());
    }

    #[test]
    fn late_signals_of_quick_changes_bring_back_no_old_value() {
        let (mut state, recv) = state();
        announced(&recv);
        // Each change is signalled before it is read back, but the signals
        // are handled after all the reads.
        let levels = [2, 8, 4, 9, 0, 10];
        for (i, level) in (0..).zip(levels) {
            let id = state.asking(level, SOURCE_PROPERTY);
            state.read_back(id, level, SOURCE_PROPERTY, level, 12 + 2 * i);
        }
        for (i, level) in (0..).zip(levels) {
            state.changed(level, UPOWER_CLIENT_SOURCE, 11 + 2 * i);
        }
        let values: Vec<i32> = announced(&recv).into_iter().map(|a| a.0).collect();
        assert_eq!(values, [20, 80, 40, 90, 0, 100]);
        assert_eq!(state.brightness(), 100);
    }

    #[test]
    fn requests_overlap_while_a_reply_is_outstanding() {
        let (mut state, recv) = state();
        announced(&recv);
        let levels = state.levels.unwrap();
        // A write of 8 is signalled, and its reply is held. The lid closes
        // and opens meanwhile; their requests start from the write's level.
        let write = state.asking(8, SOURCE_PROPERTY);
        assert_eq!(state.target(levels).level, 8);
        state.changed(8, UPOWER_CLIENT_SOURCE, 11);
        let close = state.asking(0, SOURCE_LID);
        state.changed(0, UPOWER_CLIENT_SOURCE, 12);
        state.read_back(close, 0, SOURCE_LID, 0, 14);
        let open = state.asking(8, SOURCE_LID);
        state.changed(8, UPOWER_CLIENT_SOURCE, 15);
        state.read_back(open, 8, SOURCE_LID, 8, 17);
        // The held reply comes last, and adds nothing.
        state.read_back(write, 8, SOURCE_PROPERTY, 8, 19);
        assert_eq!(
            announced(&recv),
            [
                change(80, SOURCE_PROPERTY),
                change(0, SOURCE_LID),
                change(80, SOURCE_LID)
            ]
        );
        assert!(state.pending.is_empty());
        // Two requests on their way before any signal: the second starts
        // from the first, and each signal gets its own source, also when a
        // read-back is handled before the other's signal.
        let step = state.asking(7, "StepDown");
        let lid = state.asking(0, SOURCE_LID);
        assert_eq!(state.target(state.levels.unwrap()).level, 0);
        state.read_back(lid, 0, SOURCE_LID, 0, 24);
        state.changed(7, UPOWER_CLIENT_SOURCE, 20);
        state.changed(0, UPOWER_CLIENT_SOURCE, 21);
        state.read_back(step, 7, "StepDown", 0, 26);
        assert_eq!(
            announced(&recv),
            [change(70, "StepDown"), change(0, SOURCE_LID)]
        );
        // Neither is on its way any more, and neither owns a change
        // signalled after the reads that followed their replies.
        assert_eq!(state.target(state.levels.unwrap()).level, 0);
        state.changed(0, UPOWER_CLIENT_SOURCE, 27);
        assert!(state.pending.is_empty());
        // A request that fails is forgotten.
        let failed = state.asking(5, "Toggle");
        state.failed(failed);
        assert!(state.pending.is_empty());
    }

    #[test]
    fn a_change_to_the_requested_level_is_the_request_whatever_its_source() {
        for source in [UPOWER_CLIENT_SOURCE, "internal", "firmware hotkey"] {
            let (mut state, recv) = state();
            state.changed(6, "internal", 11);
            let id = state.asking(0, "StepDown");
            state.changed(0, source, 12);
            state.read_back(id, 0, "StepDown", 0, 14);
            assert_eq!(
                announced(&recv)[1..],
                [change(60, "internal"), change(0, "StepDown")],
                "{source}"
            );
            // The steps do not touch the Toggle memory.
            assert_eq!(state.lit_before_dark, None, "{source}");
            assert!(state.pending.is_empty(), "{source}");
        }
    }

    #[test]
    fn the_request_owns_changes_to_its_level_until_its_reply() {
        let (mut state, recv) = state();
        announced(&recv);
        // A write of 8 is signalled, the hardware changes to 3, and another
        // change back to 8 comes before the reply.
        let id = state.asking(8, SOURCE_PROPERTY);
        state.changed(8, UPOWER_CLIENT_SOURCE, 11);
        state.changed(3, "internal", 12);
        state.changed(8, UPOWER_CLIENT_SOURCE, 13);
        state.read_back(id, 8, SOURCE_PROPERTY, 8, 15);
        assert_eq!(
            announced(&recv),
            [
                change(80, SOURCE_PROPERTY),
                change(30, "internal"),
                change(80, SOURCE_PROPERTY)
            ]
        );
        assert!(state.pending.is_empty());
        // After the read that followed the reply, a change to 8 is not the
        // write's any more.
        let id = state.asking(5, SOURCE_PROPERTY);
        state.changed(5, UPOWER_CLIENT_SOURCE, 16);
        state.changed(8, "internal", 17);
        state.read_back(id, 5, SOURCE_PROPERTY, 8, 19);
        state.changed(5, UPOWER_CLIENT_SOURCE, 20);
        assert_eq!(
            announced(&recv),
            [
                change(50, SOURCE_PROPERTY),
                change(80, "internal"),
                change(50, UPOWER_CLIENT_SOURCE)
            ]
        );
        assert!(state.pending.is_empty());
    }

    #[test]
    fn a_change_from_elsewhere_supersedes_the_level_on_its_way() {
        let (mut state, recv) = state();
        announced(&recv);
        let levels = state.levels.unwrap();
        // A write of 8 is sent, and the hardware changes to 3 before UPower
        // takes the write: the next step starts from 3.
        let write = state.asking(8, SOURCE_PROPERTY);
        assert_eq!(state.target(levels).level, 8);
        state.changed(3, "internal", 11);
        let levels = state.levels.unwrap();
        assert_eq!(state.target(levels).level, 3);
        let step = state.asking(4, "StepUp");
        assert_eq!(state.target(levels).level, 4);
        // The write lands later; it is still the write's, and the step's
        // own change follows it.
        state.changed(8, UPOWER_CLIENT_SOURCE, 12);
        state.read_back(write, 8, SOURCE_PROPERTY, 8, 13);
        assert_eq!(state.target(state.levels.unwrap()).level, 4);
        state.changed(4, UPOWER_CLIENT_SOURCE, 14);
        state.read_back(step, 4, "StepUp", 4, 15);
        assert_eq!(
            announced(&recv),
            [
                change(30, "internal"),
                change(80, SOURCE_PROPERTY),
                change(40, "StepUp")
            ]
        );
        assert_eq!(state.brightness(), 40);
        // A change the read overtook already supersedes nothing.
        let id = state.asking(6, "StepUp");
        state.changed(2, "internal", 15);
        assert_eq!(state.target(state.levels.unwrap()).level, 6);
        state.changed(6, UPOWER_CLIENT_SOURCE, 16);
        state.read_back(id, 6, "StepUp", 6, 17);
        assert!(state.pending.is_empty());
    }

    #[test]
    fn a_new_backlight_forgets_the_requests_to_the_old_one() {
        let (mut state, recv) = state();
        announced(&recv);
        let generation = state.generation;
        state.asking(8, SOURCE_PROPERTY);
        state.lost();
        assert!(state.pending.is_empty());
        state.picked_up(Levels { level: 5, max: 10 }, 3, None, None);
        assert!(state.pending.is_empty());
        assert_eq!(state.generation, generation + 2);
        assert_eq!(state.target(state.levels.unwrap()).level, 5);
    }

    #[test]
    fn changes_from_others_are_announced_with_upower_source() {
        let (mut state, recv) = state();
        announced(&recv);
        state.changed(3, UPOWER_CLIENT_SOURCE, 11);
        state.changed(7, "internal", 12);
        // A change to the same level is not announced.
        state.changed(7, "internal", 13);
        // Another client's change, signalled before this daemon's.
        let id = state.asking(5, "Toggle");
        state.changed(9, UPOWER_CLIENT_SOURCE, 14);
        state.changed(5, UPOWER_CLIENT_SOURCE, 15);
        state.read_back(id, 5, "Toggle", 5, 16);
        // A change that came before the level was read is old.
        state.changed(6, "internal", 16);
        assert_eq!(
            announced(&recv),
            [
                change(30, UPOWER_CLIENT_SOURCE),
                change(70, "internal"),
                change(90, UPOWER_CLIENT_SOURCE),
                change(50, "Toggle")
            ]
        );
        assert_eq!(state.brightness(), 50);
    }

    #[test]
    fn toggle_remembers_going_dark_through_writes_others_and_hardware() {
        let (mut state, _recv) = state();
        // Another client, then the hardware, then a write.
        state.changed(4, UPOWER_CLIENT_SOURCE, 11);
        state.changed(0, UPOWER_CLIENT_SOURCE, 12);
        assert_eq!(state.lit_before_dark, Some(4));
        state.changed(6, "internal", 13);
        state.changed(0, "internal", 14);
        assert_eq!(state.lit_before_dark, Some(6));
        state.changed(2, "internal", 15);
        state.asking(0, SOURCE_PROPERTY);
        state.changed(0, UPOWER_CLIENT_SOURCE, 16);
        assert_eq!(state.lit_before_dark, Some(2));
        // The steps, the idle handling, the lid and sleep are not.
        for source in ["StepDown", SOURCE_IDLE, SOURCE_LID, SOURCE_SUSPEND] {
            state.changed(5, "internal", state.serial + 1);
            let id = state.asking(0, source);
            state.read_back(id, 0, source, 0, state.serial + 1);
            assert_eq!(state.lit_before_dark, Some(2), "{source}");
        }
    }

    fn idle(state: &mut State, action: IdleAction, level: i32) -> i32 {
        let levels = Levels { level, max: 255 };
        state.levels = Some(levels);
        action.apply(state, levels)
    }

    #[test]
    fn idle_restores_the_level_the_idle_period_started_at() {
        let (mut state, _recv) = state();
        let state = &mut state;
        // Dim, off, back.
        assert_eq!(idle(state, IdleAction::Dim(30), 200), 77);
        assert_eq!(idle(state, IdleAction::Off, 77), 0);
        assert_eq!(idle(state, IdleAction::Restore, 0), 200);
        assert_eq!((state.idle_from, state.idle), (None, None));
        // A keyboard dimmer than the dim level stays as it is.
        assert_eq!(idle(state, IdleAction::Dim(30), 50), 50);
        assert_eq!(idle(state, IdleAction::Restore, 50), 50);
        // Off without dimming first.
        assert_eq!(idle(state, IdleAction::Off, 123), 0);
        assert_eq!(idle(state, IdleAction::Restore, 0), 123);
        // Coming back without an idle period leaves the level alone.
        assert_eq!(idle(state, IdleAction::Restore, 9), 9);
    }

    #[test]
    fn a_new_idle_brightness_dims_further_while_dimmed() {
        let (mut state, _recv) = state();
        let state = &mut state;
        // Not dimmed: nothing to do.
        assert_eq!(idle(state, IdleAction::Redim(10), 200), 200);
        assert_eq!(idle(state, IdleAction::Dim(30), 200), 77);
        assert_eq!(idle(state, IdleAction::Redim(10), 77), 26);
        // A brighter setting does not brighten the keyboard.
        assert_eq!(idle(state, IdleAction::Redim(50), 26), 26);
        assert_eq!(idle(state, IdleAction::Restore, 26), 200);
        // Once off, only coming back changes the level.
        assert_eq!(idle(state, IdleAction::Off, 200), 0);
        assert_eq!(idle(state, IdleAction::Redim(10), 0), 0);
        assert_eq!(idle(state, IdleAction::Restore, 0), 200);
    }

    #[test]
    fn the_idle_period_outlives_upower_restarting() {
        let (mut state, _recv) = state();
        assert_eq!(idle(&mut state, IdleAction::Dim(30), 200), 77);
        state.lost();
        state.picked_up(Levels { level: 0, max: 255 }, 20, None, None);
        assert_eq!(idle(&mut state, IdleAction::Restore, 0), 200);
    }

    #[test]
    fn the_lid_and_sleep_hold_the_level_the_idle_period_works_on() {
        let (mut state, _recv) = state();
        let state = &mut state;
        // The lid closes at 200, the screen turns off, the lid opens: the
        // keyboard stays off until the user is back.
        state.holding = true;
        state.held = Some(200);
        assert_eq!(idle(state, IdleAction::Off, 0), 0);
        assert_eq!(state.held, Some(0));
        state.holding = false;
        state.held = None;
        assert_eq!(idle(state, IdleAction::Restore, 0), 200);
        // Dimmed when the machine goes to sleep: the dimmed level is held,
        // and a new idle brightness lowers it.
        assert_eq!(idle(state, IdleAction::Dim(30), 200), 77);
        state.holding = true;
        state.held = Some(77);
        assert_eq!(idle(state, IdleAction::Redim(10), 0), 0);
        assert_eq!(state.held, Some(26));
        // Back while asleep: the level to come back to is the earlier one.
        assert_eq!(idle(state, IdleAction::Restore, 0), 0);
        assert_eq!(state.held, Some(200));
    }

    #[test]
    fn the_screen_turning_off_switches_off_a_keyboard_relit_during_a_hold() {
        let (mut state, _recv) = state();
        let state = &mut state;
        // The lid closed at 200, and a request lit the keyboard at 100.
        state.holding = true;
        state.held = Some(200);
        // A dim only lowers the level the lid brings back.
        assert_eq!(idle(state, IdleAction::Dim(30), 100), 100);
        assert_eq!(state.held, Some(77));
        // The screen turns off: so does the keyboard.
        assert_eq!(idle(state, IdleAction::Off, 100), 0);
        assert_eq!((state.held, state.idle_from), (Some(0), Some(200)));
        // The user is back: the lid still holds the keyboard off, and is to
        // bring back the level from before it closed.
        assert_eq!(idle(state, IdleAction::Restore, 0), 0);
        assert_eq!((state.held, state.idle), (Some(200), None));
    }

    #[test]
    fn introspection_matches_gnome_settings_daemon() {
        let (send, _recv) = async_channel::unbounded();
        let keyboard = Keyboard {
            service: KeyboardService {
                backlight: Backlight::new(send),
            },
        };
        let mut xml = String::new();
        keyboard.introspect_to_writer(&mut xml, 0);
        // The members of gnome-settings-daemon's power plugin, which the
        // Settings power panel looks for.
        let xml: String = xml.split_whitespace().collect::<Vec<_>>().join(" ");
        for member in [
            r#"<interface name="org.gnome.SettingsDaemon.Power.Keyboard">"#,
            r#"<method name="StepUp"> <arg type="i" direction="out"/> </method>"#,
            r#"<method name="StepDown"> <arg type="i" direction="out"/> </method>"#,
            r#"<method name="Toggle"> <arg type="i" direction="out"/> </method>"#,
            r#"<signal name="BrightnessChanged"> <arg name="brightness" type="i"/> <arg name="source" type="s"/> </signal>"#,
            r#"<property name="Brightness" type="i" access="readwrite"/>"#,
            r#"<property name="Steps" type="i" access="read"/>"#,
        ] {
            assert!(xml.contains(member), "{member} missing from {xml}");
        }
        assert_eq!(xml.matches("<method ").count(), 3, "{xml}");
        assert_eq!(xml.matches("<property ").count(), 2, "{xml}");
        assert_eq!(xml.matches("<signal ").count(), 1, "{xml}");
    }

    #[test]
    fn brightness_writes_are_percentages() {
        assert_eq!(requested_brightness(&Value::from(0)).unwrap(), 0);
        assert_eq!(requested_brightness(&Value::from(100)).unwrap(), 100);
        for value in [Value::from(-1), Value::from(101), Value::from("50")] {
            assert!(matches!(
                requested_brightness(&value),
                Err(fdo::Error::InvalidArgs(_))
            ));
        }
    }

    #[test]
    fn idle_commands_always_succeed() {
        for call in ["Dim", "Off", "Restore", "Returned", "Watching t 1"] {
            let cmd = idle_command(call);
            assert!(!cmd.contains('\n'));
            let status = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("false;{cmd}"))
                .env("PATH", "/nonexistent")
                .status()
                .unwrap();
            assert!(status.success(), "{cmd}");
        }
    }

    #[test]
    fn a_running_command_is_a_child_that_has_not_exited() {
        use std::os::unix::process::CommandExt;
        // Each in a process group of its own, so that nothing is left.
        let spawn = |script: &str| {
            std::process::Command::new("/bin/sh")
                .args(["-c", script])
                .process_group(0)
                .spawn()
                .unwrap()
        };
        // A shell waiting for its command, and one that is the command.
        let mut waiting = spawn("sleep 30 & wait");
        let mut alone = spawn("exec sleep 30");
        let started = Instant::now();
        while !runs_a_command(waiting.id()) && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(runs_a_command(waiting.id()));
        assert!(!runs_a_command(alone.id()));
        for child in [&mut waiting, &mut alone] {
            // SAFETY: kill(2) has no memory-safety requirements.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            child.wait().unwrap();
        }
    }
}
