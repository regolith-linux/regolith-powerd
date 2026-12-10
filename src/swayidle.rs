//! swayidle, which runs the idle actions, as the systemd user units
//! `regolith-swayidle.service` (data/regolith-swayidle.service), for the
//! screen, and `regolith-swayidle-sleep.service`
//! (data/regolith-swayidle-sleep.service), for the sleep-inactive action
//! and its warning.
//!
//! powerd writes swayidle's commands to a config file, which the unit hands
//! to swayidle with `-C`, and restarts the unit when the commands change.
//! systemd stops swayidle with SIGTERM, so it runs its pending resume
//! commands, and starts it again, with a growing delay, whenever it ends or
//! cannot be started; the reason goes to the journal under the unit's name.
//! A swayidle restarted that way reads the file powerd wrote last, so it
//! always runs the commands of the settings in force.

use std::{
    error::Error,
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
};
use zbus::{dbus_proxy, zvariant::OwnedObjectPath};

/// The systemd user unit that runs swayidle.
pub const UNIT: &str = "regolith-swayidle.service";

/// The systemd user unit that runs the swayidle of the sleep-inactive
/// action, so that its idle period can start over on its own.
pub const SLEEP_UNIT: &str = "regolith-swayidle-sleep.service";

/// The config file the unit passes to swayidle
/// (`%t/regolith-powerd/swayidle.conf`).
pub fn config_path() -> PathBuf {
    glib::user_runtime_dir()
        .join("regolith-powerd")
        .join("swayidle.conf")
}

/// The config file [`SLEEP_UNIT`] passes to swayidle
/// (`%t/regolith-powerd/swayidle-sleep.conf`).
pub fn sleep_config_path() -> PathBuf {
    glib::user_runtime_dir()
        .join("regolith-powerd")
        .join("swayidle-sleep.conf")
}

/// swayidle's config file for `commands`, each given as its words with the
/// keyword first (see [`crate::swayidle_commands`]): one command per line.
///
/// swayidle splits a line into words with wordexp(3), which expands `$`,
/// backquotes, `~` and globs and splits on blanks, as the shell does. So
/// every word after the keyword goes in single quotes, which keep it as it
/// is; swayidle reads the keyword itself before that, so it stays bare. A
/// word can't hold a newline, as swayidle reads the file line by line.
pub fn config(commands: &[Vec<String>]) -> String {
    let mut config = String::from(
        "# swayidle commands, written by regolith-powerd from the settings in force\n",
    );
    for command in commands {
        let mut words = command.iter();
        if let Some(keyword) = words.next() {
            config.push_str(keyword);
        }
        for word in words {
            debug_assert!(!word.contains('\n'), "{word}");
            config.push_str(" '");
            config.push_str(&word.replace('\'', r"'\''"));
            config.push('\'');
        }
        config.push('\n');
    }
    config
}

#[dbus_proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait SystemdManager {
    fn restart_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
    fn stop_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
    fn get_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;
}

/// Start swayidle's unit, or restart it when it runs, through the systemd
/// user manager. The `replace` mode also cancels a start that is waiting
/// out its delay after swayidle failed, so new settings apply at once.
pub async fn restart_unit() -> Result<(), Box<dyn Error>> {
    restart(UNIT).await
}

/// [`restart_unit`] for [`SLEEP_UNIT`].
pub async fn restart_sleep_unit() -> Result<(), Box<dyn Error>> {
    restart(SLEEP_UNIT).await
}

async fn restart(unit: &str) -> Result<(), Box<dyn Error>> {
    let session = zbus::Connection::session().await?;
    SystemdManagerProxy::new(&session)
        .await?
        .restart_unit(unit, "replace")
        .await?;
    Ok(())
}

/// Stop swayidle's unit through the systemd user manager, also cancelling a
/// start that is waiting out its delay. Used while sway is away: a swayidle
/// started then would only fail, or follow a sway that no longer answers.
/// systemd stops it with SIGTERM, so it runs its pending resume commands.
pub async fn stop_unit() -> Result<(), Box<dyn Error>> {
    stop(UNIT).await
}

/// [`stop_unit`] for [`SLEEP_UNIT`].
pub async fn stop_sleep_unit() -> Result<(), Box<dyn Error>> {
    stop(SLEEP_UNIT).await
}

async fn stop(unit: &str) -> Result<(), Box<dyn Error>> {
    let session = zbus::Connection::session().await?;
    SystemdManagerProxy::new(&session)
        .await?
        .stop_unit(unit, "replace")
        .await?;
    Ok(())
}

/// The pid of the swayidle the unit runs, if it runs one, from the
/// service's `MainPID` on the systemd user manager.
pub async fn main_pid() -> Option<u32> {
    let pid = async {
        let session = zbus::Connection::session().await?;
        let unit = SystemdManagerProxy::new(&session)
            .await?
            .get_unit(UNIT)
            .await?;
        let properties = zbus::fdo::PropertiesProxy::builder(&session)
            .destination("org.freedesktop.systemd1")?
            .path(unit.into_inner())?
            .build()
            .await?;
        let pid = properties
            .get(
                zbus::names::InterfaceName::from_static_str_unchecked(
                    "org.freedesktop.systemd1.Service",
                ),
                "MainPID",
            )
            .await?;
        Ok::<u32, Box<dyn Error>>(u32::try_from(pid)?)
    };
    // A unit that is not loaded, or runs nothing (pid 0), has no swayidle.
    pid.await.ok().filter(|&pid| pid != 0)
}

/// swayidle's config file and the way to restart swayidle so that it reads
/// it again ([`restart_unit`], or a stand-in in tests).
pub struct Swayidle<R> {
    path: PathBuf,
    restart: R,
    /// The config swayidle was last restarted with
    in_force: Option<String>,
}

impl<R, F> Swayidle<R>
where
    R: FnMut() -> F,
    F: Future<Output = Result<(), Box<dyn Error>>>,
{
    pub fn new(path: PathBuf, restart: R) -> Self {
        Self {
            path,
            restart,
            in_force: None,
        }
    }

    /// Whether [`Swayidle::apply`] with these arguments would restart
    /// swayidle.
    pub fn would_restart(&self, config: &str, restart: bool) -> bool {
        restart || self.in_force.as_deref() != Some(config)
    }

    /// Whether swayidle was last restarted with `config`.
    pub fn in_force(&self, config: &str) -> bool {
        self.in_force.as_deref() == Some(config)
    }

    /// Put `config` in force: write it and restart swayidle, unless swayidle
    /// was already restarted with this config and no `restart` is asked
    /// for. Restarting swayidle starts its idle count again, so an unchanged
    /// config leaves it running. Returns whether swayidle was restarted.
    /// After an error the next call writes and restarts again.
    pub async fn apply(&mut self, config: String, restart: bool) -> Result<bool, Box<dyn Error>> {
        if !self.would_restart(&config, restart) {
            return Ok(false);
        }
        // The file no longer matches what is in force once it is written.
        self.in_force = None;
        replace_file(&self.path, &config)?;
        (self.restart)().await?;
        self.in_force = Some(config);
        Ok(true)
    }
}

impl<R> Swayidle<R> {
    /// Stop swayidle with `stop` ([`stop_unit`], or a stand-in in tests).
    /// The next [`Swayidle::apply`] starts it again, even with the same
    /// config.
    pub async fn stop(
        &mut self,
        stop: impl Future<Output = Result<(), Box<dyn Error>>>,
    ) -> Result<(), Box<dyn Error>> {
        self.in_force = None;
        stop.await
    }
}

/// Replace the file at `path` with one holding `contents`, so that a
/// swayidle starting meanwhile reads either the old file or the new one.
fn replace_file(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    fs::write(&new, contents)?;
    fs::rename(&new, path)
}

/// The words of each command in a swayidle `config`, split by the shell,
/// which for these lines does what wordexp(3) does in swayidle.
#[cfg(test)]
pub fn split_config(config: &str) -> Vec<Vec<String>> {
    config
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("set -- {line}\nprintf '%s\\0' \"$@\""))
                .output()
                .unwrap();
            assert!(out.status.success(), "{line}");
            let words = String::from_utf8(out.stdout).unwrap();
            let words = words.strip_suffix('\0').unwrap_or(&words);
            words.split('\0').map(str::to_string).collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{config, split_config, Swayidle};
    use std::{cell::Cell, error::Error, fs, path::PathBuf, rc::Rc};

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "regolith-powerd-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn config_lines_split_back_into_the_words_of_each_command() {
        let commands: Vec<Vec<String>> = [
            &[
                "timeout",
                "300",
                "swaymsg output '*' dpms off",
                "resume",
                "a  b",
            ][..],
            &["timeout", "5", "echo \"$HOME\" `id` $(id) ~ * \\n; it's"],
            &["before-sleep", "x='1'; [ \"${x#'~/'}\" ]"],
            &["lock", ""],
        ]
        .iter()
        .map(|c| c.iter().map(|w| w.to_string()).collect())
        .collect();
        let config = config(&commands);
        assert!(config.starts_with("# "));
        assert_eq!(config.lines().count(), commands.len() + 1);
        assert_eq!(split_config(&config), commands);
        // The keyword is bare: swayidle matches it before expanding the line.
        let keywords: Vec<&str> = config
            .lines()
            .skip(1)
            .map(|l| l.split(' ').next().unwrap())
            .collect();
        assert_eq!(keywords, ["timeout", "timeout", "before-sleep", "lock"]);
    }

    /// A stand-in for [`super::restart_unit`] that counts its calls and
    /// fails while `fail` is set.
    fn stand_in(
        restarts: &Rc<Cell<u32>>,
        fail: &Rc<Cell<bool>>,
    ) -> impl FnMut() -> std::future::Ready<Result<(), Box<dyn Error>>> {
        let (restarts, fail) = (restarts.clone(), fail.clone());
        move || {
            restarts.set(restarts.get() + 1);
            std::future::ready(if fail.get() {
                Err("no systemd".into())
            } else {
                Ok(())
            })
        }
    }

    #[test]
    fn an_unchanged_config_leaves_swayidle_running() {
        let dir = test_dir("swayidle-apply");
        let path = dir.join("regolith-powerd/swayidle.conf");
        let restarts = Rc::new(Cell::new(0));
        let fail = Rc::new(Cell::new(false));
        let mut swayidle = Swayidle::new(path.clone(), stand_in(&restarts, &fail));
        let mut apply = |config: &str| {
            glib::MainContext::new()
                .block_on(swayidle.apply(config.to_string(), false))
                .unwrap()
        };

        // The first config starts swayidle, in a directory made for it.
        assert!(apply("timeout '300' 'a'\n"));
        assert_eq!(restarts.get(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), "timeout '300' 'a'\n");
        // The same config again: no restart, so the idle count goes on.
        assert!(!apply("timeout '300' 'a'\n"));
        assert!(!apply("timeout '300' 'a'\n"));
        assert_eq!(restarts.get(), 1);
        // A new config is written and swayidle restarted, once.
        assert!(apply("timeout '600' 'a'\n"));
        assert!(!apply("timeout '600' 'a'\n"));
        assert_eq!(restarts.get(), 2);
        assert_eq!(fs::read_to_string(&path).unwrap(), "timeout '600' 'a'\n");
        // Back to the first one is a change too.
        assert!(apply("timeout '300' 'a'\n"));
        assert_eq!(restarts.get(), 3);
        assert_eq!(fs::read_to_string(&path).unwrap(), "timeout '300' 'a'\n");
        // No temporary file is left behind.
        let files: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files, ["swayidle.conf"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_restart_asked_for_restarts_swayidle_with_the_same_config() {
        let dir = test_dir("swayidle-apply-restart");
        let path = dir.join("swayidle.conf");
        let restarts = Rc::new(Cell::new(0));
        let fail = Rc::new(Cell::new(false));
        let mut swayidle = Swayidle::new(path.clone(), stand_in(&restarts, &fail));
        let mut apply = |config: &str, restart: bool| {
            glib::MainContext::new()
                .block_on(swayidle.apply(config.to_string(), restart))
                .unwrap()
        };

        assert!(apply("a\n", false));
        assert!(!apply("a\n", false));
        assert_eq!(restarts.get(), 1);
        // Asked for: restarted although nothing changed, once.
        assert!(apply("a\n", true));
        assert_eq!(restarts.get(), 2);
        assert!(!apply("a\n", false));
        assert_eq!(restarts.get(), 2);
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stopped_swayidle_starts_again_with_the_same_config() {
        let dir = test_dir("swayidle-stop");
        let path = dir.join("swayidle.conf");
        let restarts = Rc::new(Cell::new(0));
        let fail = Rc::new(Cell::new(false));
        let mut swayidle = Swayidle::new(path.clone(), stand_in(&restarts, &fail));
        let context = glib::MainContext::new();

        assert!(context
            .block_on(swayidle.apply("a\n".to_string(), false))
            .unwrap());
        // Stopped, as when sway goes away.
        context
            .block_on(swayidle.stop(std::future::ready(Ok(()))))
            .unwrap();
        assert!(context
            .block_on(swayidle.apply("a\n".to_string(), false))
            .unwrap());
        assert_eq!(restarts.get(), 2);
        assert!(!context
            .block_on(swayidle.apply("a\n".to_string(), false))
            .unwrap());
        // Even a failed stop counts: swayidle may be gone anyway.
        assert!(context
            .block_on(swayidle.stop(std::future::ready(Err("no systemd".into()))))
            .is_err());
        assert!(context
            .block_on(swayidle.apply("a\n".to_string(), false))
            .unwrap());
        assert_eq!(restarts.get(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn would_restart_tells_what_apply_does() {
        let dir = test_dir("swayidle-would-restart");
        let restarts = Rc::new(Cell::new(0));
        let fail = Rc::new(Cell::new(false));
        let mut swayidle = Swayidle::new(dir.join("swayidle.conf"), stand_in(&restarts, &fail));
        assert!(swayidle.would_restart("a\n", false));
        glib::MainContext::new()
            .block_on(swayidle.apply("a\n".to_string(), false))
            .unwrap();
        assert!(!swayidle.would_restart("a\n", false));
        assert!(swayidle.would_restart("a\n", true));
        assert!(swayidle.would_restart("b\n", false));
        assert_eq!(restarts.get(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_config_in_force_is_the_one_swayidle_was_last_restarted_with() {
        let dir = test_dir("swayidle-in-force");
        let restarts = Rc::new(Cell::new(0));
        let fail = Rc::new(Cell::new(false));
        let mut swayidle = Swayidle::new(dir.join("swayidle.conf"), stand_in(&restarts, &fail));
        let context = glib::MainContext::new();
        assert!(!swayidle.in_force("a\n"));
        context
            .block_on(swayidle.apply("a\n".into(), false))
            .unwrap();
        assert!(swayidle.in_force("a\n") && !swayidle.in_force("b\n"));
        fail.set(true);
        assert!(context
            .block_on(swayidle.apply("b\n".into(), false))
            .is_err());
        assert!(!swayidle.in_force("a\n") && !swayidle.in_force("b\n"));
        // Stopped, as when sway goes away: no config is in force, so the
        // next apply starts it again whatever its config.
        fail.set(false);
        context
            .block_on(swayidle.apply("a\n".into(), false))
            .unwrap();
        assert!(swayidle.in_force("a\n"));
        context
            .block_on(swayidle.stop(std::future::ready(Ok(()))))
            .unwrap();
        assert!(!swayidle.in_force("a\n"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_restart_is_tried_again_on_the_next_reload() {
        let dir = test_dir("swayidle-apply-fail");
        let path = dir.join("swayidle.conf");
        let restarts = Rc::new(Cell::new(0));
        let fail = Rc::new(Cell::new(false));
        let mut swayidle = Swayidle::new(path.clone(), stand_in(&restarts, &fail));
        let mut apply = |config: &str| {
            glib::MainContext::new().block_on(swayidle.apply(config.to_string(), false))
        };

        assert!(apply("a\n").unwrap());
        fail.set(true);
        assert!(apply("b\n").is_err());
        assert_eq!(restarts.get(), 2);
        // The file was written: a swayidle that systemd restarts reads it.
        assert_eq!(fs::read_to_string(&path).unwrap(), "b\n");
        fail.set(false);
        // Neither the new config nor the previous one counts as in force.
        assert!(apply("a\n").unwrap());
        assert_eq!(restarts.get(), 3);
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\n");
        assert!(!apply("a\n").unwrap());
        assert_eq!(restarts.get(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }
}
