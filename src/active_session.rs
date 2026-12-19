//! Follow whether this daemon's login session is the active one on its seat
//! (logind's `Active`), so that the idle actions run only in the session the
//! user is in front of.
//!
//! The same user can run several sessions on one seat, one per virtual
//! terminal, and several users can each have a session there, each with its
//! own powerd. Only one of them is active; the others keep running in the
//! background, where nobody types. Their idle time only grows, so an idle
//! suspend armed there suspended the machine while the user was working in
//! the active session, and an idle dim set the backlight of the screen in
//! use. gnome-settings-daemon's power plugin arms no idle actions at all
//! while its session is inactive, and neither does powerd: the session is
//! put in the idle context ([`crate::IdleContext::session_inactive`]), and
//! a session in the background gets no swayidle timeout, only the lock
//! before a sleep and on logind's request. Coming back to the foreground
//! starts the idle period afresh.
//!
//! The shell guards of the idle actions also ask gnome-session's
//! `SessionIsActive` when they are due, which needs gnome-session and an
//! answer within 2 seconds; logind is asked here, in the daemon, and
//! nothing is armed in the background in the first place.
//!
//! The session is the one logind's `auto` resolves to: the session powerd
//! runs in, or the user's graphical session when powerd runs from the user's
//! service manager. When it cannot be found (no logind), the session counts
//! as active, which arms the idle actions as before. A session without a
//! seat is always active.

use glib::g_log;
use std::time::Duration;
use zbus::export::futures_util::{stream, StreamExt};
use zbus::zvariant::OwnedObjectPath;
use zbus::{dbus_proxy, Connection, Result};

use crate::IdleState;

const LOGIND: &str = "org.freedesktop.login1";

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
    #[dbus_proxy(property)]
    fn active(&self) -> zbus::Result<bool>;
}

async fn watch(system: &Connection, idle: &IdleState) -> Result<()> {
    let dbus = zbus::fdo::DBusProxy::new(system).await?;
    // Subscribe before reading, so that a change in between is not lost. A
    // restarted logind is read again.
    let owners = dbus
        .receive_name_owner_changed_with_args(&[(0, LOGIND)])
        .await?
        .map(|_| ());
    let path = LoginManagerProxy::new(system)
        .await?
        .get_session("auto")
        .await?;
    let session = LoginSessionProxy::builder(system)
        .path(path.clone())?
        .cache_properties(zbus::CacheProperties::No)
        .build()
        .await?;
    let properties = zbus::fdo::PropertiesProxy::builder(system)
        .destination(LOGIND)?
        .path(path)?
        .build()
        .await?;
    let changes = properties.receive_properties_changed().await?.map(|_| ());
    let mut updates = stream::select(changes, owners);
    loop {
        // While logind restarts, the last state stays.
        if let Ok(active) = session.active().await {
            idle.update(|c| c.session_inactive = !active);
        }
        if updates.next().await.is_none() {
            return Ok(());
        }
    }
}

/// Follow the session's `Active` for the lifetime of the daemon. While it
/// cannot be read, the last state stays.
pub async fn run(idle: IdleState) {
    let mut warned = false;
    loop {
        let result = async {
            let system = Connection::system().await?;
            watch(&system, &idle).await
        }
        .await;
        if let Err(e) = result {
            if !warned {
                g_log!(
                    glib::LogLevel::Warning,
                    "Cannot follow whether the session is active: {e}"
                );
                warned = true;
            }
        }
        glib::timeout_future(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use zbus::export::futures_util::{future, pin_mut};
    use zbus::{dbus_interface, ConnectionBuilder};

    const SESSION_PATH: &str = "/org/freedesktop/login1/session/_32";

    struct FakeManager;

    #[dbus_interface(name = "org.freedesktop.login1.Manager")]
    impl FakeManager {
        fn get_session(&self, session_id: &str) -> zbus::fdo::Result<OwnedObjectPath> {
            if session_id != "auto" {
                return Err(zbus::fdo::Error::Failed(format!("asked for {session_id}")));
            }
            Ok(OwnedObjectPath::try_from(SESSION_PATH).unwrap())
        }
    }

    struct FakeSession {
        active: bool,
    }

    #[dbus_interface(name = "org.freedesktop.login1.Session")]
    impl FakeSession {
        #[dbus_interface(property)]
        fn active(&self) -> bool {
            self.active
        }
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

    async fn start_logind(address: &str, active: bool) -> Connection {
        ConnectionBuilder::address(address)
            .unwrap()
            .name(LOGIND)
            .unwrap()
            .serve_at("/org/freedesktop/login1", FakeManager)
            .unwrap()
            .serve_at(SESSION_PATH, FakeSession { active })
            .unwrap()
            .build()
            .await
            .unwrap()
    }

    async fn set_active(logind: &Connection, active: bool) {
        let iface = logind
            .object_server()
            .interface::<_, FakeSession>(SESSION_PATH)
            .await
            .unwrap();
        iface.get_mut().await.active = active;
        iface
            .get()
            .await
            .active_changed(iface.signal_context())
            .await
            .unwrap();
    }

    /// Wait until the idle context says the session is (in)active, for at
    /// most 5 s.
    async fn expect_active(idle: &IdleState, active: bool) {
        for _ in 0..250 {
            if idle.get().session_inactive != active {
                return;
            }
            glib::timeout_future(Duration::from_millis(20)).await;
        }
        panic!("the session never became active={active}");
    }

    #[test]
    fn follows_the_session_active_state_and_logind_restarts() {
        let (_bus, address) = private_bus();
        glib::MainContext::new().block_on(async {
            let logind = start_logind(&address, false).await;
            let client = ConnectionBuilder::address(address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            let (send, reloads) = async_channel::bounded(1);
            let idle = IdleState::new(send);
            // Until it is known, the session counts as active.
            assert!(!idle.get().session_inactive);
            let watcher = watch(&client, &idle);
            let sequence = async {
                // Read at start: a session in the background.
                expect_active(&idle, false).await;
                assert_eq!(reloads.try_recv(), Ok(()));
                // The user switches to it, and away again.
                set_active(&logind, true).await;
                expect_active(&idle, true).await;
                assert_eq!(reloads.try_recv(), Ok(()));
                set_active(&logind, false).await;
                expect_active(&idle, false).await;
                assert_eq!(reloads.try_recv(), Ok(()));
                // An update that leaves the state as it is doesn't re-arm.
                set_active(&logind, false).await;
                glib::timeout_future(Duration::from_millis(300)).await;
                assert!(reloads.try_recv().is_err());
                // A restarted logind is read again.
                drop(logind);
                glib::timeout_future(Duration::from_millis(300)).await;
                let _logind = start_logind(&address, true).await;
                expect_active(&idle, true).await;
            };
            let watchdog = glib::timeout_future(Duration::from_secs(20));
            pin_mut!(watcher, sequence, watchdog);
            match future::select(watcher, future::select(sequence, watchdog)).await {
                future::Either::Left((result, _)) => panic!("watcher ended: {result:?}"),
                future::Either::Right((future::Either::Right(_), _)) => panic!("timed out"),
                future::Either::Right((future::Either::Left(_), _)) => {}
            }
        });
    }
}
