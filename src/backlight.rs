//! The screen backlight, without a setuid helper.
//!
//! The level is read from sysfs (`brightness` and `max_brightness` under
//! `/sys/class/backlight/<device>`), which anyone may read. It is written
//! through systemd-logind's `org.freedesktop.login1.Session.SetBrightness`,
//! which logind allows for the user of the session the device's seat belongs
//! to, without root, a setuid binary or membership in the `video` group.
//! The session is logind's `auto` one: the caller's own session, or, as for
//! this daemon, which runs as a systemd user service outside any session,
//! its user's graphical session.
//!
//! When logind can't set it (no system bus, no session, a logind older than
//! systemd 243), `light` sets it, as this daemon did before.

use glib::g_log;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use zbus::blocking::Connection;

pub const CLASS: &str = "/sys/class/backlight";

const LOGIND: &str = "org.freedesktop.login1";
const SESSION_AUTO: &str = "/org/freedesktop/login1/session/auto";
const SESSION_IFACE: &str = "org.freedesktop.login1.Session";

/// A backlight device: its name under the class and its range.
#[derive(Debug, PartialEq)]
pub struct Device {
    pub name: String,
    pub max: u32,
}

/// The rank of a backlight's `type`: firmware (ACPI) interfaces first, then
/// platform drivers, then raw GPU registers, as gnome-settings-daemon and
/// systemd-backlight prefer them.
fn rank(kind: &str) -> u8 {
    match kind.trim() {
        "firmware" => 0,
        "platform" => 1,
        "raw" => 2,
        _ => 3,
    }
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The backlight device under `class` to use: the best ranked type, and of
/// those the first by name. Devices without a usable range are left out.
pub fn find(class: &Path) -> Option<Device> {
    let mut found: Vec<(u8, Device)> = fs::read_dir(class)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let dir = entry.path();
            let max = read_u32(&dir.join("max_brightness")).filter(|&max| max > 0)?;
            let kind = fs::read_to_string(dir.join("type")).unwrap_or_default();
            let name = entry.file_name().into_string().ok()?;
            Some((rank(&kind), Device { name, max }))
        })
        .collect();
    found.sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| x.name.cmp(&y.name)));
    found.into_iter().next().map(|(_, device)| device)
}

/// `raw` of `max` in percent.
fn to_percent(raw: u32, max: u32) -> f64 {
    f64::from(raw) * 100.0 / f64::from(max)
}

/// `percent` of `max`, rounded, and at least 1 for any percentage above 0:
/// a dim to a low percentage of a short range must not turn the screen off.
fn to_raw(percent: f64, max: u32) -> u32 {
    let raw = (percent.clamp(0.0, 100.0) * f64::from(max) / 100.0).round() as u32;
    if percent > 0.0 {
        raw.max(1)
    } else {
        raw
    }
}

/// How the system bus is reached; tests use a private bus.
type Connect = Box<dyn FnMut() -> zbus::Result<Connection>>;

pub struct Backlight {
    class: PathBuf,
    light: PathBuf,
    connect: Connect,
    system: Option<Connection>,
    /// Whether the last write fell back to `light`, to log the change once.
    fell_back: bool,
}

impl Backlight {
    pub fn new() -> Self {
        Self::with(CLASS, "light", Box::new(Connection::system))
    }

    fn with(class: impl Into<PathBuf>, light: impl Into<PathBuf>, connect: Connect) -> Self {
        Self {
            class: class.into(),
            light: light.into(),
            connect,
            system: None,
            fell_back: false,
        }
    }

    /// Whether there is a backlight to control.
    pub fn present(&self) -> bool {
        find(&self.class).is_some()
    }

    /// The brightness in percent.
    pub fn read(&self) -> Option<f64> {
        let device = find(&self.class)?;
        let raw = read_u32(&self.class.join(&device.name).join("brightness"))?;
        Some(to_percent(raw.min(device.max), device.max))
    }

    /// Set the brightness to `percent`.
    pub fn write(&mut self, percent: f64) {
        let Some(device) = find(&self.class) else {
            return;
        };
        let raw = to_raw(percent, device.max);
        match self.set_with_logind(&device.name, raw) {
            Ok(()) => {
                if self.fell_back {
                    g_log!(glib::LogLevel::Info, "logind sets the backlight again");
                    self.fell_back = false;
                }
            }
            Err(e) => {
                if !self.fell_back {
                    g_log!(
                        glib::LogLevel::Info,
                        "logind cannot set the backlight ({e}), using light"
                    );
                    self.fell_back = true;
                }
                self.set_with_light(&device.name, percent);
            }
        }
    }

    fn set_with_logind(&mut self, name: &str, raw: u32) -> zbus::Result<()> {
        if self.system.is_none() {
            self.system = Some((self.connect)()?);
        }
        let system = self.system.as_ref().expect("connected above");
        let reply = system.call_method(
            Some(LOGIND),
            SESSION_AUTO,
            Some(SESSION_IFACE),
            "SetBrightness",
            &("backlight", name, raw),
        );
        match reply {
            Ok(_) => Ok(()),
            // logind answered: the connection is fine.
            Err(e @ zbus::Error::MethodError(..)) => Err(e),
            // Anything else may be a connection gone bad: start over next time.
            Err(e) => {
                self.system = None;
                Err(e)
            }
        }
    }

    /// `light`, aimed at the same device as the reads.
    fn set_with_light(&self, name: &str, percent: f64) {
        let value = format!("{:.2}", percent.clamp(0.0, 100.0));
        let status = Command::new(&self.light)
            .arg("-s")
            .arg(format!("sysfs/backlight/{name}"))
            .arg("-S")
            .arg(&value)
            .stdout(Stdio::null())
            .status();
        match status {
            Ok(status) if status.success() => {}
            Ok(status) => g_log!(glib::LogLevel::Warning, "light -S {value}: {status}"),
            Err(e) => g_log!(glib::LogLevel::Warning, "Cannot run light: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Child;
    use std::sync::{Arc, Mutex};
    use zbus::blocking::ConnectionBuilder;
    use zbus::dbus_interface;

    /// A directory for one test, gone when it is dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(test: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "regolith-powerd-test-{}-backlight-{test}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// A backlight class with `devices`: name, type, brightness, max.
        fn class(&self, devices: &[(&str, &str, u32, u32)]) -> PathBuf {
            let class = self.0.join("class");
            for (name, kind, brightness, max) in devices {
                let dir = class.join(name);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("type"), format!("{kind}\n")).unwrap();
                fs::write(dir.join("brightness"), format!("{brightness}\n")).unwrap();
                fs::write(dir.join("max_brightness"), format!("{max}\n")).unwrap();
            }
            fs::create_dir_all(&class).unwrap();
            class
        }

        /// A stand-in for `light` that appends its arguments to `calls`.
        fn light(&self) -> PathBuf {
            let light = self.0.join("light");
            let calls = self.0.join("calls");
            fs::write(
                &light,
                format!("#!/bin/sh\necho \"$*\" >> '{}'\n", calls.display()),
            )
            .unwrap();
            fs::set_permissions(&light, fs::Permissions::from_mode(0o755)).unwrap();
            light
        }

        fn light_calls(&self) -> String {
            fs::read_to_string(self.0.join("calls")).unwrap_or_default()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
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

    fn connect_to(address: &str) -> Connect {
        let address = address.to_string();
        Box::new(move || ConnectionBuilder::address(address.as_str())?.build())
    }

    type Calls = Arc<Mutex<Vec<(String, String, u32)>>>;

    /// logind's session object, as far as `SetBrightness` goes: it records
    /// the call and, as logind does, writes the value to the device.
    struct FakeSession {
        class: PathBuf,
        calls: Calls,
    }

    #[dbus_interface(name = "org.freedesktop.login1.Session")]
    impl FakeSession {
        fn set_brightness(&self, subsystem: &str, name: &str, brightness: u32) {
            self.calls
                .lock()
                .unwrap()
                .push((subsystem.into(), name.into(), brightness));
            fs::write(
                self.class.join(name).join("brightness"),
                brightness.to_string(),
            )
            .unwrap();
        }
    }

    #[test]
    fn firmware_backlights_come_before_platform_and_raw_ones() {
        let scratch = Scratch::new("find");
        let class = scratch.class(&[
            ("intel_backlight", "raw", 10, 1000),
            ("dell_backlight", "platform", 3, 15),
            ("acpi_video1", "firmware", 1, 7),
            ("acpi_video0", "firmware", 2, 0),
        ]);
        // acpi_video0 has no range.
        assert_eq!(
            find(&class),
            Some(Device {
                name: "acpi_video1".into(),
                max: 7
            })
        );
        fs::remove_dir_all(class.join("acpi_video1")).unwrap();
        assert_eq!(find(&class).unwrap().name, "dell_backlight");
        fs::remove_dir_all(class.join("dell_backlight")).unwrap();
        assert_eq!(find(&class).unwrap().name, "intel_backlight");
        fs::remove_dir_all(class.join("intel_backlight")).unwrap();
        assert_eq!(find(&class), None);
        assert_eq!(find(&scratch.0.join("missing")), None);
    }

    #[test]
    fn of_the_same_type_the_first_by_name_is_used() {
        let scratch = Scratch::new("same-type");
        let class = scratch.class(&[("nvidia_0", "raw", 10, 100), ("amdgpu_bl1", "raw", 10, 255)]);
        assert_eq!(find(&class).unwrap().name, "amdgpu_bl1");
    }

    #[test]
    fn percentages_map_to_the_device_range() {
        assert_eq!(to_percent(600, 1000), 60.0);
        assert_eq!(to_raw(60.0, 1000), 600);
        assert_eq!(to_raw(33.3, 255), 85);
        assert_eq!(to_raw(100.0, 7), 7);
        assert_eq!(to_raw(150.0, 7), 7);
        // A low dim on a short range still lights the screen.
        assert_eq!(to_raw(1.0, 7), 1);
        assert_eq!(to_raw(0.0, 7), 0);
    }

    #[test]
    fn the_brightness_is_read_from_sysfs() {
        let scratch = Scratch::new("read");
        let class = scratch.class(&[("intel_backlight", "raw", 300, 1200)]);
        let backlight = Backlight::with(
            &class,
            scratch.light(),
            Box::new(|| Err(zbus::Error::Unsupported)),
        );
        assert!(backlight.present());
        assert_eq!(backlight.read(), Some(25.0));
        fs::remove_dir_all(class.join("intel_backlight")).unwrap();
        assert!(!backlight.present());
        assert_eq!(backlight.read(), None);
    }

    #[test]
    fn logind_sets_the_brightness_and_light_is_not_run() {
        let scratch = Scratch::new("logind");
        let class = scratch.class(&[
            ("intel_backlight", "raw", 300, 1200),
            ("acpi_video0", "firmware", 3, 10),
        ]);
        let (_bus, address) = private_bus();
        let calls = Calls::default();
        let _logind = ConnectionBuilder::address(address.as_str())
            .unwrap()
            .name(LOGIND)
            .unwrap()
            .serve_at(
                SESSION_AUTO,
                FakeSession {
                    class: class.clone(),
                    calls: calls.clone(),
                },
            )
            .unwrap()
            .build()
            .unwrap();
        let mut backlight = Backlight::with(&class, scratch.light(), connect_to(&address));
        backlight.write(70.0);
        assert_eq!(backlight.read(), Some(70.0));
        backlight.write(1.0);
        assert_eq!(
            *calls.lock().unwrap(),
            [
                ("backlight".into(), "acpi_video0".into(), 7),
                ("backlight".into(), "acpi_video0".into(), 1),
            ]
        );
        assert_eq!(scratch.light_calls(), "");
    }

    #[test]
    fn light_sets_the_brightness_when_logind_cannot() {
        let scratch = Scratch::new("fallback");
        let class = scratch.class(&[("intel_backlight", "raw", 300, 1200)]);

        // No system bus at all.
        let mut backlight = Backlight::with(
            &class,
            scratch.light(),
            Box::new(|| Err(zbus::Error::Address("no bus".into()))),
        );
        backlight.write(30.0);
        assert_eq!(
            scratch.light_calls(),
            "-s sysfs/backlight/intel_backlight -S 30.00\n"
        );

        // A bus without logind.
        let (_bus, address) = private_bus();
        let mut backlight = Backlight::with(&class, scratch.light(), connect_to(&address));
        backlight.write(55.5);
        backlight.write(60.0);
        assert_eq!(
            scratch.light_calls(),
            "-s sysfs/backlight/intel_backlight -S 30.00\n\
             -s sysfs/backlight/intel_backlight -S 55.50\n\
             -s sysfs/backlight/intel_backlight -S 60.00\n"
        );
    }

    #[test]
    fn without_a_backlight_nothing_is_set() {
        let scratch = Scratch::new("none");
        let class = scratch.class(&[]);
        let mut backlight = Backlight::with(
            &class,
            scratch.light(),
            Box::new(|| panic!("no backlight, no bus")),
        );
        backlight.write(50.0);
        assert_eq!(scratch.light_calls(), "");
    }
}
