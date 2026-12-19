//! What to do with the content of a freshly mounted medium, as Settings'
//! Removable Media page asks for it. gnome-flashback does this in the X11
//! session; [`crate::automount`] calls on this module once a medium it
//! handles is mounted.
//!
//! The choices live in `org.gnome.desktop.media-handling`: for every
//! `x-content/*` type GIO can guess from a medium's files, the type's
//! default application is started (`autorun-x-content-start-app`), a folder
//! window opens (`autorun-x-content-open-folder`), nothing happens
//! (`autorun-x-content-ignore`), or, when the type is in none of these
//! lists, the user is asked. `autorun-never` turns all of it off.
//!
//! Asking is a swaynag bar, the sway session's kind of prompt (see
//! `end_session`). Its buttons print which one was pressed, through the
//! shell swaynag runs them with; the "Always" buttons also store the choice
//! for the next medium of the same type.

use gio::prelude::*;
use gio::{AppInfo, Settings};
use glib::g_log;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub const NEVER_KEY: &str = "autorun-never";
const START_APP_KEY: &str = "autorun-x-content-start-app";
const IGNORE_KEY: &str = "autorun-x-content-ignore";
const OPEN_FOLDER_KEY: &str = "autorun-x-content-open-folder";

/// Windows software is never started, nor asked about.
const WIN32_SOFTWARE: &str = "x-content/win32-software";

/// The prompt program.
pub const PROMPT: &str = "swaynag";

/// What a button prints, followed by the choice.
const CHOICE_PREFIX: &str = "autorun-choice:";

/// How long a withdrawn bar gets to exit before it is killed.
const KILL_AFTER: Duration = Duration::from_secs(3);

/// What the settings say to do with one content type of a medium.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Nothing,
    StartApp,
    OpenFolder,
    Ask,
}

/// What to remember for a content type, besides forgetting what was
/// remembered before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remember {
    StartApp,
    OpenFolder,
    Ignore,
}

/// The three autorun lists of content types.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lists {
    pub start_app: Vec<String>,
    pub ignore: Vec<String>,
    pub open_folder: Vec<String>,
}

impl Lists {
    pub fn read(settings: &Settings) -> Self {
        let read = |key| {
            settings
                .strv(key)
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        };
        Self {
            start_app: read(START_APP_KEY),
            ignore: read(IGNORE_KEY),
            open_folder: read(OPEN_FOLDER_KEY),
        }
    }

    /// Store the lists that differ from `old`, the lists as read, and wait
    /// until they are stored. Lists left alone keep following their default.
    pub fn write(&self, settings: &Settings, old: &Lists) {
        for (key, list, old) in [
            (START_APP_KEY, &self.start_app, &old.start_app),
            (IGNORE_KEY, &self.ignore, &old.ignore),
            (OPEN_FOLDER_KEY, &self.open_folder, &old.open_folder),
        ] {
            if list == old {
                continue;
            }
            if let Err(e) = settings.set_strv(key, list.as_slice()) {
                g_log!(glib::LogLevel::Warning, "Cannot store {key}: {e}");
            }
        }
        Settings::sync();
    }

    /// What to do with `content_type`. Opening a folder wins over the
    /// other lists, and ignoring over starting the application.
    pub fn action(&self, content_type: &str) -> Action {
        if content_type == WIN32_SOFTWARE || gio::content_type_is_a(content_type, WIN32_SOFTWARE) {
            return Action::Nothing;
        }
        let has = |list: &[String]| list.iter().any(|t| t == content_type);
        if has(&self.open_folder) {
            Action::OpenFolder
        } else if has(&self.ignore) {
            Action::Nothing
        } else if has(&self.start_app) {
            Action::StartApp
        } else {
            Action::Ask
        }
    }

    /// Take `content_type` out of all three lists, leaving the other
    /// entries as they are, and then add it to the one `remember` names.
    pub fn remember(&mut self, content_type: &str, remember: Option<Remember>) {
        for list in [&mut self.start_app, &mut self.ignore, &mut self.open_folder] {
            list.retain(|t| t != content_type);
        }
        let list = match remember {
            None => return,
            Some(Remember::StartApp) => &mut self.start_app,
            Some(Remember::OpenFolder) => &mut self.open_folder,
            Some(Remember::Ignore) => &mut self.ignore,
        };
        list.push(content_type.to_string());
    }
}

/// How the bar describes what was found on a medium.
pub fn phrase(content_type: &str) -> &'static str {
    match content_type {
        "x-content/audio-cdda" => "an audio CD",
        "x-content/audio-dvd" => "an audio DVD",
        "x-content/audio-player" => "an audio player",
        "x-content/blank-bd" => "a blank Blu-ray disc",
        "x-content/blank-cd" => "a blank CD",
        "x-content/blank-dvd" => "a blank DVD",
        "x-content/blank-hddvd" => "a blank HD DVD disc",
        "x-content/ebook-reader" => "an e-book reader",
        "x-content/image-dcf" => "digital photos",
        "x-content/image-picturecd" => "a Picture CD",
        "x-content/unix-software" | "x-content/software" => "software",
        "x-content/video-dvd" => "a video DVD",
        "x-content/video-svcd" => "a Super Video CD",
        "x-content/video-vcd" => "a video CD",
        _ => "files",
    }
}

/// The bar's message for `content_type` on the medium named `name`.
pub fn message(content_type: &str, name: &str) -> String {
    format!(
        "You have just inserted a medium with {}. Choose what to do with {name}.",
        phrase(content_type)
    )
}

/// A button of the bar. Applications are numbered as in the list the bar
/// was made with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Open(usize),
    Unmount,
    OpenFolder,
    DoNothing,
    AlwaysOpen(usize),
    AlwaysOpenFolder,
    AlwaysDoNothing,
}

impl Choice {
    fn token(self) -> String {
        match self {
            Self::Open(i) => format!("open:{i}"),
            Self::Unmount => "unmount".into(),
            Self::OpenFolder => "folder".into(),
            Self::DoNothing => "nothing".into(),
            Self::AlwaysOpen(i) => format!("always-open:{i}"),
            Self::AlwaysOpenFolder => "always-folder".into(),
            Self::AlwaysDoNothing => "always-nothing".into(),
        }
    }

    fn parse(token: &str) -> Option<Self> {
        let app = |i: &str| i.parse().ok();
        Some(match token {
            "unmount" => Self::Unmount,
            "folder" => Self::OpenFolder,
            "nothing" => Self::DoNothing,
            "always-folder" => Self::AlwaysOpenFolder,
            "always-nothing" => Self::AlwaysDoNothing,
            _ => match token.split_once(':')? {
                ("open", i) => Self::Open(app(i)?),
                ("always-open", i) => Self::AlwaysOpen(app(i)?),
                _ => return None,
            },
        })
    }

    /// What [`Lists::remember`] is to be told about the type the bar asked
    /// about; `None` leaves the lists alone. Every choice but ejecting
    /// forgets what was remembered, so that the type asks again; the
    /// "Always" ones then remember themselves.
    pub fn remembers(self) -> Option<Option<Remember>> {
        match self {
            Self::Open(_) | Self::OpenFolder | Self::DoNothing => Some(None),
            Self::AlwaysOpen(_) => Some(Some(Remember::StartApp)),
            Self::AlwaysOpenFolder => Some(Some(Remember::OpenFolder)),
            Self::AlwaysDoNothing => Some(Some(Remember::Ignore)),
            Self::Unmount => None,
        }
    }
}

/// The choice a bar's output reports: the last button pressed, if any.
fn choice_from(output: &str) -> Option<Choice> {
    output
        .lines()
        .rev()
        .find_map(|line| Choice::parse(line.trim().strip_prefix(CHOICE_PREFIX)?))
}

/// The bar's command line: the message, then a button for each choice,
/// with `apps` named as they are to be shown. Every button closes the bar.
pub fn prompt_args(message: &str, apps: &[String], eject: bool) -> Vec<String> {
    let mut buttons: Vec<(String, Choice)> = Vec::new();
    for (i, app) in apps.iter().enumerate() {
        buttons.push((format!("Open with {app}"), Choice::Open(i)));
    }
    buttons.push((
        if eject { "Eject" } else { "Unmount" }.to_string(),
        Choice::Unmount,
    ));
    buttons.push(("Open Folder".into(), Choice::OpenFolder));
    buttons.push(("Do Nothing".into(), Choice::DoNothing));
    for (i, app) in apps.iter().enumerate() {
        buttons.push((format!("Always open with {app}"), Choice::AlwaysOpen(i)));
    }
    buttons.push(("Always open folder".into(), Choice::AlwaysOpenFolder));
    buttons.push(("Always do nothing".into(), Choice::AlwaysDoNothing));

    let mut args: Vec<String> = vec!["-t".into(), "warning".into(), "-m".into(), message.into()];
    for (label, choice) in buttons {
        args.push("-Z".into());
        args.push(label);
        args.push(format!("echo {CHOICE_PREFIX}{}", choice.token()));
    }
    args
}

/// The applications that handle `content_type`, its default one first.
pub fn handlers(content_type: &str) -> Vec<AppInfo> {
    let mut apps: Vec<AppInfo> = AppInfo::default_for_type(content_type, false)
        .into_iter()
        .collect();
    for app in AppInfo::all_for_type(content_type) {
        if !apps.iter().any(|a| a.equal(&app)) {
            apps.push(app);
        }
    }
    apps
}

/// A bar on screen.
pub struct Bar {
    pid: libc::pid_t,
    /// Set by the child watch that reaps the bar's process.
    ended: Arc<AtomicBool>,
    /// The main context the bar reports to.
    context: glib::MainContext,
}

impl Bar {
    /// Take the bar off the screen, unanswered.
    pub fn close(&self) {
        if self.ended.load(Ordering::SeqCst) {
            return;
        }
        // SAFETY: a plain signal to the bar's process. It is only reaped by
        // the child watch, which runs on this thread and sets `ended` in the
        // same dispatch, so the pid cannot have been reused yet.
        unsafe { libc::kill(self.pid, libc::SIGTERM) };
        let (pid, ended) = (self.pid, self.ended.clone());
        let kill = glib::timeout_source_new(KILL_AFTER, None, glib::Priority::DEFAULT, move || {
            if !ended.load(Ordering::SeqCst) {
                // SAFETY: as above.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            glib::ControlFlow::Break
        });
        kill.attach(Some(&self.context));
    }
}

/// Show a bar made with `prompt_args`. `on_end` gets the button pressed,
/// or nothing when the bar was closed without one, from this thread's main
/// context.
pub fn show(
    program: &Path,
    args: &[String],
    on_end: impl FnOnce(Option<Choice>) + 'static,
) -> io::Result<Bar> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let pid = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take().unwrap();
    // Not waited for here: the child watch below reaps the process.
    drop(child);
    let (send_output, output) = async_channel::bounded::<String>(1);
    // The output ends once the bar and the pressed button's command exit.
    thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = send_output.send_blocking(out);
    });
    let context = glib::MainContext::ref_thread_default();
    let ended = Arc::new(AtomicBool::new(false));
    let (send_exit, exit) = async_channel::bounded::<()>(1);
    let flag = ended.clone();
    let watch = glib::child_watch_source_new(
        glib::Pid(pid),
        None,
        glib::Priority::DEFAULT,
        move |_, _| {
            flag.store(true, Ordering::SeqCst);
            let _ = send_exit.try_send(());
        },
    );
    watch.attach(Some(&context));
    context.spawn_local(async move {
        let out = output.recv().await.unwrap_or_default();
        let _ = exit.recv().await;
        on_end(choice_from(&out));
    });
    Ok(Bar {
        pid,
        ended,
        context,
    })
}

/// Start `app` on `root`, logging failures.
pub fn launch(app: &AppInfo, root: &gio::File) {
    if let Err(e) = app.launch(std::slice::from_ref(root), None::<&gio::AppLaunchContext>) {
        g_log!(
            glib::LogLevel::Warning,
            "Cannot start {} for {}: {e}",
            app.name(),
            root.uri()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn lists(start_app: &[&str], ignore: &[&str], open_folder: &[&str]) -> Lists {
        let own = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        Lists {
            start_app: own(start_app),
            ignore: own(ignore),
            open_folder: own(open_folder),
        }
    }

    const DCF: &str = "x-content/image-dcf";

    #[test]
    fn decides_by_the_lists() {
        assert_eq!(lists(&[], &[], &[]).action(DCF), Action::Ask);
        assert_eq!(lists(&[DCF], &[], &[]).action(DCF), Action::StartApp);
        assert_eq!(lists(&[], &[DCF], &[]).action(DCF), Action::Nothing);
        assert_eq!(lists(&[], &[], &[DCF]).action(DCF), Action::OpenFolder);
        // Opening a folder wins, then ignoring.
        assert_eq!(lists(&[DCF], &[], &[DCF]).action(DCF), Action::OpenFolder);
        assert_eq!(lists(&[], &[DCF], &[DCF]).action(DCF), Action::OpenFolder);
        assert_eq!(lists(&[DCF], &[DCF], &[]).action(DCF), Action::Nothing);
        // Other types' entries play no part.
        assert_eq!(
            lists(&["x-content/unix-software"], &[], &[]).action(DCF),
            Action::Ask
        );
        // Windows software is never acted on.
        let win = "x-content/win32-software";
        assert_eq!(lists(&[], &[], &[]).action(win), Action::Nothing);
        assert_eq!(lists(&[win], &[], &[win]).action(win), Action::Nothing);
    }

    #[test]
    fn remembering_keeps_other_entries() {
        let other = "x-content/video-dvd";
        let mut l = lists(&[other, DCF], &[DCF, other], &[DCF]);
        l.remember(DCF, None);
        assert_eq!(l, lists(&[other], &[other], &[]));
        l.remember(DCF, Some(Remember::StartApp));
        assert_eq!(l, lists(&[other, DCF], &[other], &[]));
        l.remember(DCF, Some(Remember::OpenFolder));
        assert_eq!(l, lists(&[other], &[other], &[DCF]));
        l.remember(DCF, Some(Remember::Ignore));
        assert_eq!(l, lists(&[other], &[other, DCF], &[]));
    }

    #[test]
    fn describes_the_medium() {
        assert_eq!(
            message(DCF, "CAMERA"),
            "You have just inserted a medium with digital photos. Choose what to do with CAMERA."
        );
        assert_eq!(phrase("x-content/unix-software"), "software");
        assert_eq!(phrase("x-content/blank-bd"), "a blank Blu-ray disc");
        assert_eq!(phrase("x-content/image-photocd"), "files");
    }

    #[test]
    fn bar_buttons_report_their_choice() {
        let apps = ["Photos".to_string(), "Viewer".to_string()];
        let args = prompt_args("msg", &apps, false);
        assert_eq!(args[..4], ["-t", "warning", "-m", "msg"]);
        let labels: Vec<&str> = args[4..]
            .chunks(3)
            .map(|b| {
                assert_eq!(b[0], "-Z");
                b[1].as_str()
            })
            .collect();
        assert_eq!(
            labels,
            [
                "Open with Photos",
                "Open with Viewer",
                "Unmount",
                "Open Folder",
                "Do Nothing",
                "Always open with Photos",
                "Always open with Viewer",
                "Always open folder",
                "Always do nothing",
            ]
        );
        assert_eq!(prompt_args("msg", &[], true)[5], "Eject");
        // What each button's command prints maps back to its choice.
        let choices: Vec<Option<Choice>> = args[4..]
            .chunks(3)
            .map(|b| choice_from(&format!("{}\n", b[2].strip_prefix("echo ").unwrap())))
            .collect();
        assert_eq!(
            choices,
            [
                Some(Choice::Open(0)),
                Some(Choice::Open(1)),
                Some(Choice::Unmount),
                Some(Choice::OpenFolder),
                Some(Choice::DoNothing),
                Some(Choice::AlwaysOpen(0)),
                Some(Choice::AlwaysOpen(1)),
                Some(Choice::AlwaysOpenFolder),
                Some(Choice::AlwaysDoNothing),
            ]
        );
        assert_eq!(choice_from(""), None);
        assert_eq!(choice_from("noise\nautorun-choice:bogus\n"), None);
    }

    /// A stand-in for swaynag, run as `sh -c FAKE_PROMPT swaynag <label>
    /// <args>`: it presses the button with that label (runs its command, as
    /// swaynag does), or stays until killed when there is none.
    const FAKE_PROMPT: &str = r#"
press=$1
shift
while [ $# -gt 0 ]; do
    if [ "$1" = -Z ] && [ "$2" = "$press" ]; then sh -c "$3"; exit 0; fi
    shift
done
exec sleep 30
"#;

    /// Show a bar through the stand-in and run a main loop until it ends.
    /// `close` takes the bar off the screen right away.
    fn answer(press: &str, close: bool) -> Option<Choice> {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let prompt = prompt_args("msg", &["Photos".to_string()], false);
                let mut args: Vec<String> = vec![
                    "-c".into(),
                    FAKE_PROMPT.into(),
                    "swaynag".into(),
                    press.into(),
                ];
                args.extend(prompt);
                let answer = Rc::new(Cell::new(None));
                let got = answer.clone();
                let bar = show(Path::new("sh"), &args, move |choice| got.set(Some(choice)))
                    .expect("sh is needed to run this test");
                if close {
                    bar.close();
                }
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while answer.get().is_none() {
                    assert!(std::time::Instant::now() < deadline, "the bar never ended");
                    if !context.iteration(false) {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                answer.get().unwrap()
            })
            .unwrap()
    }

    #[test]
    fn a_bar_reports_its_button() {
        assert_eq!(
            answer("Always open with Photos", false),
            Some(Choice::AlwaysOpen(0))
        );
        assert_eq!(answer("Open Folder", false), Some(Choice::OpenFolder));
    }

    #[test]
    fn a_closed_bar_reports_nothing() {
        assert_eq!(answer("", true), None);
    }
}
