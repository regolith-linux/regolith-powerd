//! systemd-logind inhibitor locks taken by this daemon.

use glib::g_log;
use std::time::Duration;
use zbus::export::futures_util::StreamExt;
use zbus::zvariant::OwnedFd;
use zbus::{dbus_proxy, Result};

pub const WHO: &str = "regolith-powerd";

#[dbus_proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
pub trait Logind {
    #[allow(non_snake_case)]
    fn Inhibit(&self, what: &str, who: &str, why: &str, mode: &str) -> zbus::Result<OwnedFd>;

    /// Sent with `start` true before the system sleeps and false once it
    /// has resumed.
    #[dbus_proxy(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

/// Start the idle period over whenever the system resumes, as
/// gnome-settings-daemon does: if the user stays away, the idle-action
/// warning and the action come again, counted from the resume. swayidle
/// only starts counting again on activity. Never returns: connection
/// failures are logged and retried.
pub async fn run_resume_watch(idle: crate::IdleState) {
    loop {
        let result: Result<()> = async {
            let connection = zbus::Connection::system().await?;
            let proxy = LogindProxy::new(&connection).await?;
            let mut signals = proxy.receive_prepare_for_sleep().await?;
            while let Some(signal) = signals.next().await {
                if matches!(signal.args(), Ok(args) if !args.start) {
                    idle.start_idle_period_over();
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            g_log!(glib::LogLevel::Warning, "Cannot follow system resumes: {e}");
        }
        glib::timeout_future(Duration::from_secs(5)).await;
    }
}

pub async fn setup_logind_inhibits() -> Result<OwnedFd> {
    let connection = zbus::Connection::system().await?;
    let proxy = LogindProxy::new(&connection).await?;
    proxy
        .Inhibit(
            "handle-power-key:handle-lid-switch",
            WHO,
            "Power key action handled by regolith-powerd",
            "block",
        )
        .await
}

/// One named logind inhibitor lock slot. The lock is held while the slot
/// owns an fd; dropping the fd releases the inhibitor.
pub struct Lock {
    what: &'static str,
    mode: &'static str,
    fd: Option<OwnedFd>,
}

impl Lock {
    /// `mode` is logind's lock mode: `block` refuses every request, while
    /// `block-weak` only holds back requests nobody explicitly asked for.
    pub fn new(what: &'static str, mode: &'static str) -> Self {
        Self {
            what,
            mode,
            fd: None,
        }
    }

    /// Release the lock when `wanted` is false, take it when true and not yet
    /// held. Repeating the same state is a no-op.
    pub async fn sync(&mut self, proxy: &LogindProxy<'_>, wanted: bool) -> Result<()> {
        if !wanted {
            self.fd = None;
        } else if self.fd.is_none() {
            self.fd = Some(
                proxy
                    .Inhibit(self.what, WHO, "GNOME session inhibition", self.mode)
                    .await?,
            );
        }
        Ok(())
    }
}
