//! GNOME Shell's key grabs, for the Wayland session.
//!
//! Programs that need keys while another window has the focus (the
//! GlobalShortcuts portal of xdg-desktop-portal-gnome, and Settings) grab
//! them through `org.gnome.Shell` at `/org/gnome/Shell`: `GrabAccelerator`
//! and `GrabAccelerators` take a key combination and return an action id,
//! `UngrabAccelerator` and `UngrabAccelerators` give it back, and the
//! `AcceleratorActivated` and `AcceleratorDeactivated` signals tell the
//! grabbing client when the combination is pressed and released. GNOME Shell
//! serves this, and gnome-flashback in the X11 session; in the sway session
//! this daemon owns that name (see `end_session`), and serves the grabs with
//! sway's own key bindings. The D-Bus side is in `monitor_labels`, which
//! serves the other methods of that interface.
//!
//! The rules follow GNOME Shell's:
//!
//! - Only a client that owns one of [`ALLOWED_CALLERS`] may grab keys.
//! - An accelerator is GTK's notation: modifier tags, then one key name
//!   (`<Control><Alt>t`, `XF86AudioMute`). One that cannot be read, or that
//!   sway cannot bind, gets action 0.
//! - A combination can be grabbed once: not again while it is grabbed (under
//!   any spelling, by any client), not when sway's configuration binds it in
//!   the default mode, and not when this daemon binds it itself (the power
//!   key). Action ids are never handed out twice.
//! - The signals go to the grabbing client only, with the `timestamp`
//!   (`CLOCK_MONOTONIC` milliseconds, 32 bits) and the `action-mode` (1
//!   unlocked, 4 on the lock screen) in their parameters. A grab's mode flags
//!   say in which of the two states it is signalled.
//! - A client's grabs end when it leaves the bus.
//!
//! Each grab is four sway bindings, all running a `nop` whose only effect is
//! the IPC binding event that names the grab: a press and a release binding,
//! each once for the unlocked session and once with `--locked` for the lock
//! screen. sway runs the binding that matches its lock state, so the binding
//! that ran tells the lock state, whoever runs the lock screen. The press
//! bindings are `--no-repeat`, so holding the keys signals one press. sway
//! drops a release when another key is pressed while the combination is
//! held; the next press then signals the missing release first, so that the
//! two signals always pair. sway's reloads drop runtime bindings, so the grabs
//! are bound again after every reload.
//!
//! sway is reached through the daemon's sway link (see `sway_link`), on
//! connections of its own: one for the bindings and one for the events. The
//! grabs are kept by one worker thread, as the sway IPC client blocks.

use crate::{power_key, sway_link};
use glib::g_log;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

/// The bus names whose owners may grab keys: Settings, gnome-settings-daemon's
/// media keys and the GNOME portal backend, as in GNOME Shell.
pub const ALLOWED_CALLERS: [&str; 3] = [
    "org.gnome.Settings",
    "org.gnome.SettingsDaemon.MediaKeys",
    "org.freedesktop.impl.portal.desktop.gnome",
];

/// Mode flag: signal while the session is unlocked.
const MODE_NORMAL: u32 = 1;
/// Mode flags: signal on the lock screen (GNOME's lock screen and unlock
/// dialog).
const MODE_LOCKED: u32 = 4 | 8;

/// The `action-mode` of signals sent while unlocked, and on the lock screen.
const ACTION_MODE_NORMAL: u32 = 1;
const ACTION_MODE_LOCKED: u32 = 4;

/// What the bindings of a grab run, followed by the action id and the edge.
const COMMAND: &str = "nop regolith-powerd accelerator";

/// How often the worker checks that it follows the sway the link has.
const CHECK_INTERVAL: Duration = Duration::from_millis(250);

const SHIFT: u8 = 1;
const CONTROL: u8 = 2;
const ALT: u8 = 4;
const SUPER: u8 = 8;

/// The modifiers in the order sway is given them, with sway's names.
const SWAY_MODIFIERS: [(u8, &str); 4] = [
    (SUPER, "Mod4"),
    (CONTROL, "Control"),
    (ALT, "Mod1"),
    (SHIFT, "Shift"),
];

/// A key combination as it is compared: modifiers, and the key name in
/// lower case (sway reads key names without regard to case).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Chord {
    modifiers: u8,
    key: String,
}

impl Chord {
    fn new(modifiers: u8, key: &str) -> Self {
        Self {
            modifiers,
            key: key.to_ascii_lowercase(),
        }
    }
}

/// A key combination that can be grabbed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Accelerator {
    chord: Chord,
    /// The combination as sway binds it.
    combo: String,
}

/// Read a GTK accelerator: any number of modifier tags (`<Shift>`,
/// `<Control>`/`<Ctrl>`/`<Primary>`, `<Alt>`/`<Mod1>`, `<Super>`/`<Mod4>`,
/// in any case and order), then one key name. None for anything else.
fn parse(accelerator: &str) -> Option<Accelerator> {
    let mut modifiers = 0;
    let mut rest = accelerator;
    while let Some(tag) = rest.strip_prefix('<') {
        let end = tag.find('>')?;
        modifiers |= match tag[..end].to_ascii_lowercase().as_str() {
            "shift" => SHIFT,
            "control" | "ctrl" | "primary" => CONTROL,
            "alt" | "mod1" => ALT,
            "super" | "mod4" => SUPER,
            _ => return None,
        };
        rest = &tag[end + 1..];
    }
    // A key name is a keysym name; anything else (more words, a second
    // key, characters sway would read as command syntax) is not.
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    // sway reads these as mouse buttons, not keys.
    let lower = rest.to_ascii_lowercase();
    let button = lower
        .strip_prefix("button")
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    if button || lower.starts_with("btn_") {
        return None;
    }
    // A letter is the same key in either case.
    let key = if rest.len() == 1 {
        lower.as_str()
    } else {
        rest
    };
    let mut combo: Vec<&str> = SWAY_MODIFIERS
        .iter()
        .filter(|(bit, _)| modifiers & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    combo.push(key);
    Some(Accelerator {
        chord: Chord::new(modifiers, key),
        combo: combo.join("+"),
    })
}

/// The combination of a sway `bindsym`, as sway reads it. None when it is
/// not one key with modifiers this API can grab (several keys, or a modifier
/// such as Mod3), so it can never be the same combination as a grab.
fn sway_chord(combo: &str) -> Option<Chord> {
    let mut modifiers = 0;
    let mut keys = Vec::new();
    for part in combo.split('+') {
        match part.to_ascii_lowercase().as_str() {
            "shift" => modifiers |= SHIFT,
            "ctrl" | "control" => modifiers |= CONTROL,
            "alt" | "mod1" => modifiers |= ALT,
            "super" | "mod4" => modifiers |= SUPER,
            "lock" | "caps" | "mod2" | "mod3" | "mod5" => return None,
            "" => return None,
            _ => keys.push(part),
        }
    }
    match keys[..] {
        [key] => Some(Chord::new(modifiers, key)),
        _ => None,
    }
}

/// The combinations this daemon binds in sway itself.
fn own_chords() -> Vec<Chord> {
    vec![Chord::new(0, power_key::KEY)]
}

/// The `bindsym` flags that make sway keep a binding apart from another of
/// the same combination; an `unbindsym` has to name them too.
const DISTINCT_FLAGS: [&str; 6] = [
    "--release",
    "--locked",
    "--inhibited",
    "--border",
    "--whole-window",
    "--exclude-titlebar",
];

/// Reads sway's configuration as sway does, for the combinations it binds in
/// the default mode: the main file and the files it includes, with `set`
/// variables, `~` and glob patterns, and blocks.
struct ConfigReader {
    home: Option<PathBuf>,
    /// The variables, as sway keeps them.
    variables: Vec<(String, String)>,
    /// Each bound combination, with the distinguishing flags of each of its
    /// bindings.
    bindings: HashMap<Chord, HashSet<Vec<String>>>,
    /// The files read, so that none is read twice.
    read: HashSet<PathBuf>,
}

/// The combinations sway's configuration at `path` binds in the default
/// mode, with `~` meaning `home`.
fn configured_chords(path: &Path, home: Option<&Path>) -> HashSet<Chord> {
    let mut reader = ConfigReader {
        home: home.map(Path::to_path_buf),
        variables: Vec::new(),
        bindings: HashMap::new(),
        read: HashSet::new(),
    };
    reader.read_file(path);
    reader
        .bindings
        .into_iter()
        .filter(|(_, flags)| !flags.is_empty())
        .map(|(chord, _)| chord)
        .collect()
}

impl ConfigReader {
    fn read_file(&mut self, path: &Path) {
        let key = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if !self.read.insert(key) {
            return;
        }
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
        // The open blocks: their lines are prefixed with the block's head.
        let mut blocks: Vec<String> = Vec::new();
        for line in logical_lines(&text) {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line == "}" {
                blocks.pop();
                continue;
            }
            let full = match blocks.last() {
                Some(head) => format!("{head} {line}"),
                None => line.to_string(),
            };
            if let Some(head) = full.strip_suffix('{') {
                blocks.push(head.trim_end().to_string());
                continue;
            }
            self.command(&full, &dir);
        }
    }

    fn command(&mut self, line: &str, dir: &Path) {
        let (word, rest) = split_word(line);
        if word == "set" {
            let (name, value) = split_word(rest);
            if name.is_empty() {
                return;
            }
            let name = if name.starts_with('$') {
                name.to_string()
            } else {
                format!("${name}")
            };
            let value = self.substitute(value);
            self.variables.retain(|(n, _)| *n != name);
            self.variables.push((name, value));
            // Longest names first, so that `$mod` does not take `$modkey`.
            self.variables.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
            return;
        }
        let rest = self.substitute(rest);
        match word {
            "include" => {
                for path in self.include_paths(&rest, dir) {
                    self.read_file(&path);
                }
            }
            "bindsym" | "unbindsym" => {
                let mut flags = Vec::new();
                let mut combo = None;
                for arg in split_args(&rest) {
                    if arg.starts_with("--") {
                        if DISTINCT_FLAGS.contains(&arg.as_str()) {
                            flags.push(arg);
                        }
                    } else {
                        combo = Some(arg);
                        break;
                    }
                }
                let Some(chord) = combo.as_deref().and_then(sway_chord) else {
                    return;
                };
                flags.sort();
                let entry = self.bindings.entry(chord).or_default();
                if word == "bindsym" {
                    entry.insert(flags);
                } else {
                    entry.remove(&flags);
                }
            }
            // Bindings of other modes, of bars, and every other command.
            _ => {}
        }
    }

    /// Replace the variables in `text`, as sway does before it runs a
    /// command.
    fn substitute(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find('$') {
            out.push_str(&rest[..at]);
            let tail = &rest[at..];
            match self
                .variables
                .iter()
                .find(|(name, _)| tail.starts_with(name))
            {
                Some((name, value)) => {
                    out.push_str(value);
                    rest = &tail[name.len()..];
                }
                None => {
                    out.push('$');
                    rest = &tail[1..];
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// The files an `include` names: `~` is the home directory, a relative
    /// path is relative to the including file, and glob patterns match
    /// files in sorted order.
    fn include_paths(&self, arg: &str, dir: &Path) -> Vec<PathBuf> {
        let arg = unquote(arg.trim());
        let path = match (arg.strip_prefix('~'), &self.home) {
            (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
                PathBuf::from(format!("{}{rest}", home.display()))
            }
            _ => PathBuf::from(arg),
        };
        let path = if path.is_relative() {
            dir.join(path)
        } else {
            path
        };
        expand_glob(&path)
    }
}

/// The lines of a config file, with lines ending in a backslash joined to
/// the next one.
fn logical_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pending = String::new();
    for line in text.lines() {
        match line.strip_suffix('\\') {
            Some(start) => pending.push_str(start),
            None => {
                pending.push_str(line);
                lines.push(std::mem::take(&mut pending));
            }
        }
    }
    if !pending.is_empty() {
        lines.push(pending);
    }
    lines
}

/// The first word of `line`, and the rest.
fn split_word(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    match line.find(char::is_whitespace) {
        Some(end) => (&line[..end], line[end..].trim_start()),
        None => (line, ""),
    }
}

/// The arguments of a command, split at blanks outside quotes, with the
/// quotes removed.
fn split_args(text: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut started = false;
    for c in text.chars() {
        match (quote, c) {
            (None, '"' | '\'') => {
                quote = Some(c);
                started = true;
            }
            (Some(q), c) if c == q => quote = None,
            (None, c) if c.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (_, c) => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    args
}

fn unquote(text: &str) -> &str {
    for q in ['"', '\''] {
        if let Some(inner) = text.strip_prefix(q).and_then(|t| t.strip_suffix(q)) {
            return inner;
        }
    }
    text
}

/// The paths matching `pattern`, whose components may hold `*`, `?` and
/// `[...]`, sorted; `pattern` itself if it holds none.
fn expand_glob(pattern: &Path) -> Vec<PathBuf> {
    let is_glob = |s: &str| s.contains(['*', '?', '[']);
    if !is_glob(&pattern.to_string_lossy()) {
        return vec![pattern.to_path_buf()];
    }
    let mut found = vec![PathBuf::new()];
    for component in pattern.components() {
        let part = component.as_os_str().to_string_lossy();
        if !is_glob(&part) {
            for path in &mut found {
                path.push(component.as_os_str());
            }
            continue;
        }
        let mut next = Vec::new();
        for dir in &found {
            let Ok(entries) = fs::read_dir(if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir.as_path()
            }) else {
                continue;
            };
            let mut names: Vec<String> = entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| !name.starts_with('.') || part.starts_with('.'))
                .filter(|name| glob_match(&part, name))
                .collect();
            names.sort();
            next.extend(names.into_iter().map(|name| dir.join(name)));
        }
        found = next;
    }
    found
}

/// Whether `name` matches the shell pattern `pattern` (`*`, `?`, `[...]`
/// with ranges and `!` or `^`).
fn glob_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    fn matches(p: &[char], n: &[char]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|i| matches(&p[1..], &n[i..])),
            Some('?') => !n.is_empty() && matches(&p[1..], &n[1..]),
            Some('[') => {
                let Some(close) = p.iter().skip(2).position(|&c| c == ']').map(|i| i + 2) else {
                    return n.first() == Some(&'[') && matches(&p[1..], &n[1..]);
                };
                let Some(&c) = n.first() else {
                    return false;
                };
                let mut set = &p[1..close];
                let negated = matches!(set.first(), Some('!' | '^'));
                if negated {
                    set = &set[1..];
                }
                let mut hit = false;
                let mut i = 0;
                while i < set.len() {
                    if i + 2 < set.len() && set[i + 1] == '-' {
                        hit |= set[i] <= c && c <= set[i + 2];
                        i += 3;
                    } else {
                        hit |= set[i] == c;
                        i += 1;
                    }
                }
                hit != negated && matches(&p[close + 1..], &n[1..])
            }
            Some(&c) => n.first() == Some(&c) && matches(&p[1..], &n[1..]),
        }
    }
    matches(&pattern, &name)
}

/// Which signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Activated,
    Deactivated,
}

/// A signal to send to a grab's client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signal {
    pub client: String,
    pub edge: Edge,
    pub action: u32,
    pub timestamp: u32,
    pub action_mode: u32,
}

/// The time signals carry: `CLOCK_MONOTONIC` in milliseconds, cut to 32 bits
/// as GNOME Shell does.
fn timestamp() -> u32 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    (now.tv_sec as u64 * 1000 + now.tv_nsec as u64 / 1_000_000) as u32
}

/// Where the bindings go: sway, or a stand-in in tests. An error is sway's
/// refusal of the command.
trait Bindings {
    fn run(&mut self, command: &str) -> Result<(), String>;
}

impl Bindings for swayipc::Connection {
    fn run(&mut self, command: &str) -> Result<(), String> {
        match self.run_command(command) {
            Ok(outcomes) => outcomes
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// The bindings of grab `action` on `combo`.
fn bind_commands(action: u32, combo: &str) -> [String; 4] {
    [
        format!("bindsym --no-repeat {combo} {COMMAND} {action} press"),
        format!("bindsym --release {combo} {COMMAND} {action} release"),
        format!("bindsym --locked --no-repeat {combo} {COMMAND} {action} press locked"),
        format!("bindsym --locked --release {combo} {COMMAND} {action} release locked"),
    ]
}

fn unbind_commands(combo: &str) -> [String; 4] {
    [
        format!("unbindsym {combo}"),
        format!("unbindsym --release {combo}"),
        format!("unbindsym --locked {combo}"),
        format!("unbindsym --locked --release {combo}"),
    ]
}

/// A binding event of a grab: its action, whether it is a press, and
/// whether it ran on the lock screen.
fn grab_binding(command: &str) -> Option<(u32, bool, bool)> {
    let rest = command.strip_prefix(COMMAND)?.strip_prefix(' ')?;
    let mut words = rest.split(' ');
    let action = words.next()?.parse().ok()?;
    let press = match words.next()? {
        "press" => true,
        "release" => false,
        _ => return None,
    };
    let locked = match words.next() {
        None => false,
        Some("locked") => true,
        Some(_) => return None,
    };
    Some((action, press, locked))
}

struct Grab {
    action: u32,
    client: String,
    accelerator: Accelerator,
    modes: u32,
    /// Whether an `AcceleratorActivated` was sent that no
    /// `AcceleratorDeactivated` has closed yet.
    pressed: bool,
}

/// The grabs, and the rules for handing them out.
#[derive(Default)]
struct Grabs {
    grabs: Vec<Grab>,
    /// The last action id handed out.
    last_action: u32,
    /// What sway's configuration binds in the default mode.
    configured: HashSet<Chord>,
}

impl Grabs {
    /// Grab `accelerator` for `client`: its action, or 0.
    fn grab(
        &mut self,
        sway: Option<&mut dyn Bindings>,
        client: &str,
        accelerator: &str,
        modes: u32,
    ) -> u32 {
        let Some(accelerator) = parse(accelerator) else {
            return 0;
        };
        let chord = &accelerator.chord;
        if self.grabs.iter().any(|g| g.accelerator.chord == *chord)
            || self.configured.contains(chord)
            || own_chords().contains(chord)
        {
            return 0;
        }
        let Some(action) = self.last_action.checked_add(1) else {
            return 0;
        };
        let Some(sway) = sway else {
            return 0;
        };
        // The first binding finds out whether sway can bind the key at all.
        for (i, command) in bind_commands(action, &accelerator.combo).iter().enumerate() {
            if let Err(e) = sway.run(command) {
                if i > 0 {
                    g_log!(
                        glib::LogLevel::Warning,
                        "Cannot bind {}: {e}",
                        accelerator.combo
                    );
                }
                for command in unbind_commands(&accelerator.combo).iter().take(i) {
                    let _ = sway.run(command);
                }
                return 0;
            }
        }
        self.last_action = action;
        self.grabs.push(Grab {
            action,
            client: client.to_string(),
            accelerator,
            modes,
            pressed: false,
        });
        action
    }

    /// Give back `client`'s grab `action`: whether it was one.
    fn ungrab(&mut self, sway: Option<&mut dyn Bindings>, client: &str, action: u32) -> bool {
        let Some(i) = self
            .grabs
            .iter()
            .position(|g| g.action == action && g.client == client)
        else {
            return false;
        };
        let grab = self.grabs.remove(i);
        if let Some(sway) = sway {
            unbind(sway, &grab.accelerator.combo);
        }
        true
    }

    /// End every grab of `client`, which left the bus.
    fn forget(&mut self, mut sway: Option<&mut dyn Bindings>, client: &str) {
        let (gone, kept): (Vec<Grab>, Vec<Grab>) = std::mem::take(&mut self.grabs)
            .into_iter()
            .partition(|g| g.client == client);
        self.grabs = kept;
        for grab in gone {
            if let Some(sway) = sway.as_deref_mut() {
                unbind(sway, &grab.accelerator.combo);
            }
        }
    }

    /// Install every grab's bindings again: on a new sway, or after a
    /// reload, which drops them.
    fn bind_all(&mut self, sway: &mut dyn Bindings) {
        for grab in &self.grabs {
            for command in bind_commands(grab.action, &grab.accelerator.combo) {
                if let Err(e) = sway.run(&command) {
                    g_log!(
                        glib::LogLevel::Warning,
                        "Cannot bind {} again: {e}",
                        grab.accelerator.combo
                    );
                }
            }
        }
    }

    /// The signals for a binding event with `command`, at `timestamp`.
    fn binding_ran(&mut self, command: &str, timestamp: u32) -> Vec<Signal> {
        let Some((action, press, locked)) = grab_binding(command) else {
            return Vec::new();
        };
        let Some(grab) = self.grabs.iter_mut().find(|g| g.action == action) else {
            return Vec::new();
        };
        let (wanted, action_mode) = if locked {
            (MODE_LOCKED, ACTION_MODE_LOCKED)
        } else {
            (MODE_NORMAL, ACTION_MODE_NORMAL)
        };
        if grab.modes & wanted == 0 {
            return Vec::new();
        }
        let client = grab.client.clone();
        let signal = |edge| Signal {
            client: client.clone(),
            edge,
            action,
            timestamp,
            action_mode,
        };
        let mut signals = Vec::new();
        if press {
            // The release of the previous press was lost.
            if grab.pressed {
                signals.push(signal(Edge::Deactivated));
            }
            signals.push(signal(Edge::Activated));
            grab.pressed = true;
        } else if grab.pressed {
            signals.push(signal(Edge::Deactivated));
            grab.pressed = false;
        }
        signals
    }
}

fn unbind(sway: &mut dyn Bindings, combo: &str) {
    for command in unbind_commands(combo) {
        let _ = sway.run(&command);
    }
}

/// How signals are sent; set by the D-Bus side.
pub type Emit = Box<dyn Fn(&Signal) + Send>;

enum Request {
    Grab {
        client: String,
        accelerators: Vec<(String, u32)>,
        reply: async_channel::Sender<Vec<u32>>,
    },
    Ungrab {
        client: String,
        actions: Vec<u32>,
        reply: async_channel::Sender<Vec<bool>>,
    },
    /// A client left the bus.
    Gone(String),
    /// The sway of this link generation ran the binding with this command.
    Binding(u64, String),
    /// The sway of this link generation reloaded its config.
    Reload(u64),
    /// The events of the sway of this link generation ended.
    EventsEnded(u64),
}

/// Handle to the key grabs, shared by the D-Bus side and the sway link.
#[derive(Clone)]
pub struct Accelerators {
    requests: Sender<Request>,
    link: Arc<Mutex<Option<sway_link::Link>>>,
    emit: Arc<Mutex<Option<Emit>>>,
}

impl Accelerators {
    /// The daemon's key grabs. The worker starts with the first use.
    pub fn shared() -> Self {
        static SHARED: OnceLock<Accelerators> = OnceLock::new();
        SHARED.get_or_init(Self::start).clone()
    }

    fn start() -> Self {
        let (requests, receiver) = mpsc::channel();
        let accelerators = Self {
            requests,
            link: Arc::default(),
            emit: Arc::default(),
        };
        let worker = Worker {
            requests: accelerators.requests.clone(),
            link: accelerators.link.clone(),
            emit: accelerators.emit.clone(),
            grabs: Grabs::default(),
            session: None,
        };
        if let Err(e) = thread::Builder::new()
            .name("accelerators".into())
            .spawn(move || worker.run(receiver))
        {
            g_log!(
                glib::LogLevel::Warning,
                "No key grabs: cannot start their thread: {e}"
            );
        }
        accelerators
    }

    /// Bind the grabs in the sway `link` is linked with, now and whenever
    /// it changes.
    pub fn follow(&self, link: sway_link::Link) {
        *self.link.lock().unwrap_or_else(|e| e.into_inner()) = Some(link);
    }

    /// Send the signals with `emit`.
    pub fn set_emit(&self, emit: Emit) {
        *self.emit.lock().unwrap_or_else(|e| e.into_inner()) = Some(emit);
    }

    /// Grab each of `accelerators` (accelerator, mode flags) for `client`,
    /// in order: their actions, 0 for those that cannot be grabbed.
    pub async fn grab(&self, client: &str, accelerators: Vec<(String, u32)>) -> Vec<u32> {
        let count = accelerators.len();
        let (reply, answer) = async_channel::bounded(1);
        let request = Request::Grab {
            client: client.to_string(),
            accelerators,
            reply,
        };
        if self.requests.send(request).is_err() {
            return vec![0; count];
        }
        answer.recv().await.unwrap_or_else(|_| vec![0; count])
    }

    /// Give back each of `client`'s grabs `actions`: whether each was one.
    pub async fn ungrab(&self, client: &str, actions: Vec<u32>) -> Vec<bool> {
        let count = actions.len();
        let (reply, answer) = async_channel::bounded(1);
        let request = Request::Ungrab {
            client: client.to_string(),
            actions,
            reply,
        };
        if self.requests.send(request).is_err() {
            return vec![false; count];
        }
        answer.recv().await.unwrap_or_else(|_| vec![false; count])
    }

    /// End the grabs of `client`, which left the bus.
    pub fn client_gone(&self, client: &str) {
        let _ = self.requests.send(Request::Gone(client.to_string()));
    }
}

/// The connections to the linked sway.
struct Session {
    generation: u64,
    conn: swayipc::Connection,
    events: UnixStream,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.events.shutdown(Shutdown::Both);
    }
}

struct Worker {
    requests: Sender<Request>,
    link: Arc<Mutex<Option<sway_link::Link>>>,
    emit: Arc<Mutex<Option<Emit>>>,
    grabs: Grabs,
    session: Option<Session>,
}

impl Worker {
    fn run(mut self, receiver: Receiver<Request>) {
        loop {
            self.follow_link();
            let request = match receiver.recv_timeout(CHECK_INTERVAL) {
                Ok(request) => request,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let generation = self.session.as_ref().map(|s| s.generation);
            match request {
                Request::Grab {
                    client,
                    accelerators,
                    reply,
                } => {
                    let mut actions = Vec::with_capacity(accelerators.len());
                    for (accelerator, modes) in &accelerators {
                        let sway = sway(&mut self.session);
                        actions.push(self.grabs.grab(sway, &client, accelerator, *modes));
                    }
                    let _ = reply.try_send(actions);
                }
                Request::Ungrab {
                    client,
                    actions,
                    reply,
                } => {
                    let mut done = Vec::with_capacity(actions.len());
                    for action in actions {
                        let sway = sway(&mut self.session);
                        done.push(self.grabs.ungrab(sway, &client, action));
                    }
                    let _ = reply.try_send(done);
                }
                Request::Gone(client) => self.grabs.forget(sway(&mut self.session), &client),
                Request::Binding(g, command) if Some(g) == generation => {
                    for signal in self.grabs.binding_ran(&command, timestamp()) {
                        if let Some(emit) = &*self.emit.lock().unwrap_or_else(|e| e.into_inner()) {
                            emit(&signal);
                        }
                    }
                }
                Request::Reload(g) if Some(g) == generation => {
                    if let Some(session) = &mut self.session {
                        self.grabs.configured = read_config(&mut session.conn);
                        self.grabs.bind_all(&mut session.conn);
                    }
                }
                Request::EventsEnded(g) if Some(g) == generation => self.session = None,
                // From an earlier sway
                Request::Binding(..) | Request::Reload(_) | Request::EventsEnded(_) => {}
            }
        }
    }

    /// Connect to the sway the link has, if it is not the one followed.
    fn follow_link(&mut self) {
        let compositor = self
            .link
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(sway_link::Link::compositor);
        if compositor.as_ref().map(|c| c.generation) == self.session.as_ref().map(|s| s.generation)
        {
            return;
        }
        self.session = None;
        let Some(compositor) = compositor else {
            return;
        };
        match self.connect(&compositor) {
            Ok(mut session) => {
                self.grabs.configured = read_config(&mut session.conn);
                self.grabs.bind_all(&mut session.conn);
                self.session = Some(session);
            }
            Err(e) => g_log!(
                glib::LogLevel::Warning,
                "Key grabs cannot reach sway at {}: {e}",
                compositor.target.socket.display()
            ),
        }
    }

    fn connect(&self, compositor: &sway_link::Compositor) -> swayipc::Fallible<Session> {
        let socket = &compositor.target.socket;
        let conn = swayipc::Connection::from(sway_link::connect(socket)?);
        let stream = sway_link::connect(socket)?;
        let events = stream.try_clone()?;
        let stream = swayipc::Connection::from(stream)
            .subscribe([swayipc::EventType::Workspace, swayipc::EventType::Binding])?;
        // Events come when they come.
        events.set_read_timeout(None)?;
        let generation = compositor.generation;
        let requests = self.requests.clone();
        thread::Builder::new()
            .name("accelerator-events".into())
            .spawn(move || {
                for event in stream {
                    let request = match event {
                        Ok(swayipc::Event::Binding(binding)) => {
                            Request::Binding(generation, binding.binding.command)
                        }
                        Ok(swayipc::Event::Workspace(workspace))
                            if workspace.change == swayipc::WorkspaceChange::Reload =>
                        {
                            Request::Reload(generation)
                        }
                        Ok(_)
                        | Err(swayipc::Error::SerdeJson(_))
                        | Err(swayipc::Error::UnimplementedEvent(..)) => continue,
                        Err(_) => break,
                    };
                    if requests.send(request).is_err() {
                        return;
                    }
                }
                let _ = requests.send(Request::EventsEnded(generation));
            })?;
        Ok(Session {
            generation,
            conn,
            events,
        })
    }
}

/// The bindings of the followed sway, if there is one.
fn sway(session: &mut Option<Session>) -> Option<&mut dyn Bindings> {
    session.as_mut().map(|s| &mut s.conn as &mut dyn Bindings)
}

/// What the configuration sway loaded binds in the default mode.
fn read_config(sway: &mut swayipc::Connection) -> HashSet<Chord> {
    match sway.get_version() {
        Ok(version) => configured_chords(
            Path::new(&version.loaded_config_file_name),
            std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        ),
        Err(e) => {
            g_log!(
                glib::LogLevel::Warning,
                "Cannot ask sway for its config file: {e}"
            );
            HashSet::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(accelerator: &str) -> Option<Chord> {
        parse(accelerator).map(|a| a.chord)
    }

    #[test]
    fn reads_gtk_accelerators() {
        let a = parse("<Control><Alt>t").unwrap();
        assert_eq!(a.combo, "Control+Mod1+t");
        assert_eq!(parse("XF86AudioMute").unwrap().combo, "XF86AudioMute");
        assert_eq!(
            parse("<super><SHIFT><mod1><Primary>F9").unwrap().combo,
            "Mod4+Control+Mod1+Shift+F9"
        );
        assert_eq!(parse("<Shift>A").unwrap().combo, "Shift+a");
        for bad in [
            "",
            "<Control>",
            "<Control><Shift>",
            "<Hyper>a",
            "<Bogus>a",
            "<Meta>a",
            "<Control>a b",
            "<Control>a<Shift>",
            "<Control",
            "Control+a",
            "a;exec",
            " a",
            "button1",
            "BTN_LEFT",
        ] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn spellings_of_one_combination_are_equal() {
        let control_a = chord("<Ctrl>a");
        assert!(control_a.is_some());
        for same in ["<Control>a", "<Primary>A", "<control>a", "<CTRL>A"] {
            assert_eq!(chord(same), control_a, "{same}");
        }
        assert_eq!(chord("<Alt><Super>Return"), chord("<Mod4><Mod1>return"));
        assert_ne!(chord("<Ctrl>a"), chord("<Ctrl><Shift>a"));
        assert_ne!(chord("<Alt>a"), chord("<Super>a"));
        assert_eq!(
            sway_chord("Ctrl+Alt+Delete"),
            chord("<Control><Mod1>Delete")
        );
        assert_eq!(sway_chord("Mod4+Return"), chord("<Super>Return"));
        assert_eq!(sway_chord("Mod4+Shift+E"), chord("<Super><Shift>e"));
        assert_eq!(sway_chord("Mod3+a"), None);
        assert_eq!(sway_chord("a+b"), None);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("powerd-accelerators-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_the_default_mode_bindings_of_the_config_and_its_includes() {
        let dir = temp_dir("config");
        let home = dir.join("home");
        fs::create_dir_all(home.join(".config/sway")).unwrap();
        fs::create_dir_all(dir.join("config.d")).unwrap();
        fs::write(
            dir.join("config"),
            "# keys\n\
             set $mod Mod4\n\
             set $modkey Mod1\n\
             bindsym $mod+Return exec foot\n\
             bindsym --release --locked $modkey+F2 exec true\n\
             bindsym Ctrl+Alt+Delete exec true\n\
             bindsym --to-code $mod+\\\nq kill\n\
             bindsym $mod+x exec true\n\
             unbindsym $mod+x\n\
             bindsym --release $mod+y exec true\n\
             unbindsym $mod+y\n\
             bindcode 10 exec true\n\
             mode \"resize\" {\n\
               bindsym Left resize shrink width\n\
               bindsym $mod+r mode default\n\
             }\n\
             mode \"other\" bindsym F7 exec true\n\
             bar {\n\
               bindsym button4 workspace next\n\
             }\n\
             bindsym {\n\
               $mod+b exec true\n\
             }\n\
             include config.d/*\n\
             include ~/.config/sway/extra\n\
             include \"$HOME_IS_NOT_A_VARIABLE\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("config.d/50-keys"),
            "bindsym $mod+Shift+e exec true\n",
        )
        .unwrap();
        fs::write(dir.join("config.d/.hidden"), "bindsym F1 exec true\n").unwrap();
        fs::write(
            home.join(".config/sway/extra"),
            "bindsym XF86AudioPlay exec true\ninclude ../../../config\n",
        )
        .unwrap();
        let chords = configured_chords(&dir.join("config"), Some(&home));
        let expected: HashSet<Chord> = [
            "<Super>Return",
            "<Alt>F2",
            "<Control><Alt>Delete",
            "<Super>q",
            "<Super>y",
            "<Super>b",
            "<Super><Shift>e",
            "XF86AudioPlay",
        ]
        .iter()
        .map(|a| chord(a).unwrap())
        .collect();
        // `unbindsym --release` was not given, so the release binding stays;
        // `unbindsym $mod+x` removed its binding.
        assert_eq!(chords, expected);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A stand-in for sway: records the commands, refuses unknown keys.
    #[derive(Default)]
    struct FakeSway {
        commands: Vec<String>,
    }

    impl Bindings for FakeSway {
        fn run(&mut self, command: &str) -> Result<(), String> {
            if command.contains("nosuchkey") {
                return Err("Unknown key or button 'nosuchkey'".into());
            }
            self.commands.push(command.to_string());
            Ok(())
        }
    }

    fn grabs() -> Grabs {
        Grabs {
            configured: [chord("<Super>Return").unwrap()].into_iter().collect(),
            ..Grabs::default()
        }
    }

    #[test]
    fn hands_out_each_combination_once_and_each_action_once() {
        let mut sway = FakeSway::default();
        let mut grabs = grabs();
        let a = grabs.grab(Some(&mut sway), ":1.1", "<Ctrl>a", 1);
        assert!(a > 0);
        assert_eq!(sway.commands, bind_commands(a, "Control+a"));
        // The same combination, by anyone, in any spelling
        assert_eq!(grabs.grab(Some(&mut sway), ":1.1", "<Primary>A", 1), 0);
        assert_eq!(grabs.grab(Some(&mut sway), ":1.2", "<control>a", 1), 0);
        // Configured, the daemon's own, unbindable, or unreadable
        assert_eq!(grabs.grab(Some(&mut sway), ":1.2", "<Mod4>return", 1), 0);
        assert_eq!(grabs.grab(Some(&mut sway), ":1.2", "XF86PowerOff", 1), 0);
        assert_eq!(grabs.grab(Some(&mut sway), ":1.2", "<Ctrl>nosuchkey", 1), 0);
        assert_eq!(grabs.grab(Some(&mut sway), ":1.2", "<Hyper>b", 1), 0);
        // Without sway nothing can be grabbed.
        assert_eq!(grabs.grab(None, ":1.2", "<Ctrl>b", 1), 0);
        assert_eq!(sway.commands.len(), 4);

        let b = grabs.grab(Some(&mut sway), ":1.2", "<Ctrl>b", 1);
        assert!(b > a);
        // Only the owner can give a grab back, and only once.
        assert!(!grabs.ungrab(Some(&mut sway), ":1.2", a));
        assert!(!grabs.ungrab(Some(&mut sway), ":1.1", 0));
        assert!(!grabs.ungrab(Some(&mut sway), ":1.1", 999));
        assert!(grabs.ungrab(Some(&mut sway), ":1.1", a));
        assert!(!grabs.ungrab(Some(&mut sway), ":1.1", a));
        assert_eq!(sway.commands[8..12], unbind_commands("Control+a"));
        // Free again, under a new action
        let again = grabs.grab(Some(&mut sway), ":1.1", "<Ctrl>a", 1);
        assert!(again > b);

        // A client that leaves loses its grabs, and only its own.
        grabs.forget(Some(&mut sway), ":1.1");
        assert_eq!(grabs.grabs.len(), 1);
        assert_eq!(grabs.grabs[0].action, b);
        assert!(grabs.grab(Some(&mut sway), ":1.3", "<Ctrl>a", 1) > again);
    }

    #[test]
    fn binds_every_grab_again() {
        let mut sway = FakeSway::default();
        let mut grabs = grabs();
        let a = grabs.grab(Some(&mut sway), ":1.1", "<Ctrl>a", 1);
        let b = grabs.grab(Some(&mut sway), ":1.2", "F9", 1);
        sway.commands.clear();
        grabs.bind_all(&mut sway);
        let mut expected = bind_commands(a, "Control+a").to_vec();
        expected.extend(bind_commands(b, "F9"));
        assert_eq!(sway.commands, expected);
    }

    #[test]
    fn signals_pair_and_follow_the_mode_flags() {
        let mut sway = FakeSway::default();
        let mut grabs = grabs();
        let normal = grabs.grab(Some(&mut sway), ":1.1", "F1", 1);
        let both = grabs.grab(Some(&mut sway), ":1.1", "F2", 5);
        let locked = grabs.grab(Some(&mut sway), ":1.1", "F3", 8);
        let silent = grabs.grab(Some(&mut sway), ":1.1", "F4", 0);
        let ran = |grabs: &mut Grabs, action: u32, edge: &str| {
            grabs
                .binding_ran(&format!("{COMMAND} {action} {edge}"), 42)
                .into_iter()
                .map(|s| (s.edge, s.action, s.action_mode))
                .collect::<Vec<_>>()
        };
        use Edge::{Activated as A, Deactivated as D};
        assert_eq!(ran(&mut grabs, normal, "press"), [(A, normal, 1)]);
        assert_eq!(ran(&mut grabs, normal, "release"), [(D, normal, 1)]);
        // A release without a press is not signalled.
        assert!(ran(&mut grabs, normal, "release").is_empty());
        // A lost release is signalled before the next press.
        assert_eq!(ran(&mut grabs, normal, "press"), [(A, normal, 1)]);
        assert_eq!(
            ran(&mut grabs, normal, "press"),
            [(D, normal, 1), (A, normal, 1)]
        );
        assert_eq!(ran(&mut grabs, normal, "release"), [(D, normal, 1)]);
        // On the lock screen
        assert!(ran(&mut grabs, normal, "press locked").is_empty());
        assert_eq!(ran(&mut grabs, both, "press locked"), [(A, both, 4)]);
        assert_eq!(ran(&mut grabs, both, "release locked"), [(D, both, 4)]);
        assert_eq!(ran(&mut grabs, both, "press"), [(A, both, 1)]);
        assert!(ran(&mut grabs, locked, "press").is_empty());
        assert_eq!(ran(&mut grabs, locked, "press locked"), [(A, locked, 4)]);
        assert!(ran(&mut grabs, silent, "press").is_empty());
        assert!(ran(&mut grabs, silent, "press locked").is_empty());
        // Other bindings, and grabs that ended
        assert!(grabs.binding_ran("exec foot", 42).is_empty());
        assert!(grabs.binding_ran(power_key::COMMAND, 42).is_empty());
        assert!(grabs.ungrab(Some(&mut sway), ":1.1", normal));
        assert!(ran(&mut grabs, normal, "press").is_empty());
        // The signal goes to the grab's client, with the time given.
        let signals = grabs.binding_ran(&format!("{COMMAND} {both} release"), 7);
        assert_eq!(
            signals,
            [Signal {
                client: ":1.1".into(),
                edge: D,
                action: both,
                timestamp: 7,
                action_mode: 1,
            }]
        );
    }

    #[test]
    fn reads_the_bindings_of_grabs_only() {
        assert_eq!(
            grab_binding(&format!("{COMMAND} 3 press")),
            Some((3, true, false))
        );
        assert_eq!(
            grab_binding(&format!("{COMMAND} 12 release locked")),
            Some((12, false, true))
        );
        assert_eq!(grab_binding(&format!("{COMMAND} x press")), None);
        assert_eq!(grab_binding(&format!("{COMMAND} 3 hold")), None);
        assert_eq!(grab_binding(&format!("{COMMAND} 3 press now")), None);
        assert_eq!(grab_binding(power_key::COMMAND), None);
    }

    #[test]
    fn globs_match_as_the_shell_does() {
        assert!(glob_match("*", "50-keys"));
        assert!(glob_match("5?-k*", "50-keys"));
        assert!(glob_match("[0-9]*", "50-keys"));
        assert!(!glob_match("[!0-9]*", "50-keys"));
        assert!(glob_match("*.conf", "a.conf"));
        assert!(!glob_match("*.conf", "a.conf.bak"));
    }

    #[test]
    fn timestamps_are_monotonic_milliseconds() {
        let a = timestamp();
        thread::sleep(Duration::from_millis(20));
        let b = timestamp();
        assert!(b.wrapping_sub(a) >= 20 && b.wrapping_sub(a) < 1000);
    }
}
