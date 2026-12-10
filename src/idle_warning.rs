//! The warning that an automatic suspend, hibernation or logout is coming,
//! which gnome-settings-daemon's power plugin shows in the X11 session: a
//! critical notification that stays up until the user comes back.
//!
//! swayidle tells when the warning is due and when the user is back: the
//! timeout and resume commands it runs for the warning (see
//! [`IdleWarnings::warning_cmd`] and [`IdleWarnings::close_cmd`]) only pass
//! that on to the daemon, through a FIFO in the runtime directory, and the
//! daemon shows and closes the notification over its own session bus
//! connection. So posting the warning takes one shell with builtins only,
//! rather than a D-Bus client started for each call, and every decision
//! about which warning is up is made in one place.
//!
//! The daemon sends the same request itself, in the name of the swayidle it
//! follows, when the sleep-inactive action counts from a moment other than
//! the last input (see [`IdleWarnings::warning_cmd`]), and it takes the
//! warning down when something holds the action back (see
//! [`IdleWarnings::withdraw`]).

use glib::g_log;
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::time::{Duration, Instant};
use zbus::dbus_proxy;
use zbus::zvariant::Value;

#[dbus_proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
    fn close_notification(&self, id: u32) -> zbus::Result<()>;
}

/// The warning for an idle action.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IdleWarning {
    /// Seconds idle after which it goes up
    pub delay: u32,
    pub summary: &'static str,
    pub body: &'static str,
}

impl IdleWarning {
    /// When the warning for an action `timeout` seconds idle goes up: at
    /// half of it, rounded down to whole seconds, and at least 1 second.
    pub fn delay(timeout: u32) -> u32 {
        (timeout / 2).max(1)
    }
}

/// Warning texts, (summary, body), as gnome-settings-daemon words them.
pub const SUSPEND_WARNING: (&str, &str) =
    ("Automatic Suspend", "Suspending soon because of inactivity");
pub const HIBERNATE_WARNING: (&str, &str) = (
    "Automatic Hibernation",
    "Suspending soon because of inactivity",
);
pub const LOGOUT_WARNING: (&str, &str) = (
    "Automatic Logout",
    "You will soon log out because of inactivity",
);

type Texts = (&'static str, &'static str);

/// The FIFO in the runtime directory through which swayidle's warning
/// commands reach the daemon, one line per request: `warn ID` when the
/// warning is due, `close ID` when the user is back (or swayidle stops),
/// ID being the one the daemon wrote into that swayidle's commands.
const FIFO: &str = "regolith-powerd-idle-warning.fifo";

/// The file in the runtime directory that holds the ids of the warnings
/// that are up, one per line, so that the next instance of the daemon
/// closes them should this one die meanwhile.
const SHOWN_FILE: &str = "regolith-powerd-idle-warning";

/// How many times in all a CloseNotification that fails is tried, and the
/// wait before the second try; the wait doubles with every further try.
/// A warning that could not be closed by then is still accounted for: the
/// next warning replaces it, and its id stays recorded for the next
/// instance of the daemon.
const CLOSE_ATTEMPTS: u32 = 6;
const FIRST_CLOSE_RETRY: Duration = Duration::from_millis(250);

/// `text` quoted for a POSIX shell.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Shell command that sends `request` for the swayidle with the id
/// `swayidle` to the daemon through the FIFO at `fifo`, whose path is
/// written into the command.
///
/// The FIFO is opened for reading and writing, which never blocks, so the
/// command returns at once even when no daemon reads it (the line is then
/// dropped with the last descriptor), and writes it in one go, so the lines
/// of concurrent commands do not mix. It is not run in the background, so
/// the daemon gets a swayidle's requests in the order swayidle ran them.
/// Without the FIFO it does nothing. It is a single line, like every
/// swayidle command here.
fn request_cmd(fifo: &Path, request: &str, swayidle: u32) -> String {
    format!(
        "p={}; [ ! -p \"$p\" ] || printf '{request} %s\\n' {swayidle} 1<>\"$p\"",
        shell_quote(&fifo.to_string_lossy())
    )
}

/// One call to the notification server, see [`Warnings::next`].
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// Show the warning of the idle period `token`, replacing the warning
    /// `replaces` (0 for none) in place.
    Notify {
        token: u64,
        replaces: u32,
        summary: &'static str,
        body: &'static str,
    },
    /// Close a warning (one the server or the user already dismissed is
    /// fine).
    Close(u32),
}

/// A warning that is up and has to come down.
#[derive(Debug)]
struct Stale {
    id: u32,
    /// How many CloseNotification calls for it failed so far.
    failures: u32,
    /// When to try again after a failure.
    retry_at: Option<Instant>,
}

/// Which warnings are up, and whose requests count.
///
/// The notification server is asked for one thing at a time ([`Self::next`],
/// answered by [`Self::notified`] or [`Self::closed`]), so a warning never
/// goes up while an earlier Notify is still unanswered: the id that answer
/// brings is closed, or passed on to the next warning, first.
///
/// Every request and every end of an idle period moves `period` on. A
/// Notify answered while its period still lasts is kept as the warning up;
/// one answered after its period ended (the user came back, swayidle was
/// restarted) has to come down at once, so a late answer never leaves a
/// warning up with nobody to close it. A warning that has to come down
/// stays accounted for until CloseNotification for it succeeds.
#[derive(Debug, Default)]
pub struct Warnings {
    /// The swayidle whose requests count, and the texts of its warning.
    swayidle: Option<(u32, Option<Texts>)>,
    period: u64,
    /// The warning of the current idle period, once the server answered.
    shown: Option<u32>,
    /// Warnings that are up and have to come down.
    stale: Vec<Stale>,
    /// The warning due in the current idle period, not asked for yet.
    due: Option<(u64, Texts)>,
    /// The call the server has not answered yet.
    busy: Option<Op>,
}

impl Warnings {
    /// The idle period ends for every swayidle (one is restarted): the
    /// warning up comes down, a Notify not answered yet is closed when its
    /// answer comes, and no swayidle's requests count until [`Self::follow`].
    pub fn end_period(&mut self) {
        self.period += 1;
        self.swayidle = None;
        self.due = None;
        self.retire_shown();
    }

    /// Take the requests of `swayidle`, which shows `texts` (none for an
    /// action without a warning).
    pub fn follow(&mut self, swayidle: u32, texts: Option<Texts>) {
        self.swayidle = Some((swayidle, texts));
    }

    /// Something now holds the action back (an inhibitor), and the swayidle
    /// followed may not run the resume command that would close the
    /// warning: the warning up comes down, and one due is not shown. The
    /// swayidle stays followed, so its next warning goes up as usual.
    pub fn withdraw(&mut self) {
        self.period += 1;
        self.due = None;
        self.retire_shown();
    }

    /// A warning that an earlier instance of the daemon left up.
    pub fn left_over(&mut self, id: u32) {
        if id != 0 {
            self.retire(id);
        }
    }

    fn retire_shown(&mut self) {
        if let Some(id) = self.shown.take() {
            self.retire(id);
        }
    }

    fn retire(&mut self, id: u32) {
        if !self.stale.iter().any(|s| s.id == id) {
            self.stale.push(Stale {
                id,
                failures: 0,
                retry_at: None,
            });
        }
    }

    /// A request line from the FIFO. Those of any swayidle but the one
    /// followed are ignored: one that is stopping, or that an earlier
    /// instance of the daemon left running, has had its idle period ended
    /// already.
    pub fn request(&mut self, line: &str) {
        let Some((what, id)) = line.trim().split_once(' ') else {
            return;
        };
        let Some((swayidle, texts)) = self.swayidle else {
            return;
        };
        if id.parse() != Ok(swayidle) {
            return;
        }
        match what {
            "warn" => {
                let Some(texts) = texts else {
                    return;
                };
                self.period += 1;
                // swayidle closes a warning before the next one is due; if
                // that close got lost, the new warning replaces the old one
                // rather than going up next to it.
                self.retire_shown();
                self.due = Some((self.period, texts));
            }
            "close" => self.withdraw(),
            _ => {}
        }
    }

    /// The next call to make, if any is due and none is waiting for its
    /// answer. A due warning goes first, replacing a warning that has to
    /// come down (so the count of warnings up never grows); then the
    /// warnings that have to come down are closed, those whose close failed
    /// once their retry is due.
    pub fn next(&mut self, now: Instant) -> Option<Op> {
        if self.busy.is_some() {
            return None;
        }
        let op = if let Some((token, (summary, body))) = self.due.take() {
            Op::Notify {
                token,
                replaces: self.stale.pop().map_or(0, |s| s.id),
                summary,
                body,
            }
        } else {
            let stale = self
                .stale
                .iter()
                .find(|s| s.failures < CLOSE_ATTEMPTS && s.retry_at.unwrap_or(now) <= now)?;
            Op::Close(stale.id)
        };
        self.busy = Some(op.clone());
        Some(op)
    }

    /// When a failed close is to be tried again, if one is.
    pub fn next_retry(&self) -> Option<Instant> {
        self.stale
            .iter()
            .filter(|s| s.failures < CLOSE_ATTEMPTS)
            .filter_map(|s| s.retry_at)
            .min()
    }

    /// The server answered the Notify from [`Self::next`] with `id`, or
    /// failed it (then nothing went up, and the warning it was to replace
    /// is still up).
    pub fn notified(&mut self, result: Result<u32, ()>) {
        let Some(Op::Notify {
            token, replaces, ..
        }) = self.busy.take()
        else {
            return;
        };
        match result {
            Ok(id) if token == self.period => self.shown = Some(id),
            Ok(id) => self.retire(id),
            Err(()) => self.left_over(replaces),
        }
    }

    /// The server answered the CloseNotification from [`Self::next`]: done,
    /// or failed (then it is tried again later).
    pub fn closed(&mut self, ok: bool, now: Instant) {
        let Some(Op::Close(id)) = self.busy.take() else {
            return;
        };
        if ok {
            self.stale.retain(|s| s.id != id);
        } else if let Some(stale) = self.stale.iter_mut().find(|s| s.id == id) {
            stale.retry_at = Some(now + FIRST_CLOSE_RETRY * 2u32.pow(stale.failures.min(16)));
            stale.failures += 1;
        }
    }

    /// The ids of the warnings that are, or may be, up: the one of this
    /// idle period, those that have to come down, and one that a Notify
    /// still unanswered is replacing.
    pub fn up(&self) -> Vec<u32> {
        let replacing = match self.busy {
            Some(Op::Notify { replaces, .. }) if replaces != 0 => Some(replaces),
            _ => None,
        };
        let mut ids: Vec<u32> = self.shown.into_iter().chain(replacing).collect();
        for stale in &self.stale {
            if !ids.contains(&stale.id) {
                ids.push(stale.id);
            }
        }
        ids
    }
}

type Connect = dyn Fn() -> Pin<Box<dyn Future<Output = zbus::Result<zbus::Connection>>>>;

/// [`Warnings`] at work: reads the requests from the FIFO and talks to the
/// notification server. Runs on the main context; nothing in it blocks.
#[derive(Clone)]
pub struct IdleWarnings {
    state: Rc<RefCell<Warnings>>,
    connect: Rc<Connect>,
    proxy: Rc<RefCell<Option<NotificationsProxy<'static>>>>,
    shown_file: Rc<PathBuf>,
    /// What was last written to `shown_file`.
    saved: Rc<RefCell<Option<Vec<u32>>>>,
    fifo: Rc<PathBuf>,
    /// Wakes the loop that makes the calls, see [`Self::make_calls`].
    wake: async_channel::Sender<()>,
}

impl IdleWarnings {
    /// Start in the session's runtime directory, on the session bus.
    pub fn start() -> Self {
        Self::start_in(
            &glib::user_runtime_dir(),
            Rc::new(|| Box::pin(zbus::Connection::session())),
        )
    }

    /// Start with the FIFO and the file in `dir`, connecting to the
    /// notification server with `connect`. The warnings that an earlier
    /// instance left up (as recorded in the file) are closed.
    pub fn start_in(dir: &Path, connect: Rc<Connect>) -> Self {
        let (wake, wakeups) = async_channel::bounded(1);
        let this = Self {
            state: Rc::default(),
            connect,
            proxy: Rc::default(),
            shown_file: Rc::new(dir.join(SHOWN_FILE)),
            saved: Rc::default(),
            fifo: Rc::new(dir.join(FIFO)),
            wake,
        };
        if let Ok(text) = std::fs::read_to_string(&*this.shown_file) {
            let mut state = this.state.borrow_mut();
            for id in text.lines().filter_map(|line| line.trim().parse().ok()) {
                state.left_over(id);
            }
        }
        match open_fifo(&this.fifo) {
            Ok(fifo) => this.read_requests(fifo),
            Err(e) => g_log!(
                glib::LogLevel::Warning,
                "Cannot take idle warning requests: {e}"
            ),
        }
        glib::spawn_future_local(this.clone().make_calls(wakeups));
        this
    }

    /// The command for the warning's timeout of the swayidle with the id
    /// `swayidle`: the warning is due. The daemon also runs it itself, in
    /// that swayidle's name: it counts only while that swayidle is the one
    /// followed, so a swayidle started since (a fresh idle period) is not
    /// warned for early.
    pub fn warning_cmd(&self, swayidle: u32) -> String {
        request_cmd(&self.fifo, "warn", swayidle)
    }

    /// The resume command for the warning's timeout of the swayidle with
    /// the id `swayidle`: the user is back, or swayidle is stopping (it
    /// runs the resume commands then too), so the warning comes down.
    pub fn close_cmd(&self, swayidle: u32) -> String {
        request_cmd(&self.fifo, "close", swayidle)
    }

    /// See [`Warnings::end_period`].
    pub fn end_period(&self) {
        self.state.borrow_mut().end_period();
        self.changed();
    }

    /// See [`Warnings::withdraw`].
    pub fn withdraw(&self) {
        self.state.borrow_mut().withdraw();
        self.changed();
    }

    /// See [`Warnings::follow`].
    pub fn follow(&self, swayidle: u32, warning: Option<&IdleWarning>) {
        let texts = warning.map(|w| (w.summary, w.body));
        self.state.borrow_mut().follow(swayidle, texts);
    }

    /// Record the change and let the calls it needs be made.
    fn changed(&self) {
        self.save();
        let _ = self.wake.try_send(());
    }

    /// Handle the requests from `fifo` as they come, on the thread-default
    /// main context.
    fn read_requests(&self, mut fifo: std::fs::File) {
        let this = self.clone();
        // The source wakes the reader below whenever the FIFO is readable.
        // It runs on the main context too, so the reader gets its turn.
        let (readable, wakeups) = async_channel::bounded(1);
        glib::unix_fd_source_new(
            fifo.as_raw_fd(),
            glib::IOCondition::IN,
            None,
            glib::Priority::DEFAULT,
            move |_, _| {
                let _ = readable.try_send(());
                glib::ControlFlow::Continue
            },
        )
        .attach(Some(&glib::MainContext::ref_thread_default()));
        glib::spawn_future_local(async move {
            let mut pending = Vec::new();
            while wakeups.recv().await.is_ok() {
                let mut buf = [0u8; 4096];
                loop {
                    match fifo.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => pending.extend_from_slice(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=end).collect();
                    this.state
                        .borrow_mut()
                        .request(&String::from_utf8_lossy(&line));
                }
                this.changed();
            }
        });
    }

    /// Make the calls [`Warnings`] asks for, one at a time, for as long as
    /// the daemon runs.
    async fn make_calls(self, wakeups: async_channel::Receiver<()>) {
        loop {
            let op = self.state.borrow_mut().next(Instant::now());
            self.save();
            match op {
                Some(Op::Notify {
                    replaces,
                    summary,
                    body,
                    ..
                }) => {
                    let result = async {
                        let hints = HashMap::from([
                            ("urgency", Value::U8(2)),
                            ("desktop-entry", Value::from("gnome-power-panel")),
                        ]);
                        let notifications = self.notifications().await?;
                        notifications
                            .notify("Power", replaces, "", summary, body, &[], hints, 0)
                            .await
                    }
                    .await;
                    if let Err(e) = &result {
                        g_log!(glib::LogLevel::Warning, "Cannot show the idle warning: {e}");
                        self.forget_connection(e);
                    }
                    self.state.borrow_mut().notified(result.map_err(drop));
                }
                Some(Op::Close(id)) => {
                    let result =
                        async { self.notifications().await?.close_notification(id).await }.await;
                    if let Err(e) = &result {
                        g_log!(
                            glib::LogLevel::Info,
                            "Cannot close the idle warning {id}, trying again later: {e}"
                        );
                        self.forget_connection(e);
                    }
                    self.state
                        .borrow_mut()
                        .closed(result.is_ok(), Instant::now());
                }
                None => {
                    if let Some(at) = self.state.borrow().next_retry() {
                        // On the thread-default main context, like the rest.
                        let wake = self.wake.clone();
                        glib::spawn_future_local(async move {
                            glib::timeout_future(at.saturating_duration_since(Instant::now()))
                                .await;
                            let _ = wake.try_send(());
                        });
                    }
                    if wakeups.recv().await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// Connect again next time, unless the server itself answered `error`.
    fn forget_connection(&self, error: &zbus::Error) {
        if !matches!(error, zbus::Error::MethodError(..) | zbus::Error::FDO(..)) {
            self.proxy.borrow_mut().take();
        }
    }

    /// Keep the ids of the warnings up in the file, or remove the file. The
    /// file is replaced in one go, so the next instance never reads half of
    /// it.
    fn save(&self) {
        let up = self.state.borrow().up();
        if self.saved.borrow().as_ref() == Some(&up) {
            return;
        }
        let result = if up.is_empty() {
            match std::fs::remove_file(&*self.shown_file) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                result => result,
            }
        } else {
            let text: String = up.iter().map(|id| format!("{id}\n")).collect();
            let partial = self.shown_file.with_extension("new");
            std::fs::write(&partial, text)
                .and_then(|()| std::fs::rename(&partial, &*self.shown_file))
        };
        match result {
            Ok(()) => *self.saved.borrow_mut() = Some(up),
            Err(e) => g_log!(
                glib::LogLevel::Warning,
                "Cannot record the idle warning: {e}"
            ),
        }
    }

    async fn notifications(&self) -> zbus::Result<NotificationsProxy<'static>> {
        if let Some(proxy) = self.proxy.borrow().clone() {
            return Ok(proxy);
        }
        let connection = (self.connect)().await?;
        let proxy = NotificationsProxy::builder(&connection)
            .cache_properties(zbus::CacheProperties::No)
            .build()
            .await?;
        Ok(self.proxy.borrow_mut().get_or_insert(proxy).clone())
    }
}

/// Make the FIFO at `path` (replacing anything else there) and open it for
/// reading, and writing too, so that the daemon never reads an end of file
/// when the last command closes it, and its open does not block.
fn open_fifo(path: &Path) -> std::io::Result<std::fs::File> {
    let is_fifo = std::fs::symlink_metadata(path).map(|m| m.file_type().is_fifo());
    if !matches!(is_fifo, Ok(true)) {
        if is_fifo.is_ok() {
            std::fs::remove_file(path)?;
        }
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        // SAFETY: mkfifo(3) reads the NUL-terminated path only.
        if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use zbus::{dbus_interface, ConnectionBuilder};

    #[test]
    fn warning_goes_up_at_half_the_timeout_and_at_least_after_a_second() {
        // timeout -> warning
        let cases = [(1200, 600), (8, 4), (7, 3), (3, 1), (2, 1), (1, 1)];
        for (timeout, delay) in cases {
            assert_eq!(IdleWarning::delay(timeout), delay, "timeout {timeout}");
        }
    }

    fn notify(token: u64, replaces: u32, (summary, body): Texts) -> Op {
        Op::Notify {
            token,
            replaces,
            summary,
            body,
        }
    }

    /// The next call, answered at once: a Notify with `id`, a close with
    /// success.
    fn call(w: &mut Warnings, id: u32) -> Option<Op> {
        let op = w.next(Instant::now());
        match op {
            Some(Op::Notify { .. }) => w.notified(Ok(id)),
            Some(Op::Close(_)) => w.closed(true, Instant::now()),
            None => {}
        }
        op
    }

    #[test]
    fn a_warning_is_shown_and_closed_by_the_id_the_server_returned() {
        let mut w = Warnings::default();
        w.follow(10, Some(SUSPEND_WARNING));
        // Nothing up: nothing to close.
        w.request("close 10\n");
        assert_eq!(call(&mut w, 0), None);
        w.request("warn 10\n");
        assert!(w.up().is_empty());
        assert_eq!(call(&mut w, 7), Some(notify(2, 0, SUSPEND_WARNING)));
        assert_eq!(w.up(), [7]);
        // Closed when the user comes back, once.
        w.request("close 10\n");
        assert_eq!(w.up(), [7]);
        assert_eq!(call(&mut w, 0), Some(Op::Close(7)));
        w.request("close 10\n");
        assert_eq!(call(&mut w, 0), None);
        assert!(w.up().is_empty());
        // The texts follow the action.
        w.follow(10, Some(LOGOUT_WARNING));
        w.request("warn 10");
        assert_eq!(call(&mut w, 8), Some(notify(5, 0, LOGOUT_WARNING)));
        w.request("close 10");
        call(&mut w, 0);
        w.follow(10, Some(HIBERNATE_WARNING));
        w.request("warn 10");
        assert_eq!(call(&mut w, 9), Some(notify(7, 0, HIBERNATE_WARNING)));
    }

    #[test]
    fn only_the_requests_of_the_swayidle_followed_count() {
        let mut w = Warnings::default();
        // None followed yet.
        w.request("warn 10");
        assert_eq!(call(&mut w, 1), None);
        // One whose action has no warning.
        w.follow(10, None);
        w.request("warn 10");
        assert_eq!(call(&mut w, 1), None);
        w.follow(10, Some(SUSPEND_WARNING));
        w.request("warn 10");
        assert_eq!(call(&mut w, 3), Some(notify(1, 0, SUSPEND_WARNING)));
        // Another swayidle (one stopping, or left by an earlier instance)
        // neither shows a warning nor closes this one.
        w.request("warn 11");
        w.request("close 11");
        for line in [
            "",
            "warn",
            "warn ",
            "warn 10x",
            "warn -10",
            "sleep 10",
            "close  10",
        ] {
            w.request(line);
            assert_eq!(call(&mut w, 4), None, "{line:?}");
        }
        assert_eq!(w.up(), [3]);
    }

    #[test]
    fn a_withdrawn_warning_comes_down_and_the_next_one_goes_up() {
        let mut w = Warnings::default();
        w.follow(10, Some(SUSPEND_WARNING));
        w.request("warn 10");
        assert_eq!(call(&mut w, 3), Some(notify(1, 0, SUSPEND_WARNING)));
        // An inhibitor holds the action back: swayidle drops the timeout
        // that fired without running its resume command.
        w.withdraw();
        assert_eq!(call(&mut w, 0), Some(Op::Close(3)));
        assert!(w.up().is_empty());
        // Withdrawing with nothing up does nothing.
        w.withdraw();
        assert_eq!(call(&mut w, 0), None);
        // The same swayidle is still followed: once the inhibitor is gone
        // its timeout fires again, and the warning goes up again.
        w.request("warn 10");
        assert_eq!(call(&mut w, 4), Some(notify(4, 0, SUSPEND_WARNING)));
        // A warning withdrawn while its Notify waits for the answer comes
        // down once the answer comes.
        w.request("close 10");
        call(&mut w, 0);
        w.request("warn 10");
        assert_eq!(w.next(Instant::now()), Some(notify(6, 0, SUSPEND_WARNING)));
        w.withdraw();
        w.notified(Ok(5));
        assert_eq!(call(&mut w, 0), Some(Op::Close(5)));
        assert!(w.up().is_empty());
        // A warning due but not asked for yet is not shown at all.
        w.request("warn 10");
        w.withdraw();
        assert_eq!(call(&mut w, 0), None);
    }

    #[test]
    fn a_late_answer_comes_down_once_the_idle_period_has_ended() {
        let mut w = Warnings::default();
        w.follow(10, Some(SUSPEND_WARNING));
        // The user comes back while Notify waits for its answer: the warning
        // comes down as soon as the answer comes.
        w.request("warn 10");
        assert_eq!(w.next(Instant::now()), Some(notify(1, 0, SUSPEND_WARNING)));
        w.request("close 10");
        assert_eq!(w.next(Instant::now()), None, "one call at a time");
        w.notified(Ok(5));
        assert_eq!(w.up(), [5]);
        assert_eq!(call(&mut w, 0), Some(Op::Close(5)));
        assert!(w.up().is_empty());
        // Likewise when swayidle is restarted meanwhile.
        w.request("warn 10");
        assert_eq!(w.next(Instant::now()), Some(notify(3, 0, SUSPEND_WARNING)));
        w.end_period();
        w.notified(Ok(6));
        assert_eq!(call(&mut w, 0), Some(Op::Close(6)));
        assert_eq!(call(&mut w, 0), None);
    }

    #[test]
    fn a_warning_asked_for_while_an_older_answer_is_due_replaces_it() {
        // The settings change while the server takes its time with the
        // Notify of the old idle period; the new period's warning comes due
        // before that answer. It is asked for only after the answer, and
        // replaces the late warning, so the two are never up together.
        let mut w = Warnings::default();
        w.follow(10, Some(SUSPEND_WARNING));
        w.request("warn 10");
        assert_eq!(w.next(Instant::now()), Some(notify(1, 0, SUSPEND_WARNING)));
        w.end_period();
        w.follow(11, Some(SUSPEND_WARNING));
        w.request("warn 11");
        assert_eq!(w.next(Instant::now()), None);
        w.notified(Ok(1));
        assert_eq!(w.up(), [1]);
        assert_eq!(call(&mut w, 1), Some(notify(3, 1, SUSPEND_WARNING)));
        assert_eq!(w.up(), [1]);
        assert_eq!(call(&mut w, 0), None);
        w.request("close 11");
        assert_eq!(call(&mut w, 0), Some(Op::Close(1)));
        assert!(w.up().is_empty());
    }

    #[test]
    fn a_warning_still_up_is_replaced_never_joined() {
        let mut w = Warnings::default();
        w.follow(10, Some(SUSPEND_WARNING));
        w.request("warn 10");
        assert_eq!(call(&mut w, 5), Some(notify(1, 0, SUSPEND_WARNING)));
        // Its close got lost.
        w.request("warn 10");
        // The server gives the replacement the same id; it is kept.
        assert_eq!(call(&mut w, 5), Some(notify(2, 5, SUSPEND_WARNING)));
        assert_eq!(w.up(), [5]);
        // A replacement answered after its period ended comes down.
        w.request("warn 10");
        assert_eq!(w.next(Instant::now()), Some(notify(3, 5, SUSPEND_WARNING)));
        assert_eq!(w.up(), [5], "the warning replaced is still accounted for");
        w.request("close 10");
        w.notified(Ok(5));
        assert_eq!(call(&mut w, 0), Some(Op::Close(5)));
        assert!(w.up().is_empty());
        // A replacement that fails leaves the old warning to come down.
        w.request("warn 10");
        call(&mut w, 6);
        w.request("warn 10");
        assert_eq!(w.next(Instant::now()), Some(notify(6, 6, SUSPEND_WARNING)));
        w.notified(Err(()));
        assert_eq!(w.up(), [6]);
        assert_eq!(call(&mut w, 0), Some(Op::Close(6)));
    }

    #[test]
    fn a_failed_close_keeps_the_warning_and_is_tried_again() {
        let mut w = Warnings::default();
        w.follow(10, Some(SUSPEND_WARNING));
        w.request("warn 10");
        call(&mut w, 4);
        w.request("close 10");
        let start = Instant::now();
        assert_eq!(w.next(start), Some(Op::Close(4)));
        w.closed(false, start);
        assert_eq!(w.up(), [4]);
        // Not before the retry is due.
        assert_eq!(w.next_retry(), Some(start + FIRST_CLOSE_RETRY));
        assert_eq!(w.next(start), None);
        let retry = start + FIRST_CLOSE_RETRY;
        assert_eq!(w.next(retry), Some(Op::Close(4)));
        w.closed(false, retry);
        assert_eq!(w.next_retry(), Some(retry + FIRST_CLOSE_RETRY * 2));
        assert_eq!(w.next(retry + FIRST_CLOSE_RETRY * 2), Some(Op::Close(4)));
        w.closed(true, retry + FIRST_CLOSE_RETRY * 2);
        assert!(w.up().is_empty());
        assert_eq!(w.next_retry(), None);
    }

    #[test]
    fn a_warning_that_cannot_be_closed_is_passed_on_to_the_next() {
        let mut w = Warnings::default();
        w.follow(10, Some(SUSPEND_WARNING));
        w.request("warn 10");
        call(&mut w, 4);
        w.request("close 10");
        let mut now = Instant::now();
        for _ in 0..CLOSE_ATTEMPTS {
            now += Duration::from_secs(60);
            assert_eq!(w.next(now), Some(Op::Close(4)));
            w.closed(false, now);
        }
        // No more tries, but still accounted for.
        assert_eq!(w.next(now + Duration::from_secs(3600)), None);
        assert_eq!(w.next_retry(), None);
        assert_eq!(w.up(), [4]);
        // The next warning replaces it.
        w.request("warn 10");
        assert_eq!(call(&mut w, 4), Some(notify(3, 4, SUSPEND_WARNING)));
        assert_eq!(w.up(), [4]);
        // A failed close of one warning does not hold the next one back.
        w.request("close 10");
        assert_eq!(w.next(now), Some(Op::Close(4)));
        w.closed(false, now);
        w.request("warn 10");
        assert_eq!(call(&mut w, 4), Some(notify(5, 4, SUSPEND_WARNING)));
    }

    #[test]
    fn the_warnings_an_earlier_instance_left_up_come_down() {
        let mut w = Warnings::default();
        w.left_over(9);
        w.left_over(9);
        w.left_over(0);
        w.left_over(8);
        assert_eq!(w.up(), [9, 8]);
        assert_eq!(call(&mut w, 0), Some(Op::Close(9)));
        assert_eq!(call(&mut w, 0), Some(Op::Close(8)));
        assert_eq!(call(&mut w, 0), None);
        // By the swayidle being restarted, whose requests stop counting.
        w.follow(10, Some(SUSPEND_WARNING));
        w.request("warn 10");
        call(&mut w, 5);
        w.end_period();
        assert_eq!(call(&mut w, 0), Some(Op::Close(5)));
        w.request("close 10");
        w.request("warn 10");
        assert_eq!(call(&mut w, 0), None);
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "regolith-powerd-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Run a swayidle command as swayidle does, through `sh -c`, with no
    /// runtime directory in its environment. Fails if it takes over 5
    /// seconds.
    fn run_cmd(cmd: &str) {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .env_remove("XDG_RUNTIME_DIR")
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "{cmd}");
                return;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("blocked: {cmd}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn read_all(fifo: &mut std::fs::File) -> String {
        let mut text = Vec::new();
        let mut buf = [0u8; 256];
        while let Ok(n) = fifo.read(&mut buf) {
            if n == 0 {
                break;
            }
            text.extend_from_slice(&buf[..n]);
        }
        String::from_utf8(text).unwrap()
    }

    #[test]
    fn swayidle_commands_send_one_line_with_the_swayidle_id() {
        // The path is written into the commands, quoted.
        let dir = test_dir("idle-warning-fifo-it's $HOME");
        let path = dir.join(FIFO);
        let mut fifo = open_fifo(&path).unwrap();
        let (warn, close) = (
            request_cmd(&path, "warn", 17),
            request_cmd(&path, "close", 17),
        );
        assert!(!warn.contains('\n') && !close.contains('\n'));
        run_cmd(&warn);
        run_cmd(&close);
        assert_eq!(read_all(&mut fifo), "warn 17\nclose 17\n");
        // Each names the swayidle it is meant for.
        let for_other = request_cmd(&path, "warn", 4242);
        assert!(!for_other.contains('\n'));
        run_cmd(&for_other);
        assert_eq!(read_all(&mut fifo), "warn 4242\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn swayidle_commands_never_block_nor_leave_anything_without_the_daemon() {
        let dir = test_dir("idle-warning-no-daemon");
        let path = dir.join(FIFO);
        let (warn, close) = (
            request_cmd(&path, "warn", 17),
            request_cmd(&path, "close", 17),
        );
        // No FIFO: nothing is created.
        run_cmd(&warn);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        // Something else in its place is left alone by the commands, and
        // replaced by the daemon.
        std::fs::write(&path, "x").unwrap();
        run_cmd(&warn);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
        drop(open_fifo(&path).unwrap());
        // A FIFO nobody reads (the daemon died): the commands return at
        // once, and their lines are gone with them.
        run_cmd(&warn);
        run_cmd(&close);
        let mut fifo = open_fifo(&path).unwrap();
        assert_eq!(read_all(&mut fifo), "");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct FakeNotifications {
        log: Arc<Mutex<Vec<String>>>,
        next_id: u32,
        /// Milliseconds to wait before answering the next Notify.
        delay_ms: Arc<Mutex<u64>>,
        /// How many of the next CloseNotification calls fail.
        failing_closes: Arc<Mutex<u32>>,
        /// The daemon's record of the warnings up, logged with a failure.
        shown_file: PathBuf,
    }

    #[dbus_interface(name = "org.freedesktop.Notifications")]
    impl FakeNotifications {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &mut self,
            app_name: &str,
            replaces_id: u32,
            app_icon: &str,
            summary: &str,
            body: &str,
            actions: Vec<&str>,
            hints: HashMap<&str, Value<'_>>,
            expire_timeout: i32,
        ) -> u32 {
            let delay = std::mem::take(&mut *self.delay_ms.lock().unwrap());
            std::thread::sleep(Duration::from_millis(delay));
            let id = if replaces_id != 0 {
                replaces_id
            } else {
                self.next_id += 1;
                self.next_id
            };
            let mut hints: Vec<String> = hints.iter().map(|(k, v)| format!("{k}={v}")).collect();
            hints.sort();
            self.log.lock().unwrap().push(format!(
                "notify {app_name} {replaces_id} [{app_icon}] {summary}: {body} \
                 {actions:?} {hints:?} {expire_timeout} -> {id}"
            ));
            id
        }
        fn close_notification(&mut self, id: u32) -> zbus::fdo::Result<()> {
            let mut failing = self.failing_closes.lock().unwrap();
            if *failing > 0 {
                *failing -= 1;
                let recorded = std::fs::read_to_string(&self.shown_file).unwrap_or_default();
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("close {id} failed, recorded {recorded:?}"));
                return Err(zbus::fdo::Error::Failed("not now".into()));
            }
            self.log.lock().unwrap().push(format!("close {id}"));
            Ok(())
        }
    }

    struct Bus(Child);

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Run the main context until `log` has `len` entries (and a little
    /// longer, for unexpected ones), at most 5 seconds.
    async fn wait_for(log: &Arc<Mutex<Vec<String>>>, len: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while log.lock().unwrap().len() < len && Instant::now() < deadline {
            glib::timeout_future(Duration::from_millis(10)).await;
        }
        glib::timeout_future(Duration::from_millis(200)).await;
        std::mem::take(&mut *log.lock().unwrap())
    }

    /// Run the main context for half a second, and take what `log` got.
    async fn quiet(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        glib::timeout_future(Duration::from_millis(500)).await;
        std::mem::take(&mut *log.lock().unwrap())
    }

    /// Run the main context until `path` holds `text` (None: is gone), at
    /// most 5 seconds.
    async fn wait_file(path: &Path, text: Option<&str>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(path).ok().as_deref() != text {
            assert!(Instant::now() < deadline, "{path:?} never held {text:?}");
            glib::timeout_future(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn the_daemon_shows_and_closes_the_warnings_swayidle_asks_for() {
        let dir = test_dir("idle-warning-daemon");
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon is needed to run this test");
        let mut address = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let _bus = Bus(child);
        let address = address.trim().to_string();
        let log = Arc::new(Mutex::new(Vec::new()));
        let delay_ms = Arc::new(Mutex::new(0));
        let failing_closes = Arc::new(Mutex::new(0));
        let shown_file = dir.join(SHOWN_FILE);
        let _service = zbus::block_on(async {
            ConnectionBuilder::address(address.as_str())?
                .name("org.freedesktop.Notifications")?
                .serve_at(
                    "/org/freedesktop/Notifications",
                    FakeNotifications {
                        log: log.clone(),
                        next_id: 0,
                        delay_ms: delay_ms.clone(),
                        failing_closes: failing_closes.clone(),
                        shown_file: shown_file.clone(),
                    },
                )?
                .build()
                .await
        })
        .unwrap();

        // Warnings an earlier instance left up.
        std::fs::write(&shown_file, "41\n42\n").unwrap();
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    let connect: Rc<Connect> = Rc::new(move || {
                        let address = address.clone();
                        Box::pin(async move {
                            ConnectionBuilder::address(address.as_str())?.build().await
                        })
                    });
                    let warnings = IdleWarnings::start_in(&dir, connect);
                    warnings.end_period();
                    assert_eq!(wait_for(&log, 2).await, ["close 41", "close 42"]);
                    wait_file(&shown_file, None).await;

                    let id = 17;
                    let (summary, body) = SUSPEND_WARNING;
                    let warning = IdleWarning {
                        delay: 4,
                        summary,
                        body,
                    };
                    warnings.follow(id, Some(&warning));
                    let suspend = "Power 0 [] Automatic Suspend: Suspending soon because \
                                   of inactivity [] [\"desktop-entry=\\\"gnome-power-panel\\\"\", \
                                   \"urgency=byte 0x02\"] 0";
                    run_cmd(&warnings.warning_cmd(id));
                    assert_eq!(wait_for(&log, 1).await, [format!("notify {suspend} -> 1")]);
                    wait_file(&shown_file, Some("1\n")).await;
                    run_cmd(&warnings.close_cmd(id));
                    assert_eq!(wait_for(&log, 1).await, ["close 1"]);
                    wait_file(&shown_file, None).await;

                    // The user comes back while Notify waits for its answer.
                    *delay_ms.lock().unwrap() = 500;
                    run_cmd(&warnings.warning_cmd(id));
                    glib::timeout_future(Duration::from_millis(100)).await;
                    run_cmd(&warnings.close_cmd(id));
                    assert_eq!(
                        wait_for(&log, 2).await,
                        [format!("notify {suspend} -> 2"), "close 2".to_string()]
                    );
                    wait_file(&shown_file, None).await;

                    // A close that fails once: the id stays recorded until
                    // the close goes through.
                    run_cmd(&warnings.warning_cmd(id));
                    assert_eq!(wait_for(&log, 1).await, [format!("notify {suspend} -> 3")]);
                    *failing_closes.lock().unwrap() = 1;
                    run_cmd(&warnings.close_cmd(id));
                    assert_eq!(
                        wait_for(&log, 2).await,
                        ["close 3 failed, recorded \"3\\n\"", "close 3"]
                    );
                    wait_file(&shown_file, None).await;

                    // The user is back before the request was read: no
                    // warning at all.
                    run_cmd(&warnings.warning_cmd(id));
                    run_cmd(&warnings.close_cmd(id));
                    assert_eq!(quiet(&log).await, Vec::<String>::new());

                    // Another swayidle's request (one stopping, or left by
                    // an earlier instance of the daemon).
                    run_cmd(&warnings.warning_cmd(id + 1));
                    assert_eq!(quiet(&log).await, Vec::<String>::new());

                    // The daemon's own request for the swayidle followed
                    // shows the warning; an inhibitor takes it down.
                    run_cmd(&warnings.warning_cmd(id));
                    assert_eq!(wait_for(&log, 1).await, [format!("notify {suspend} -> 4")]);
                    warnings.withdraw();
                    assert_eq!(wait_for(&log, 1).await, ["close 4"]);
                    wait_file(&shown_file, None).await;
                    // One for any other swayidle shows nothing.
                    run_cmd(&warnings.warning_cmd(id + 1));
                    assert_eq!(quiet(&log).await, Vec::<String>::new());

                    // Restarting swayidle closes the warning up.
                    run_cmd(&warnings.warning_cmd(id));
                    assert_eq!(wait_for(&log, 1).await, [format!("notify {suspend} -> 5")]);
                    warnings.end_period();
                    assert_eq!(wait_for(&log, 1).await, ["close 5"]);
                    wait_file(&shown_file, None).await;

                    // The next period's warning comes due while the old
                    // period's Notify still waits for its answer: it
                    // replaces the late one once that comes.
                    warnings.follow(id, Some(&warning));
                    *delay_ms.lock().unwrap() = 500;
                    run_cmd(&warnings.warning_cmd(id));
                    glib::timeout_future(Duration::from_millis(100)).await;
                    warnings.end_period();
                    warnings.follow(id, Some(&warning));
                    run_cmd(&warnings.warning_cmd(id));
                    let replace = suspend.replacen("Power 0", "Power 6", 1);
                    assert_eq!(
                        wait_for(&log, 2).await,
                        [
                            format!("notify {suspend} -> 6"),
                            format!("notify {replace} -> 6")
                        ]
                    );
                    wait_file(&shown_file, Some("6\n")).await;
                    run_cmd(&warnings.close_cmd(id));
                    assert_eq!(wait_for(&log, 1).await, ["close 6"]);
                    wait_file(&shown_file, None).await;
                })
            })
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
