use gio::{prelude::*, Application, ApplicationFlags};
use glib::g_log;
use gsettings_macro::gen_settings;
use std::{cell::Cell, error::Error, mem::ManuallyDrop, rc::Rc, time::Duration};
use swayipc;

mod battery;
mod end_session;
mod idle_monitor;
mod logind;
mod monitor_labels;
mod power_source;
mod profiles;
mod screensaver;
mod session;
mod swayidle;

// Removable-media automount and its passphrase prompts.
mod automount;
mod prompter;
mod secret_exchange;

/// What decides the idle actions besides the settings: the power source
/// (UPower's `OnBattery`) and whether a GNOME application inhibits suspend.
/// gnome-settings-daemon re-arms its idle timers when either changes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IdleContext {
    pub on_battery: bool,
    pub suspend_inhibited: bool,
}

/// Shared idle context plus a way to ask the manager to re-arm the timers.
#[derive(Clone)]
pub struct IdleState {
    context: Rc<Cell<IdleContext>>,
    reload: async_channel::Sender<()>,
}

impl IdleState {
    fn new(reload: async_channel::Sender<()>) -> Self {
        Self {
            context: Rc::new(Cell::new(IdleContext::default())),
            reload,
        }
    }

    pub fn get(&self) -> IdleContext {
        self.context.get()
    }

    /// Ask for a reload; never blocks, see [`request_reload`].
    pub fn request_reload(&self) {
        request_reload(&self.reload);
    }

    /// Change the context, and ask for a reload if it changed.
    pub fn update(&self, f: impl FnOnce(&mut IdleContext)) {
        let mut ctx = self.context.get();
        f(&mut ctx);
        if ctx != self.context.get() {
            self.context.set(ctx);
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
    pub fn new(session_settings: Rc<SessionSettings>) -> Self {
        let (send_reload_event, recv_reload_event) = async_channel::bounded(1);
        Self {
            session_settings,
            power_settings: PowerSettings::new(),
            screensaver_settings: ScreensaverSettings::new(),
            lockdown_settings: LockdownSettings::new(),
            idle: IdleState::new(send_reload_event),
            recv_reload_event,
        }
    }

    pub fn idle_state(&self) -> IdleState {
        self.idle.clone()
    }

    pub fn run(self) -> Result<(), Box<dyn Error>> {
        let send_reload_event = self.idle.reload.clone();
        let recv_reload_event = self.recv_reload_event.clone();

        // Send initial Reload
        request_reload(&send_reload_event);
        self.power_settings.handle_power_btn_action_change()?;
        rebind_power_button_after_reloads();

        let send_reload_cb = || {
            let tx_cpy = send_reload_event.clone();
            return move |_: &PowerSettings| request_reload(&tx_cpy);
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
        self.power_settings
            .connect_power_button_action_changed(|s| {
                s.handle_power_btn_action_change()
                    .expect("Failed to set Power button action")
            });
        let send_screensaver_reload_cb = || {
            let tx_cpy = send_reload_event.clone();
            return move |_: &ScreensaverSettings| request_reload(&tx_cpy);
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

        // swayidle runs as a systemd user unit, which starts it again when it
        // ends; see the swayidle module. Each reload writes its config file
        // and restarts it when the config changed.
        let mut swayidle = swayidle::Swayidle::new(swayidle::config_path(), swayidle::restart_unit);
        glib::spawn_future_local(async move {
            while recv_reload_event.recv().await.is_ok() {
                let config = swayidle::config(&swayidle_commands(&self.idle_settings()));
                // Restarting swayidle starts its idle count again, so an
                // unchanged config leaves the running one alone (for example
                // after a power-source change with the same action).
                match swayidle.apply(config).await {
                    Ok(true) => g_log!(glib::LogLevel::Info, "Swayidle Reloaded"),
                    Ok(false) => {}
                    Err(e) => g_log!(glib::LogLevel::Warning, "Cannot reload swayidle: {e}"),
                }
            }
        });

        Ok(())
    }

    /// The settings in force that swayidle's commands are made from.
    fn idle_settings(&self) -> IdleSettings {
        IdleSettings {
            idle_delay: self.session_settings.idle_delay(),
            idle_dim: self.power_settings.idle_dim(),
            idle_brightness: self.power_settings.idle_brightness(),
            locks: lock_triggers(
                self.screensaver_settings.lock_enabled(),
                self.lock_on_suspend(),
                self.lockdown_settings.disable_lock_screen(),
            ),
            lock_delay: self.screensaver_settings.lock_delay(),
            sleep: Self::sleep_timeout(
                self.idle.get(),
                self.power_settings.sleep_inactive_ac_type(),
                self.power_settings.sleep_inactive_ac_timeout(),
                self.power_settings.sleep_inactive_battery_type(),
                self.power_settings.sleep_inactive_battery_timeout(),
            ),
        }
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
    /// arm: the type is nothing (or interactive), or the timeout is 0, which
    /// means never.
    ///
    /// A suspend or hibernate action is left out while a GNOME application
    /// inhibits suspend: that inhibition holds back automatic suspend only,
    /// so logind's lock for it is weak and explicit requests (power button,
    /// keybinding) still go through. The manager re-arms the timers when the
    /// inhibitor goes away.
    fn sleep_timeout(
        ctx: IdleContext,
        ac_type: SleepInactiveAcType,
        ac_timeout: i32,
        battery_type: SleepInactiveBatteryType,
        battery_timeout: i32,
    ) -> Option<SleepTimeout> {
        let ((action, resume), timeout, sleeps) = if ctx.on_battery {
            use SleepInactiveBatteryType::*;
            (
                Self::battery_sleep_cmds(battery_type),
                battery_timeout,
                matches!(battery_type, Suspend | Hibernate),
            )
        } else {
            use SleepInactiveAcType::*;
            (
                Self::ac_sleep_cmds(ac_type),
                ac_timeout,
                matches!(ac_type, Suspend | Hibernate),
            )
        };
        if sleeps && ctx.suspend_inhibited {
            return None;
        }
        Some(SleepTimeout {
            timeout: u32::try_from(timeout).ok().filter(|t| *t > 0)?,
            action: action?,
            resume,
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
            Logout => (Some("gnome-session-quit --no-prompt"), None),
            // TODO: Show some gui prompt to the user; until then, do nothing
            Interactive => (None, None),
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
            Logout => (Some("gnome-session-quit --no-prompt"), None),
            // TODO: Show some gui prompt to the user; until then, do nothing
            Interactive => (None, None),
            _ => (None, None),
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
        let checks = (wait.as_millis() + 99) / 100;
        format!(
            "{locker} & lock_pid=$!; i=0; \
             while [ $i -lt {checks} ] && kill -0 $lock_pid 2>/dev/null; do \
             sleep 0.1; i=$((i + 1)); done"
        )
    }
}

/// The settings swayidle's commands are made from (see
/// [`swayidle_commands`]).
#[derive(Debug, PartialEq)]
struct IdleSettings {
    /// `idle-delay` (Screen Blank), in seconds; 0 is never
    idle_delay: u32,
    /// `idle-dim` (Dim Screen)
    idle_dim: bool,
    /// `idle-brightness`, the brightness to dim to, in percent
    idle_brightness: i32,
    locks: LockTriggers,
    /// `lock-delay`, seconds from the blank to the idle lock
    lock_delay: u32,
    /// The sleep-inactive timeout of the power source in use, if any
    sleep: Option<SleepTimeout>,
}

/// swayidle's commands for `settings`, each as its words:
/// `timeout <seconds> <command> [resume <command>]`, `before-sleep
/// <command>`, `after-resume <command>` and `lock <command>`. Each is a
/// line of swayidle's config file (see [`swayidle::config`]).
fn swayidle_commands(settings: &IdleSettings) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let lock_screen = Manager::get_lock_cmd(LOCKER, LOCK_WAIT);
    let times = idle_times(settings.idle_delay, settings.idle_dim);

    if let Some(dim_timeout_sec) = times.dim {
        // Dim the screen to idle-brightness, and restore the brightness when
        // the user comes back
        let mut dim = Manager::get_timeout_cmd(dim_timeout_sec, &dim_cmd(settings.idle_brightness));
        dim.append(&mut Manager::get_resume_cmd(RESTORE_BRIGHTNESS));
        commands.push(dim);
    }

    if let Some(display_off_timeout_sec) = times.blank {
        let mut blank = Manager::get_timeout_cmd(display_off_timeout_sec, DISPLAY_OFF);
        blank.append(&mut Manager::get_resume_cmd(DISPLAY_ON));
        commands.push(blank);

        // Locked lock-delay seconds after display off
        if settings.locks.idle {
            let lock_timeout_sec = display_off_timeout_sec.saturating_add(settings.lock_delay);
            commands.push(Manager::get_timeout_cmd(lock_timeout_sec, &lock_screen));
        }
    }

    // While the screen is locked, turn it off soon, whatever idle-delay is
    // set to
    commands.append(&mut blank_while_locked_commands());

    if let Some(sleep) = &settings.sleep {
        let mut timeout = Manager::get_timeout_cmd(sleep.timeout, sleep.action);
        if let Some(resume_action) = sleep.resume {
            timeout.append(&mut Manager::get_resume_cmd(resume_action));
        }
        commands.push(timeout);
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

/// Shell command that saves the current brightness for the resume command
/// to restore, and dims the screen to `idle_brightness` percent if it is
/// brighter than that. It is a single line, as each line of swayidle's
/// config file is one command.
fn dim_cmd(idle_brightness: i32) -> String {
    format!(
        "export curr_brightness=$(light); \
         echo $curr_brightness | tee $XDG_RUNTIME_DIR/screen_brightness_old.var; \
         if [ 1 -eq \"$(echo \"${{curr_brightness}} > {idle_brightness}\" | bc)\" ]; then \
         light -S {idle_brightness}; fi"
    )
}

/// Shell command that restores the brightness [`dim_cmd`] saved.
const RESTORE_BRIGHTNESS: &str = "light -S $(cat $XDG_RUNTIME_DIR/screen_brightness_old.var)";

#[cfg(test)]
mod swayidle_config_tests {
    use super::{
        blank_while_locked_commands, dim_cmd, swayidle, swayidle_commands, IdleSettings,
        LockTriggers, Manager, SleepTimeout, DISPLAY_OFF, DISPLAY_ON, JUST_LOCKED_BLANK_SECS,
        LOCKED_BLANK_SECS, LOCKER, LOCK_WAIT, RESTORE_BRIGHTNESS,
    };
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    /// GNOME's defaults, on AC.
    fn defaults() -> IdleSettings {
        IdleSettings {
            idle_delay: 300,
            idle_dim: true,
            idle_brightness: 30,
            locks: LockTriggers {
                idle: true,
                before_sleep: true,
                on_request: true,
            },
            lock_delay: 0,
            sleep: Some(SleepTimeout {
                timeout: 1200,
                action: "systemctl suspend",
                resume: None,
            }),
        }
    }

    /// The lines of swayidle's config file for `settings`, each with its
    /// words as swayidle reads them, joined by " | ", and the long commands
    /// written as `<name>`.
    fn config(settings: &IdleSettings) -> Vec<String> {
        let config = swayidle::config(&swayidle_commands(settings));
        let lock = Manager::get_lock_cmd(LOCKER, LOCK_WAIT);
        let while_locked = blank_while_locked_commands();
        let [just_locked, locked] = &while_locked[..] else {
            panic!("expected two timeouts while locked");
        };
        assert_eq!(just_locked[4], locked[4]);
        let names = [
            (dim_cmd(settings.idle_brightness), "<dim>"),
            (RESTORE_BRIGHTNESS.to_string(), "<restore>"),
            (just_locked[2].clone(), "<blank if just locked>"),
            (locked[2].clone(), "<blank if locked>"),
            (locked[4].clone(), "<unblank>"),
            (lock.clone(), "<lock>"),
            (DISPLAY_OFF.to_string(), "<off>"),
            (DISPLAY_ON.to_string(), "<on>"),
        ];
        let name = |word: String| match names.iter().find(|(cmd, _)| *cmd == word) {
            Some((_, name)) => name.to_string(),
            // before-sleep joins several commands
            None => word.replace(&lock, "<lock>").replace(DISPLAY_OFF, "<off>"),
        };
        swayidle::split_config(&config)
            .into_iter()
            .map(|words| words.into_iter().map(name).collect::<Vec<_>>().join(" | "))
            .collect()
    }

    /// `head`, then the two timeouts that turn the screen off while it is
    /// locked, which don't depend on the settings, then `tail`.
    fn lines(head: &[&str], tail: &[&str]) -> Vec<String> {
        let while_locked = [
            format!(
                "timeout | {JUST_LOCKED_BLANK_SECS} | <blank if just locked> | resume | <unblank>"
            ),
            format!("timeout | {LOCKED_BLANK_SECS} | <blank if locked> | resume | <unblank>"),
        ];
        head.iter()
            .map(|l| l.to_string())
            .chain(while_locked)
            .chain(tail.iter().map(|l| l.to_string()))
            .collect()
    }

    const DIM: &str = "timeout | 150 | <dim> | resume | <restore>";
    const BLANK: &str = "timeout | 300 | <off> | resume | <on>";
    const IDLE_LOCK: &str = "timeout | 300 | <lock>";
    const SUSPEND: &str = "timeout | 1200 | systemctl suspend";
    const LOCK_BEFORE_SLEEP: &str = "before-sleep | <off>;<lock>;playerctl -a pause;sleep 1";
    const BEFORE_SLEEP: &str = "before-sleep | <off>;playerctl -a pause;sleep 1";
    const AFTER_RESUME: &str = "after-resume | <on>";
    const LOCK: &str = "lock | <lock>";

    #[test]
    fn config_follows_the_idle_times() {
        let tail = [SUSPEND, LOCK_BEFORE_SLEEP, AFTER_RESUME, LOCK];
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
                    "timeout | 19 | <off> | resume | <on>",
                    "timeout | 19 | <lock>"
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
                    "timeout | 21 | <off> | resume | <on>",
                    "timeout | 21 | <lock>"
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
            [&[SUSPEND, before_sleep, AFTER_RESUME][..], lock].concat()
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
                &[DIM, BLANK, "timeout | 330 | <lock>"],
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
    fn config_follows_the_sleep_action() {
        let tail = [LOCK_BEFORE_SLEEP, AFTER_RESUME, LOCK];
        let blank = IdleSettings {
            sleep: Some(SleepTimeout {
                timeout: 600,
                action: DISPLAY_OFF,
                resume: Some(DISPLAY_ON),
            }),
            ..defaults()
        };
        assert_eq!(
            config(&blank),
            lines(
                &[DIM, BLANK, IDLE_LOCK],
                &[&["timeout | 600 | <off> | resume | <on>"][..], &tail[..]].concat()
            )
        );
        // Nothing to do, or suspend held back by an inhibitor
        let nothing = IdleSettings {
            sleep: None,
            ..defaults()
        };
        assert_eq!(config(&nothing), lines(&[DIM, BLANK, IDLE_LOCK], &tail));
    }

    #[test]
    fn config_dims_to_idle_brightness() {
        let settings = IdleSettings {
            idle_brightness: 50,
            ..defaults()
        };
        let commands = swayidle_commands(&settings);
        assert_eq!(commands[0][2], dim_cmd(50));
        assert_eq!(config(&settings)[0], DIM);
        // Every command is a single line of the config file.
        let text = swayidle::config(&commands);
        assert_eq!(
            text.lines().filter(|l| !l.starts_with('#')).count(),
            commands.len()
        );
    }

    /// Run `cmd` through `sh -c`, as swayidle does, with stand-ins for
    /// light (at `brightness`) and bc, and return the light calls that set
    /// the brightness and the brightness saved for the resume command.
    fn run_dim(dir: &std::path::Path, cmd: &str, brightness: u32) -> (Vec<String>, String) {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            bin.join("light"),
            format!(
                "#!/bin/sh\nif [ $# -eq 0 ]; then echo {brightness}; \
                 else echo \"$*\" >> \"$XDG_RUNTIME_DIR/light.log\"; fi\n"
            ),
        )
        .unwrap();
        fs::write(
            bin.join("bc"),
            "#!/bin/sh\nread a op b\n[ \"$op\" = '>' ] || exit 2\n\
             if [ \"$a\" -gt \"$b\" ]; then echo 1; else echo 0; fi\n",
        )
        .unwrap();
        for f in ["light", "bc"] {
            fs::set_permissions(bin.join(f), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = fs::remove_file(dir.join("light.log"));
        let status = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("XDG_RUNTIME_DIR", dir)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "{cmd}");
        let calls = fs::read_to_string(dir.join("light.log"))
            .map(|l| l.lines().map(str::to_string).collect())
            .unwrap_or_default();
        let saved = fs::read_to_string(dir.join("screen_brightness_old.var")).unwrap_or_default();
        (calls, saved.trim().to_string())
    }

    #[test]
    fn dim_saves_the_brightness_and_dims_only_a_brighter_screen() {
        let dir =
            std::env::temp_dir().join(format!("regolith-powerd-test-{}-dim", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let dim = dim_cmd(30);
        assert_eq!(
            run_dim(&dir, &dim, 80),
            (vec!["-S 30".to_string()], "80".into())
        );
        assert_eq!(run_dim(&dir, RESTORE_BRIGHTNESS, 30).0, ["-S 80"]);
        assert_eq!(run_dim(&dir, &dim, 30), (vec![], "30".into()));
        assert_eq!(run_dim(&dir, &dim, 20), (vec![], "20".into()));
        assert_eq!(run_dim(&dir, RESTORE_BRIGHTNESS, 20).0, ["-S 20"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// Ask [`Manager::run`] to bring swayidle in line with the current settings.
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
    use super::request_reload;
    use std::{sync::mpsc, time::Duration};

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

/// Turn every output off and on again. swayidle runs its commands through
/// `sh -c` in powerd's working directory (the home directory), so the `*`
/// has to be quoted, or the shell replaces it with the file names there.
const DISPLAY_OFF: &str = "swaymsg output '*' dpms off";
const DISPLAY_ON: &str = "swaymsg output '*' dpms on";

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
const JUST_LOCKED_BLANK_SECS: u32 = 5;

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
/// turned off.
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
        command.append(&mut Manager::get_resume_cmd(&format!(
            "if [ -e \"{LOCKED_BLANK_MARK}\" ]; then rm -f \"{LOCKED_BLANK_MARK}\"; {DISPLAY_ON}; fi"
        )));
        command
    })
    .collect()
}

/// Shell command that turns the outputs off if the screen is locked and,
/// with `locked_for_at_most`, has been locked for no more seconds than that.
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
        "if [ \"$({CALL} GetActive 2>/dev/null)\" = \"b true\" ]{recently}; then \
         {DISPLAY_OFF} && touch \"{LOCKED_BLANK_MARK}\"; fi"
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
    /// the swaymsg calls.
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
        let off = vec!["output * dpms off".to_string()];
        let on = vec!["output * dpms on".to_string()];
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
/// `action`, and `resume` when the user comes back.
#[derive(Debug, PartialEq)]
struct SleepTimeout {
    timeout: u32,
    action: &'static str,
    resume: Option<&'static str>,
}

#[cfg(test)]
mod idle_tests {
    use super::{
        IdleContext, IdleState, Manager, SleepInactiveAcType as Ac,
        SleepInactiveBatteryType as Battery, SleepTimeout, DISPLAY_OFF, DISPLAY_ON,
    };

    const ON_AC: IdleContext = IdleContext {
        on_battery: false,
        suspend_inhibited: false,
    };
    const ON_BATTERY: IdleContext = IdleContext {
        on_battery: true,
        suspend_inhibited: false,
    };

    #[test]
    fn only_the_sleep_action_of_the_power_source_in_use_is_armed() {
        let suspend = |timeout| SleepTimeout {
            timeout,
            action: "systemctl suspend",
            resume: None,
        };
        let blank = |timeout| SleepTimeout {
            timeout,
            action: DISPLAY_OFF,
            resume: Some(DISPLAY_ON),
        };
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
        let inhibited = |on_battery| IdleContext {
            on_battery,
            suspend_inhibited: true,
        };
        for ctx in [inhibited(false), inhibited(true)] {
            for (ac, battery) in [
                (Ac::Suspend, Battery::Suspend),
                (Ac::Hibernate, Battery::Hibernate),
            ] {
                assert_eq!(Manager::sleep_timeout(ctx, ac, 60, battery, 60), None);
            }
        }
        // The other actions go on.
        let blank = SleepTimeout {
            timeout: 60,
            action: DISPLAY_OFF,
            resume: Some(DISPLAY_ON),
        };
        assert_eq!(
            Manager::sleep_timeout(inhibited(false), Ac::Blank, 60, Battery::Suspend, 30),
            Some(blank)
        );
        let logout = SleepTimeout {
            timeout: 30,
            action: "gnome-session-quit --no-prompt",
            resume: None,
        };
        assert_eq!(
            Manager::sleep_timeout(inhibited(true), Ac::Suspend, 60, Battery::Logout, 30),
            Some(logout)
        );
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
    }
}

#[derive(Debug)]
enum KeySymAction {
    Unbind { key: String },
    ReBind { key: String, action: String },
}

const POWER_OFF_KEY: &str = "XF86Poweroff";

/// Bind the power button again after every sway reload.
///
/// The binding is added over sway IPC, and `swaymsg reload` (Super+Shift+C,
/// and `regolith-look` after every look change) rebuilds the bindings from
/// the config files, which drops it. powerd keeps logind's power key
/// inhibitor, so the button then did nothing at all.
///
/// The reload events are read in a thread of their own, as the sway IPC
/// client blocks; the binding is set on the main context, where the
/// settings live.
fn rebind_power_button_after_reloads() {
    let (send_reload, recv_reload) = async_channel::unbounded();
    std::thread::spawn(move || {
        let result = swayipc::Connection::new().and_then(|conn| {
            watch_sway_reloads(conn, || {
                let _ = send_reload.try_send(());
            })
        });
        if let Err(e) = result {
            g_log!(
                glib::LogLevel::Warning,
                "Stopped following sway reloads: {e}"
            );
        }
    });
    glib::spawn_future_local(async move {
        let power_settings = PowerSettings::new();
        while recv_reload.recv().await.is_ok() {
            if let Err(e) = power_settings.handle_power_btn_action_change() {
                g_log!(
                    glib::LogLevel::Warning,
                    "Cannot bind the power button after a sway reload: {e}"
                );
            }
        }
    });
}

/// Call `on_reload` after every sway config reload (the workspace event
/// with change `reload`, sent once the new config is in place), until the
/// connection to sway ends.
fn watch_sway_reloads(
    conn: swayipc::Connection,
    mut on_reload: impl FnMut(),
) -> swayipc::Fallible<()> {
    for event in conn.subscribe([swayipc::EventType::Workspace])? {
        if let swayipc::Event::Workspace(workspace) = event? {
            if workspace.change == swayipc::WorkspaceChange::Reload {
                on_reload();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod sway_reload_tests {
    use super::watch_sway_reloads;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    /// A sway IPC message: magic, payload length, type, payload.
    fn ipc_message(kind: u32, payload: &str) -> Vec<u8> {
        let mut msg = b"i3-ipc".to_vec();
        msg.extend((payload.len() as u32).to_ne_bytes());
        msg.extend(kind.to_ne_bytes());
        msg.extend(payload.as_bytes());
        msg
    }

    #[test]
    fn follows_sway_reloads_until_sway_goes_away() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let fake_sway = std::thread::spawn(move || {
            let mut header = [0u8; 14];
            server.read_exact(&mut header).unwrap();
            assert_eq!(&header[..6], b"i3-ipc");
            let len = u32::from_ne_bytes(header[6..10].try_into().unwrap());
            let kind = u32::from_ne_bytes(header[10..14].try_into().unwrap());
            let mut payload = vec![0u8; len as usize];
            server.read_exact(&mut payload).unwrap();
            assert_eq!(kind, 2, "SUBSCRIBE");
            assert_eq!(String::from_utf8(payload).unwrap(), r#"["workspace"]"#);
            server
                .write_all(&ipc_message(2, r#"{"success":true}"#))
                .unwrap();
            // Workspace events; only "reload" counts.
            for change in ["reload", "init", "empty", "reload"] {
                let event = format!(r#"{{"change":"{change}","current":null,"old":null}}"#);
                server.write_all(&ipc_message(0x8000_0000, &event)).unwrap();
            }
            // Dropping the socket stands for sway exiting.
        });
        let mut reloads = 0;
        let result = watch_sway_reloads(swayipc::Connection::from(client), || reloads += 1);
        fake_sway.join().unwrap();
        assert_eq!(reloads, 2);
        assert!(result.is_err());
    }
}

impl PowerSettings {
    // Requires settings HandlePowerKey=ignore in logind.conf
    fn handle_power_btn_action_change(&self) -> Result<(), Box<dyn Error>> {
        use PowerButtonAction::*;
        let mut sway_conn = swayipc::Connection::new()?;
        use KeySymAction::*;
        let btn_change_action = match self.power_button_action() {
            Nothing => Unbind {
                key: POWER_OFF_KEY.to_string(),
            },
            Suspend => ReBind {
                key: POWER_OFF_KEY.to_string(),
                action: "systemctl suspend".to_string(),
            },
            Hibernate => ReBind {
                key: POWER_OFF_KEY.to_string(),
                action: "systemctl hibernate".to_string(),
            },
            Interactive => ReBind {
                key: POWER_OFF_KEY.to_string(),
                // TODO: Replace with a more sensible action (Prefferably user defined)
                action: "swaynag -t warning -m 'Do you really want to shutdown' -b 'Shutdown' '/usr/bin/gnome-session-quit --power-off --no-prompt'".to_string()
            }
        };

        match btn_change_action {
            Unbind { ref key } => sway_conn.run_command(format!("unbindsym {key}"))?,
            ReBind {
                ref key,
                ref action,
            } => {
                let _ = sway_conn.run_command(format!("unbindsym {key}"));
                sway_conn.run_command(format!("bindsym {key} exec \"{action}\""))?
            }
        };

        Ok(())
    }
}
fn main() {
    // The lock screen's D-Bus interface, which gnome-flashback provides in
    // the X11 session. It runs in a thread of its own.
    screensaver::start();

    // The idle monitor that gnome-session's presence and other GNOME
    // components ask for idle time, which gnome-flashback provides in the
    // X11 session. It follows sway's idle notifications in threads of its
    // own.
    idle_monitor::start();

    let app = Application::new(Some("org.regolith.powerd"), ApplicationFlags::IS_SERVICE);

    // Keep the application alive until the end of the program
    let hold_guard = ManuallyDrop::new(app.hold());

    // Removable-media automount, which gnome-flashback provides in the X11
    // session.
    let _automount = automount::start();

    // Take over power-key and lid-switch handling from logind for the
    // daemon's lifetime, once the session main context starts running.
    glib::spawn_future_local(async {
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
    });

    // Bridge GNOME session inhibition to logind, which swayidle already honors.
    let session_settings = Rc::new(SessionSettings::new());
    let manager = Manager::new(session_settings.clone());
    let idle = manager.idle_state();
    glib::spawn_future_local(session::run_inhibits(session_settings, idle.clone()));

    // Follow the power source, as gnome-settings-daemon does through UPower.
    glib::spawn_future_local(power_source::run(idle));

    // The confirmation that gnome-session asks the shell for before ending
    // the session, which gnome-flashback provides in the X11 session, and the
    // Displays panel's monitor labels, which are asked for under the same
    // name. They run in a thread of their own.
    end_session::start();

    manager.run().expect("Failed to run");

    // Hold the power-saver profile while the battery is low, as
    // gnome-settings-daemon's power plugin does.
    glib::spawn_future_local(profiles::run_power_saver());

    // Low-battery notifications, which gnome-settings-daemon's power
    // plugin gives the X11 session.
    glib::spawn_future_local(battery::run_warnings());

    app.run();

    // Drop the hold guard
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
