//! The power key, handled as gnome-settings-daemon's media-keys plugin
//! handles it in the X11 session.
//!
//! sway runs the key's binding, a `nop` whose only effect is the IPC binding
//! event that announces the press. What the press does is decided here at
//! every press, from the current `power-button-action`, the lock state that
//! `org.gnome.ScreenSaver` reports, logind's answer about the action, and
//! whether the machine has just woken up:
//!
//! - On a virtual machine every action but `nothing` powers off: that is how
//!   the host's shutdown request (an ACPI power-button event) arrives.
//! - An action logind cannot perform turns to the user instead, as the
//!   `interactive` action does.
//! - On the lock screen nothing is asked of the user: the `interactive`
//!   action stays silent and requests go without interactive authorization.
//!   The binding is a `--locked` one, so sway runs it on the lock screen too.
//! - The press that woke the machine up is not taken for a new request, and
//!   a press still being decided when the machine goes to sleep is dropped.
//!
//! A press is decided within [`DECISION_TIME`]: a chassis or support answer
//! that has not arrived by then counts as "physical machine" respectively
//! "not supported", so the request or prompt follows inside the key's
//! two-second budget.
//!
//! The actions themselves are requested from logind directly; powerd holds
//! logind's power-key inhibitor, so logind does not act on the key itself.

use glib::g_log;
use std::cell::RefCell;
use std::error::Error;
use std::future::Future;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};
use zbus::export::futures_util::future::{FutureExt, LocalBoxFuture, Shared};
use zbus::export::futures_util::StreamExt;
use zbus::{dbus_proxy, Connection, MethodFlags};

use crate::logind::LogindProxy;
use crate::screensaver::LockWatch;
use crate::{PowerButtonAction, PowerSettings};

/// The key sway binds.
pub const KEY: &str = "XF86PowerOff";

/// The command of the key's binding. sway's `nop` does nothing; the binding
/// event, which carries this command, tells powerd about the press.
pub const COMMAND: &str = "nop regolith-powerd power-key";

/// How long after waking up the key stays ignored, so that the press that
/// woke the machine does not send it straight back to sleep.
const RESUME_GRACE: Duration = Duration::from_secs(3);

/// How long after a press the answers it waits for (the chassis, while it
/// has not been read yet, and logind's `CanSuspend`/`CanHibernate`) are
/// honoured. Later ones count as missing, leaving time for the request or
/// prompt inside the press's two-second budget.
const DECISION_TIME: Duration = Duration::from_millis(1500);

/// logind's `SD_LOGIND_SKIP_INHIBITORS`: the user asked for it with the
/// key, so delay and block inhibitors do not hold the request back.
const SKIP_INHIBITORS: u64 = 1 << 4;

/// The confirmation prompt of the `interactive` action ("Power Off" in
/// Settings): gnome-session's power-off request, which shows the end-session
/// dialog from `end_session`, with the same question, 60-second countdown and
/// list of busy apps as the X11 session's dialog.
const PROMPT: &str = "/usr/bin/gnome-session-quit --power-off";

#[dbus_proxy(
    interface = "org.freedesktop.hostname1",
    default_service = "org.freedesktop.hostname1",
    default_path = "/org/freedesktop/hostname1"
)]
trait Hostnamed {
    #[dbus_proxy(property)]
    fn chassis(&self) -> zbus::Result<String>;
}

/// What logind is asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    Suspend,
    Hibernate,
    PowerOff,
}

impl Request {
    fn method(self) -> &'static str {
        match self {
            Request::Suspend => "SuspendWithFlags",
            Request::Hibernate => "HibernateWithFlags",
            Request::PowerOff => "PowerOffWithFlags",
        }
    }

    /// The flags argument of the method.
    fn flags(self) -> u64 {
        match self {
            Request::Suspend | Request::Hibernate => SKIP_INHIBITORS,
            Request::PowerOff => 0,
        }
    }
}

/// What a press asks for, from the setting and the chassis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    Nothing,
    /// The virtual machine's power off: no support check, no prompt and no
    /// interactive authorization.
    PowerOff,
    /// Suspend or hibernate, if logind says the machine can.
    Sleep(Request),
    Interactive,
}

fn plan(action: PowerButtonAction, vm: bool) -> Plan {
    match action {
        PowerButtonAction::Nothing => Plan::Nothing,
        _ if vm => Plan::PowerOff,
        PowerButtonAction::Suspend => Plan::Sleep(Request::Suspend),
        PowerButtonAction::Hibernate => Plan::Sleep(Request::Hibernate),
        PowerButtonAction::Interactive => Plan::Interactive,
    }
}

/// What a press finally does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Nothing,
    Prompt,
    Request { request: Request, interactive: bool },
}

/// Whether logind's `CanSuspend`/`CanHibernate` answer means the action is
/// available. A challenge only needs authorization, and an inhibited action
/// is still carried out once the inhibitor is skipped or gone; `na`, `no`
/// and anything unknown mean it is not.
fn supported(answer: &str) -> bool {
    matches!(
        answer,
        "yes" | "challenge" | "inhibited" | "inhibitor-blocked" | "challenge-inhibitor-blocked"
    )
}

/// The `interactive` action: the prompt, unless the screen is locked, where
/// nobody can answer it.
fn interactive(locked: bool) -> Outcome {
    if locked {
        Outcome::Nothing
    } else {
        Outcome::Prompt
    }
}

/// The outcome of a press. `support` is only called for suspend and
/// hibernate, and gives logind's answer (`None` when the call failed or the
/// answer came too late).
async fn decide<F, Fut>(plan: Plan, locked: bool, support: F) -> Outcome
where
    F: FnOnce(Request) -> Fut,
    Fut: Future<Output = Option<String>>,
{
    match plan {
        Plan::Nothing => Outcome::Nothing,
        Plan::PowerOff => Outcome::Request {
            request: Request::PowerOff,
            interactive: false,
        },
        Plan::Sleep(request) => match support(request).await {
            Some(answer) if supported(&answer) => Outcome::Request {
                request,
                interactive: !locked,
            },
            _ => interactive(locked),
        },
        Plan::Interactive => interactive(locked),
    }
}

/// `future`'s output if it is ready by `deadline`, `None` otherwise.
async fn by<F: Future>(deadline: Instant, future: F) -> Option<F::Output> {
    let left = deadline.saturating_duration_since(Instant::now());
    glib::future_with_timeout(left, future).await.ok()
}

/// The span from logind's `PrepareForSleep(true)` until [`RESUME_GRACE`]
/// after the following `PrepareForSleep(false)`, in which the key is
/// ignored, and the count of sleeps, which drops the presses that were
/// still being decided when the machine went to sleep.
#[derive(Debug, Default)]
struct ResumeWindow {
    asleep: bool,
    woke_at: Option<Instant>,
    sleeps: u64,
}

impl ResumeWindow {
    fn prepare_for_sleep(&mut self, start: bool, at: Instant) {
        if start {
            self.asleep = true;
            self.sleeps += 1;
        } else {
            self.asleep = false;
            self.woke_at = Some(at);
        }
    }

    fn ignores(&self, pressed_at: Instant) -> bool {
        self.asleep
            || self
                .woke_at
                .is_some_and(|woke| pressed_at.saturating_duration_since(woke) < RESUME_GRACE)
    }

    /// A mark to tell, with [`ResumeWindow::slept_since`], whether the
    /// machine went to sleep after it was taken.
    fn mark(&self) -> u64 {
        self.sleeps
    }

    fn slept_since(&self, mark: u64) -> bool {
        self.sleeps != mark
    }
}

/// Bind the key in the sway at the other end of `sway`, on the lock screen
/// too, replacing any binding it had. The sway link runs this on every sway
/// it finds and after every reload. A binding sway refuses is logged; only
/// losing sway is an error.
pub fn bind(sway: &mut swayipc::Connection) -> swayipc::Fallible<()> {
    // sway keeps a `--locked` binding apart from a plain one of the same
    // key, and prefers the plain one while unlocked: drop both. Unbinding a
    // key that is not bound is refused, which is fine.
    sway.run_command(format!("unbindsym {KEY}"))?;
    sway.run_command(format!("unbindsym --locked {KEY}"))?;
    for outcome in sway.run_command(format!("bindsym --locked --no-repeat {KEY} {COMMAND}"))? {
        if let Err(e) = outcome {
            g_log!(glib::LogLevel::Warning, "Cannot bind the power key: {e}");
        }
    }
    Ok(())
}

/// Whether hostnamed says this is a virtual machine; without hostnamed the
/// machine is not taken for one.
async fn read_vm() -> bool {
    let read = async {
        let system = Connection::system().await?;
        HostnamedProxy::builder(&system)
            .cache_properties(zbus::CacheProperties::No)
            .build()
            .await?
            .chassis()
            .await
    };
    match read.await {
        Ok(chassis) => chassis == "vm",
        Err(e) => {
            g_log!(glib::LogLevel::Info, "No chassis from hostnamed: {e}");
            false
        }
    }
}

/// The chassis hostnamed reports, read once, as the daemon starts.
pub struct Chassis(async_channel::Receiver<bool>);

/// Start reading the chassis, in a thread of its own so that a hostnamed
/// that is slow or missing holds up nothing, and as early as possible so
/// that the answer is there by the first press.
pub fn read_chassis() -> Chassis {
    let (send, recv) = async_channel::bounded(1);
    thread::spawn(move || {
        let _ = send.try_send(zbus::block_on(read_vm()));
    });
    Chassis(recv)
}

/// The chassis answer, for every press to wait on: `true` for a virtual
/// machine, `false` for anything else and when it could not be read.
type Vm = Shared<LocalBoxFuture<'static, bool>>;

impl Chassis {
    fn answer(self) -> Vm {
        let Chassis(recv) = self;
        async move { recv.recv().await.unwrap_or(false) }
            .boxed_local()
            .shared()
    }
}

async fn follow_sleep(logind: LogindProxy<'static>, window: Rc<RefCell<ResumeWindow>>) {
    let mut signals = match logind.receive_prepare_for_sleep().await {
        Ok(signals) => signals,
        Err(e) => {
            g_log!(
                glib::LogLevel::Warning,
                "Cannot follow logind's sleep and resume: {e}"
            );
            return;
        }
    };
    while let Some(signal) = signals.next().await {
        if let Ok(args) = signal.args() {
            window
                .borrow_mut()
                .prepare_for_sleep(args.start, Instant::now());
        }
    }
}

/// Ask logind whether it can carry out `request`.
async fn can(logind: &LogindProxy<'_>, request: Request) -> Option<String> {
    let answer = match request {
        Request::Suspend => logind.can_suspend().await,
        Request::Hibernate => logind.can_hibernate().await,
        Request::PowerOff => return Some("yes".to_string()),
    };
    answer
        .map_err(|e| g_log!(glib::LogLevel::Warning, "Cannot ask logind: {e}"))
        .ok()
}

/// Ask logind to carry out `request`, allowing it to authorize the caller
/// interactively when `interactive`.
async fn send(logind: &LogindProxy<'_>, request: Request, interactive: bool) -> zbus::Result<()> {
    let call_flags = if interactive {
        MethodFlags::AllowInteractiveAuth.into()
    } else {
        Default::default()
    };
    logind
        .inner()
        .call_with_flags::<_, _, ()>(request.method(), call_flags, &(request.flags(),))
        .await
        .map(|_| ())
}

/// A press of the key, announced by the sway at `sway` (its IPC socket).
pub struct KeyPress {
    pub at: Instant,
    pub sway: PathBuf,
}

/// Show the prompt in the sway the key was pressed in. That sway is the one
/// the sway link found, which the daemon's own environment may not name.
fn prompt(sway: &Path) -> Result<(), Box<dyn Error>> {
    let mut sway = swayipc::Connection::from(UnixStream::connect(sway)?);
    for outcome in sway.run_command(format!("exec {PROMPT}"))? {
        outcome?;
    }
    Ok(())
}

/// A press, with what was current when it was made.
struct Press {
    at: Instant,
    action: PowerButtonAction,
    locked: bool,
    /// The resume window's mark at the press.
    sleeps: u64,
    /// The sway the key was pressed in.
    sway: PathBuf,
}

/// The outcome of `press`, decided by [`DECISION_TIME`] after it.
async fn decide_press(press: &Press, logind: &LogindProxy<'_>, vm: Vm) -> Outcome {
    let deadline = press.at + DECISION_TIME;
    let vm = match press.action {
        PowerButtonAction::Nothing => false,
        _ => match vm.peek() {
            Some(vm) => *vm,
            None => by(deadline, vm).await.unwrap_or_else(|| {
                g_log!(
                    glib::LogLevel::Info,
                    "No chassis yet, the power key follows the physical machine's rules"
                );
                false
            }),
        },
    };
    let support = |request| async move {
        let answer = by(deadline, can(logind, request)).await;
        if answer.is_none() {
            g_log!(glib::LogLevel::Info, "logind did not answer in time");
        }
        answer.flatten()
    };
    decide(plan(press.action, vm), press.locked, support).await
}

async fn carry_out(
    press: Press,
    logind: LogindProxy<'static>,
    vm: Vm,
    window: Rc<RefCell<ResumeWindow>>,
) {
    let outcome = decide_press(&press, &logind, vm).await;
    if outcome != Outcome::Nothing && window.borrow().slept_since(press.sleeps) {
        // Once the machine has been sent to sleep the press is over.
        return;
    }
    match outcome {
        Outcome::Nothing => {}
        Outcome::Prompt => {
            if let Err(e) = prompt(&press.sway) {
                g_log!(glib::LogLevel::Warning, "Cannot show the power prompt: {e}");
            }
        }
        Outcome::Request {
            request,
            interactive,
        } => {
            if let Err(e) = send(&logind, request, interactive).await {
                g_log!(
                    glib::LogLevel::Warning,
                    "logind refused {}: {e}",
                    request.method()
                );
            }
        }
    }
}

/// Handle the presses sent to `presses` for the lifetime of the daemon.
pub async fn run(presses: async_channel::Receiver<KeyPress>, lock: LockWatch, chassis: Chassis) {
    let setup = async {
        let system = Connection::system().await?;
        LogindProxy::builder(&system)
            .cache_properties(zbus::CacheProperties::No)
            .build()
            .await
    };
    let logind = match setup.await {
        Ok(logind) => logind,
        Err(e) => {
            g_log!(glib::LogLevel::Warning, "The power key is not handled: {e}");
            return;
        }
    };
    let vm = chassis.answer();

    let window = Rc::new(RefCell::new(ResumeWindow::default()));
    glib::spawn_future_local(follow_sleep(logind.clone(), window.clone()));

    let settings = PowerSettings::new();
    while let Ok(KeyPress { at, sway }) = presses.recv().await {
        if window.borrow().ignores(at) {
            continue;
        }
        let press = Press {
            at,
            action: settings.power_button_action(),
            locked: lock.locked_since().is_some(),
            sleeps: window.borrow().mark(),
            sway,
        };
        // A press still being decided, or a pending authorization, must not
        // hold up the next press.
        glib::spawn_future_local(carry_out(press, logind.clone(), vm.clone(), window.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use zbus::{dbus_interface, ConnectionBuilder, MessageFlags, MessageHeader};

    const ACTIONS: [PowerButtonAction; 4] = [
        PowerButtonAction::Nothing,
        PowerButtonAction::Suspend,
        PowerButtonAction::Hibernate,
        PowerButtonAction::Interactive,
    ];

    #[test]
    fn virtual_machines_power_off_for_every_action_but_nothing() {
        for action in ACTIONS {
            let expected = match action {
                PowerButtonAction::Nothing => Plan::Nothing,
                _ => Plan::PowerOff,
            };
            assert_eq!(plan(action, true), expected);
        }
        assert_eq!(plan(PowerButtonAction::Nothing, false), Plan::Nothing);
        assert_eq!(
            plan(PowerButtonAction::Suspend, false),
            Plan::Sleep(Request::Suspend)
        );
        assert_eq!(
            plan(PowerButtonAction::Hibernate, false),
            Plan::Sleep(Request::Hibernate)
        );
        assert_eq!(
            plan(PowerButtonAction::Interactive, false),
            Plan::Interactive
        );
    }

    #[test]
    fn the_prompt_is_the_end_session_dialog() {
        assert_eq!(PROMPT, "/usr/bin/gnome-session-quit --power-off");
    }

    #[test]
    fn the_prompt_goes_to_the_sway_the_key_was_pressed_in() {
        use std::io::{Read, Write};
        let dir = std::env::temp_dir().join(format!("rpk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let sway = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0u8; 14];
            stream.read_exact(&mut header).unwrap();
            assert_eq!(&header[..6], b"i3-ipc");
            let len = u32::from_ne_bytes(header[6..10].try_into().unwrap());
            assert_eq!(u32::from_ne_bytes(header[10..14].try_into().unwrap()), 0);
            let mut payload = vec![0u8; len as usize];
            stream.read_exact(&mut payload).unwrap();
            let reply = br#"[{"success":true}]"#;
            let mut msg = b"i3-ipc".to_vec();
            msg.extend((reply.len() as u32).to_ne_bytes());
            msg.extend(0u32.to_ne_bytes());
            msg.extend(reply);
            stream.write_all(&msg).unwrap();
            String::from_utf8(payload).unwrap()
        });
        prompt(&path).unwrap();
        assert_eq!(sway.join().unwrap(), format!("exec {PROMPT}"));
        // No sway there: an error, not a panic.
        assert!(prompt(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_known_positive_answers_are_supported() {
        for answer in [
            "yes",
            "challenge",
            "inhibited",
            "inhibitor-blocked",
            "challenge-inhibitor-blocked",
        ] {
            assert!(supported(answer), "{answer}");
        }
        for answer in ["na", "no", "", "YES", "maybe"] {
            assert!(!supported(answer), "{answer}");
        }
    }

    fn outcome(plan: Plan, locked: bool, answer: Option<&str>) -> (Outcome, Vec<Request>) {
        let asked = RefCell::new(Vec::new());
        let outcome = glib::MainContext::default().block_on(decide(plan, locked, |request| {
            asked.borrow_mut().push(request);
            std::future::ready(answer.map(str::to_string))
        }));
        (outcome, asked.into_inner())
    }

    #[test]
    fn unsupported_actions_behave_as_interactive_and_the_lock_screen_stays_silent() {
        let suspend = Outcome::Request {
            request: Request::Suspend,
            interactive: true,
        };
        assert_eq!(
            outcome(Plan::Sleep(Request::Suspend), false, Some("yes")),
            (suspend, vec![Request::Suspend])
        );
        assert_eq!(
            outcome(Plan::Sleep(Request::Hibernate), true, Some("challenge")),
            (
                Outcome::Request {
                    request: Request::Hibernate,
                    interactive: false
                },
                vec![Request::Hibernate]
            )
        );
        for answer in [Some("na"), None] {
            assert_eq!(
                outcome(Plan::Sleep(Request::Hibernate), false, answer),
                (Outcome::Prompt, vec![Request::Hibernate])
            );
            assert_eq!(
                outcome(Plan::Sleep(Request::Suspend), true, answer),
                (Outcome::Nothing, vec![Request::Suspend])
            );
        }
        assert_eq!(
            outcome(Plan::Interactive, false, None),
            (Outcome::Prompt, vec![])
        );
        assert_eq!(
            outcome(Plan::Interactive, true, None),
            (Outcome::Nothing, vec![])
        );
        // The virtual machine's power off asks nothing, locked or not.
        for locked in [false, true] {
            assert_eq!(
                outcome(Plan::PowerOff, locked, Some("na")),
                (
                    Outcome::Request {
                        request: Request::PowerOff,
                        interactive: false
                    },
                    vec![]
                )
            );
        }
        assert_eq!(
            outcome(Plan::Nothing, false, Some("yes")),
            (Outcome::Nothing, vec![])
        );
    }

    #[test]
    fn the_key_is_ignored_from_sleep_until_three_seconds_after_waking() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut window = ResumeWindow::default();
        assert!(!window.ignores(at(0)));
        window.prepare_for_sleep(true, at(100));
        assert!(window.ignores(at(200)));
        // However long the machine sleeps.
        assert!(window.ignores(at(60_000)));
        window.prepare_for_sleep(false, at(60_000));
        assert!(window.ignores(at(62_999)));
        assert!(!window.ignores(at(63_000)));
        // Going to sleep again inside the three seconds starts over from the
        // latest wake-up, the earlier deadline no longer counts.
        window.prepare_for_sleep(true, at(70_000));
        window.prepare_for_sleep(false, at(70_500));
        window.prepare_for_sleep(true, at(72_000));
        assert!(window.ignores(at(74_000)));
        window.prepare_for_sleep(false, at(75_000));
        assert!(window.ignores(at(77_900)));
        assert!(!window.ignores(at(78_000)));
    }

    #[test]
    fn going_to_sleep_drops_the_presses_still_being_decided() {
        let start = Instant::now();
        let mut window = ResumeWindow::default();
        let mark = window.mark();
        assert!(!window.slept_since(mark));
        window.prepare_for_sleep(true, start);
        assert!(window.slept_since(mark));
        // Waking up does not bring the press back.
        window.prepare_for_sleep(false, start + Duration::from_secs(10));
        assert!(window.slept_since(mark));
        // A press made after waking up counts again.
        let mark = window.mark();
        assert!(!window.slept_since(mark));
    }

    #[test]
    fn answers_count_only_until_the_deadline() {
        // A context of its own: the timeouts are glib sources, and the
        // default context belongs to whichever test thread took it first.
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let start = Instant::now();
                let deadline = start + Duration::from_millis(300);
                // In time.
                let answer = context.block_on(by(deadline, async {
                    glib::timeout_future(Duration::from_millis(100)).await;
                    Some("yes".to_string())
                }));
                assert_eq!(answer, Some(Some("yes".to_string())));
                // Too late, and never: both end at the deadline.
                let late = context.block_on(by(deadline, async {
                    glib::timeout_future(Duration::from_millis(1000)).await;
                    Some("yes".to_string())
                }));
                assert_eq!(late, None);
                let never = context.block_on(by(deadline, std::future::pending::<()>()));
                assert_eq!(never, None);
                let waited = start.elapsed();
                // glib timeouts have millisecond granularity.
                assert!(waited >= Duration::from_millis(280), "{waited:?}");
                assert!(waited < Duration::from_millis(900), "{waited:?}");
                // A deadline already gone still takes an answer that is ready.
                assert_eq!(context.block_on(by(start, std::future::ready(7))), Some(7));
            })
            .unwrap();
    }

    struct Bus(Child);

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A private bus that stands in for the system bus.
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

    /// The calls logind got: method, flags argument and whether the caller
    /// allowed interactive authorization.
    type Calls = Arc<Mutex<Vec<(&'static str, u64, bool)>>>;

    struct FakeLogind {
        calls: Calls,
    }

    impl FakeLogind {
        fn record(&self, method: &'static str, flags: u64, header: &MessageHeader<'_>) {
            let interactive = header
                .primary()
                .flags()
                .contains(MessageFlags::AllowInteractiveAuth);
            self.calls
                .lock()
                .unwrap()
                .push((method, flags, interactive));
        }
    }

    #[dbus_interface(name = "org.freedesktop.login1.Manager")]
    impl FakeLogind {
        fn suspend_with_flags(&self, flags: u64, #[zbus(header)] header: MessageHeader<'_>) {
            self.record("SuspendWithFlags", flags, &header);
        }

        fn hibernate_with_flags(&self, flags: u64, #[zbus(header)] header: MessageHeader<'_>) {
            self.record("HibernateWithFlags", flags, &header);
        }

        fn power_off_with_flags(&self, flags: u64, #[zbus(header)] header: MessageHeader<'_>) {
            self.record("PowerOffWithFlags", flags, &header);
        }
    }

    #[test]
    fn requests_skip_inhibitors_and_allow_authorization_when_asked() {
        let (_bus, address) = private_bus();
        let calls = Calls::default();
        zbus::block_on(async {
            let _logind = ConnectionBuilder::address(address.as_str())?
                .name("org.freedesktop.login1")?
                .serve_at(
                    "/org/freedesktop/login1",
                    FakeLogind {
                        calls: calls.clone(),
                    },
                )?
                .build()
                .await?;
            let client = ConnectionBuilder::address(address.as_str())?
                .build()
                .await?;
            let logind = LogindProxy::new(&client).await?;
            send(&logind, Request::Suspend, true).await?;
            send(&logind, Request::Hibernate, false).await?;
            send(&logind, Request::PowerOff, false).await?;
            Ok::<_, zbus::Error>(())
        })
        .unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            [
                ("SuspendWithFlags", 16, true),
                ("HibernateWithFlags", 16, false),
                ("PowerOffWithFlags", 0, false),
            ]
        );
    }
}
