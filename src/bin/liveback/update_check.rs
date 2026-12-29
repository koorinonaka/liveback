//! The settings screen's update rows, and the check behind them
//! (task t260920-2be2).
//!
//! `livia::update` does the talking; this file decides *when*, keeps the answer
//! off the UI thread, and turns it into the one line the screen shows.
//!
//! Three rules shape it, and all three came from what this app is:
//!
//! - **One OS notification, at startup only, and never while recording.** The
//!   answer always goes in the settings screen and waits there. Beyond that,
//!   only the check at launch that finds a newer release raises one Windows
//!   notification (user's ruling, 2026-09-30, t260930-4822) -- and not when a
//!   capture is running, because a recording is running while someone is in a
//!   game and a toast would land on top of it. The 24-hour check and the
//!   check a switch-on starts stay silent (`os_notice_due`).
//!   The Store build is the exception to "startup only": the Store closes the
//!   running app to update it, so any check may raise the notification, once
//!   per run, and one found while recording waits for the recording to stop
//!   (`notify_once_idle`; user's request, 2026-12-27).
//! - **Nothing blocks the recording.** The request is on its own thread; only
//!   the result comes back through `upgrade_in_event_loop`.
//! - **Nothing goes out before the user says so.** The installer's last page
//!   carries the checkbox; the first launch reads what it recorded and never
//!   asks again. The Store build has no such switch: it asks the Store, through
//!   Windows, whether this package has an update.

use std::cell::Cell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use livia::capture::CaptureController;
use livia::settings::AppSettings;
use livia::ui_state::settings as settings_ui;
use livia::ui_state::update::{launch_check_due, os_notice_due, status_text, Status};
use livia::update;

#[cfg(test)]
use self::tests::commit_settings;
#[cfg(not(test))]
use super::settings_page::commit_settings;
use super::settings_page::settings_snapshot;
use super::{tr_locale, AppWindow, SettingsLabels, SettingsVm};
use slint::ComponentHandle;

#[cfg(test)]
#[path = "update_check/tests.rs"]
mod tests;

type IsRecording = Arc<dyn Fn() -> bool + Send + Sync>;

enum CheckOrigin {
    Manual,
    Automatic,
    Startup(IsRecording),
}

/// Every 24 hours after the one at startup. The app is tray-resident and stays
/// up for days, so a startup-only check would not run for weeks.
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// How soon after a recording stops a held-back notification appears.
const STOP_POLL: Duration = Duration::from_secs(1);

thread_local! {
    /// A `Timer` stops when it is dropped, so it has to outlive `wire`.
    static WATCH: slint::Timer = slint::Timer::default();
    /// Only the newest request can change the row or show a notification.
    static CHECK_SEQUENCE: Cell<u64> = const { Cell::new(0) };
    /// Turning off automatic checks also cancels replies already on their way.
    static AUTO_CANCELLED_THROUGH: Cell<u64> = const { Cell::new(0) };
    /// The installer of the release the status line is currently naming. Set
    /// when a check finds one; read when the user presses 更新.
    static PENDING: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// What the status line last said, as a state rather than text, so a
    /// language switch can say it again in the new language (t260927-563b).
    static STATUS: std::cell::RefCell<Status> = const { std::cell::RefCell::new(Status::Blank) };
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or_default()
}

/// The label set, re-pushed on a language change like the rest of the screen.
pub(super) fn push_labels(ui: &AppWindow) {
    let labels = ui.global::<SettingsLabels>();
    labels.set_update_check(settings_ui::update_check(tr_locale()).into());
    labels.set_update_now(settings_ui::update_now(tr_locale()).into());
    labels.set_update_check_now(settings_ui::update_check_now(tr_locale()).into());
    labels.set_update_version(
        settings_ui::update_version(tr_locale(), update::current_version()).into(),
    );
    let text = STATUS.with(|status| status_text(tr_locale(), &status.borrow()));
    labels.set_update_status(text.into());
}

fn set_status(ui: &AppWindow, status: Status, actionable: bool) {
    let text = status_text(tr_locale(), &status);
    STATUS.with(|current| *current.borrow_mut() = status);
    ui.global::<SettingsLabels>().set_update_status(text.into());
    ui.global::<SettingsVm>().set_update_available(actionable);
}

/// What the row says when no check is in flight and none has answered yet.
/// Switched on, it says nothing: "up to date" before any answer would be a
/// guess, and a check starts right after this anyway.
fn idle_status(ui: &AppWindow, enabled: bool) {
    let status = if enabled { Status::Blank } else { Status::Off };
    set_status(ui, status, false);
}

/// A press on the update notification: the window comes forward on the
/// settings screen, scrolled to the row that names the new version.
#[cfg(not(test))]
fn reveal_update_row(ui: AppWindow) {
    if let Some(hwnd) = super::shell::hwnd_of(ui.window()) {
        super::desktop::show_window(hwnd);
    }
    let settings = livia::ui_state::shell::Pane::Settings;
    ui.invoke_rail_clicked(livia::ui_state::shell::rail_current(settings));
    // A running export keeps the pane where it is (`show_pane`); a flag left
    // set then would jump the next ordinary visit.
    if ui.get_active_pane() == settings.index() {
        ui.global::<SettingsVm>().set_reveal_update(true);
    }
}

/// Asks GitHub on a worker thread. The stamp is written when the check
/// *starts*: an offline machine that recorded only successes would re-check on
/// every single launch.
///
fn run_check(ui: &AppWindow, settings: &Arc<Mutex<AppSettings>>, origin: CheckOrigin) {
    let request = CHECK_SEQUENCE.with(|sequence| {
        let request = sequence.get() + 1;
        sequence.set(request);
        request
    });
    commit_settings(settings, |current| {
        current.update_last_checked = Some(now_secs());
    });
    set_status(ui, Status::Checking, false);
    request_latest(ui, move |ui, found| {
        if request != CHECK_SEQUENCE.get()
            || (!matches!(origin, CheckOrigin::Manual) && request <= AUTO_CANCELLED_THROUGH.get())
        {
            return;
        }
        let current = update::current_version();
        match found {
            Ok(release) if update::is_newer(&release.version, current) => {
                let recording = match &origin {
                    CheckOrigin::Startup(is_recording) => is_recording(),
                    _ => false,
                };
                if os_notice_due(matches!(origin, CheckOrigin::Startup(_)), recording, true) {
                    notify_release(&ui, &release.version);
                }
                let status = Status::Available(release.version.clone());
                // Only actionable when the release actually carries an
                // installer: an 更新 button that can only fail is worse
                // than the line alone.
                let url = release.installer_url.clone();
                let actionable = url.is_some();
                PENDING.with(|pending| *pending.borrow_mut() = url);
                set_status(&ui, status, actionable);
            }
            Ok(_) => {
                PENDING.with(|pending| *pending.borrow_mut() = None);
                set_status(&ui, Status::UpToDate, false);
            }
            // Never "up to date" here: the check did not answer, so the app
            // does not know, and saying it does would be a guess.
            Err(error) => {
                // Not `eprintln!`: this is a GUI-subsystem binary, so stderr
                // goes nowhere and the screen would say "could not check"
                // with the reason lost (measured 2026-09-21).
                tracing::warn!(%error, "the update check did not answer");
                PENDING.with(|pending| *pending.borrow_mut() = None);
                set_status(&ui, Status::Failed, false);
            }
        }
    });
}

fn request_latest(
    ui: &AppWindow,
    apply: impl FnOnce(AppWindow, Result<update::Release, String>) + Send + 'static,
) {
    let weak = ui.as_weak();
    #[cfg(test)]
    tests::REPLIES.with(|replies| {
        replies.borrow_mut().push(Some(Box::new(move |found| {
            if let Some(ui) = weak.upgrade() {
                apply(ui, found);
            }
        })));
    });
    #[cfg(not(test))]
    std::thread::spawn(move || {
        let found = update::fetch_latest();
        let _ = weak.upgrade_in_event_loop(move |ui| apply(ui, found));
    });
}

#[cfg(not(test))]
fn notify_release(ui: &AppWindow, version: &str) {
    let (title, body) = settings_ui::update_notice(tr_locale(), version);
    let weak = ui.as_weak();
    super::desktop::toast_then(&title, &body, move || {
        let _ = weak.upgrade_in_event_loop(reveal_update_row);
    });
}

#[cfg(test)]
use self::tests::{notify_release, notify_store_update};

/// Downloads the installer and hands over to it. NSIS owns everything about a
/// running exe from here (task3001), so this process leaves rather than trying
/// to replace its own files.
fn run_update(ui: &AppWindow) {
    let Some(url) = PENDING.with(|pending| pending.borrow().clone()) else {
        return;
    };
    set_status(ui, Status::Downloading, false);
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let downloaded = update::download_installer(&url);
        let _ = weak.upgrade_in_event_loop(move |ui| match downloaded {
            Ok(path) => match update::launch(&path) {
                Ok(()) => slint::quit_event_loop().unwrap_or_default(),
                Err(error) => {
                    tracing::warn!(%error, "could not start the downloaded installer");
                    set_status(&ui, Status::Failed, true);
                }
            },
            Err(error) => {
                tracing::warn!(%error, "could not download the installer");
                set_status(&ui, Status::Failed, true);
            }
        });
    });
}

pub(super) fn wire(
    ui: &AppWindow,
    settings: &Arc<Mutex<AppSettings>>,
    controller: &CaptureController,
) {
    push_labels(ui);
    let controller = controller.clone();
    let is_recording: IsRecording = Arc::new(move || controller.is_active());
    // The Store build is updated by the Store: no download, no installer to
    // launch, and no switch. The button asks the Store, and 更新 opens its page.
    if super::desktop::packaged() {
        wire_store(ui, is_recording);
        return;
    }
    let mut current = settings_snapshot(settings);

    // First run after an install: take the answer the installer's checkbox
    // recorded. A build run from source has no such key and keeps the default
    // (on). This happens once -- afterwards the settings row is the only thing
    // that moves the flag, so a reinstall cannot overrule a later choice.
    if !current.update_check_prompted {
        let from_installer = livia::update::installer_preference().unwrap_or(true);
        current = commit_settings(settings, |stored| {
            stored.update_check_enabled = from_installer;
            stored.update_check_prompted = true;
        });
    }
    wire_checks(ui, settings, &current, is_recording);
}

fn wire_store(ui: &AppWindow, is_recording: IsRecording) {
    let vm = ui.global::<SettingsVm>();
    vm.set_store_build(true);
    {
        let weak = ui.as_weak();
        let is_recording = Arc::clone(&is_recording);
        vm.on_update_check_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            if STATUS.with(|status| *status.borrow() != Status::Checking) {
                check_store(&ui, Arc::clone(&is_recording), true);
            }
        });
    }
    {
        let weak = ui.as_weak();
        vm.on_update_requested(move || {
            super::desktop::open_off_thread(&weak, open_store_page, |_| {
                tracing::warn!("could not open the Store page");
            });
        });
    }
    check_store(ui, is_recording, false);
}

/// This app's page in the Store, where its update button is.
const STORE_PAGE: &str = "ms-windows-store://pdp/?ProductId=9NLV9VHN647B";

fn open_store_page() -> Result<(), String> {
    livia::com::init_sta();
    if super::desktop::shell_open(std::path::Path::new(STORE_PAGE)) {
        Ok(())
    } else {
        Err("the Store did not open".into())
    }
}

/// Asks the Store on a worker thread. `manual` is a press on the button: its
/// answer goes on the line beside it, not in a notification.
fn check_store(ui: &AppWindow, is_recording: IsRecording, manual: bool) {
    // The answer starts it again, so one check runs at a time.
    WATCH.with(slint::Timer::stop);
    set_status(ui, Status::Checking, false);
    let weak = ui.as_weak();
    #[cfg(test)]
    tests::STORE_REPLIES.with(|replies| {
        replies.borrow_mut().push(Box::new(move |found| {
            if let Some(ui) = weak.upgrade() {
                store_answered(&ui, is_recording, manual, found);
            }
        }));
    });
    #[cfg(not(test))]
    std::thread::spawn(move || {
        let found = super::desktop::store_update_available().map_err(|error| {
            tracing::warn!(%error, "the Store did not answer the update check");
            error.to_string()
        });
        let _ =
            weak.upgrade_in_event_loop(move |ui| store_answered(&ui, is_recording, manual, found));
    });
}

/// Found: say so, and check no more in this run. Not found, or no answer: ask
/// again after `EVERY`.
fn store_answered(
    ui: &AppWindow,
    is_recording: IsRecording,
    manual: bool,
    found: Result<bool, String>,
) {
    match found {
        Ok(true) => {
            set_status(ui, Status::StoreAvailable, true);
            if !manual {
                notify_once_idle(ui, is_recording);
            }
            return;
        }
        Ok(false) => set_status(ui, Status::UpToDate, false),
        Err(_) => set_status(ui, Status::Failed, false),
    }
    let weak = ui.as_weak();
    WATCH.with(|timer| {
        timer.start(slint::TimerMode::SingleShot, EVERY, move || {
            if let Some(ui) = weak.upgrade() {
                check_store(&ui, Arc::clone(&is_recording), false);
            }
        });
    });
}

/// Notifies now, or as soon as the recording stops.
fn notify_once_idle(ui: &AppWindow, is_recording: IsRecording) {
    if !is_recording() {
        notify_store_update(ui);
        return;
    }
    let weak = ui.as_weak();
    WATCH.with(|timer| {
        timer.start(slint::TimerMode::SingleShot, STOP_POLL, move || {
            if let Some(ui) = weak.upgrade() {
                notify_once_idle(&ui, Arc::clone(&is_recording));
            }
        });
    });
}

/// A press opens the Store on this app's page.
#[cfg(not(test))]
fn notify_store_update(_ui: &AppWindow) {
    super::desktop::toast_opening(
        settings_ui::store_update_title(tr_locale()),
        settings_ui::store_update_body(tr_locale()),
        STORE_PAGE,
    );
}

fn wire_checks(
    ui: &AppWindow,
    settings: &Arc<Mutex<AppSettings>>,
    current: &AppSettings,
    is_recording: IsRecording,
) {
    let vm = ui.global::<SettingsVm>();
    vm.set_update_check_enabled(current.update_check_enabled);
    idle_status(ui, current.update_check_enabled);

    {
        let ui = ui.as_weak();
        let settings = Arc::clone(settings);
        vm.on_update_check_toggled(move |enabled| {
            let Some(ui) = ui.upgrade() else { return };
            let next = commit_settings(&settings, |current| {
                current.update_check_enabled = enabled;
            });
            ui.global::<SettingsVm>()
                .set_update_check_enabled(next.update_check_enabled);
            if next.update_check_enabled {
                run_check(&ui, &settings, CheckOrigin::Automatic);
                start_watch(&ui, &settings);
            } else {
                WATCH.with(slint::Timer::stop);
                AUTO_CANCELLED_THROUGH.set(CHECK_SEQUENCE.get());
                PENDING.with(|pending| *pending.borrow_mut() = None);
                idle_status(&ui, false);
            }
        });
    }

    {
        let ui = ui.as_weak();
        vm.on_update_requested(move || {
            if let Some(ui) = ui.upgrade() {
                run_update(&ui);
            }
        });
    }

    {
        let ui = ui.as_weak();
        let settings = Arc::clone(settings);
        vm.on_update_check_requested(move || {
            let Some(ui) = ui.upgrade() else { return };
            // A second press while one is in flight would only race it.
            let busy = STATUS
                .with(|status| matches!(*status.borrow(), Status::Checking | Status::Downloading));
            if !busy {
                run_check(&ui, &settings, CheckOrigin::Manual);
            }
        });
    }

    if current.update_check_enabled {
        // Within a day of the last check, the launch check waits out the rest
        // of the day instead of asking again (t261101-eab9).
        match launch_check_due(
            current.update_last_checked,
            now_secs(),
            EVERY.as_secs() as i64,
        ) {
            None => {
                run_check(ui, settings, CheckOrigin::Startup(is_recording));
                start_watch(ui, settings);
            }
            Some(remaining) => {
                let weak = ui.as_weak();
                let settings = Arc::clone(settings);
                WATCH.with(|timer| {
                    timer.start(
                        slint::TimerMode::SingleShot,
                        Duration::from_secs(remaining as u64),
                        move || {
                            let Some(ui) = weak.upgrade() else { return };
                            if settings_snapshot(&settings).update_check_enabled {
                                run_check(
                                    &ui,
                                    &settings,
                                    CheckOrigin::Startup(Arc::clone(&is_recording)),
                                );
                                start_watch(&ui, &settings);
                            }
                        },
                    );
                });
            }
        }
    }
}

/// The 24-hour check from now on.
fn start_watch(ui: &AppWindow, settings: &Arc<Mutex<AppSettings>>) {
    let weak = ui.as_weak();
    let settings = Arc::clone(settings);
    WATCH.with(|timer| {
        timer.start(slint::TimerMode::Repeated, EVERY, move || {
            if let Some(ui) = weak.upgrade() {
                if settings_snapshot(&settings).update_check_enabled {
                    run_check(&ui, &settings, CheckOrigin::Automatic);
                }
            }
        });
    });
}
