use gio::{prelude::*, Application, ApplicationFlags};
use glib::g_log;
use gsettings_macro::gen_settings;
use idle_warning::{IdleWarning, IdleWarnings, HIBERNATE_WARNING, LOGOUT_WARNING, SUSPEND_WARNING};
use std::{
    cell::Cell,
    error::Error,
    fs,
    mem::ManuallyDrop,
    path::PathBuf,
    process::Command,
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};
use zbus::export::futures_util::future;

mod active_session;
mod backlight;
mod battery;
mod brightness;
mod devices;
mod end_session;
mod idle_monitor;
mod idle_warning;
mod keyboard;
mod logind;
mod monitor_labels;
mod power_key;
mod power_source;
mod profiles;
mod remembered;
mod screensaver;
mod session;
mod sway_link;
mod swayidle;

// Removable-media automount and its passphrase prompts.
mod automount;
mod prompter;
mod secret_exchange;

/// What decides the idle actions besides the settings: the power source
/// (UPower's `OnBattery`), and whether the session is in the background on
/// its seat (another session is active there, see [`active_session`]).
/// gnome-settings-daemon re-arms its idle timers when either changes; here
/// a move between sources, or the session coming to the foreground, starts
/// the idle period of the sleep-inactive action over (see
/// [`IdleState::update`]), and a session in the background arms no idle
/// action at all. Whether a GNOME application inhibits suspend or logging
/// out is checked when the sleep-inactive action is due (see
/// [`sleep_guards`]); the session inhibition bridge has the timers re-armed
/// when that changes on an unlocked screen (see [`crate::session`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IdleContext {
    pub on_battery: bool,
    pub session_inactive: bool,
}

/// Shared idle context plus a way to ask the manager to re-arm the timers.
#[derive(Clone)]
pub struct IdleState {
    context: Rc<Cell<IdleContext>>,
    reload: async_channel::Sender<()>,
    /// Restart both swayidles at the next reload even if their commands
    /// stay the same.
    restart: Rc<Cell<bool>>,
    /// Start the idle period of the sleep-inactive action over at the next
    /// reload, see [`Self::start_idle_period_over`].
    fresh_period: Rc<Cell<bool>>,
    /// The inhibited actions, when an inhibitor came on a locked screen,
    /// for the next reload to take the warning down if they hold the
    /// sleep-inactive action back (see [`Self::request_withdraw_if_held`]).
    held_while_locked: Rc<Cell<Option<u32>>>,
    /// Undo what swayidle's timeouts did, at the next reload.
    wake: Rc<Cell<bool>>,
    /// When a suspend inhibitor went away on a locked screen, for the next
    /// reload to run an overdue sleep-inactive action (see
    /// [`run_overdue_sleep`]).
    overdue_sleep: Rc<Cell<Option<Instant>>>,
    /// When an idle inhibitor went away on a locked screen, for the next
    /// reload to count the sleep-inactive action from then (see
    /// [`sleep_from`]).
    idle_dropped: Rc<Cell<Option<Instant>>>,
    /// The latest such moment the sleep-inactive action counts from: an
    /// earlier count gives way to it.
    sleep_counts_from: Rc<Cell<Option<Instant>>>,
    /// One message per startup step done (see [`STARTUP_STEPS`]).
    startup_steps: async_channel::Receiver<()>,
    startup_steps_tx: async_channel::Sender<()>,
}

impl IdleState {
    fn new(reload: async_channel::Sender<()>) -> Self {
        let (startup_steps_tx, startup_steps) = async_channel::bounded(STARTUP_STEPS);
        Self {
            context: Rc::new(Cell::new(IdleContext::default())),
            reload,
            restart: Rc::new(Cell::new(false)),
            fresh_period: Rc::new(Cell::new(false)),
            held_while_locked: Rc::new(Cell::new(None)),
            wake: Rc::new(Cell::new(false)),
            overdue_sleep: Rc::new(Cell::new(None)),
            idle_dropped: Rc::new(Cell::new(None)),
            sleep_counts_from: Rc::new(Cell::new(None)),
            startup_steps,
            startup_steps_tx,
        }
    }

    /// Report one of the [`STARTUP_STEPS`] done (or given up). Never blocks.
    pub fn startup_step_done(&self) {
        let _ = self.startup_steps_tx.try_send(());
    }

    /// Ask for both swayidles to be restarted, even if their commands stay
    /// the same: their idle countdowns start over, and stopping them runs the
    /// resume command of every timeout that has fired (systemd stops them
    /// with SIGTERM, see [`swayidle`]), which brightens a dimmed screen,
    /// turns the outputs back on and takes the idle-action warning down.
    /// Never blocks.
    pub fn request_restart(&self) {
        self.restart.set(true);
        self.request_reload();
    }

    /// Start the idle period of the sleep-inactive action over, as after
    /// the system resumed: the action and its warning count from now, even
    /// though nothing swayidle runs has changed. Only the swayidle of the
    /// sleep-inactive action is restarted, so the screen's timeouts go on,
    /// and none of their resume commands runs: a dimmed or blanked screen
    /// stays as it is. swayidle itself only starts its count again on
    /// activity. Never blocks.
    pub fn start_idle_period_over(&self) {
        self.fresh_period.set(true);
        self.request_reload();
    }

    /// Whether a fresh idle period was asked for since the last call.
    fn take_fresh_period(&self) -> bool {
        self.fresh_period.replace(false)
    }

    /// Ask for the idle-action warning to come down if `actions` (the
    /// session manager's inhibited actions, after an inhibitor came on a
    /// locked screen) hold the sleep-inactive action back (see
    /// [`holds_back`]). Never blocks.
    pub fn request_withdraw_if_held(&self, actions: u32) {
        self.held_while_locked.set(Some(actions));
        self.request_reload();
    }

    /// Ask for what swayidle's timeouts did to be undone, without restarting
    /// it (see [`wake_cmd`]). Never blocks.
    pub fn request_wake(&self) {
        self.wake.set(true);
        self.request_reload();
    }

    /// Ask for the sleep-inactive action to run if it was already overdue
    /// when a suspend inhibitor went away on a locked screen at `since`,
    /// without restarting swayidle (see [`run_overdue_sleep`]). Never blocks.
    pub fn request_overdue_sleep(&self, since: Instant) {
        self.overdue_sleep.set(Some(since));
        self.request_reload();
    }

    /// Ask for the sleep-inactive action to count from `since`, when an idle
    /// inhibitor went away on a locked screen then, without restarting
    /// swayidle (see [`sleep_from`]). Never blocks.
    pub fn request_sleep_from(&self, since: Instant) {
        self.idle_dropped.set(Some(since));
        self.request_reload();
    }

    pub fn get(&self) -> IdleContext {
        self.context.get()
    }

    /// Ask for a reload; never blocks, see [`request_reload`].
    pub fn request_reload(&self) {
        request_reload(&self.reload);
    }

    /// Change the context, and ask for a reload if it changed. A move
    /// between power sources starts the idle period of the sleep-inactive
    /// action over, even when both sources have the same settings, and so
    /// does the session going to the background or coming back: back in
    /// front, the action and its warning count from then, not from an idle
    /// time gathered while another session was in use.
    pub fn update(&self, f: impl FnOnce(&mut IdleContext)) {
        let old = self.context.get();
        let mut ctx = old;
        f(&mut ctx);
        if ctx != old {
            self.context.set(ctx);
            if ctx.on_battery != old.on_battery || ctx.session_inactive != old.session_inactive {
                self.fresh_period.set(true);
            }
            self.request_reload();
        }
    }
}

struct Manager {
    power_settings: PowerSettings,
    session_settings: Rc<SessionSettings>,
    screensaver_settings: ScreensaverSettings,
    lockdown_settings: LockdownSettings,
    idle: IdleState,
    recv_reload_event: async_channel::Receiver<()>,
    /// When `org.gnome.ScreenSaver` last started the idle count over, which
    /// a failed swayidle restart takes back (see [`SWAYIDLE_SINCE_RESET`])
    idle_reset_at: Arc<AtomicU64>,
}

#[gen_settings(
    file = "org.gnome.settings-daemon.plugins.power.gschema.xml",
    id = "org.gnome.settings-daemon.plugins.power"
)]
pub struct PowerSettings;

#[gen_settings(
    file = "org.gnome.desktop.session.gschema.xml",
    id = "org.gnome.desktop.session"
)]
pub struct SessionSettings;

#[gen_settings(
    file = "org.gnome.desktop.screensaver.gschema.xml",
    id = "org.gnome.desktop.screensaver"
)]
pub struct ScreensaverSettings;

#[gen_settings(
    file = "org.gnome.desktop.lockdown.gschema.xml",
    id = "org.gnome.desktop.lockdown"
)]
pub struct LockdownSettings;

// Added by Ubuntu's gsettings-desktop-schemas; upstream GNOME has no such key.
// It is left out of the schema file above on purpose: gen_settings generates
// accessors from that file at build time, but they read the schema installed
// at run time, and GSettings aborts on a key that schema lacks. So this key is
// read through the underlying gio::Settings after checking it exists.
const LOCK_ON_SUSPEND_KEY: &str = "ubuntu-lock-on-suspend";

impl Manager {
    pub fn new(session_settings: Rc<SessionSettings>, idle_reset_at: Arc<AtomicU64>) -> Self {
        let (send_reload_event, recv_reload_event) = async_channel::bounded(1);
        Self {
            session_settings,
            power_settings: PowerSettings::new(),
            screensaver_settings: ScreensaverSettings::new(),
            lockdown_settings: LockdownSettings::new(),
            idle: IdleState::new(send_reload_event),
            recv_reload_event,
            idle_reset_at,
        }
    }

    pub fn idle_state(&self) -> IdleState {
        self.idle.clone()
    }

    /// Start the idle actions and the link to sway. Every press of the
    /// power key in sway goes to `presses`.
    pub fn run(
        self,
        presses: async_channel::Sender<power_key::KeyPress>,
    ) -> Result<(), Box<dyn Error>> {
        let send_reload_event = self.idle.reload.clone();
        let recv_reload_event = self.recv_reload_event.clone();

        // Look for sway in a thread of its own; it binds the power key on
        // every sway it finds and after every reload, sends the key's
        // presses to `presses`, and asks for a reload whenever sway is found
        // or lost, which starts or stops swayidle.
        let tx_cpy = send_reload_event.clone();
        let link = sway_link::Link::start(presses, move || request_reload(&tx_cpy));

        // Send initial Reload
        request_reload(&send_reload_event);

        let send_reload_cb = || {
            let tx_cpy = send_reload_event.clone();
            move |_: &PowerSettings| request_reload(&tx_cpy)
        };

        self.power_settings
            .connect_idle_brightness_changed(send_reload_cb());
        self.power_settings
            .connect_idle_dim_changed(send_reload_cb());
        self.power_settings
            .connect_sleep_inactive_ac_timeout_changed(send_reload_cb());
        self.power_settings
            .connect_sleep_inactive_ac_type_changed(send_reload_cb());
        self.power_settings
            .connect_sleep_inactive_battery_timeout_changed(send_reload_cb());
        self.power_settings
            .connect_sleep_inactive_battery_type_changed(send_reload_cb());
        let send_screensaver_reload_cb = || {
            let tx_cpy = send_reload_event.clone();
            move |_: &ScreensaverSettings| request_reload(&tx_cpy)
        };
        self.screensaver_settings
            .connect_lock_enabled_changed(send_screensaver_reload_cb());
        self.screensaver_settings
            .connect_lock_delay_changed(send_screensaver_reload_cb());
        let tx_cpy = send_reload_event.clone();
        self.screensaver_settings
            .connect_changed(Some(LOCK_ON_SUSPEND_KEY), move |_, _| {
                request_reload(&tx_cpy)
            });
        let tx_cpy = send_reload_event.clone();
        self.lockdown_settings
            .connect_disable_lock_screen_changed(move |_| request_reload(&tx_cpy));
        self.session_settings
            .connect_idle_delay_changed(move |_| request_reload(&send_reload_event));

        // Two swayidles, each run by a systemd user unit that starts it
        // again when it ends (see the swayidle module): one for the screen
        // (dim, blank, lock and the commands around a sleep cycle), one for
        // the sleep-inactive action and its warning. Each reload writes their
        // config files and restarts one whose config changed, and both when
        // sway was found again; without sway both units are stopped until
        // sway is back. A fresh idle period restarts only the second, so the
        // screen's timeouts go on counting and none of their resume commands
        // runs: a blanked screen stays blank, a dimmed one dimmed.
        //
        // While the session is in the background on its seat, neither
        // swayidle has a timeout: the screen's keeps only the commands
        // around a sleep cycle and logind's lock request, so that the
        // session still locks before the machine sleeps, and the sleep one
        // has nothing to count. Both units keep running rather than being
        // stopped as without sway, as the lock before sleep has to stay.
        // Going to the background and coming back changes both configs, so
        // both swayidles restart then, and the idle period starts afresh in
        // front.
        let mut screen = swayidle::Swayidle::new(swayidle::config_path(), swayidle::restart_unit);
        let mut sleep =
            swayidle::Swayidle::new(swayidle::sleep_config_path(), swayidle::restart_sleep_unit);
        // The id that the sleep swayidle's warning requests carry, written
        // into its config: a new one with every restart, so that the
        // requests of the swayidle stopping (or of one an earlier instance
        // of the daemon left running) are ignored, while a swayidle that
        // systemd starts again on its own keeps it.
        let mut sleep_id = std::process::id();
        // Before any swayidle runs, so that none of its requests is missed.
        let warnings = IdleWarnings::start();
        // The sway the running swayidles belong to
        let mut sway = SwayFollow::default();
        glib::spawn_future_local(async move {
            // Marks left by an earlier daemon's swayidle tell nothing about
            // this one's idle time.
            for mark in [
                IDLE_MARK,
                SLEEP_DUE_MARK,
                WARNING_DUE_MARK,
                SLEEP_HELD_UNTIL,
            ] {
                if let Some(path) = runtime_path(mark) {
                    let _ = fs::remove_file(path);
                }
            }
            self.idle.startup().await;
            while recv_reload_event.recv().await.is_ok() {
                if self.idle.wake.take() {
                    // swayidle let go of its timeouts without running their
                    // resume commands, the warning's among them.
                    warnings.withdraw();
                    run_shell(&wake_cmd(), "turn the screen on").await;
                }
                if let Some(actions) = self.idle.held_while_locked.take() {
                    let sleep = self.sleep_timeout_in_use();
                    if sleep.is_some_and(|s| holds_back(actions, s.action)) {
                        warnings.withdraw();
                    }
                }
                // First, so that an overdue action (below) finds the hold.
                if let Some(since) = self.idle.idle_dropped.take() {
                    self.idle.sleep_counts_from.set(Some(since));
                    if let Some(sleep_timeout) = self.sleep_timeout_in_use() {
                        let (due, hold) = hold_sleep(since, sleep_timeout.timeout);
                        let action = sleep_from_cmd(&sleep_timeout);
                        let warning = sleep_from_warning(&sleep_timeout, &warnings, sleep_id)
                            .map(|(ahead, cmd)| (due - ahead, hold - ahead, cmd));
                        let counts_from = self.idle.sleep_counts_from.clone();
                        glib::spawn_future_local(async move {
                            sleep_from(since, due, hold, warning, &action, &counts_from).await
                        });
                    }
                }
                if let Some(since) = self.idle.overdue_sleep.take() {
                    if let Some(sleep_timeout) = self.sleep_timeout_in_use() {
                        let action = guarded_sleep_cmd(sleep_timeout.action);
                        let warning = overdue_warning(&sleep_timeout, &warnings, sleep_id);
                        glib::spawn_future_local(async move {
                            run_overdue_sleep(since, &action, warning.as_deref()).await
                        });
                    }
                }
                // A session in the background has no sleep-inactive action
                // (see [`Manager::sleep_timeout`]), so the one that
                // [`sleep_from`] still waits to run, counted from before,
                // is dropped too. Back in front, the action counts afresh.
                if self.idle.get().session_inactive {
                    self.idle.sleep_counts_from.set(None);
                }
                // Restarting a swayidle starts its idle count again, so an
                // unchanged config leaves the running one alone (for example
                // after a power-source change with the same action), unless
                // a restart was asked for, or sway was found again. A fresh
                // idle period restarts the sleep-inactive action's swayidle
                // only.
                let restart = self.idle.restart.take();
                let fresh_period = self.idle.take_fresh_period();
                let restart = match sway.step(link.compositor(), restart) {
                    SwayStep::Apply { restart } => restart,
                    SwayStep::Wait => continue,
                    SwayStep::Stop => {
                        // Both swayidles go with their sway, and start again
                        // once it is back (see [`SwayFollow`]). The warning
                        // of the idle period that ends here comes down, and
                        // the requests of the sleep swayidle stopping no
                        // longer count.
                        warnings.end_period();
                        if let Err(e) = screen.stop(swayidle::stop_unit()).await {
                            g_log!(glib::LogLevel::Warning, "Cannot stop swayidle: {e}");
                        }
                        if let Err(e) = sleep.stop(swayidle::stop_sleep_unit()).await {
                            g_log!(
                                glib::LogLevel::Warning,
                                "Cannot stop the swayidle of the sleep-inactive action: {e}"
                            );
                        }
                        continue;
                    }
                };
                let config = swayidle::config(&swayidle_commands(&self.idle_settings()));
                // A restart for a new sway counts as asked for: the old
                // swayidle went, or is going, with its sway.
                if !restart && screen.would_restart(&config, false) {
                    // Its resume commands bring the screen back, but not
                    // the keyboard: the user is not back (see [`keyboard`]).
                    // During an idle period, it tells when the user comes
                    // back until the keyboard's input watch can. A restart
                    // asked for brings the screen back on purpose (see
                    // [`IdleState::request_restart`]), and the keyboard
                    // with it. Only the screen swayidle dims and blanks the
                    // keyboard, so only its restarts count here.
                    if let Some(pid) = swayidle::main_pid().await {
                        keyboard::swayidle_stopping(pid).await;
                    }
                }
                match screen.apply(config, restart).await {
                    Ok(true) => {
                        keyboard::swayidle_started();
                        g_log!(glib::LogLevel::Info, "Swayidle Reloaded")
                    }
                    Ok(false) => {}
                    Err(e) => {
                        g_log!(glib::LogLevel::Warning, "Cannot reload swayidle: {e}");
                        // The swayidle that runs on, if any, is no longer
                        // waiting to be replaced (see [`SWAYIDLE_SINCE_RESET`]).
                        self.idle_reset_at.store(0, Ordering::SeqCst);
                    }
                }
                let sleep_timeout = self.sleep_timeout_in_use();
                let sleep_config = |id| {
                    swayidle::config(&Self::get_sleep_swayidle_commands(
                        sleep_timeout.as_ref(),
                        &warnings.warning_cmd(id),
                        &warnings.close_cmd(id),
                    ))
                };
                // With no sleep-inactive action, its swayidle has nothing to
                // count, and a fresh idle period leaves it alone.
                let fresh_period = fresh_period && sleep_timeout.is_some();
                if !restart && !fresh_period && sleep.in_force(&sleep_config(sleep_id)) {
                    continue;
                }
                // The idle period of the sleep action ends here: systemd stops
                // the old swayidle and starts the new one, so that the new
                // idle period, and the warning and action in it, count from
                // this moment. The warning of the old idle period comes down
                // now, or, if its Notify call has not been answered yet, as
                // soon as it is. The old swayidle's own close request, when it
                // gets to the warning's resume command, carries the old id and
                // is ignored then; it never comes when swayidle has to be
                // killed, nor once an idle inhibitor made it drop the
                // timeouts that had fired (swayidle runs no resume command
                // for those).
                sleep_id = sleep_id.wrapping_add(1);
                warnings.end_period();
                let warning = sleep_timeout.as_ref().and_then(|t| t.warning.as_ref());
                warnings.follow(sleep_id, warning);
                match sleep.apply(sleep_config(sleep_id), true).await {
                    Ok(_) => g_log!(
                        glib::LogLevel::Info,
                        "Swayidle of the sleep-inactive action Reloaded"
                    ),
                    Err(e) => g_log!(
                        glib::LogLevel::Warning,
                        "Cannot reload the swayidle of the sleep-inactive action: {e}"
                    ),
                }
            }
        });

        Ok(())
    }

    /// The settings in force that the screen's swayidle commands are made
    /// from.
    fn idle_settings(&self) -> IdleSettings {
        IdleSettings {
            idle_delay: self.session_settings.idle_delay(),
            idle_dim: self.power_settings.idle_dim(),
            locks: lock_triggers(
                self.screensaver_settings.lock_enabled(),
                self.lock_on_suspend(),
                self.lockdown_settings.disable_lock_screen(),
            ),
            lock_delay: self.screensaver_settings.lock_delay(),
            session_inactive: self.idle.get().session_inactive,
        }
    }

    /// The commands of the swayidle for the sleep-inactive action `sleep`
    /// (None: there is none): its warning, if it has one, and the action
    /// itself, each as its words, as [`swayidle_commands`] gives them.
    ///
    /// The action is held back while a GNOME application inhibits idleness,
    /// locked or not: in the X11 session the idle monitor stops counting
    /// idle time then, so gnome-settings-daemon's sleep timer never fires.
    /// Unlocked, logind's idle lock holds it back too; on a locked screen
    /// only the test here does. When the inhibitor goes away on a locked
    /// screen, the action counts from then (see [`sleep_from`]).
    ///
    /// A suspend or hibernate action is held back while a GNOME application
    /// inhibits suspend: that inhibition holds back automatic suspend only,
    /// so logind's lock for it is weak and explicit requests (power button,
    /// keybinding) still go through. A logout action is held back likewise
    /// while an application inhibits logging out (an editor with unsaved
    /// work). The tests are made when the action is due, so that a change
    /// of these inhibitors needs no new swayidle on a locked screen.
    ///
    /// The warning goes up only if the action would not be held back (see
    /// [`guarded_warning_cmd`]). It comes ahead of the action's own timeout,
    /// which puts it up first with the shortest timeouts, where both fall on
    /// the same second. Both timeouts leave a mark while they have passed
    /// with no input since, for [`sleep_from`] and [`run_overdue_sleep`].
    ///
    /// `warn` and `close` are the warning's requests (see
    /// [`IdleWarnings::warning_cmd`] and [`IdleWarnings::close_cmd`]).
    fn get_sleep_swayidle_commands(
        sleep: Option<&SleepTimeout>,
        warn: &str,
        close: &str,
    ) -> Vec<Vec<String>> {
        let mut commands = Vec::new();
        if let Some(sleep) = sleep {
            if let Some(warning) = sleep.warning.as_ref() {
                let warn = guarded_warning_cmd(sleep, warn);
                let mut warning = Self::get_timeout_cmd(
                    warning.delay,
                    &format!("touch {WARNING_DUE_MARK}; {warn}"),
                );
                warning.append(&mut Self::get_resume_cmd(&format!(
                    "rm -f {WARNING_DUE_MARK}; {close}"
                )));
                commands.push(warning);
            }
            let mut action = Self::get_timeout_cmd(
                sleep.timeout,
                &format!(
                    "touch {SLEEP_DUE_MARK}; {}",
                    guarded_sleep_cmd(sleep.action)
                ),
            );
            let resume = match sleep.resume {
                Some(resume_action) => format!("rm -f {SLEEP_DUE_MARK}; {resume_action}"),
                None => format!("rm -f {SLEEP_DUE_MARK}"),
            };
            action.append(&mut Self::get_resume_cmd(&resume));
            commands.push(action);
        }
        // swayidle (1.9) follows logind's idle lock (`BlockInhibited`) only
        // when it is connected to logind, which it is only with a command
        // for a logind event. Without one, an idle inhibitor on an unlocked
        // screen would not hold the timeouts back, and they would not be
        // armed afresh when it goes away. A lock hook that does nothing
        // connects it, and, unlike the commands around a sleep, takes no
        // inhibitor of its own.
        commands.push(vec!["lock".to_owned(), ":".to_owned()]);
        commands
    }

    /// The sleep-inactive timeout for the current settings and context, see
    /// [`Self::sleep_timeout`].
    fn sleep_timeout_in_use(&self) -> Option<SleepTimeout> {
        Self::sleep_timeout(
            self.idle.get(),
            self.power_settings.sleep_inactive_ac_type(),
            self.power_settings.sleep_inactive_ac_timeout(),
            self.power_settings.sleep_inactive_battery_type(),
            self.power_settings.sleep_inactive_battery_timeout(),
        )
    }

    /// Whether to lock the screen before the system sleeps. Keeps locking
    /// when the installed screensaver schema lacks the Ubuntu key.
    fn lock_on_suspend(&self) -> bool {
        let has_key = self
            .screensaver_settings
            .settings_schema()
            .is_some_and(|schema| schema.has_key(LOCK_ON_SUSPEND_KEY));
        !has_key || self.screensaver_settings.boolean(LOCK_ON_SUSPEND_KEY)
    }

    /// The sleep-inactive timeout swayidle arms. Like gnome-settings-daemon,
    /// only the one of the power source in use is armed; the manager re-arms
    /// the timers when the source changes. None when there is nothing to
    /// arm: the type is nothing, the timeout is 0, which means never, or the
    /// session is in the background on its seat, where a suspend or power
    /// off would act on the machine under the session in use.
    /// What holds the action back is checked when it is due (see
    /// [`Self::get_sleep_swayidle_commands`]).
    ///
    /// Suspend, hibernate and logout come with a warning at half the
    /// timeout, see [`IdleWarning`].
    fn sleep_timeout(
        ctx: IdleContext,
        ac_type: SleepInactiveAcType,
        ac_timeout: i32,
        battery_type: SleepInactiveBatteryType,
        battery_timeout: i32,
    ) -> Option<SleepTimeout> {
        if ctx.session_inactive {
            return None;
        }
        let ((action, resume), texts, timeout) = if ctx.on_battery {
            (
                Self::battery_sleep_cmds(battery_type),
                Self::battery_warning_texts(battery_type),
                battery_timeout,
            )
        } else {
            (
                Self::ac_sleep_cmds(ac_type),
                Self::ac_warning_texts(ac_type),
                ac_timeout,
            )
        };
        let timeout = u32::try_from(timeout).ok().filter(|t| *t > 0)?;
        Some(SleepTimeout {
            timeout,
            action: action?,
            resume,
            warning: texts.map(|(summary, body)| IdleWarning {
                delay: IdleWarning::delay(timeout),
                summary,
                body,
            }),
        })
    }

    /// Commands for the sleep-inactive type on AC: the one to run when the
    /// timeout is hit and, if any, the one to run when the user comes back.
    fn ac_sleep_cmds(action: SleepInactiveAcType) -> (Option<&'static str>, Option<&'static str>) {
        use SleepInactiveAcType::*;
        match action {
            Suspend => (Some("systemctl suspend"), None),
            Hibernate => (Some("systemctl hibernate"), None),
            Blank => (Some(DISPLAY_OFF), Some(DISPLAY_ON)),
            Shutdown => (Some("poweroff"), None),
            Logout => (Some(LOGOUT), None),
            Interactive => (Some(ASK_TO_POWER_OFF), None),
            _ => (None, None),
        }
    }

    /// Commands for the sleep-inactive type on battery, as [`Self::ac_sleep_cmds`].
    fn battery_sleep_cmds(
        action: SleepInactiveBatteryType,
    ) -> (Option<&'static str>, Option<&'static str>) {
        use SleepInactiveBatteryType::*;
        match action {
            Suspend => (Some("systemctl suspend"), None),
            Hibernate => (Some("systemctl hibernate"), None),
            Blank => (Some(DISPLAY_OFF), Some(DISPLAY_ON)),
            Shutdown => (Some("poweroff"), None),
            Logout => (Some(LOGOUT), None),
            Interactive => (Some(ASK_TO_POWER_OFF), None),
            _ => (None, None),
        }
    }

    /// The warning texts for the sleep-inactive type on AC, (summary, body),
    /// or None if it does not warn.
    fn ac_warning_texts(action: SleepInactiveAcType) -> Option<(&'static str, &'static str)> {
        use SleepInactiveAcType::*;
        match action {
            Suspend => Some(SUSPEND_WARNING),
            Hibernate => Some(HIBERNATE_WARNING),
            Logout => Some(LOGOUT_WARNING),
            _ => None,
        }
    }

    /// The warning texts for the sleep-inactive type on battery, as
    /// [`Self::ac_warning_texts`].
    fn battery_warning_texts(
        action: SleepInactiveBatteryType,
    ) -> Option<(&'static str, &'static str)> {
        use SleepInactiveBatteryType::*;
        match action {
            Suspend => Some(SUSPEND_WARNING),
            Hibernate => Some(HIBERNATE_WARNING),
            Logout => Some(LOGOUT_WARNING),
            _ => None,
        }
    }

    fn get_timeout_cmd(timeout: u32, action: &str) -> Vec<String> {
        vec![
            "timeout".to_owned(),
            timeout.to_string(),
            action.to_string(),
        ]
    }

    fn get_resume_cmd(action: &str) -> Vec<String> {
        vec!["resume".to_owned(), action.to_owned()]
    }

    /// Shell command that starts `locker` and waits until it exits, but for
    /// at most `wait` (checked every 100 milliseconds).
    ///
    /// swayidle runs with `-w`, so it waits for every command before it
    /// handles anything else. `gtklock -d` exits as soon as the session is
    /// locked, but a locker that does not daemonize (plain `gtklock`, or
    /// `swaylock` without `-f`, set through `wm.program.lock_sway`) keeps
    /// running until the user unlocks. Waiting for it would stall swayidle
    /// for the whole time the session is locked: the resume and after-resume
    /// commands would not run, so the screen would stay off and dimmed behind
    /// the lock screen.
    ///
    /// The command is a single line, so it can be joined with other commands
    /// by `;`, as in the before-sleep command.
    fn get_lock_cmd(locker: &str, wait: Duration) -> String {
        let checks = wait.as_millis().div_ceil(100);
        format!(
            "{locker} & lock_pid=$!; i=0; \
             while [ $i -lt {checks} ] && kill -0 $lock_pid 2>/dev/null; do \
             sleep 0.1; i=$((i + 1)); done"
        )
    }
}

/// What is done before the first swayidle starts: taking logind's power-key
/// and lid lock, and bringing the session's inhibitor locks in line.
///
/// swayidle (1.9.0) sets itself up with blocking D-Bus calls, and answers
/// some signals with them; a signal that arrives during one waits until the
/// next one comes in, and holds that one back in turn. A change of logind's
/// `BlockInhibited` while swayidle sets itself up could so make it miss the
/// next `PrepareForSleep` or `Lock`: with stay awake on at login, the screen
/// was then not locked and turned off before the sleep. So at startup the
/// locks are taken before swayidle starts, and swayidle finds them in place.
const STARTUP_STEPS: usize = 2;

/// How long the first swayidle waits for the [`STARTUP_STEPS`] at most.
const STARTUP_WAIT: Duration = Duration::from_secs(2);

impl IdleState {
    /// Wait until the [`STARTUP_STEPS`] are done, or for [`STARTUP_WAIT`].
    async fn startup(&self) {
        let steps = async {
            for _ in 0..STARTUP_STEPS {
                if self.startup_steps.recv().await.is_err() {
                    break;
                }
            }
        };
        let steps = std::pin::pin!(steps);
        let _ = future::select(steps, glib::timeout_future(STARTUP_WAIT)).await;
    }
}

/// The settings swayidle's commands are made from (see
/// [`swayidle_commands`]).
#[derive(Debug, PartialEq)]
struct IdleSettings {
    /// `idle-delay` (Screen Blank), in seconds; 0 is never
    idle_delay: u32,
    /// `idle-dim` (Dim Screen); the brightness it dims to, `idle-brightness`,
    /// is applied by [`brightness`]
    idle_dim: bool,
    locks: LockTriggers,
    /// `lock-delay`, seconds from the blank to the idle lock
    lock_delay: u32,
    /// The session is in the background on its seat (see
    /// [`IdleContext::session_inactive`]): no timeout at all
    session_inactive: bool,
}

/// The commands of the swayidle for the screen for `settings`, each as its
/// words:
/// `timeout <seconds> <command> [resume <command>]`, `before-sleep
/// <command>`, `after-resume <command>` and `lock <command>`. Each is a
/// line of swayidle's config file (see [`swayidle::config`]).
///
/// A session in the background on its seat gets no timeout at all, as
/// gnome-settings-daemon arms no idle action in an inactive session: its
/// idle time only grows, as nobody types there, and its dim would set the
/// backlight of the screen in use. It keeps the commands around a sleep
/// cycle and logind's lock request, so that it is locked when the machine
/// sleeps or when every session is locked.
fn swayidle_commands(settings: &IdleSettings) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let lock_screen = Manager::get_lock_cmd(LOCKER, LOCK_WAIT);
    if !settings.session_inactive {
        commands.append(&mut idle_timeouts(settings, &lock_screen));
    }

    let pause_audio = "playerctl -a pause";
    let before_sleep = if settings.locks.before_sleep {
        format!("{DISPLAY_OFF};{lock_screen};{pause_audio};sleep 1")
    } else {
        format!("{DISPLAY_OFF};{pause_audio};sleep 1")
    };
    commands.push(vec!["before-sleep".to_owned(), before_sleep]);
    commands.push(vec!["after-resume".to_owned(), DISPLAY_ON.to_owned()]);
    if settings.locks.on_request {
        commands.push(vec!["lock".to_owned(), lock_screen]);
    }
    commands
}

/// The timeouts of the swayidle for the screen for `settings`, as
/// [`swayidle_commands`] gives them, `lock_screen` being the idle lock's
/// command.
fn idle_timeouts(settings: &IdleSettings, lock_screen: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let times = idle_times(settings.idle_delay, settings.idle_dim);

    // While a GNOME application inhibits idleness, the screen doesn't dim,
    // turn off or lock on the usual idle times. swayidle holds them back
    // itself through logind's idle lock while the screen is unlocked; on a
    // locked screen, where only the locked-screen blanking goes on, they
    // leave themselves out (as does the sleep-inactive action, see
    // [`Manager::get_sleep_swayidle_commands`]). In the background, as
    // gnome-session tells it, nothing runs at all; a session that logind
    // tells is in the background gets none of these timeouts in the first
    // place (see [`swayidle_commands`]). A swayidle that is being restarted
    // to start the idle count over leaves them out too.
    let usual_idle = [
        SESSION_IN_FOREGROUND,
        IDLE_NOT_INHIBITED,
        SWAYIDLE_SINCE_RESET,
    ];

    if let Some(dim_timeout_sec) = times.dim {
        // Dim through org.gnome.Shell.Brightness (see [`brightness`]), which
        // lowers the screen to idle-brightness and brings it back when the
        // user comes back, unless they changed it meanwhile. Undimming an
        // undimmed screen does nothing, so a dim left out above leaves
        // nothing to bring back. The keyboard backlight dims and comes back
        // with the screen (see [`keyboard`]).
        let dim_cmd = only_if(&usual_idle, &idle_dim_cmd());
        let mut dim = Manager::get_timeout_cmd(dim_timeout_sec, &dim_cmd);
        dim.append(&mut Manager::get_resume_cmd(&idle_restore_cmd()));
        commands.push(dim);
    }

    if let Some(display_off_timeout_sec) = times.blank {
        let mut blank = Manager::get_timeout_cmd(
            display_off_timeout_sec,
            &only_if(&usual_idle, &idle_blank_cmd()),
        );
        blank.append(&mut Manager::get_resume_cmd(&idle_unblank_cmd()));
        commands.push(blank);

        // Locked lock-delay seconds after display off
        if settings.locks.idle {
            let lock_timeout_sec = display_off_timeout_sec.saturating_add(settings.lock_delay);
            commands.push(Manager::get_timeout_cmd(
                lock_timeout_sec,
                &only_if(&usual_idle, lock_screen),
            ));
        }
    }

    // While the screen is locked, turn it off soon, whatever idle-delay is
    // set to
    commands.append(&mut blank_while_locked_commands());

    // Whether the user has been idle since a lock, for the fresh-lock blank
    // (see [`blank_fresh_lock`])
    commands.push(idle_mark_command());
    commands
}

/// The idle dim: the screen dims through [`brightness`], and the keyboard
/// backlight dims with it (see [`keyboard`]).
fn idle_dim_cmd() -> String {
    format!(
        "{}; {}",
        brightness::idle_dim_command(true),
        keyboard::idle_command("Dim")
    )
}

/// What undoes the idle dim: the screen and the keyboard backlight come
/// back.
fn idle_restore_cmd() -> String {
    format!(
        "{}; {}",
        brightness::idle_dim_command(false),
        keyboard::idle_command("Restore")
    )
}

/// The idle blank: the outputs and the keyboard backlight go off.
fn idle_off_cmd() -> String {
    format!("{DISPLAY_OFF}; {}", keyboard::idle_command("Off"))
}

/// What undoes the idle blank: the outputs and the keyboard backlight come
/// back.
fn idle_on_cmd() -> String {
    format!("{DISPLAY_ON}; {}", keyboard::idle_command("Restore"))
}

/// The idle blank as swayidle runs it: `org.gnome.ScreenSaver` learns that
/// the outputs go off, which makes the screen saver active (see
/// [`screensaver`]), then [`idle_off_cmd`]. In this order, outputs that are
/// seen off always count as blanked, so `SetActive(false)` or
/// `SimulateUserActivity` right after turns them back on. One that comes in
/// between finds them still on; it restarts swayidle, which then runs this
/// timeout's resume command.
fn idle_blank_cmd() -> String {
    format!(
        "{}; {}",
        screensaver::idle_command("Blanked"),
        idle_off_cmd()
    )
}

/// What undoes the idle blank in swayidle: [`idle_on_cmd`], then
/// `org.gnome.ScreenSaver` learns that the outputs are back.
fn idle_unblank_cmd() -> String {
    format!(
        "{}; {}",
        idle_on_cmd(),
        screensaver::idle_command("Unblanked")
    )
}

#[cfg(test)]
mod swayidle_config_tests {
    use super::{
        blank_while_locked_commands, guarded_sleep_cmd, guarded_warning_cmd, idle_blank_cmd,
        idle_dim_cmd, idle_off_cmd, idle_on_cmd, idle_restore_cmd, idle_unblank_cmd, only_if,
        swayidle, swayidle_commands, IdleContext, IdleSettings, LockTriggers, Manager,
        SleepInactiveAcType, SleepInactiveBatteryType, SleepTimeout, DISPLAY_OFF, DISPLAY_ON,
        IDLE_MARK, IDLE_NOT_INHIBITED, JUST_LOCKED_BLANK_SECS, LOCKED_BLANK_SECS, LOCKER,
        LOCK_WAIT, SESSION_IN_FOREGROUND, SLEEP_DUE_MARK, SWAYIDLE_SINCE_RESET, WARNING_DUE_MARK,
    };

    /// What the usual idle actions are guarded with.
    const USUAL_IDLE: [&str; 3] = [
        SESSION_IN_FOREGROUND,
        IDLE_NOT_INHIBITED,
        SWAYIDLE_SINCE_RESET,
    ];

    /// GNOME's defaults, on AC.
    fn defaults() -> IdleSettings {
        IdleSettings {
            idle_delay: 300,
            idle_dim: true,
            locks: LockTriggers {
                idle: true,
                before_sleep: true,
                on_request: true,
            },
            lock_delay: 0,
            session_inactive: false,
        }
    }

    /// The lines of the screen swayidle's config file for `settings`, each
    /// with its words as swayidle reads them, joined by " | ", and the long
    /// commands written as `<name>`.
    fn config(settings: &IdleSettings) -> Vec<String> {
        let config = swayidle::config(&swayidle_commands(settings));
        named(&config, vec![])
    }

    /// The warning's requests the sleep swayidle's config is made with.
    const WARN: &str = "p='/run/user/1000/fifo'; printf 'warn %s\\n' 7 1<>\"$p\"";
    const CLOSE: &str = "p='/run/user/1000/fifo'; printf 'close %s\\n' 7 1<>\"$p\"";

    /// The lines of the sleep swayidle's config file for `sleep`, as
    /// [`config`] gives them.
    fn sleep_config(sleep: Option<&SleepTimeout>) -> Vec<String> {
        let config = swayidle::config(&Manager::get_sleep_swayidle_commands(sleep, WARN, CLOSE));
        let mut names = vec![(
            format!("rm -f {WARNING_DUE_MARK}; {CLOSE}"),
            "<warning not due>; <close>".to_string(),
        )];
        if let Some(sleep) = sleep {
            names.push((
                format!(
                    "touch {WARNING_DUE_MARK}; {}",
                    guarded_warning_cmd(sleep, WARN)
                ),
                "<warning due, guarded>".into(),
            ));
        }
        named(&config, names)
    }

    /// The lines of swayidle's `config`, as [`config`] gives them, with the
    /// commands in `names` written as their names too.
    fn named(config: &str, mut names: Vec<(String, String)>) -> Vec<String> {
        let lock = Manager::get_lock_cmd(LOCKER, LOCK_WAIT);
        let while_locked = blank_while_locked_commands();
        let [just_locked, locked] = &while_locked[..] else {
            panic!("expected two timeouts while locked");
        };
        assert_eq!(just_locked[4], locked[4]);
        names.extend([
            (only_if(&USUAL_IDLE, &idle_dim_cmd()), "<dim>".to_string()),
            (idle_restore_cmd(), "<restore>".into()),
            (only_if(&USUAL_IDLE, &idle_blank_cmd()), "<idle off>".into()),
            (idle_unblank_cmd(), "<idle on>".into()),
            (only_if(&USUAL_IDLE, &lock), "<idle lock>".into()),
            (just_locked[2].clone(), "<blank if just locked>".into()),
            (locked[2].clone(), "<blank if locked>".into()),
            (locked[4].clone(), "<unblank>".into()),
            (format!("touch {IDLE_MARK}"), "<mark idle>".into()),
            (format!("rm -f {IDLE_MARK}"), "<unmark idle>".into()),
            (format!("rm -f {SLEEP_DUE_MARK}"), "<not due>".into()),
            (
                format!("rm -f {SLEEP_DUE_MARK}; {DISPLAY_ON}"),
                "<not due>; <on>".into(),
            ),
            (lock.clone(), "<lock>".into()),
            (DISPLAY_OFF.to_string(), "<off>".into()),
            (DISPLAY_ON.to_string(), "<on>".into()),
        ]);
        // The sleep-inactive action marks itself due and checks what holds
        // it back.
        for (action, short) in [
            ("systemctl suspend", "systemctl suspend"),
            (DISPLAY_OFF, "<off>"),
        ] {
            names.push((
                format!("touch {SLEEP_DUE_MARK}; {}", guarded_sleep_cmd(action)),
                format!("<due, guarded> {short}"),
            ));
        }
        let name = |word: String| match names.iter().find(|(cmd, _)| *cmd == word) {
            Some((_, name)) => name.clone(),
            // before-sleep joins several commands
            None => word.replace(&lock, "<lock>").replace(DISPLAY_OFF, "<off>"),
        };
        swayidle::split_config(config)
            .into_iter()
            .map(|words| words.into_iter().map(name).collect::<Vec<_>>().join(" | "))
            .collect()
    }

    /// `head`, then the two timeouts that turn the screen off while it is
    /// locked and the one that marks the user idle, which don't depend on
    /// the settings, then `tail`.
    fn lines(head: &[&str], tail: &[&str]) -> Vec<String> {
        let while_locked = [
            format!(
                "timeout | {JUST_LOCKED_BLANK_SECS} | <blank if just locked> | resume | <unblank>"
            ),
            format!("timeout | {LOCKED_BLANK_SECS} | <blank if locked> | resume | <unblank>"),
            format!("timeout | {JUST_LOCKED_BLANK_SECS} | <mark idle> | resume | <unmark idle>"),
        ];
        head.iter()
            .map(|l| l.to_string())
            .chain(while_locked)
            .chain(tail.iter().map(|l| l.to_string()))
            .collect()
    }

    const DIM: &str = "timeout | 150 | <dim> | resume | <restore>";
    const BLANK: &str = "timeout | 300 | <idle off> | resume | <idle on>";
    const IDLE_LOCK: &str = "timeout | 300 | <idle lock>";
    const SUSPEND: &str = "timeout | 1200 | <due, guarded> systemctl suspend | resume | <not due>";
    const LOCK_BEFORE_SLEEP: &str = "before-sleep | <off>;<lock>;playerctl -a pause;sleep 1";
    const BEFORE_SLEEP: &str = "before-sleep | <off>;playerctl -a pause;sleep 1";
    const AFTER_RESUME: &str = "after-resume | <on>";
    const LOCK: &str = "lock | <lock>";
    /// The sleep swayidle's lock hook, which does nothing
    const HOOK: &str = "lock | :";

    #[test]
    fn config_follows_the_idle_times() {
        let tail = [LOCK_BEFORE_SLEEP, AFTER_RESUME, LOCK];
        assert_eq!(config(&defaults()), lines(&[DIM, BLANK, IDLE_LOCK], &tail));
        let dim_off = IdleSettings {
            idle_dim: false,
            ..defaults()
        };
        assert_eq!(config(&dim_off), lines(&[BLANK, IDLE_LOCK], &tail));
        // Half the delay is under 10 s: no dim
        let short = IdleSettings {
            idle_delay: 19,
            ..defaults()
        };
        assert_eq!(
            config(&short),
            lines(
                &[
                    "timeout | 19 | <idle off> | resume | <idle on>",
                    "timeout | 19 | <idle lock>"
                ],
                &tail
            )
        );
        let short = IdleSettings {
            idle_delay: 21,
            ..defaults()
        };
        assert_eq!(
            config(&short),
            lines(
                &[
                    "timeout | 10 | <dim> | resume | <restore>",
                    "timeout | 21 | <idle off> | resume | <idle on>",
                    "timeout | 21 | <idle lock>"
                ],
                &tail
            )
        );
        // Screen Blank Never: dim after 60 s, and no blank or idle lock
        let never = IdleSettings {
            idle_delay: 0,
            ..defaults()
        };
        assert_eq!(
            config(&never),
            lines(&["timeout | 60 | <dim> | resume | <restore>"], &tail)
        );
        let never_dim_off = IdleSettings {
            idle_dim: false,
            ..never
        };
        assert_eq!(config(&never_dim_off), lines(&[], &tail));
    }

    #[test]
    fn config_follows_the_lock_settings() {
        let tail = |before_sleep, lock: &[&'static str]| {
            [&[before_sleep, AFTER_RESUME][..], lock].concat()
        };
        let with = |idle, before_sleep, on_request, lock_delay| IdleSettings {
            locks: LockTriggers {
                idle,
                before_sleep,
                on_request,
            },
            lock_delay,
            ..defaults()
        };
        // The idle lock comes lock-delay seconds after the blank.
        assert_eq!(
            config(&with(true, true, true, 30)),
            lines(
                &[DIM, BLANK, "timeout | 330 | <idle lock>"],
                &tail(LOCK_BEFORE_SLEEP, &[LOCK])
            )
        );
        // lock-enabled off
        assert_eq!(
            config(&with(false, true, true, 0)),
            lines(&[DIM, BLANK], &tail(LOCK_BEFORE_SLEEP, &[LOCK]))
        );
        // ubuntu-lock-on-suspend off
        assert_eq!(
            config(&with(true, false, true, 0)),
            lines(&[DIM, BLANK, IDLE_LOCK], &tail(BEFORE_SLEEP, &[LOCK]))
        );
        // disable-lock-screen: no lock at all, the screen still turns off
        assert_eq!(
            config(&with(false, false, false, 0)),
            lines(&[DIM, BLANK], &tail(BEFORE_SLEEP, &[]))
        );
    }

    #[test]
    fn a_session_in_the_background_gets_no_timeout() {
        let background = |settings| IdleSettings {
            session_inactive: true,
            ..settings
        };
        // No dim, blank, idle lock, locked-screen blank or idle mark: only
        // the lock before a sleep and on logind's request, so that the
        // session is still locked when the machine sleeps.
        assert_eq!(
            config(&background(defaults())),
            [LOCK_BEFORE_SLEEP, AFTER_RESUME, LOCK]
        );
        // Without the locks, only the commands around a sleep cycle.
        let no_locks = IdleSettings {
            locks: LockTriggers {
                idle: false,
                before_sleep: false,
                on_request: false,
            },
            ..defaults()
        };
        assert_eq!(config(&background(no_locks)), [BEFORE_SLEEP, AFTER_RESUME]);
        // Whatever the idle times.
        let never = IdleSettings {
            idle_delay: 0,
            idle_dim: false,
            ..defaults()
        };
        assert_eq!(config(&background(never)), config(&background(defaults())));
    }

    #[test]
    fn going_to_the_background_and_back_restarts_both_swayidles() {
        use std::{cell::Cell, error::Error, fs, rc::Rc};
        let dir = std::env::temp_dir().join(format!(
            "regolith-powerd-test-{}-background-restarts",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        // Stand-ins for the units' restarts, which count them.
        let counter = |count: &Rc<Cell<u32>>| {
            let count = count.clone();
            move || {
                count.set(count.get() + 1);
                std::future::ready(Ok::<(), Box<dyn Error>>(()))
            }
        };
        let (screen_restarts, sleep_restarts) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let mut screen =
            swayidle::Swayidle::new(dir.join("screen.conf"), counter(&screen_restarts));
        let mut sleep = swayidle::Swayidle::new(dir.join("sleep.conf"), counter(&sleep_restarts));
        let context = glib::MainContext::new();
        // What a reload puts in force for the context `ctx`, with GNOME's
        // defaults and an idle suspend after 20 minutes on AC.
        let mut reload = |ctx: IdleContext| {
            let screen_config = swayidle::config(&swayidle_commands(&IdleSettings {
                session_inactive: ctx.session_inactive,
                ..defaults()
            }));
            let sleep_timeout = Manager::sleep_timeout(
                ctx,
                SleepInactiveAcType::Suspend,
                1200,
                SleepInactiveBatteryType::Nothing,
                0,
            );
            let sleep_config = swayidle::config(&Manager::get_sleep_swayidle_commands(
                sleep_timeout.as_ref(),
                WARN,
                CLOSE,
            ));
            context.block_on(async {
                screen.apply(screen_config, false).await.unwrap();
                sleep.apply(sleep_config, false).await.unwrap();
            });
        };
        let front = IdleContext::default();
        let back = IdleContext {
            session_inactive: true,
            ..front
        };
        reload(front);
        assert_eq!((screen_restarts.get(), sleep_restarts.get()), (1, 1));
        // Another reload in front keeps both counting.
        reload(front);
        assert_eq!((screen_restarts.get(), sleep_restarts.get()), (1, 1));
        // To the background: both restart without their timeouts; the
        // stopping sleep swayidle takes its warning down.
        reload(back);
        assert_eq!((screen_restarts.get(), sleep_restarts.get()), (2, 2));
        assert!(!fs::read_to_string(dir.join("screen.conf"))
            .unwrap()
            .contains("timeout"));
        assert!(!fs::read_to_string(dir.join("sleep.conf"))
            .unwrap()
            .contains("timeout"));
        reload(back);
        assert_eq!((screen_restarts.get(), sleep_restarts.get()), (2, 2));
        // Back in front: both restart, so the idle period starts afresh.
        reload(front);
        assert_eq!((screen_restarts.get(), sleep_restarts.get()), (3, 3));
        assert!(fs::read_to_string(dir.join("sleep.conf"))
            .unwrap()
            .contains("systemctl suspend"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_follows_the_sleep_action() {
        // The sleep-inactive action has a swayidle of its own, so the
        // screen's config is the same whatever the action is (see above).
        let blank = SleepTimeout {
            timeout: 600,
            action: DISPLAY_OFF,
            resume: Some(DISPLAY_ON),
            warning: None,
        };
        assert_eq!(
            sleep_config(Some(&blank)),
            [
                "timeout | 600 | <due, guarded> <off> | resume | <not due>; <on>",
                HOOK
            ]
        );
        // Suspend warns at half the timeout first.
        let suspend = Manager::sleep_timeout(
            IdleContext::default(),
            SleepInactiveAcType::Suspend,
            1200,
            SleepInactiveBatteryType::Nothing,
            0,
        );
        assert_eq!(
            sleep_config(suspend.as_ref()),
            [
                "timeout | 600 | <warning due, guarded> | resume | <warning not due>; <close>",
                SUSPEND,
                HOOK
            ]
        );
        // Nothing to do: only the lock hook
        assert_eq!(sleep_config(None), [HOOK]);
    }

    #[test]
    fn config_dims_through_set_dimming() {
        let commands = swayidle_commands(&defaults());
        assert_eq!(commands[0][2], only_if(&USUAL_IDLE, &idle_dim_cmd()));
        assert_eq!(commands[0][4], idle_restore_cmd());
        assert_eq!(config(&defaults())[0], DIM);
        // Every command is a single line of the config file.
        let text = swayidle::config(&commands);
        assert_eq!(
            text.lines().filter(|l| !l.starts_with('#')).count(),
            commands.len()
        );
    }

    /// The keyboard backlight dims, goes off and comes back with the screen
    /// (see [`crate::keyboard`]).
    #[test]
    fn the_keyboard_follows_the_idle_dim_and_blank() {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};
        let dir = std::env::temp_dir().join(format!(
            "regolith-powerd-test-{}-keyboard-idle",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            bin.join("busctl"),
            "#!/bin/sh\n\
             [ \"$1 $2 $3 $4 $5\" = \"--user call org.gnome.SettingsDaemon.Power \
             /org/regolith/powerd/KeyboardIdle org.regolith.powerd.KeyboardIdle\" ] || exit 2\n\
             shift 5\necho keyboard \"$*\" >> \"$XDG_RUNTIME_DIR/calls\"\n",
        )
        .unwrap();
        for tool in ["gdbus", "swaymsg"] {
            fs::write(
                bin.join(tool),
                format!("#!/bin/sh\necho {tool} \"$*\" >> \"$XDG_RUNTIME_DIR/calls\"\n"),
            )
            .unwrap();
        }
        for f in ["busctl", "gdbus", "swaymsg"] {
            fs::set_permissions(bin.join(f), fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Run as swayidle does, through `sh -c`.
        let run = |cmd: &str| {
            let _ = fs::remove_file(dir.join("calls"));
            let status = Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("XDG_RUNTIME_DIR", &dir)
                .status()
                .unwrap();
            assert!(status.success(), "{cmd}");
            fs::read_to_string(dir.join("calls")).unwrap_or_default()
        };
        let set_dimming = |on: bool| {
            format!(
                "gdbus call --session --dest org.gnome.Shell.Brightness \
                 --object-path /org/gnome/Shell/Brightness \
                 --method org.gnome.Shell.Brightness.SetDimming {on}\n"
            )
        };
        assert_eq!(
            run(&idle_dim_cmd()),
            format!("{}keyboard Dim\n", set_dimming(true))
        );
        assert_eq!(
            run(&idle_restore_cmd()),
            format!("{}keyboard Restore\n", set_dimming(false))
        );
        assert_eq!(
            run(&idle_off_cmd()),
            "swaymsg output * dpms off\nkeyboard Off\n"
        );
        assert_eq!(
            run(&idle_on_cmd()),
            "swaymsg output * dpms on\nkeyboard Restore\n"
        );
        // A failing call leaves the screen commands' outcome alone.
        fs::write(bin.join("busctl"), "#!/bin/sh\nexit 1\n").unwrap();
        assert_eq!(run(&idle_off_cmd()), "swaymsg output * dpms off\n");
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// What both swayidles have to do at a reload, for the sway the link to
/// sway has then (see [`SwayFollow::step`]).
#[derive(Debug, PartialEq, Eq)]
enum SwayStep {
    /// Sway was lost: stop both units, so that systemd does not keep
    /// starting swayidles that would only fail, or follow a sway that no
    /// longer answers.
    Stop,
    /// Sway is still away, and both units are stopped already.
    Wait,
    /// Sway is there: apply both configs, and restart both units if
    /// `restart` (asked for, or a new sway: the old swayidles went, or are
    /// going, with theirs). A restart of the sleep swayidle takes a new
    /// warning id, as every one does.
    Apply { restart: bool },
}

/// The sway the running swayidles belong to.
#[derive(Default)]
struct SwayFollow {
    current: Option<sway_link::Compositor>,
    /// Whether the swayidles were stopped since sway was last lost
    stopped: bool,
}

impl SwayFollow {
    /// The step for the sway the link has `now`, with a restart asked for
    /// or not.
    fn step(&mut self, now: Option<sway_link::Compositor>, restart: bool) -> SwayStep {
        let restart = restart || now != self.current;
        self.current = now;
        if self.current.is_none() {
            if self.stopped {
                return SwayStep::Wait;
            }
            self.stopped = true;
            return SwayStep::Stop;
        }
        self.stopped = false;
        SwayStep::Apply { restart }
    }
}

#[cfg(test)]
mod sway_follow_tests {
    use super::{sway_link, SwayFollow, SwayStep};
    use std::path::PathBuf;

    fn sway(socket: &str, generation: u64) -> Option<sway_link::Compositor> {
        Some(sway_link::Compositor {
            target: sway_link::Target {
                socket: PathBuf::from(socket),
                display: Some("wayland-1".into()),
            },
            generation,
        })
    }

    #[test]
    fn both_swayidles_stop_without_sway_and_restart_for_each_new_sway() {
        let mut follow = SwayFollow::default();
        // No sway at start: stopped once, then left alone.
        assert_eq!(follow.step(None, false), SwayStep::Stop);
        assert_eq!(follow.step(None, true), SwayStep::Wait);
        // Sway found: both start, even with the same configs.
        let first = sway("/run/user/1000/sway-ipc.1.sock", 1);
        assert_eq!(
            follow.step(first.clone(), false),
            SwayStep::Apply { restart: true }
        );
        // The same sway: only a restart asked for restarts.
        assert_eq!(
            follow.step(first.clone(), false),
            SwayStep::Apply { restart: false }
        );
        assert_eq!(
            follow.step(first.clone(), true),
            SwayStep::Apply { restart: true }
        );
        // Lost: both stopped, once, and started again when it is back.
        assert_eq!(follow.step(None, false), SwayStep::Stop);
        assert_eq!(follow.step(None, false), SwayStep::Wait);
        assert_eq!(
            follow.step(first.clone(), false),
            SwayStep::Apply { restart: true }
        );
        // A new sway at the same socket, found without a loss in between,
        // and another socket: restarted too.
        let again = sway("/run/user/1000/sway-ipc.1.sock", 2);
        assert_eq!(
            follow.step(again.clone(), false),
            SwayStep::Apply { restart: true }
        );
        let other = sway("/run/user/1000/sway-ipc.2.sock", 3);
        assert_eq!(follow.step(other, false), SwayStep::Apply { restart: true });
        // Lost again after that: stopped again.
        assert_eq!(follow.step(None, false), SwayStep::Stop);
    }
}

/// Ask [`Manager::run`] to bring the swayidles in line with the current
/// settings.
///
/// Never blocks. The receiver runs on this same main context, so waiting
/// for room in the channel would wait forever: GSettings emits one `changed`
/// signal per key from a single dispatch, and a change of two keys at once
/// (`gsettings reset-recursively`, `dconf load`) used to hang the daemon on
/// the second one. A reload already queued covers this one, as the settings
/// are read when the reload runs.
fn request_reload(reload: &async_channel::Sender<()>) {
    let _ = reload.try_send(());
}

#[cfg(test)]
mod reload_tests {
    use super::{request_reload, IdleState};
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn a_power_source_move_a_resume_or_the_foreground_starts_the_idle_period_over() {
        let (send, recv) = async_channel::bounded(1);
        let idle = IdleState::new(send);
        // A restart is no fresh period of its own (it restarts both
        // swayidles anyway).
        idle.request_restart();
        assert_eq!(recv.try_recv(), Ok(()));
        assert!(!idle.take_fresh_period());
        assert!(idle.restart.take());
        // A source move is, once.
        idle.update(|c| c.on_battery = true);
        assert_eq!(recv.try_recv(), Ok(()));
        assert!(idle.take_fresh_period());
        assert!(!idle.take_fresh_period());
        // The same source again is no change at all.
        idle.update(|c| c.on_battery = true);
        assert!(recv.try_recv().is_err());
        assert!(!idle.take_fresh_period());
        idle.update(|c| c.on_battery = false);
        assert_eq!(recv.try_recv(), Ok(()));
        assert!(idle.take_fresh_period());
        // The session coming back to the foreground is, and so is going to
        // the background (its sleep swayidle then has nothing to count).
        idle.update(|c| c.session_inactive = true);
        assert_eq!(recv.try_recv(), Ok(()));
        assert!(idle.take_fresh_period());
        idle.update(|c| c.session_inactive = true);
        assert!(recv.try_recv().is_err());
        assert!(!idle.take_fresh_period());
        idle.update(|c| c.session_inactive = false);
        assert_eq!(recv.try_recv(), Ok(()));
        assert!(idle.take_fresh_period());
        assert!(!idle.restart.get());
        // A resume (or a logout inhibitor change, unlocked) is too.
        idle.start_idle_period_over();
        assert_eq!(recv.try_recv(), Ok(()));
        assert!(idle.take_fresh_period());
        assert!(!idle.restart.get());
    }

    #[test]
    fn an_inhibitor_on_a_locked_screen_asks_to_check_the_warning() {
        let (send, recv) = async_channel::bounded(1);
        let idle = IdleState::new(send);
        idle.request_withdraw_if_held(8);
        assert_eq!(recv.try_recv(), Ok(()));
        // The latest inhibited actions count.
        idle.request_withdraw_if_held(4);
        assert_eq!(idle.held_while_locked.take(), Some(4));
        assert_eq!(idle.held_while_locked.take(), None);
        assert!(!idle.take_fresh_period());
    }

    #[test]
    fn reload_requests_never_block_and_coalesce() {
        let (send, recv) = async_channel::bounded(1);
        // Nothing reads the channel meanwhile, as when the requests come
        // from signal handlers on the receiver's own main context.
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..3 {
                request_reload(&send);
            }
            done.send(send).unwrap();
        });
        let send = finished
            .recv_timeout(Duration::from_secs(5))
            .expect("a reload request blocked");
        // One reload is queued; it covers all three requests.
        assert_eq!(recv.try_recv(), Ok(()));
        assert!(recv.try_recv().is_err());
        // Once it has been taken, the next request queues a new one.
        request_reload(&send);
        assert_eq!(recv.try_recv(), Ok(()));
    }
}

/// The interactive idle action: ask gnome-session to power off, which asks
/// the user first through the end-session dialog, as gnome-settings-daemon
/// does. gnome-session answers the call only once the session ends or the
/// user cancels, and swayidle waits for its commands, so no answer is
/// waited for.
const ASK_TO_POWER_OFF: &str = "busctl --user --expect-reply=no call \
     org.gnome.SessionManager /org/gnome/SessionManager \
     org.gnome.SessionManager Shutdown";

/// The logout idle action.
const LOGOUT: &str = "gnome-session-quit --no-prompt";

#[cfg(test)]
mod interactive_tests {
    use super::ASK_TO_POWER_OFF;
    use std::process::Command;

    #[test]
    fn interactive_asks_the_session_to_power_off_without_waiting() {
        // busctl stands in as a shell function that prints its arguments,
        // each in brackets.
        let busctl = "busctl() { for arg in \"$@\"; do printf '[%s]' \"$arg\"; done; }\n";
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("{busctl}{ASK_TO_POWER_OFF}"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "[--user][--expect-reply=no][call][org.gnome.SessionManager]\
             [/org/gnome/SessionManager][org.gnome.SessionManager][Shutdown]"
        );
    }
}

/// Turn every output off and on again. swayidle runs its commands through
/// `sh -c` in powerd's working directory (the home directory), so the `*`
/// has to be quoted, or the shell replaces it with the file names there.
const DISPLAY_OFF: &str = "swaymsg output '*' dpms off";
const DISPLAY_ON: &str = "swaymsg output '*' dpms on";

/// Shell command that undoes what swayidle's timeouts did: it restores the
/// brightness from before a dim, turns the outputs on and brings the
/// keyboard backlight back (see [`keyboard`]), as gnome-settings-daemon
/// does when it goes back to its normal idle mode.
///
/// Run when an idle inhibitor holds idleness back again, say after an
/// unlock. swayidle then lets go of its timeouts without running their
/// resume commands, and won't see the input that would have run them; so
/// the idle marks go too. Restarting it instead would run them, but would
/// leave a moment in which no swayidle follows logind, and a sleep then
/// would go without the before-sleep commands.
fn wake_cmd() -> String {
    format!(
        "{}; rm -f \"{LOCKED_BLANK_MARK}\" {IDLE_MARK} {SLEEP_DUE_MARK} {WARNING_DUE_MARK} \
         \"{SLEEP_HELD_UNTIL}\"; {DISPLAY_ON}; {}; {}",
        brightness::idle_dim_command(false),
        keyboard::idle_command("Restore"),
        screensaver::idle_command("Unblanked")
    )
}

/// Run the shell command `cmd` and reap it, waiting for at most 5 seconds.
/// `what` it does goes into the warning if it cannot start.
async fn run_shell(cmd: &str, what: &str) {
    let mut child = match Command::new("sh").arg("-c").arg(cmd).spawn() {
        Ok(child) => child,
        Err(e) => {
            g_log!(glib::LogLevel::Warning, "Cannot {what}: {e}");
            return;
        }
    };
    for _ in 0..50 {
        match child.try_wait() {
            Ok(None) => glib::timeout_future(Duration::from_millis(100)).await,
            _ => return,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Shell command that prints the session manager's property `$name` as
/// busctl does (`b true`, `u 8`), waiting for an answer for 2 seconds at
/// most; nothing without one.
macro_rules! session_manager_property {
    ($name:literal) => {
        concat!(
            "timeout 2 busctl --user get-property org.gnome.SessionManager ",
            "/org/gnome/SessionManager org.gnome.SessionManager ",
            $name,
            " 2>/dev/null"
        )
    };
}

/// Shell test: no GNOME application inhibits the actions of bit `$bit` of
/// the session manager's `InhibitedActions`. Without a session manager to ask,
/// or an answer in time, none does.
macro_rules! not_inhibited {
    ($bit:literal) => {
        concat!(
            "{ a=$(",
            session_manager_property!("InhibitedActions"),
            ") && a=${a#u } && [ \"$a\" -eq \"$a\" ] 2>/dev/null || a=0; ",
            "[ $((a & ",
            $bit,
            ")) -eq 0 ]; }"
        )
    };
}

/// Shell test: `SessionIsActive` does not read false. No session manager to
/// ask, or no answer within 2 seconds, counts as active.
const SESSION_IN_FOREGROUND: &str = concat!(
    "[ \"$(",
    session_manager_property!("SessionIsActive"),
    ")\" != \"b false\" ]"
);

/// Shell test: no GNOME application inhibits idleness (the idle bit, 8).
const IDLE_NOT_INHIBITED: &str = not_inhibited!(8);

/// Shell test: no GNOME application inhibits suspend (the suspend bit, 4).
const SUSPEND_NOT_INHIBITED: &str = not_inhibited!(4);

/// Shell test: no GNOME application inhibits logging out (the logout bit, 1).
const LOGOUT_NOT_INHIBITED: &str = not_inhibited!(1);

/// Whether `action` suspends or hibernates the machine.
fn suspends(action: &str) -> bool {
    matches!(action, "systemctl suspend" | "systemctl hibernate")
}

/// Shell test: the swayidle that runs the command, the shell's parent (it
/// runs with `-w`, so it starts the shell itself), started no earlier than
/// the last time `SetActive(false)` or `SimulateUserActivity` started the
/// idle count over on an unlocked screen. One started before then is being
/// restarted for it, and its timeouts count from before it: until it is
/// gone, they must not dim, blank or lock. `org.gnome.ScreenSaver` answers
/// from its memory, given the swayidle's start time (clock ticks since
/// boot, from /proc), so a reset is seen as soon as the call that made it
/// returns. Without an answer the command runs, as before.
const SWAYIDLE_SINCE_RESET: &str = concat!(
    "{ s=$(sed 's/.*) //' /proc/$PPID/stat 2>/dev/null | cut -d' ' -f20); ",
    "[ \"$(timeout 2 busctl --user call org.gnome.ScreenSaver /org/regolith/powerd/ScreenSaverIdle ",
    "org.regolith.powerd.ScreenSaverIdle Current t \"${s:-0}\" 2>/dev/null)\" != \"b false\" ]; }"
);

/// What holds the sleep-inactive `action` back, as shell tests: a session
/// in the background, an idle inhibitor (locked or not), with `held` the
/// hold [`sleep_from`] sets, for suspend and hibernate a suspend inhibitor,
/// and for logout a logout inhibitor.
fn sleep_guards(action: &str, held: bool) -> Vec<&'static str> {
    let mut tests = vec![SESSION_IN_FOREGROUND, IDLE_NOT_INHIBITED];
    if held {
        tests.push(SLEEP_NOT_HELD);
    }
    if suspends(action) {
        tests.push(SUSPEND_NOT_INHIBITED);
    }
    if action == LOGOUT {
        tests.push(LOGOUT_NOT_INHIBITED);
    }
    tests
}

/// Whether the session manager's inhibited `actions` hold the sleep-inactive
/// `action` back, as the inhibitor tests of [`sleep_guards`] do.
fn holds_back(actions: u32, action: &str) -> bool {
    use session::{INHIBIT_IDLE, INHIBIT_LOGOUT, INHIBIT_SUSPEND};
    actions & INHIBIT_IDLE != 0
        || (suspends(action) && actions & INHIBIT_SUSPEND != 0)
        || (action == LOGOUT && actions & INHIBIT_LOGOUT != 0)
}

/// The sleep-inactive `action` as swayidle runs it, with what holds it back
/// (see [`sleep_guards`]) checked first. A single line.
fn guarded_sleep_cmd(action: &str) -> String {
    only_if(&sleep_guards(action, true), action)
}

/// The sleep-inactive action as [`sleep_from`] runs it: the hold it set
/// itself (see [`SLEEP_NOT_HELD`]) is left out.
fn sleep_from_cmd(sleep: &SleepTimeout) -> String {
    only_if(&sleep_guards(sleep.action, false), sleep.action)
}

/// How many seconds the warning of `sleep` goes up before the action, if
/// it has one.
fn warning_ahead(sleep: &SleepTimeout) -> Option<u32> {
    let warning = sleep.warning.as_ref()?;
    Some(sleep.timeout.saturating_sub(warning.delay))
}

/// The warning request `warn` for the sleep-inactive action `sleep`, with
/// what would hold the action back checked first: the warning goes up only
/// if the action would run. A hold set by [`sleep_from`] holds it back until
/// as long before the held action as the warning's own lead (see
/// [`sleep_not_held_for`]). A single line.
fn guarded_warning_cmd(sleep: &SleepTimeout, warn: &str) -> String {
    let hold = sleep_not_held_for(warning_ahead(sleep).unwrap_or(0));
    let mut tests: Vec<&str> = sleep_guards(sleep.action, false);
    tests.push(hold.as_str());
    only_if(&tests, warn)
}

/// The warning [`sleep_from`] puts up for the swayidle of `sleep` with the
/// id `swayidle`, as (its lead on the action, the guarded command), if the
/// action warns. Like the action there, it leaves the hold out.
fn sleep_from_warning(
    sleep: &SleepTimeout,
    warnings: &IdleWarnings,
    swayidle: u32,
) -> Option<(Duration, String)> {
    let ahead = warning_ahead(sleep)?;
    let warn = only_if(
        &sleep_guards(sleep.action, false),
        &warnings.warning_cmd(swayidle),
    );
    Some((Duration::from_secs(ahead.into()), warn))
}

/// The warning [`run_overdue_sleep`] puts up for the swayidle of `sleep`
/// with the id `swayidle`, guarded as swayidle's own, if the action warns.
fn overdue_warning(sleep: &SleepTimeout, warnings: &IdleWarnings, swayidle: u32) -> Option<String> {
    sleep.warning.as_ref()?;
    Some(guarded_warning_cmd(sleep, &warnings.warning_cmd(swayidle)))
}

/// [`SLEEP_HELD_UNTIL`], for `concat!`.
macro_rules! sleep_held_until {
    () => {
        "$XDG_RUNTIME_DIR/regolith-powerd-sleep-held-until"
    };
}

/// Holds the sleep-inactive action back until the time in it (whole
/// seconds since the epoch), see [`sleep_from`].
const SLEEP_HELD_UNTIL: &str = sleep_held_until!();

/// Shell test: [`SLEEP_HELD_UNTIL`] holds no time still to come.
const SLEEP_NOT_HELD: &str = concat!(
    "! { h=$(cat \"",
    sleep_held_until!(),
    "\" 2>/dev/null) && [ \"$h\" -eq \"$h\" ] 2>/dev/null ",
    "&& [ \"$(date +%s)\" -lt \"$h\" ]; }"
);

/// Shell test: [`SLEEP_HELD_UNTIL`] holds no time more than `ahead` seconds
/// to come (with 0, as [`SLEEP_NOT_HELD`]).
fn sleep_not_held_for(ahead: u32) -> String {
    format!(
        "! {{ h=$(cat \"{SLEEP_HELD_UNTIL}\" 2>/dev/null) && [ \"$h\" -eq \"$h\" ] 2>/dev/null \
         && [ \"$(($(date +%s) + {ahead}))\" -lt \"$h\" ]; }}"
    )
}

/// Shell command that runs `cmd` only if every one of the shell `tests` holds.
/// It is a single line if `cmd` is.
fn only_if(tests: &[&str], cmd: &str) -> String {
    format!("if {}; then {cmd}; fi", tests.join(" && "))
}

#[cfg(test)]
mod session_guard_tests {
    use super::{
        only_if, sleep_guards, sleep_not_held_for, IDLE_NOT_INHIBITED, LOGOUT,
        SESSION_IN_FOREGROUND, SLEEP_NOT_HELD,
    };
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    /// Run `only_if(tests, "echo ran")` through `sh -c`, as swayidle does,
    /// with a stand-in busctl that answers for `org.gnome.SessionManager`
    /// with `active` and `actions` (None: the session manager is not on the
    /// bus), and `XDG_RUNTIME_DIR` holding the sleep hold `held_until` (if
    /// any). Returns whether the command ran.
    fn runs(
        name: &str,
        tests: &[&str],
        active: bool,
        actions: Option<&str>,
        held_until: Option<&str>,
    ) -> bool {
        let dir = std::env::temp_dir().join(format!(
            "regolith-powerd-test-{}-guard-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let busctl = match actions {
            None => "#!/bin/sh\necho 'Failed to get property' >&2\nexit 1\n".to_string(),
            Some(actions) => format!(
                "#!/bin/sh\n\
                 [ \"$1 $2 $3 $4 $5\" = \"--user get-property org.gnome.SessionManager /org/gnome/SessionManager org.gnome.SessionManager\" ] || exit 2\n\
                 case $6 in SessionIsActive) echo 'b {active}';; InhibitedActions) echo '{actions}';; *) exit 2;; esac\n"
            ),
        };
        fs::write(dir.join("busctl"), busctl).unwrap();
        fs::set_permissions(dir.join("busctl"), fs::Permissions::from_mode(0o755)).unwrap();
        if let Some(held_until) = held_until {
            fs::write(dir.join("regolith-powerd-sleep-held-until"), held_until).unwrap();
        }
        let output = Command::new("sh")
            .arg("-c")
            .arg(only_if(tests, "echo ran"))
            .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
            .env("XDG_RUNTIME_DIR", &dir)
            .output()
            .unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).trim() == "ran"
    }

    #[test]
    fn session_tests_ask_the_session_manager() {
        let usual = [SESSION_IN_FOREGROUND, IDLE_NOT_INHIBITED];
        let foreground = [SESSION_IN_FOREGROUND];
        let sleep = sleep_guards("poweroff", false);
        let suspend = sleep_guards("systemctl suspend", false);
        // (tests, session active, InhibitedActions, runs)
        type Case<'a> = (&'a [&'a str], bool, Option<&'a str>, bool);
        let cases: [Case; 20] = [
            (&usual, true, Some("u 0"), true),
            (&usual, true, Some("u 4"), true),
            // logging out is not idleness
            (&usual, true, Some("u 1"), true),
            (&usual, true, Some("u 8"), false),
            (&usual, true, Some("u 12"), false),
            (&usual, false, Some("u 0"), false),
            // Nothing to ask: as without inhibitors, in the foreground
            (&usual, true, None, true),
            (&usual, true, Some("garbage"), true),
            (&foreground, true, Some("u 8"), true),
            (&foreground, false, Some("u 0"), false),
            (&foreground, false, None, true),
            // The sleep-inactive action: held back by an idle inhibitor
            (&sleep, true, Some("u 0"), true),
            (&sleep, true, Some("u 4"), true),
            (&sleep, true, Some("u 8"), false),
            (&sleep, false, Some("u 0"), false),
            // Suspend and hibernate: also held back by a suspend inhibitor
            (&suspend, true, Some("u 0"), true),
            (&suspend, true, Some("u 4"), false),
            (&suspend, true, Some("u 8"), false),
            (&suspend, true, Some("u 12"), false),
            (&suspend, true, None, true),
        ];
        for (i, (tests, active, actions, ran)) in cases.into_iter().enumerate() {
            assert_eq!(
                runs(&i.to_string(), tests, active, actions, None),
                ran,
                "case {i}: active {active}, InhibitedActions {actions:?}"
            );
        }
    }

    #[test]
    fn idle_logout_is_held_back_by_a_logout_inhibitor() {
        let logout = sleep_guards(LOGOUT, false);
        let suspend = sleep_guards("systemctl suspend", false);
        type Case<'a> = (&'a [&'a str], bool, Option<&'a str>, bool);
        let cases: [Case; 9] = [
            (&logout, true, Some("u 0"), true),
            (&logout, true, Some("u 1"), false),
            (&logout, true, Some("u 9"), false),
            (&logout, true, Some("u 8"), false),
            // A suspend inhibitor does not hold back a logout
            (&logout, true, Some("u 4"), true),
            (&logout, false, Some("u 0"), false),
            (&logout, true, None, true),
            // nor a logout inhibitor a suspend
            (&suspend, true, Some("u 1"), true),
            (&suspend, true, Some("u 5"), false),
        ];
        for (i, (tests, active, actions, ran)) in cases.into_iter().enumerate() {
            assert_eq!(
                runs(&format!("logout-{i}"), tests, active, actions, None),
                ran,
                "case {i}: active {active}, InhibitedActions {actions:?}"
            );
        }
    }

    #[test]
    fn the_warning_is_held_as_long_before_the_held_action_as_its_lead() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let held = |name: &str, ahead: u32, until: Option<String>| {
            let test = sleep_not_held_for(ahead);
            !runs(name, &[test.as_str()], true, Some("u 0"), until.as_deref())
        };
        // The action is held for 60 s more; a warning 10 s ahead of it for
        // 50 s more, and one 70 s ahead of it not at all.
        let until = Some(format!("{}\n", now + 60));
        assert!(held("lead-10", 10, until.clone()));
        assert!(!held("lead-70", 70, until.clone()));
        // With no lead, as the action's own hold.
        assert!(held("lead-0", 0, until));
        assert!(!held("lead-past", 0, Some(format!("{}\n", now - 1))));
        assert!(!held("lead-none", 10, None));
        assert!(!held("lead-garbage", 10, Some("soon\n".into())));
        let cmd = only_if(&[sleep_not_held_for(5).as_str()], "true");
        assert!(!cmd.contains('\n'));
    }

    #[test]
    fn the_sleep_hold_holds_until_its_time() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let held = |name: &str, until: Option<String>| {
            !runs(name, &[SLEEP_NOT_HELD], true, Some("u 0"), until.as_deref())
        };
        assert!(held("future", Some(format!("{}\n", now + 60))));
        assert!(!held("past", Some(format!("{}\n", now - 1))));
        assert!(!held("none", None));
        assert!(!held("garbage", Some("soon\n".into())));
        // swayidle runs the action guarded with the hold; the daemon's own
        // count from the inhibitor's drop leaves its hold out.
        assert!(sleep_guards("poweroff", true).contains(&SLEEP_NOT_HELD));
        assert!(!sleep_guards("poweroff", false).contains(&SLEEP_NOT_HELD));
    }

    #[test]
    fn wake_undoes_the_dim_and_the_blanks() {
        use super::wake_cmd;
        let dir =
            std::env::temp_dir().join(format!("regolith-powerd-test-{}-wake", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for tool in ["gdbus", "swaymsg"] {
            fs::write(
                bin.join(tool),
                format!("#!/bin/sh\necho {tool} \"$*\" >> \"$XDG_RUNTIME_DIR/calls\"\n"),
            )
            .unwrap();
            fs::set_permissions(bin.join(tool), fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The keyboard backlight's idle calls.
        fs::write(
            bin.join("busctl"),
            "#!/bin/sh\n\
             [ \"$1 $2 $3 $4 $5\" = \"--user call org.gnome.SettingsDaemon.Power \
             /org/regolith/powerd/KeyboardIdle org.regolith.powerd.KeyboardIdle\" ] || exit 2\n\
             echo keyboard \"$6\" >> \"$XDG_RUNTIME_DIR/calls\"\n",
        )
        .unwrap();
        fs::set_permissions(bin.join("busctl"), fs::Permissions::from_mode(0o755)).unwrap();
        let run = || {
            let _ = fs::remove_file(dir.join("calls"));
            let status = Command::new("sh")
                .arg("-c")
                .arg(wake_cmd())
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("XDG_RUNTIME_DIR", &dir)
                .status()
                .unwrap();
            assert!(status.success());
            fs::read_to_string(dir.join("calls")).unwrap()
        };
        let undim = "gdbus call --session --dest org.gnome.Shell.Brightness \
                     --object-path /org/gnome/Shell/Brightness \
                     --method org.gnome.Shell.Brightness.SetDimming false\n";
        // Dimmed and blanked on the locked screen: both undone.
        fs::write(dir.join("regolith-powerd-locked-blank"), "").unwrap();
        fs::write(dir.join("regolith-powerd-idle"), "").unwrap();
        fs::write(dir.join("regolith-powerd-sleep-due"), "").unwrap();
        fs::write(dir.join("regolith-powerd-warning-due"), "").unwrap();
        fs::write(dir.join("regolith-powerd-sleep-held-until"), "1\n").unwrap();
        assert_eq!(
            run(),
            format!("{undim}swaymsg output * dpms on\nkeyboard Restore\n")
        );
        assert!(!dir.join("regolith-powerd-locked-blank").exists());
        assert!(!dir.join("regolith-powerd-idle").exists());
        assert!(!dir.join("regolith-powerd-sleep-due").exists());
        assert!(!dir.join("regolith-powerd-warning-due").exists());
        assert!(!dir.join("regolith-powerd-sleep-held-until").exists());
        // Nothing left: undimming an undimmed screen does nothing, the
        // outputs just go on, and the keyboard keeps its level (see
        // [`crate::keyboard`]).
        assert_eq!(
            run(),
            format!("{undim}swaymsg output * dpms on\nkeyboard Restore\n")
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The shell's parent here is this test process, standing in for
    /// swayidle: its start time goes to `org.gnome.ScreenSaver`, whose answer
    /// decides; without an answer the command runs.
    #[test]
    fn a_swayidle_from_before_the_idle_reset_does_nothing() {
        use super::SWAYIDLE_SINCE_RESET;
        let dir = std::env::temp_dir().join(format!(
            "regolith-powerd-test-{}-idle-reset",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        let after_comm = stat.rsplit_once(") ").unwrap().1;
        let started: u64 = after_comm.split(' ').nth(19).unwrap().parse().unwrap();
        // A stand-in busctl that logs its arguments and answers $ANSWER
        // (nothing: the service is not there).
        fs::write(
            dir.join("busctl"),
            "#!/bin/sh\necho \"$*\" >> \"$LOG\"\n\
             [ -n \"$ANSWER\" ] || exit 1\necho \"$ANSWER\"\n",
        )
        .unwrap();
        fs::set_permissions(dir.join("busctl"), fs::Permissions::from_mode(0o755)).unwrap();
        let log = dir.join("calls");
        let runs = |answer: &str| {
            let _ = fs::remove_file(&log);
            let output = Command::new("sh")
                .arg("-c")
                .arg(only_if(&[SWAYIDLE_SINCE_RESET], "echo ran"))
                .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
                .env("ANSWER", answer)
                .env("LOG", &log)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                fs::read_to_string(&log).unwrap(),
                format!(
                    "--user call org.gnome.ScreenSaver /org/regolith/powerd/ScreenSaverIdle \
                     org.regolith.powerd.ScreenSaverIdle Current t {started}\n"
                )
            );
            String::from_utf8_lossy(&output.stdout).trim() == "ran"
        };
        assert!(runs("b true"));
        assert!(!runs("b false"));
        assert!(runs(""));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn guarded_commands_stay_single_lines() {
        let cmd = only_if(&[SESSION_IN_FOREGROUND, IDLE_NOT_INHIBITED], "true");
        assert!(!cmd.contains('\n'));
        let status = Command::new("sh")
            .args(["-n", "-c", &format!("true;{cmd};true")])
            .status()
            .unwrap();
        assert!(status.success(), "{cmd}");
    }
}

#[cfg(test)]
mod display_cmd_tests {
    use super::{Manager, SleepInactiveAcType, SleepInactiveBatteryType, DISPLAY_OFF, DISPLAY_ON};
    use std::{fs, process::Command};

    /// Run `cmd` the way swayidle does (`sh -c`), from a directory that
    /// holds files, as the home directory does, with `swaymsg` replaced by a
    /// shell function that prints its arguments. Returns what it printed.
    fn swaymsg_args(name: &str, cmd: &str) -> String {
        let dir = std::env::temp_dir().join(format!(
            "regolith-powerd-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Desktop")).unwrap();
        fs::create_dir_all(dir.join("Documents")).unwrap();
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("swaymsg() {{ echo \"$@\"; }}\n{cmd}"))
            .current_dir(&dir)
            .output()
            .unwrap();
        fs::remove_dir_all(&dir).unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn blank_turns_every_output_off_and_on() {
        let cmds = [
            Manager::ac_sleep_cmds(SleepInactiveAcType::Blank),
            Manager::battery_sleep_cmds(SleepInactiveBatteryType::Blank),
        ];
        for (off, on) in cmds {
            assert_eq!(swaymsg_args("blank", off.unwrap()), "output * dpms off");
            assert_eq!(swaymsg_args("blank", on.unwrap()), "output * dpms on");
        }
    }

    #[test]
    fn display_off_and_on_turn_every_output_off_and_on() {
        assert_eq!(swaymsg_args("display", DISPLAY_OFF), "output * dpms off");
        assert_eq!(swaymsg_args("display", DISPLAY_ON), "output * dpms on");
    }
}

/// Idle seconds after which the outputs turn off while the screen is locked
/// (gnome-settings-daemon's `SCREENSAVER_TIMEOUT_BLANK`).
const LOCKED_BLANK_SECS: u32 = 30;

/// Idle seconds after which the outputs turn off when the screen was locked
/// after the user's last input (the lock key, or the lid).
pub(crate) const JUST_LOCKED_BLANK_SECS: u32 = 5;

/// Present while the user has been idle for [`JUST_LOCKED_BLANK_SECS`] or
/// more (see [`idle_mark_command`]).
const IDLE_MARK: &str = "$XDG_RUNTIME_DIR/regolith-powerd-idle";

/// Present while the sleep-inactive timeout has passed with no input since.
const SLEEP_DUE_MARK: &str = "$XDG_RUNTIME_DIR/regolith-powerd-sleep-due";

/// Present while the timeout of the sleep-inactive action's warning has
/// passed with no input since.
const WARNING_DUE_MARK: &str = "$XDG_RUNTIME_DIR/regolith-powerd-warning-due";

/// The file a `$XDG_RUNTIME_DIR/...` path of the shell commands names here.
fn runtime_path(shell_path: &str) -> Option<PathBuf> {
    let name = shell_path.strip_prefix("$XDG_RUNTIME_DIR/")?;
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(name))
}

/// Whether the mark `shell_path` is present and was made no later than
/// `at`: the user has been idle since then at least.
fn marked_since(shell_path: &str, at: Instant) -> bool {
    let made = runtime_path(shell_path)
        .and_then(|path| fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok());
    let at = SystemTime::now().checked_sub(at.elapsed());
    matches!((made, at), (Some(made), Some(at)) if made <= at)
}

/// The swayidle timeout that keeps [`IDLE_MARK`] while the user is idle.
fn idle_mark_command() -> Vec<String> {
    let mut command =
        Manager::get_timeout_cmd(JUST_LOCKED_BLANK_SECS, &format!("touch {IDLE_MARK}"));
    command.append(&mut Manager::get_resume_cmd(&format!("rm -f {IDLE_MARK}")));
    command
}

/// Turn the outputs off on a screen locked at `locked_since` while an idle
/// inhibitor is held, [`JUST_LOCKED_BLANK_SECS`] after the lock, when the
/// user has not come back since: the session gathers no idle time while
/// idleness is held back, so the lock screen starts from the lock.
///
/// swayidle does this itself when its idle count starts at the lock (see
/// [`blank_while_locked_commands`]). It cannot when the user had been idle for a
/// while before the lock and the stay-awake request only came afterwards:
/// its short timeout has passed by then, and it only has one idle count,
/// which the sleep-inactive action has to keep.
pub(crate) async fn blank_fresh_lock(locked_since: Instant) {
    let since_lock = locked_since + Duration::from_secs(JUST_LOCKED_BLANK_SECS.into());
    let blanked = runtime_path(LOCKED_BLANK_MARK).is_some_and(|path| path.exists());
    if !blanked && marked_since(IDLE_MARK, since_lock) {
        run_shell(&blank_while_locked_cmd(None), "turn the screen off").await;
    }
}

/// Run the sleep-inactive `action` now, when a suspend inhibitor went away
/// on a locked screen at `since` and the timeout had passed already with no
/// input since: the action was held back when it was due, and swayidle
/// won't run it again before the next input. When the timeout has not
/// passed yet, swayidle runs it when it does, with nothing holding it back
/// any more, so the action keeps the deadline it had.
///
/// Restarting swayidle for the change instead, as on an unlocked screen,
/// would turn the outputs on and start the lock screen's delays over.
///
/// Likewise the action's `warning` (the guarded command), if it has one,
/// goes up now when its own timeout had passed already with no input since,
/// and the action is not overdue yet: the warning was held back when it was
/// due, and the action would otherwise come without one.
async fn run_overdue_sleep(since: Instant, action: &str, warning: Option<&str>) {
    if marked_since(SLEEP_DUE_MARK, since) {
        run_shell(action, "run the sleep-inactive action").await;
    } else if let Some(warning) = warning {
        if marked_since(WARNING_DUE_MARK, since) {
            run_shell(warning, "warn of the sleep-inactive action").await;
        }
    }
}

/// Hold the sleep-inactive action back until `timeout` seconds after
/// `since`, when an idle inhibitor went away on a locked screen then (see
/// [`sleep_from`]). Returns that deadline and the hold written to
/// [`SLEEP_HELD_UNTIL`]: the deadline's whole second.
fn hold_sleep(since: Instant, timeout: u32) -> (SystemTime, SystemTime) {
    let at = SystemTime::now()
        .checked_sub(since.elapsed())
        .unwrap_or_else(SystemTime::now);
    let due = at + Duration::from_secs(timeout.into());
    let secs = due
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if let Some(path) = runtime_path(SLEEP_HELD_UNTIL) {
        if let Err(e) = fs::write(&path, format!("{secs}\n")) {
            g_log!(
                glib::LogLevel::Warning,
                "Cannot hold the sleep-inactive action back: {e}"
            );
        }
    }
    (due, SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

/// Run the sleep-inactive `action` (guarded, see [`Manager::sleep_from_cmd`])
/// at `due`, `timeout` seconds after an idle inhibitor went away on a locked
/// screen at `since`, as the X11 session counts idle time from that moment:
/// unless the user came back meanwhile, or a later such moment took over in
/// `counts_from`.
///
/// swayidle keeps its own count from the last input. Its timeout may have
/// passed already (the action was held back then) or may come before `due`;
/// [`SLEEP_HELD_UNTIL`] holds the action back until `hold`, `due`'s whole
/// second. A mark from a timeout that swayidle held back, made before
/// `hold` and not removed by input since, means no input since `since`: the
/// action runs here. A timeout after `hold` (after input since `since`, or
/// within the last second before `due`) runs it in swayidle.
///
/// The action's `warning`, if it has one, goes up the same way at its own
/// time before `due`: (that time, its hold, the guarded command). swayidle's
/// warning timeout is held back until then by the same hold (see
/// [`guarded_warning_cmd`]), and leaves [`WARNING_DUE_MARK`].
async fn sleep_from(
    since: Instant,
    due: SystemTime,
    hold: SystemTime,
    warning: Option<(SystemTime, SystemTime, String)>,
    action: &str,
    counts_from: &Cell<Option<Instant>>,
) {
    if let Some((warn_at, warn_hold, warn)) = warning {
        glib::timeout_future(
            warn_at
                .duration_since(SystemTime::now())
                .unwrap_or_default(),
        )
        .await;
        if counts_from.get() == Some(since) && made_before(WARNING_DUE_MARK, warn_hold) {
            run_shell(&warn, "warn of the sleep-inactive action").await;
        }
    }
    glib::timeout_future(due.duration_since(SystemTime::now()).unwrap_or_default()).await;
    if counts_from.get() == Some(since) && made_before(SLEEP_DUE_MARK, hold) {
        run_shell(action, "run the sleep-inactive action").await;
    }
}

/// Whether the mark `shell_path` is present and was made before `at`.
fn made_before(shell_path: &str, at: SystemTime) -> bool {
    runtime_path(shell_path)
        .and_then(|path| fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
        .is_some_and(|made| made < at)
}

/// Marks that the outputs were turned off by [`blank_while_locked_commands`], so
/// that only then does coming back turn them on.
const LOCKED_BLANK_MARK: &str = "$XDG_RUNTIME_DIR/regolith-powerd-locked-blank";

/// swayidle timeouts that turn the outputs off while the screen is locked,
/// as gnome-settings-daemon does in the X11 session: soon after the screen
/// is locked ([`JUST_LOCKED_BLANK_SECS`] of idle time, if it was locked
/// after the last input), and after [`LOCKED_BLANK_SECS`] of idle time when
/// the user woke the lock screen and left it again.
///
/// The lock key and the lid close start the lock screen directly, not
/// through swayidle, and the idle timeouts count from the last key press.
/// So after Super+Escape the outputs stayed on until idle-delay + 5 seconds
/// (more than 5 minutes by default), and never with Screen Blank set to
/// Never.
///
/// Whether and since when the screen is locked comes from
/// `org.gnome.ScreenSaver`, which this daemon provides (see
/// [`screensaver`]). When the outputs were not turned off here, coming back
/// leaves them alone, so it doesn't turn on an output that something else
/// turned off. The keyboard backlight goes off and comes back with the
/// outputs (see [`keyboard`]).
fn blank_while_locked_commands() -> Vec<Vec<String>> {
    [
        // Locked for no longer than the user has been idle
        (JUST_LOCKED_BLANK_SECS, Some(JUST_LOCKED_BLANK_SECS)),
        (LOCKED_BLANK_SECS, None),
    ]
    .into_iter()
    .map(|(timeout, locked_for_at_most)| {
        let mut command =
            Manager::get_timeout_cmd(timeout, &blank_while_locked_cmd(locked_for_at_most));
        command.append(&mut Manager::get_resume_cmd(&locked_unblank_cmd()));
        command
    })
    .collect()
}

/// Shell command that turns the outputs back on if
/// [`blank_while_locked_commands`] turned them off, and only then.
fn locked_unblank_cmd() -> String {
    format!(
        "if [ -e \"{LOCKED_BLANK_MARK}\" ]; then rm -f \"{LOCKED_BLANK_MARK}\"; {DISPLAY_ON}; {}; fi",
        keyboard::idle_command("Restore")
    )
}

/// Shell command for `SetActive(false)` and `SimulateUserActivity` (see
/// [`screensaver`]), except when they undo the screen saver's own blank on
/// an unlocked screen: the outputs come back on whatever turned them off, as
/// input would bring them back, and the mark of
/// [`blank_while_locked_commands`] goes. Nothing else is sure to turn them
/// on: on a locked screen swayidle isn't restarted, and on an unlocked one
/// its restart runs a resume only for a timeout that fired. It doesn't
/// depend on the mark, which is made only after the outputs are off: a call
/// that comes in between would otherwise leave them off.
fn forced_wake_cmd() -> String {
    format!(
        "rm -f \"{LOCKED_BLANK_MARK}\"; {DISPLAY_ON}; {}",
        keyboard::idle_command("Restore")
    )
}

/// Shell command that turns the outputs off if the screen is locked and,
/// with `locked_for_at_most`, has been locked for no more seconds than that.
/// A session in the background leaves them alone.
fn blank_while_locked_cmd(locked_for_at_most: Option<u32>) -> String {
    const CALL: &str =
        "busctl --user call org.gnome.ScreenSaver /org/gnome/ScreenSaver org.gnome.ScreenSaver";
    let recently = match locked_for_at_most {
        Some(secs) => {
            format!(" && t=$({CALL} GetActiveTime 2>/dev/null) && [ \"${{t#u }}\" -le {secs} ]")
        }
        None => String::new(),
    };
    format!(
        "if {SESSION_IN_FOREGROUND} && [ \"$({CALL} GetActive 2>/dev/null)\" = \"b true\" ]{recently}; then \
         {DISPLAY_OFF} && touch \"{LOCKED_BLANK_MARK}\"; {}; fi",
        keyboard::idle_command("Off")
    )
}

#[cfg(test)]
mod blank_while_locked_tests {
    use super::{blank_while_locked_commands, JUST_LOCKED_BLANK_SECS, LOCKED_BLANK_SECS};
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    /// The swayidle commands as (timeout, command, resume command).
    fn timeouts() -> Vec<(u32, String, String)> {
        blank_while_locked_commands()
            .iter()
            .map(|c| {
                assert_eq!(c.len(), 5);
                assert_eq!((c[0].as_str(), c[3].as_str()), ("timeout", "resume"));
                (c[1].parse().unwrap(), c[2].clone(), c[4].clone())
            })
            .collect()
    }

    /// Run `cmd` through `sh -c`, as swayidle does, with a stand-in busctl
    /// that answers as `org.gnome.ScreenSaver` does when `locked_for` is the
    /// number of seconds the screen has been locked (None: not locked, or
    /// with `no_service`, not on the bus), and a stand-in swaymsg. Returns
    /// the swaymsg calls and the keyboard backlight's idle calls.
    fn run(
        dir: &std::path::Path,
        cmd: &str,
        locked_for: Option<u32>,
        no_service: bool,
    ) -> Vec<String> {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let busctl = if no_service {
            "#!/bin/sh\necho 'Call failed: The name is not activatable' >&2\nexit 1\n".to_string()
        } else {
            let (active, time) = match locked_for {
                Some(t) => ("true", t),
                None => ("false", 0),
            };
            format!(
                "#!/bin/sh\n\
                 if [ \"$1 $2 $3\" = \"--user call org.gnome.SettingsDaemon.Power\" ]; then echo \"keyboard $6\" >> \"$XDG_RUNTIME_DIR/swaymsg.log\"; exit 0; fi\n\
                 [ \"$1 $2 $3 $4 $5\" = \"--user call org.gnome.ScreenSaver /org/gnome/ScreenSaver org.gnome.ScreenSaver\" ] || exit 2\n\
                 case $6 in GetActive) echo 'b {active}';; GetActiveTime) echo 'u {time}';; *) exit 2;; esac\n"
            )
        };
        fs::write(bin.join("busctl"), busctl).unwrap();
        fs::write(
            bin.join("swaymsg"),
            "#!/bin/sh\necho \"$*\" >> \"$XDG_RUNTIME_DIR/swaymsg.log\"\n",
        )
        .unwrap();
        for f in ["busctl", "swaymsg"] {
            fs::set_permissions(bin.join(f), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let log = dir.join("swaymsg.log");
        let _ = fs::remove_file(&log);
        let status = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("XDG_RUNTIME_DIR", dir)
            .status()
            .unwrap();
        assert!(status.success(), "{cmd}");
        fs::read_to_string(&log)
            .map(|l| l.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    #[test]
    fn outputs_turn_off_while_locked_and_on_when_the_user_comes_back() {
        let dir = std::env::temp_dir().join(format!(
            "regolith-powerd-test-{}-locked-blank",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let timeouts = timeouts();
        let secs: Vec<u32> = timeouts.iter().map(|t| t.0).collect();
        assert_eq!(secs, [JUST_LOCKED_BLANK_SECS, LOCKED_BLANK_SECS]);
        let (just_locked, locked) = (&timeouts[0], &timeouts[1]);
        // The keyboard backlight goes off and comes back with the outputs.
        let off = vec!["output * dpms off".to_string(), "keyboard Off".to_string()];
        let on = vec![
            "output * dpms on".to_string(),
            "keyboard Restore".to_string(),
        ];
        let none: Vec<String> = Vec::new();

        // (timeout, locked for, outputs turned off)
        let cases = [
            (just_locked, None, false),
            // Locked by the last input: the lock key, or the lid
            (just_locked, Some(0), true),
            (just_locked, Some(JUST_LOCKED_BLANK_SECS), true),
            // The user woke the lock screen and left it again
            (just_locked, Some(JUST_LOCKED_BLANK_SECS + 1), false),
            (just_locked, Some(600), false),
            (locked, None, false),
            (locked, Some(0), true),
            (locked, Some(600), true),
        ];
        for ((secs, cmd, resume), locked_for, blanks) in cases {
            let what = format!("{secs} s idle, locked for {locked_for:?}");
            assert_eq!(
                run(&dir, cmd, locked_for, false),
                if blanks { off.clone() } else { none.clone() },
                "{what}"
            );
            // Coming back turns the outputs on only if they were turned off
            // here, and only once.
            assert_eq!(
                run(&dir, resume, locked_for, false),
                if blanks { on.clone() } else { none.clone() },
                "{what}, back"
            );
            assert_eq!(
                run(&dir, resume, locked_for, false),
                none,
                "{what}, back again"
            );
        }

        // Without org.gnome.ScreenSaver on the bus nothing happens.
        for (_, cmd, resume) in [just_locked, locked] {
            assert_eq!(run(&dir, cmd, None, true), none);
            assert_eq!(run(&dir, resume, None, true), none);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A wake request turns the outputs on whether or not the lock-screen
    /// blank has left its mark yet, and takes the mark; also once the screen
    /// was unlocked with no input since that blank.
    #[test]
    fn a_wake_does_not_wait_for_the_mark() {
        use super::forced_wake_cmd;
        let dir = std::env::temp_dir().join(format!(
            "regolith-powerd-test-{}-locked-wake",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let on = ["output * dpms on", "keyboard Restore"];
        let mark = dir.join("regolith-powerd-locked-blank");
        // Turned off, mark not made yet
        assert_eq!(run(&dir, &forced_wake_cmd(), Some(5), false), on);
        // Mark made
        fs::write(&mark, "").unwrap();
        assert_eq!(run(&dir, &forced_wake_cmd(), Some(5), false), on);
        assert!(!mark.exists());
        // Unlocked since, the mark still there
        fs::write(&mark, "").unwrap();
        assert_eq!(run(&dir, &forced_wake_cmd(), None, false), on);
        assert!(!mark.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// How long a lock command may take before swayidle carries on (the same
/// limit as regolith-sway-clamshell's lock before sleep).
const LOCK_WAIT: Duration = Duration::from_millis(5000);

/// When swayidle locks the screen.
#[derive(Debug, PartialEq)]
struct LockTriggers {
    /// lock-delay seconds after the screen turns off when idle
    idle: bool,
    /// before the system sleeps
    before_sleep: bool,
    /// on logind's `Lock` signal (`loginctl lock-session`, or `Lock` on
    /// `org.gnome.ScreenSaver`)
    on_request: bool,
}

/// When to lock, from the screensaver settings `lock-enabled` and
/// `ubuntu-lock-on-suspend` and the lockdown setting `disable-lock-screen`.
///
/// `disable-lock-screen` keeps the screen from being locked at all, as
/// gnome-flashback and GNOME Shell do: no lock when idle, before sleep or on
/// request. The screen still turns off. `lock-enabled` only turns off the
/// idle lock.
fn lock_triggers(
    lock_enabled: bool,
    lock_on_suspend: bool,
    lock_screen_disabled: bool,
) -> LockTriggers {
    LockTriggers {
        idle: lock_enabled && !lock_screen_disabled,
        before_sleep: lock_on_suspend && !lock_screen_disabled,
        on_request: !lock_screen_disabled,
    }
}

#[cfg(test)]
mod lock_trigger_tests {
    use super::{lock_triggers, LockTriggers};

    #[test]
    fn lock_triggers_follow_the_settings() {
        // (lock-enabled, ubuntu-lock-on-suspend, disable-lock-screen)
        //     -> (idle, before sleep, on request)
        let cases = [
            ((true, true, false), (true, true, true)),
            ((false, true, false), (false, true, true)),
            ((true, false, false), (true, false, true)),
            ((false, false, false), (false, false, true)),
            // disable-lock-screen wins over the other two
            ((true, true, true), (false, false, false)),
            ((false, false, true), (false, false, false)),
        ];
        for ((enabled, on_suspend, disabled), (idle, before_sleep, on_request)) in cases {
            assert_eq!(
                lock_triggers(enabled, on_suspend, disabled),
                LockTriggers {
                    idle,
                    before_sleep,
                    on_request
                },
                "lock-enabled {enabled}, lock-on-suspend {on_suspend}, disabled {disabled}"
            );
        }
    }
}

/// When the screen dims and when it turns off, in seconds of idle time.
#[derive(Debug, PartialEq)]
struct IdleTimes {
    dim: Option<u32>,
    blank: Option<u32>,
}

/// The idle times for `idle-delay` (Screen Blank) and `idle-dim` (Dim
/// Screen), as gnome-settings-daemon's power plugin sets them in the X11
/// session (`idle_configure` and the constants in gsd-power-constants.h):
///
/// - The screen turns off when the session becomes idle, after idle-delay
///   seconds. 0 (Never) turns blanking off.
/// - With Dim Screen on, it dims at half the idle delay, or not at all when
///   that is under 10 seconds. With Screen Blank set to Never it dims after
///   60 seconds.
///
/// The idle lock follows the blank, lock-delay seconds later.
fn idle_times(idle_delay: u32, idle_dim: bool) -> IdleTimes {
    let blank = (idle_delay > 0).then_some(idle_delay);
    let dim = match (idle_dim, idle_delay) {
        (false, _) => None,
        // IDLE_DIM_BLANK_DISABLED_MIN
        (true, 0) => Some(60),
        // IDLE_DELAY_TO_IDLE_DIM_MULTIPLIER and MINIMUM_IDLE_DIM_DELAY
        (true, delay) => Some(delay / 2).filter(|&dim| dim >= 10),
    };
    IdleTimes { dim, blank }
}

#[cfg(test)]
mod idle_times_tests {
    use super::{idle_times, IdleTimes};

    #[test]
    fn dim_and_blank_follow_gnome() {
        // (idle-delay, idle-dim) -> (dim, blank)
        let cases = [
            ((300, true), (Some(150), Some(300))),
            ((300, false), (None, Some(300))),
            ((60, true), (Some(30), Some(60))),
            ((21, true), (Some(10), Some(21))),
            // Half the delay is under 10 s: no dim
            ((19, true), (None, Some(19))),
            ((1, true), (None, Some(1))),
            // Screen Blank Never
            ((0, true), (Some(60), None)),
            ((0, false), (None, None)),
        ];
        for ((delay, dim_on), (dim, blank)) in cases {
            assert_eq!(
                idle_times(delay, dim_on),
                IdleTimes { dim, blank },
                "idle-delay {delay}, idle-dim {dim_on}"
            );
        }
    }
}

/// Shell command that starts the lock screen: `wm.program.lock_sway` when it
/// is set, else `regolith-sway-gtklock -d` when it is installed, else
/// `gtklock -d` showing the lock-screen wallpaper
/// (`regolith.lockscreen.wallpaper.file`).
///
/// `regolith-sway-gtklock` (from regolith-wm-config's regolith-sway-gtklock
/// package) is what the lock key and the lid close script run, so idle,
/// suspend and logind locks show the same lock screen: the look's wallpaper
/// or colours, and its gtklock stylesheet. powerd doesn't depend on that
/// package, so without it gtklock is started directly. The wallpaper path
/// then goes to gtklock as a single argument, so it may contain spaces, and
/// a leading `~` is expanded to the home directory. When the resource is
/// unset or the file doesn't exist, gtklock still starts, just without the
/// image. (A path with a space used to reach gtklock as several arguments,
/// and gtklock then crashed, leaving the session unlocked.)
///
/// The group runs in the background in [`Manager::get_lock_cmd`], and each
/// branch `exec`s the locker (`regolith-sway-gtklock` `exec`s gtklock in
/// turn), so the pid that is waited for is the locker's. It is a single
/// line, so it can be joined with other commands by `;`.
const LOCKER: &str = concat!(
    "{ locker=$(trawlcat wm.program.lock_sway ''); ",
    "if [ -n \"$locker\" ]; then exec $locker; fi; ",
    "if command -v regolith-sway-gtklock >/dev/null; then ",
    "exec regolith-sway-gtklock -d; fi; ",
    "wallpaper=$(trawlcat regolith.lockscreen.wallpaper.file ''); ",
    "case $wallpaper in '~/'*) wallpaper=$HOME/${wallpaper#'~/'};; esac; ",
    "if [ -n \"$wallpaper\" ] && [ -f \"$wallpaper\" ]; then ",
    "exec gtklock -d --background \"$wallpaper\"; fi; ",
    "exec gtklock -d; }"
);

/// A sleep-inactive timeout for swayidle: after `timeout` seconds idle run
/// `action`, and `resume` when the user comes back. `warning`, if any, goes
/// up before.
#[derive(Debug, PartialEq)]
struct SleepTimeout {
    timeout: u32,
    action: &'static str,
    resume: Option<&'static str>,
    warning: Option<IdleWarning>,
}

#[cfg(test)]
mod idle_tests {
    use super::{
        guarded_sleep_cmd, guarded_warning_cmd, holds_back, sleep_from_cmd, IdleContext, IdleState,
        IdleWarning, Manager, SleepInactiveAcType as Ac, SleepInactiveBatteryType as Battery,
        SleepTimeout, ASK_TO_POWER_OFF, DISPLAY_OFF, DISPLAY_ON, HIBERNATE_WARNING,
        IDLE_NOT_INHIBITED, LOGOUT, LOGOUT_NOT_INHIBITED, LOGOUT_WARNING, SESSION_IN_FOREGROUND,
        SLEEP_DUE_MARK, SLEEP_NOT_HELD, SUSPEND_NOT_INHIBITED, SUSPEND_WARNING, WARNING_DUE_MARK,
    };

    const ON_AC: IdleContext = IdleContext {
        on_battery: false,
        session_inactive: false,
    };
    const ON_BATTERY: IdleContext = IdleContext {
        on_battery: true,
        session_inactive: false,
    };

    fn warning(delay: u32, (summary, body): (&'static str, &'static str)) -> Option<IdleWarning> {
        Some(IdleWarning {
            delay,
            summary,
            body,
        })
    }

    fn suspend(timeout: u32) -> SleepTimeout {
        SleepTimeout {
            timeout,
            action: "systemctl suspend",
            resume: None,
            warning: warning(timeout / 2, SUSPEND_WARNING),
        }
    }

    fn logout(timeout: u32) -> SleepTimeout {
        SleepTimeout {
            timeout,
            action: LOGOUT,
            resume: None,
            warning: warning(timeout / 2, LOGOUT_WARNING),
        }
    }

    fn blank(timeout: u32) -> SleepTimeout {
        SleepTimeout {
            timeout,
            action: DISPLAY_OFF,
            resume: Some(DISPLAY_ON),
            warning: None,
        }
    }

    #[test]
    fn only_the_sleep_action_of_the_power_source_in_use_is_armed() {
        assert_eq!(
            Manager::sleep_timeout(ON_AC, Ac::Suspend, 1200, Battery::Blank, 300),
            Some(suspend(1200))
        );
        assert_eq!(
            Manager::sleep_timeout(ON_BATTERY, Ac::Suspend, 1200, Battery::Blank, 300),
            Some(blank(300))
        );
        // Nothing on the source in use: the other source's action is not
        // armed either.
        assert_eq!(
            Manager::sleep_timeout(ON_AC, Ac::Nothing, 1200, Battery::Suspend, 30),
            None
        );
        assert_eq!(
            Manager::sleep_timeout(ON_BATTERY, Ac::Suspend, 1200, Battery::Nothing, 30),
            None
        );
        // A timeout of 0 means never.
        assert_eq!(
            Manager::sleep_timeout(ON_AC, Ac::Suspend, 0, Battery::Suspend, 30),
            None
        );
        assert_eq!(
            Manager::sleep_timeout(ON_BATTERY, Ac::Suspend, 1200, Battery::Suspend, 0),
            None
        );
    }

    #[test]
    fn idle_suspend_and_hibernate_are_held_back_while_suspend_is_inhibited() {
        // Checked when the action is due: the timeout stays armed.
        for ctx in [ON_AC, ON_BATTERY] {
            for (ac, battery) in [
                (Ac::Suspend, Battery::Suspend),
                (Ac::Hibernate, Battery::Hibernate),
            ] {
                let sleep = Manager::sleep_timeout(ctx, ac, 60, battery, 60).unwrap();
                assert!(guarded_sleep_cmd(sleep.action).contains(SUSPEND_NOT_INHIBITED));
            }
        }
        // The other actions go on.
        for action in [DISPLAY_OFF, "poweroff", "gnome-session-quit --no-prompt"] {
            let cmd = guarded_sleep_cmd(action);
            assert!(!cmd.contains(SUSPEND_NOT_INHIBITED), "{cmd}");
            assert!(cmd.ends_with(&format!("then {action}; fi")), "{cmd}");
        }
    }

    #[test]
    fn a_session_in_the_background_arms_no_sleep_action_and_no_warning() {
        let background = |ctx| IdleContext {
            session_inactive: true,
            ..ctx
        };
        // Every action, on either source: suspend, hibernate and power off
        // would act on the machine under the session in use, and a blank,
        // a logout or the power-off dialog have nobody to act for.
        let types = [
            (Ac::Suspend, Battery::Suspend),
            (Ac::Hibernate, Battery::Hibernate),
            (Ac::Shutdown, Battery::Shutdown),
            (Ac::Blank, Battery::Blank),
            (Ac::Logout, Battery::Logout),
            (Ac::Interactive, Battery::Interactive),
        ];
        for ctx in [ON_AC, ON_BATTERY] {
            for (ac, battery) in types {
                assert!(
                    Manager::sleep_timeout(ctx, ac, 60, battery, 60).is_some(),
                    "{ac:?} {battery:?} in front"
                );
                assert_eq!(
                    Manager::sleep_timeout(background(ctx), ac, 60, battery, 60),
                    None,
                    "{ac:?} {battery:?} in the background"
                );
            }
        }
        // So the sleep swayidle counts nothing: no warning, no action, only
        // the lock hook that connects it to logind.
        let commands = Manager::get_sleep_swayidle_commands(None, "warn", "close");
        assert_eq!(commands, [["lock", ":"]]);
    }

    #[test]
    fn idle_state_asks_for_a_reload_only_when_the_context_changes() {
        let (send, recv) = async_channel::bounded(1);
        let idle = IdleState::new(send);
        assert_eq!(idle.get(), ON_AC);
        // Battery updates that leave the source as it is don't re-arm.
        idle.update(|c| c.on_battery = false);
        assert!(recv.try_recv().is_err());
        idle.update(|c| c.on_battery = true);
        assert_eq!(idle.get(), ON_BATTERY);
        assert_eq!(recv.try_recv(), Ok(()));
        // A second change while a reload is queued neither blocks nor
        // queues another: the queued one reads the latest context.
        idle.update(|c| c.on_battery = false);
        idle.update(|c| c.on_battery = true);
        assert_eq!(recv.try_recv(), Ok(()));
        assert!(recv.try_recv().is_err());
        // The session going to the background and back re-arms; staying
        // there doesn't.
        idle.update(|c| c.session_inactive = true);
        assert_eq!(recv.try_recv(), Ok(()));
        idle.update(|c| c.session_inactive = true);
        assert!(recv.try_recv().is_err());
        idle.update(|c| c.session_inactive = false);
        assert_eq!(recv.try_recv(), Ok(()));
    }

    #[test]
    fn idle_logout_is_held_back_while_logging_out_is_inhibited() {
        // Checked when the action is due, as the suspend inhibitor is for
        // suspend and hibernate: the timeout stays armed.
        for ctx in [ON_AC, ON_BATTERY] {
            let sleep = Manager::sleep_timeout(ctx, Ac::Logout, 60, Battery::Logout, 60).unwrap();
            assert_eq!(sleep, logout(60));
            let cmd = guarded_sleep_cmd(sleep.action);
            assert!(cmd.contains(LOGOUT_NOT_INHIBITED), "{cmd}");
            assert!(!cmd.contains(SUSPEND_NOT_INHIBITED), "{cmd}");
        }
        // Suspend and hibernate follow the suspend inhibitor only, the other
        // actions neither.
        for action in ["systemctl suspend", "systemctl hibernate"] {
            assert!(!guarded_sleep_cmd(action).contains(LOGOUT_NOT_INHIBITED));
        }
        for action in [DISPLAY_OFF, "poweroff", ASK_TO_POWER_OFF] {
            let cmd = guarded_sleep_cmd(action);
            assert!(!cmd.contains(LOGOUT_NOT_INHIBITED), "{cmd}");
            assert!(!cmd.contains(SUSPEND_NOT_INHIBITED), "{cmd}");
            // Idleness and the foreground hold every action back.
            assert!(cmd.contains(IDLE_NOT_INHIBITED) && cmd.contains(SESSION_IN_FOREGROUND));
        }
    }

    #[test]
    fn suspend_hibernate_and_logout_warn_at_half_the_timeout() {
        assert_eq!(
            Manager::sleep_timeout(ON_AC, Ac::Hibernate, 7, Battery::Nothing, 0),
            Some(SleepTimeout {
                timeout: 7,
                action: "systemctl hibernate",
                resume: None,
                warning: warning(3, HIBERNATE_WARNING),
            })
        );
        assert_eq!(
            Manager::sleep_timeout(ON_BATTERY, Ac::Nothing, 0, Battery::Hibernate, 1200),
            Some(SleepTimeout {
                timeout: 1200,
                action: "systemctl hibernate",
                resume: None,
                warning: warning(600, HIBERNATE_WARNING),
            })
        );
        assert_eq!(
            Manager::sleep_timeout(ON_AC, Ac::Logout, 6, Battery::Suspend, 8),
            Some(logout(6))
        );
        assert_eq!(
            Manager::sleep_timeout(ON_BATTERY, Ac::Logout, 6, Battery::Suspend, 8),
            Some(suspend(8))
        );
        // Never sooner than a second.
        assert_eq!(
            Manager::sleep_timeout(ON_AC, Ac::Suspend, 1, Battery::Nothing, 0)
                .and_then(|s| s.warning)
                .map(|w| w.delay),
            Some(1)
        );
    }

    #[test]
    fn blank_shutdown_and_interactive_do_not_warn() {
        assert_eq!(
            Manager::sleep_timeout(ON_AC, Ac::Blank, 60, Battery::Nothing, 0),
            Some(blank(60))
        );
        assert_eq!(
            Manager::sleep_timeout(ON_AC, Ac::Shutdown, 60, Battery::Nothing, 0),
            Some(SleepTimeout {
                timeout: 60,
                action: "poweroff",
                resume: None,
                warning: None,
            })
        );
        let interactive = Some(SleepTimeout {
            timeout: 60,
            action: ASK_TO_POWER_OFF,
            resume: None,
            warning: None,
        });
        assert_eq!(
            Manager::sleep_timeout(ON_AC, Ac::Interactive, 60, Battery::Nothing, 0),
            interactive
        );
        assert_eq!(
            Manager::sleep_timeout(ON_BATTERY, Ac::Nothing, 0, Battery::Interactive, 60),
            interactive
        );
        assert_eq!(
            Manager::sleep_timeout(ON_AC, Ac::Interactive, 0, Battery::Nothing, 0),
            None
        );
    }

    /// The swayidle commands as (timeout, command, resume command).
    /// The sleep swayidle always ends with a lock hook that does nothing:
    /// without a logind command, swayidle does not follow logind's idle
    /// lock at all.
    fn timeouts(commands: &[Vec<String>]) -> Vec<(u32, String, String)> {
        let (hook, commands) = commands.split_last().unwrap();
        assert_eq!(hook, &["lock", ":"]);
        commands
            .iter()
            .map(|c| {
                assert_eq!(c.len(), 5, "{c:?}");
                assert_eq!((c[0].as_str(), c[3].as_str()), ("timeout", "resume"));
                (c[1].parse().unwrap(), c[2].clone(), c[4].clone())
            })
            .collect()
    }

    #[test]
    fn the_sleep_swayidle_warns_first_then_runs_the_guarded_action() {
        let sleep = suspend(20);
        let commands = Manager::get_sleep_swayidle_commands(Some(&sleep), "WARN", "CLOSE");
        let armed = timeouts(&commands);
        assert_eq!(armed.len(), 2);
        let (warn_at, warn, close) = &armed[0];
        assert_eq!(*warn_at, 10);
        assert_eq!(
            *warn,
            format!(
                "touch {WARNING_DUE_MARK}; {}",
                guarded_warning_cmd(&sleep, "WARN")
            )
        );
        assert_eq!(*close, format!("rm -f {WARNING_DUE_MARK}; CLOSE"));
        let (action_at, action, resume) = &armed[1];
        assert_eq!(*action_at, 20);
        assert_eq!(
            *action,
            format!(
                "touch {SLEEP_DUE_MARK}; {}",
                guarded_sleep_cmd("systemctl suspend")
            )
        );
        assert_eq!(*resume, format!("rm -f {SLEEP_DUE_MARK}"));
        // The warning passes the action's own tests (but the hold, which
        // it has with its own lead), so that it never goes up for an
        // action held back.
        let warn = guarded_warning_cmd(&sleep, "WARN");
        for test in [
            SESSION_IN_FOREGROUND,
            IDLE_NOT_INHIBITED,
            SUSPEND_NOT_INHIBITED,
        ] {
            assert!(warn.contains(test), "{warn}");
        }
        assert!(!warn.contains(SLEEP_NOT_HELD), "{warn}");
        assert!(warn.contains("+ 10))"), "{warn}");
        assert!(guarded_warning_cmd(&logout(7), "WARN").contains(LOGOUT_NOT_INHIBITED));
        assert!(guarded_warning_cmd(&logout(7), "WARN").contains("+ 4))"));
        // The daemon's own count from an inhibitor's drop leaves the hold
        // out of the action.
        assert_eq!(
            sleep_from_cmd(&sleep),
            format!(
                "if {SESSION_IN_FOREGROUND} && {IDLE_NOT_INHIBITED} && {SUSPEND_NOT_INHIBITED}; \
                 then systemctl suspend; fi"
            )
        );

        // An action without a warning: just the action and its resume.
        let commands = Manager::get_sleep_swayidle_commands(Some(&blank(30)), "WARN", "CLOSE");
        let armed = timeouts(&commands);
        assert_eq!(armed.len(), 1);
        assert_eq!(armed[0].0, 30);
        assert_eq!(armed[0].2, format!("rm -f {SLEEP_DUE_MARK}; {DISPLAY_ON}"));
        assert!(!commands.concat().iter().any(|a| a.contains("WARN")));
        // No action: no timeout at all.
        assert!(timeouts(&Manager::get_sleep_swayidle_commands(None, "WARN", "CLOSE")).is_empty());
    }

    #[test]
    fn the_warning_comes_down_only_for_what_holds_its_action_back() {
        // InhibitedActions bits: 1 logout, 4 suspend, 8 idle
        let cases = [
            (8, "systemctl suspend", true),
            (8, LOGOUT, true),
            (8, DISPLAY_OFF, true),
            (4, "systemctl suspend", true),
            (4, "systemctl hibernate", true),
            (4, LOGOUT, false),
            (1, LOGOUT, true),
            (1, "systemctl suspend", false),
            (2 | 16, "systemctl suspend", false),
            (2 | 16, LOGOUT, false),
            (0, LOGOUT, false),
        ];
        for (actions, action, held) in cases {
            assert_eq!(holds_back(actions, action), held, "{actions} {action}");
        }
    }
}

fn main() {
    // The X11 session runs only the power profiles: gnome-settings-daemon
    // and gnome-flashback do everything else there, sway does not run.
    let profiles_only = std::env::args()
        .skip(1)
        .any(|arg| arg == "--power-profiles-only");
    if profiles_only {
        run_power_profiles_only();
        return;
    }

    // The chassis the power key follows, read from hostnamed first thing so
    // that it is known by the first press. It is read in a thread of its own.
    let chassis = power_key::read_chassis();

    // The lock screen's D-Bus interface, which gnome-flashback provides in
    // the X11 session. It runs in a thread of its own, and tells the session
    // inhibition bridge when the screen locks and unlocks.
    let (lock_watch, lock_changes) = screensaver::LockWatch::new();
    let (idle_reset, idle_resets) = async_channel::unbounded();
    let idle_reset_at = Arc::new(AtomicU64::new(0));
    screensaver::start(lock_watch.clone(), idle_reset, idle_reset_at.clone());

    // The idle monitor that gnome-session's presence and other GNOME
    // components ask for idle time, which gnome-flashback provides in the
    // X11 session. It follows sway's idle notifications in threads of its
    // own.
    idle_monitor::start();

    // The screen-brightness interface and automatic brightness, which GNOME
    // Shell (gnome-flashback in the X11 session) and gnome-settings-daemon
    // provide. They run in a thread of their own.
    brightness::start();

    let app = Application::new(Some("org.regolith.powerd"), ApplicationFlags::IS_SERVICE);

    // Keep the application alive until the end of the program
    let hold_guard = ManuallyDrop::new(app.hold());

    // Removable-media automount, which gnome-flashback provides in the X11
    // session.
    let _automount = automount::start();

    let session_settings = Rc::new(SessionSettings::new());
    let manager = Manager::new(session_settings.clone(), idle_reset_at);
    let idle = manager.idle_state();

    // Take over power-key and lid-switch handling from logind for the
    // daemon's lifetime, once the session main context starts running.
    let startup = idle.clone();
    glib::spawn_future_local(async move {
        match logind::setup_logind_inhibits().await {
            Ok(fd) => {
                // Intentionally leak the fd: dropping it would release the
                // inhibitor, and the kernel closes it when the daemon exits.
                let _ = ManuallyDrop::new(fd);
            }
            Err(e) => g_log!(
                glib::LogLevel::Warning,
                "Failed to acquire logind inhibitors: {e}"
            ),
        }
        startup.startup_step_done();
    });

    // Bridge GNOME session inhibition to logind, which swayidle already honors.
    glib::spawn_future_local(session::run_inhibits(
        session_settings,
        idle.clone(),
        lock_watch.clone(),
        lock_changes,
    ));

    // Start the idle period of the sleep-inactive action over when the
    // system resumes.
    glib::spawn_future_local(logind::run_resume_watch(idle.clone()));

    // SetActive(false) and SimulateUserActivity on org.gnome.ScreenSaver
    // start the idle count over. sway's idle timers only start over on
    // input, so both swayidles are restarted: new ones count the whole idle
    // time again, the sleep-inactive action's included.
    let reset = idle.clone();
    glib::spawn_future_local(async move {
        while idle_resets.recv().await.is_ok() {
            reset.request_restart();
        }
    });

    // Follow the power source, as gnome-settings-daemon does through UPower.
    glib::spawn_future_local(power_source::run(idle.clone()));

    // Follow whether the session is the active one on its seat, as
    // gnome-settings-daemon does through logind: a session in the
    // background arms no idle action.
    glib::spawn_future_local(active_session::run(idle));

    // The keyboard backlight on the session bus, which
    // gnome-settings-daemon's power plugin provides in the X11 session.
    glib::spawn_future_local(keyboard::run());

    // The confirmation that gnome-session asks the shell for before ending
    // the session, which gnome-flashback provides in the X11 session, and the
    // Displays panel's monitor labels, which are asked for under the same
    // name. They run in a thread of their own.
    end_session::start();

    // The power key: sway announces every press over the link that
    // `Manager::run` keeps, powerd decides what it does, as
    // gnome-settings-daemon does in the X11 session.
    let (send_press, recv_press) = async_channel::unbounded();
    manager.run(send_press).expect("Failed to run");
    glib::spawn_future_local(power_key::run(recv_press, lock_watch, chassis));

    // Hold the power-saver profile while the battery is low, as
    // gnome-settings-daemon's power plugin does, and switch to the profile
    // remembered for the power source.
    glib::spawn_future_local(profiles::run(true));

    // Low-battery notifications, which gnome-settings-daemon's power
    // plugin gives the X11 session.
    glib::spawn_future_local(battery::run_warnings());
    // And those for the batteries of wireless devices.
    glib::spawn_future_local(devices::run_warnings());

    app.run();

    // Drop the hold guard
    let _ = ManuallyDrop::into_inner(hold_guard);
}

/// Switch to the profile remembered for the power source, and nothing else.
/// gnome-settings-daemon holds the power-saver profile on low battery.
fn run_power_profiles_only() {
    let app = Application::new(Some("org.regolith.powerd"), ApplicationFlags::IS_SERVICE);
    let hold_guard = ManuallyDrop::new(app.hold());
    glib::spawn_future_local(profiles::run(false));
    // The option is the daemon's: GApplication would reject it.
    app.run_with_args::<&str>(&[]);
    let _ = ManuallyDrop::into_inner(hold_guard);
}

#[cfg(test)]
mod tests {
    use super::{Manager, LOCKER};
    use std::{
        fs,
        os::unix::fs::{symlink, PermissionsExt},
        path::{Path, PathBuf},
        process::Command,
        time::{Duration, Instant},
    };

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "regolith-powerd-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Run the lock command for `locker` and report how long it took and
    /// whether the locker was still running when it returned.
    fn run_lock_cmd(locker: &str, wait: Duration) -> (Duration, bool) {
        let dir = test_dir(&format!("lock-{}", wait.as_millis()));
        let pid_file = dir.join("pid");
        let cmd = Manager::get_lock_cmd(
            &format!("sh -c 'echo $$ > {}; exec {locker}'", pid_file.display()),
            wait,
        );
        let start = Instant::now();
        let status = Command::new("sh").arg("-c").arg(&cmd).status().unwrap();
        let elapsed = start.elapsed();
        assert!(status.success());
        let pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let running = Command::new("kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        let _ = Command::new("kill")
            .arg(&pid)
            .stderr(std::process::Stdio::null())
            .status();
        fs::remove_dir_all(&dir).unwrap();
        (elapsed, running)
    }

    #[test]
    fn lock_cmd_can_be_joined_with_other_commands() {
        let lock = Manager::get_lock_cmd("true", Duration::from_millis(5000));
        assert!(!lock.contains('\n'));
        let joined = format!("true;{lock};true");
        let status = Command::new("sh")
            .args(["-n", "-c", &joined])
            .status()
            .unwrap();
        assert!(status.success(), "{joined}");
    }

    #[test]
    fn lock_cmd_returns_when_the_locker_daemonizes() {
        let (elapsed, running) = run_lock_cmd("sleep 0.3", Duration::from_millis(5000));
        assert!(!running);
        assert!(elapsed >= Duration::from_millis(300), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    #[test]
    fn lock_cmd_does_not_wait_for_a_locker_that_keeps_running() {
        let (elapsed, running) = run_lock_cmd("sleep 30", Duration::from_millis(1000));
        assert!(running);
        assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    }

    /// Run the lock command with stand-ins for trawlcat (answering from
    /// `resources`, "key: value" lines) and the lock screens, and return the
    /// lock screen that started and its arguments, or None if none did.
    /// regolith-sway-gtklock is installed if `script` is true.
    fn run_locker(resources: &[&str], script: bool) -> Option<Vec<String>> {
        static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let run = RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = test_dir(&format!("locker-{run}"));
        let bin = dir.join("bin");
        let home = dir.join("home");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("lock.png"), "").unwrap();
        fs::create_dir_all(dir.join("my pictures")).unwrap();
        fs::write(dir.join("my pictures/lock screen.png"), "").unwrap();
        let resources: Vec<String> = resources
            .iter()
            .map(|r| r.replace("@DIR@", &dir.display().to_string()))
            .collect();
        fs::write(dir.join("resources"), resources.join("\n") + "\n").unwrap();
        fs::write(
            bin.join("trawlcat"),
            "#!/bin/sh\n\
             value=$(sed -n \"s/^$1:[[:space:]]*//p\" \"$STUB_RESOURCES\" | tail -n 1)\n\
             if [ -n \"$value\" ]; then printf '%s\\n' \"$value\"; else printf '%s\\n' \"$2\"; fi\n",
        )
        .unwrap();
        // The few programs the command needs, so that PATH can be the stand-ins
        // alone: a regolith-sway-gtklock installed on this system mustn't be
        // found.
        for tool in ["sh", "sed", "tail", "sleep"] {
            let path = ["/usr/bin", "/bin"]
                .iter()
                .map(|dir| Path::new(dir).join(tool))
                .find(|path| path.exists())
                .unwrap();
            symlink(path, bin.join(tool)).unwrap();
        }
        let lockers: &[&str] = if script {
            &["gtklock", "swaylock", "regolith-sway-gtklock"]
        } else {
            &["gtklock", "swaylock"]
        };
        for locker in lockers {
            fs::write(
                bin.join(locker),
                format!(
                    "#!/bin/sh\necho {locker} > \"$STUB_LOG\"\n\
                     for arg in \"$@\"; do printf '%s\\n' \"$arg\"; done >> \"$STUB_LOG\"\n"
                ),
            )
            .unwrap();
            fs::set_permissions(bin.join(locker), fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::set_permissions(bin.join("trawlcat"), fs::Permissions::from_mode(0o755)).unwrap();

        let cmd = Manager::get_lock_cmd(LOCKER, Duration::from_millis(5000));
        let status = Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .env("PATH", &bin)
            .env("HOME", &home)
            .env("STUB_RESOURCES", dir.join("resources"))
            .env("STUB_LOG", dir.join("log"))
            .status()
            .unwrap();
        assert!(status.success());
        let args = fs::read_to_string(dir.join("log")).ok().map(|log| {
            log.lines()
                .map(|l| l.replace(&dir.display().to_string(), "@DIR@"))
                .collect()
        });
        fs::remove_dir_all(&dir).unwrap();
        args
    }

    /// [`run_locker`] without regolith-sway-gtklock
    fn locker_args(resources: &[&str]) -> Option<Vec<String>> {
        run_locker(resources, false)
    }

    #[test]
    fn locker_runs_regolith_sway_gtklock_when_it_is_installed() {
        let args = run_locker(&["regolith.lockscreen.wallpaper.file: ~/lock.png"], true);
        assert_eq!(args.unwrap(), ["regolith-sway-gtklock", "-d"]);
        let unset = run_locker(&[], true);
        assert_eq!(unset.unwrap(), ["regolith-sway-gtklock", "-d"]);
    }

    #[test]
    fn locker_prefers_wm_program_lock_sway_to_regolith_sway_gtklock() {
        let args = run_locker(&["wm.program.lock_sway: swaylock -f -c 000000"], true);
        assert_eq!(args.unwrap(), ["swaylock", "-f", "-c", "000000"]);
    }

    #[test]
    fn locker_passes_a_wallpaper_path_with_spaces_as_one_argument() {
        let args =
            locker_args(&["regolith.lockscreen.wallpaper.file: @DIR@/my pictures/lock screen.png"]);
        assert_eq!(
            args.unwrap(),
            [
                "gtklock",
                "-d",
                "--background",
                "@DIR@/my pictures/lock screen.png"
            ]
        );
    }

    #[test]
    fn locker_expands_a_wallpaper_path_under_home() {
        let args = locker_args(&["regolith.lockscreen.wallpaper.file: ~/lock.png"]);
        assert_eq!(
            args.unwrap(),
            ["gtklock", "-d", "--background", "@DIR@/home/lock.png"]
        );
    }

    #[test]
    fn locker_locks_without_an_image_when_the_wallpaper_is_missing_or_unset() {
        let missing = locker_args(&["regolith.lockscreen.wallpaper.file: /nonexistent/lock.png"]);
        assert_eq!(missing.unwrap(), ["gtklock", "-d"]);
        let unset = locker_args(&[]);
        assert_eq!(unset.unwrap(), ["gtklock", "-d"]);
    }

    #[test]
    fn locker_runs_wm_program_lock_sway_when_it_is_set() {
        let args = locker_args(&[
            "wm.program.lock_sway: swaylock -f -c 000000",
            "regolith.lockscreen.wallpaper.file: ~/lock.png",
        ]);
        assert_eq!(args.unwrap(), ["swaylock", "-f", "-c", "000000"]);
    }

    #[test]
    fn locker_can_be_joined_with_other_commands() {
        let lock = Manager::get_lock_cmd(LOCKER, Duration::from_millis(5000));
        assert!(!lock.contains('\n'));
        let joined = format!("true;{lock};true");
        let status = Command::new("sh")
            .args(["-n", "-c", &joined])
            .status()
            .unwrap();
        assert!(status.success(), "{joined}");
    }
}
