//! Removable-media automount for the sway session, which gnome-flashback
//! provides in the X11 session.
//!
//! Watches the system's volumes and mounts removable ones when they are
//! plugged in, following `org.gnome.desktop.media-handling`: `automount`
//! turns mounting on, and `automount-open` opens each new mount in the
//! default file manager. Encrypted volumes ask for their passphrase through
//! the GNOME system prompter, one drive at a time; a passphrase the user
//! asks to remember is stored in the keyring by gvfs, which uses it on the
//! next plug.
//!
//! Volumes present when the daemon starts, and volumes the user unmounts,
//! are left alone until they are plugged in again.
//!
//! Volumes are tracked by their `GVolume` object. The volume monitor keeps
//! one per plugged-in volume and updates it in place, so it is the one
//! identity that survives unlocking an encrypted volume (its name, uuid and
//! device all change to the unlocked device's). A replug makes a new one.
//!
//! Once a volume plugged in while the daemon runs is mounted, by the daemon
//! or within [`AUTORUN_WINDOW`] of being plugged in by anyone else, what is
//! on it is acted on as Settings' Removable Media page says (see
//! [`autorun`]), once per plug. While the screen is locked that waits for
//! the unlock; the mount itself does not.

use gio::prelude::*;
use gio::{
    AppInfo, AskPasswordFlags, Mount, MountMountFlags, MountOperation, MountOperationResult,
    MountUnmountFlags, PasswordSave, Settings, SettingsSchemaSource, Volume, VolumeMonitor,
};
use glib::g_log;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::autorun::{self, Action, Bar, Choice, Lists};
use crate::prompter::{Bus, PromptAnswer, PromptError, PromptQueue, PromptRequest};
use crate::screensaver;

const MEDIA_SCHEMA: &str = "org.gnome.desktop.media-handling";
const AUTOMOUNT_KEY: &str = "automount";
const AUTOMOUNT_OPEN_KEY: &str = "automount-open";
/// How soon after a volume is plugged in a mount made by someone else (the
/// user, from a file manager) still counts as the plug's, for autorun.
/// Mounts the daemon makes itself always count, however long their
/// passphrase prompt took.
const AUTORUN_WINDOW: Duration = Duration::from_secs(10);
const REMEMBER_CHOICE: &str = "Remember passphrase";
const WRONG_PASSPHRASE_WARNING: &str = "Wrong passphrase, try again";
/// How long a prompt waits for its turn at the prompter, and then for the
/// user's answer.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(300);
/// The volume monitor reports the volumes present at startup a little at a
/// time. They count as present at startup until the list has been stable
/// for this long...
const STARTUP_SETTLE: Duration = Duration::from_millis(300);
/// ...or for at most this long.
const STARTUP_SETTLE_MAX: Duration = Duration::from_secs(5);
const STARTUP_POLL: Duration = Duration::from_millis(50);

#[derive(Default)]
struct State {
    /// Whether the volumes present at startup are all known.
    settled: bool,
    /// Volumes present at startup.
    startup: HashSet<Volume>,
    /// Volumes the user unmounted.
    user_unmounted: HashSet<Volume>,
    /// Volumes with a mount in flight.
    mounting: HashSet<Volume>,
    /// Volumes we are mounting or have mounted but not opened yet: only
    /// these are opened with `automount-open`, once.
    ours: HashSet<Volume>,
    /// Volumes plugged in while the daemon runs, and when, until their
    /// first mount.
    plugged: HashMap<Volume, Instant>,
    /// Mounts waiting for the screen to be unlocked, and whether they are
    /// ours.
    waiting: Vec<(Mount, bool)>,
    /// Mounts that got a folder window.
    opened: HashSet<Mount>,
    /// Ask bars on screen, by number.
    bars: HashMap<u64, AskBar>,
    next_bar: u64,
}

/// An ask bar on screen: for which mount and content type, and the
/// applications its buttons offer.
struct AskBar {
    mount: Mount,
    content_type: String,
    apps: Vec<AppInfo>,
    eject: bool,
    bar: Bar,
}

#[derive(Clone)]
pub struct Automount {
    state: Rc<RefCell<State>>,
    settings: Settings,
    monitor: VolumeMonitor,
    prompts: PromptQueue<Volume>,
}

/// Start automounting, unless GNOME's media-handling settings are missing.
/// Returns at once; volumes found within the first moments count as present
/// at startup.
pub fn start() -> Option<Automount> {
    let schema = SettingsSchemaSource::default().and_then(|s| s.lookup(MEDIA_SCHEMA, true));
    if schema.is_none() {
        g_log!(
            glib::LogLevel::Warning,
            "No {MEDIA_SCHEMA} settings: removable media won't be mounted"
        );
        return None;
    }
    let this = Automount {
        state: Rc::default(),
        settings: Settings::new(MEDIA_SCHEMA),
        monitor: VolumeMonitor::get(),
        prompts: PromptQueue::new(Bus::Session, PROMPT_TIMEOUT),
    };
    this.connect();
    this.settle();
    let locks = screensaver::lock_changes();
    let unlocked = this.clone();
    glib::spawn_future_local(async move {
        while let Ok(locked) = locks.recv().await {
            if !locked {
                unlocked.on_unlocked();
            }
        }
    });
    Some(this)
}

impl Automount {
    fn connect(&self) {
        let this = self.clone();
        self.monitor
            .connect_volume_added(move |_, volume| this.on_volume_added(volume));
        let this = self.clone();
        self.monitor
            .connect_volume_removed(move |_, volume| this.on_volume_removed(volume));
        let this = self.clone();
        self.monitor
            .connect_mount_added(move |_, mount| this.on_mount_added(mount));
        let this = self.clone();
        self.monitor
            .connect_mount_removed(move |_, mount| this.on_mount_removed(mount));
    }

    /// Collect the volumes present at startup from the main loop, until the
    /// list stops changing. A volume added meanwhile counts as one of them.
    fn settle(&self) {
        let started = Instant::now();
        let mut last = self.volumes();
        let mut stable_since = started;
        self.state.borrow_mut().startup.extend(last.iter().cloned());
        let this = self.clone();
        glib::timeout_add_local(STARTUP_POLL, move || {
            let current = this.volumes();
            if current != last {
                last = current.clone();
                stable_since = Instant::now();
            }
            let mut state = this.state.borrow_mut();
            state.startup.extend(current);
            if stable_since.elapsed() >= STARTUP_SETTLE || started.elapsed() >= STARTUP_SETTLE_MAX {
                state.settled = true;
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    fn volumes(&self) -> HashSet<Volume> {
        self.monitor.volumes().into_iter().collect()
    }

    fn automount_on(&self) -> bool {
        self.settings.boolean(AUTOMOUNT_KEY)
    }

    fn present(&self, volume: &Volume) -> bool {
        self.monitor.volumes().contains(volume)
    }

    fn on_volume_added(&self, volume: &Volume) {
        {
            let mut state = self.state.borrow_mut();
            if !state.settled {
                state.startup.insert(volume.clone());
                return;
            }
            if state.startup.contains(volume)
                || state.user_unmounted.contains(volume)
                || state.mounting.contains(volume)
            {
                return;
            }
            state
                .plugged
                .entry(volume.clone())
                .or_insert_with(Instant::now);
        }
        let removable = volume
            .drive()
            .map(|drive| drive.is_removable())
            .unwrap_or(false);
        if self.automount_on()
            && removable
            && volume.should_automount()
            && volume.can_mount()
            && volume.get_mount().is_none()
        {
            self.mount(volume, None);
        }
    }

    fn on_volume_removed(&self, volume: &Volume) {
        {
            let mut state = self.state.borrow_mut();
            state.startup.remove(volume);
            state.user_unmounted.remove(volume);
            state.mounting.remove(volume);
            state.ours.remove(volume);
            state.plugged.remove(volume);
        }
        // Unplugging closes the drive's passphrase prompt.
        self.prompts.cancel(volume);
    }

    fn on_mount_added(&self, mount: &Mount) {
        let Some(volume) = mount.volume() else {
            return;
        };
        // Taken, not just checked: a later mount of the same volume, by
        // hand, is not acted on again.
        let (ours, plugged) = {
            let mut state = self.state.borrow_mut();
            (state.ours.remove(&volume), state.plugged.remove(&volume))
        };
        let fresh = plugged.is_some_and(|since| since.elapsed() <= AUTORUN_WINDOW);
        if !(ours || fresh) || in_hidden_dir(mount) {
            return;
        }
        if screensaver::locked() {
            self.state.borrow_mut().waiting.push((mount.clone(), ours));
            return;
        }
        self.autorun(mount, ours);
    }

    fn on_unlocked(&self) {
        let waiting = std::mem::take(&mut self.state.borrow_mut().waiting);
        for (mount, ours) in waiting {
            if self.mounted(&mount) {
                self.autorun(&mount, ours);
            }
        }
    }

    fn mounted(&self, mount: &Mount) -> bool {
        self.monitor.mounts().contains(mount)
    }

    /// Act on what is on a new mount; `ours` if the daemon mounted it.
    fn autorun(&self, mount: &Mount, ours: bool) {
        if self.settings.boolean(autorun::NEVER_KEY) {
            return;
        }
        let this = self.clone();
        let target = mount.clone();
        mount.guess_content_type(
            false,
            None::<&gio::Cancellable>,
            move |result| match result {
                Ok(types) if this.mounted(&target) => this.autorun_types(&target, ours, &types),
                Ok(_) => {}
                Err(e) => g_log!(
                    glib::LogLevel::Warning,
                    "Cannot tell what is on {}: {e}",
                    target.name()
                ),
            },
        );
    }

    fn autorun_types(&self, mount: &Mount, ours: bool, types: &[glib::GString]) {
        // Nothing recognised: automount-open decides, for our own mounts.
        if types.is_empty() {
            if ours && self.settings.boolean(AUTOMOUNT_OPEN_KEY) {
                self.open_folder(mount);
            }
            return;
        }
        let lists = Lists::read(&self.settings);
        let mut open_folder = false;
        for content_type in types {
            match lists.action(content_type) {
                Action::Nothing => {}
                Action::StartApp => match AppInfo::default_for_type(content_type, false) {
                    Some(app) => autorun::launch(&app, &mount.root()),
                    None => g_log!(
                        glib::LogLevel::Warning,
                        "No application to start for {content_type} on {}",
                        mount.name()
                    ),
                },
                Action::OpenFolder => open_folder = true,
                Action::Ask => self.ask(mount, content_type),
            }
        }
        if open_folder {
            self.open_folder(mount);
        }
    }

    /// Open `mount` in the default file manager, once per mount.
    fn open_folder(&self, mount: &Mount) {
        if !self.state.borrow_mut().opened.insert(mount.clone()) {
            return;
        }
        let uri = mount.root().uri();
        AppInfo::launch_default_for_uri_async(
            &uri.clone(),
            None::<&gio::AppLaunchContext>,
            None::<&gio::Cancellable>,
            move |result| {
                if let Err(e) = result {
                    g_log!(glib::LogLevel::Warning, "Failed to open {uri}: {e}");
                }
            },
        );
    }

    /// Ask what to do with `content_type` on `mount`.
    fn ask(&self, mount: &Mount, content_type: &str) {
        let apps = autorun::handlers(content_type);
        let names: Vec<String> = apps.iter().map(|a| a.name().to_string()).collect();
        let eject = mount.can_eject();
        let args = autorun::prompt_args(
            &autorun::message(content_type, &mount.name()),
            &names,
            eject,
        );
        let id = {
            let mut state = self.state.borrow_mut();
            state.next_bar += 1;
            state.next_bar
        };
        let this = self.clone();
        match autorun::show(Path::new(autorun::PROMPT), &args, move |choice| {
            this.on_answer(id, choice)
        }) {
            Ok(bar) => {
                self.state.borrow_mut().bars.insert(
                    id,
                    AskBar {
                        mount: mount.clone(),
                        content_type: content_type.to_string(),
                        apps,
                        eject,
                        bar,
                    },
                );
            }
            Err(e) => g_log!(
                glib::LogLevel::Warning,
                "Cannot ask what to do with {}: {}: {e}",
                mount.name(),
                autorun::PROMPT
            ),
        }
    }

    fn on_answer(&self, id: u64, choice: Option<Choice>) {
        // A bar withdrawn when its medium went away is not answered.
        let Some(asked) = self.state.borrow_mut().bars.remove(&id) else {
            return;
        };
        let Some(choice) = choice else {
            return;
        };
        let content_type = asked.content_type.as_str();
        if let Some(remember) = choice.remembers() {
            let old = Lists::read(&self.settings);
            let mut lists = old.clone();
            lists.remember(content_type, remember);
            lists.write(&self.settings, &old);
        }
        let root = asked.mount.root();
        match choice {
            Choice::Open(i) => {
                if let Some(app) = asked.apps.get(i) {
                    autorun::launch(app, &root);
                }
            }
            Choice::AlwaysOpen(i) => {
                if let Some(app) = asked.apps.get(i) {
                    if let Err(e) = app.set_as_default_for_type(content_type) {
                        g_log!(
                            glib::LogLevel::Warning,
                            "Cannot make {} the default for {content_type}: {e}",
                            app.name()
                        );
                    }
                    autorun::launch(app, &root);
                }
            }
            Choice::OpenFolder | Choice::AlwaysOpenFolder => self.open_folder(&asked.mount),
            Choice::DoNothing | Choice::AlwaysDoNothing => {}
            Choice::Unmount => unmount(&asked.mount, asked.eject),
        }
    }

    /// Forget a mount that went away, and take its bars off the screen.
    fn forget_mount(&self, mount: &Mount) {
        let bars: Vec<AskBar> = {
            let mut state = self.state.borrow_mut();
            state.waiting.retain(|(m, _)| m != mount);
            state.opened.remove(mount);
            let ids: Vec<u64> = state
                .bars
                .iter()
                .filter(|(_, b)| &b.mount == mount)
                .map(|(id, _)| *id)
                .collect();
            ids.iter().filter_map(|id| state.bars.remove(id)).collect()
        };
        for asked in bars {
            asked.bar.close();
        }
    }

    fn on_mount_removed(&self, mount: &Mount) {
        self.forget_mount(mount);
        let Some(volume) = mount.volume() else {
            return;
        };
        // Unplugged volumes are gone already; one still here was unmounted.
        if self.present(&volume) {
            let mut state = self.state.borrow_mut();
            state.ours.remove(&volume);
            state.user_unmounted.insert(volume);
        }
    }

    /// Mount `volume`. `warning` goes on the passphrase prompt, after a
    /// wrong passphrase.
    fn mount(&self, volume: &Volume, warning: Option<&'static str>) {
        {
            let mut state = self.state.borrow_mut();
            state.mounting.insert(volume.clone());
            // Before the call: mount-added can arrive before its reply.
            state.ours.insert(volume.clone());
        }
        // Whether a passphrase was asked for, whether to ask again, and
        // whether gvfs is done with the operation (so it takes no reply).
        let asked = Rc::new(Cell::new(false));
        let retry = Rc::new(Cell::new(true));
        let done = Rc::new(Cell::new(false));

        let operation = MountOperation::new();
        {
            let this = self.clone();
            let volume = volume.clone();
            let (asked, retry, done) = (asked.clone(), retry.clone(), done.clone());
            operation.connect_ask_password(move |operation, message, _, _, flags| {
                // The default handler answers "unhandled" from an idle
                // callback, before any prompt is answered, which fails the
                // mount. Every ask is answered below.
                glib::signal_stop_emission_by_name(operation, "ask-password");
                asked.set(true);
                if !this.automount_on() {
                    retry.set(false);
                    operation.reply(MountOperationResult::Aborted);
                    return;
                }
                let operation = operation.clone();
                let (retry, done) = (retry.clone(), done.clone());
                this.prompts.ask(
                    volume.clone(),
                    prompt_request(&volume, message, flags, warning),
                    move |answer| {
                        if !done.get() {
                            answer_operation(&operation, &retry, answer);
                        }
                    },
                );
            });
        }
        {
            // gvfs gives up on the operation, as when the drive goes away.
            let this = self.clone();
            let volume = volume.clone();
            let done = done.clone();
            operation.connect_aborted(move |_| {
                done.set(true);
                this.prompts.cancel(&volume);
            });
        }

        let this = self.clone();
        let target = volume.clone();
        volume.mount(
            MountMountFlags::NONE,
            Some(&operation),
            None::<&gio::Cancellable>,
            move |result| {
                done.set(true);
                this.state.borrow_mut().mounting.remove(&target);
                let Err(e) = result else {
                    this.prompts.release(&target);
                    return;
                };
                this.state.borrow_mut().ours.remove(&target);
                // Not worth a warning: a cancelled prompt or an unplugged drive.
                if !e.matches(gio::IOErrorEnum::FailedHandled)
                    && !e.matches(gio::IOErrorEnum::Cancelled)
                {
                    g_log!(glib::LogLevel::Warning, "Mount failed: {}", e.message());
                }
                // A wrong passphrase asks again, unless the user cancelled,
                // the drive is gone or automount was turned off. The drive
                // keeps its turn at the prompt.
                if asked.get() && retry.get() && this.automount_on() && this.present(&target) {
                    this.mount(&target, Some(WRONG_PASSPHRASE_WARNING));
                } else {
                    // Also closes a prompt the failed mount left behind.
                    this.prompts.cancel(&target);
                }
            },
        );
    }
}

/// Whether `mount` is somewhere hidden, in a directory whose name starts
/// with a dot; autorun leaves those alone.
fn in_hidden_dir(mount: &Mount) -> bool {
    mount
        .root()
        .path()
        .is_some_and(|path| path.to_string_lossy().contains("/."))
}

/// Eject or unmount `mount`, as the ask bar offered.
fn unmount(mount: &Mount, eject: bool) {
    let name = mount.name();
    let done = move |result: Result<(), glib::Error>| {
        if let Err(e) = result {
            if !e.matches(gio::IOErrorEnum::FailedHandled) {
                g_log!(glib::LogLevel::Warning, "Cannot unmount {name}: {e}");
            }
        }
    };
    let operation = MountOperation::new();
    if eject {
        mount.eject_with_operation(
            MountUnmountFlags::NONE,
            Some(&operation),
            None::<&gio::Cancellable>,
            done,
        );
    } else {
        mount.unmount_with_operation(
            MountUnmountFlags::NONE,
            Some(&operation),
            None::<&gio::Cancellable>,
            done,
        );
    }
}

/// The prompt for gvfs's passphrase request. gvfs's (translated) message
/// is a line to show in bold and a line naming the drive.
fn prompt_request(
    volume: &Volume,
    message: &str,
    flags: AskPasswordFlags,
    warning: Option<&str>,
) -> PromptRequest {
    let name = volume.name();
    let (message, description) = match message.split_once('\n') {
        Some((first, rest)) => (first.to_string(), rest.to_string()),
        None if !message.is_empty() => (message.to_string(), String::new()),
        None => (
            format!("Enter passphrase to unlock \"{name}\""),
            String::new(),
        ),
    };
    PromptRequest {
        title: format!("Unlock {name}"),
        message,
        description,
        choice_label: flags
            .contains(AskPasswordFlags::SAVING_SUPPORTED)
            .then(|| REMEMBER_CHOICE.to_string()),
        warning: warning.map(str::to_string),
    }
}

/// Answer gvfs's passphrase request.
fn answer_operation(
    operation: &MountOperation,
    retry: &Cell<bool>,
    answer: Result<PromptAnswer, PromptError>,
) {
    match answer {
        Ok(PromptAnswer {
            password: Some(password),
            choice_chosen,
        }) => {
            operation.set_password(Some(&password));
            operation.set_password_save(if choice_chosen {
                PasswordSave::Permanently
            } else {
                PasswordSave::Never
            });
            operation.reply(MountOperationResult::Handled);
        }
        Ok(PromptAnswer { password: None, .. }) | Err(PromptError::Closed) => {
            retry.set(false);
            operation.reply(MountOperationResult::Aborted);
        }
        Err(e) => {
            g_log!(glib::LogLevel::Warning, "Passphrase prompt failed: {e}");
            retry.set(false);
            operation.reply(MountOperationResult::Aborted);
        }
    }
}
