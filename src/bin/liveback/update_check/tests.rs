use std::cell::RefCell;

use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};

use super::*;

type Reply = Box<dyn FnOnce(Result<update::Release, String>)>;

thread_local! {
    pub(super) static REPLIES: RefCell<Vec<Option<Reply>>> = const { RefCell::new(Vec::new()) };
    static NOTICES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn commit_settings(
    settings: &Mutex<AppSettings>,
    mutate: impl FnOnce(&mut AppSettings),
) -> AppSettings {
    let mut settings = settings.lock().unwrap();
    mutate(&mut settings);
    settings.clone()
}

pub(super) fn notify_release(_ui: &AppWindow, version: &str) {
    NOTICES.with(|notices| notices.borrow_mut().push(version.to_owned()));
}

fn setup(enabled: bool) -> AppWindow {
    init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    let initial = AppSettings {
        update_check_enabled: enabled,
        ..AppSettings::default()
    };
    let settings = Arc::new(Mutex::new(initial.clone()));
    wire_checks(&ui, &settings, &initial, Arc::new(|| false));
    ui
}

fn requests() -> usize {
    REPLIES.with(|replies| replies.borrow().len())
}

fn reply(index: usize, version: &str) {
    let callback = REPLIES.with(|replies| replies.borrow_mut()[index].take().unwrap());
    callback(Ok(update::Release {
        version: version.to_owned(),
        installer_url: Some("https://example.invalid/installer.exe".into()),
    }));
}

fn status() -> Status {
    STATUS.with(|status| status.borrow().clone())
}

fn notices() -> usize {
    NOTICES.with(|notices| notices.borrow().len())
}

#[test]
fn enabling_after_disabled_launch_starts_one_daily_watch() {
    let ui = setup(false);
    assert_eq!(requests(), 0);
    ui.global::<SettingsVm>().invoke_update_check_toggled(true);
    assert_eq!(requests(), 1);
    reply(0, "999.0.0");
    mock_elapsed_time(EVERY - Duration::from_secs(1));
    assert_eq!(requests(), 1);
    mock_elapsed_time(Duration::from_secs(1));
    assert_eq!(requests(), 2);
    reply(1, "999.0.0");
    mock_elapsed_time(EVERY);
    assert_eq!(requests(), 3);
    assert_eq!(notices(), 0);
}

#[test]
fn disabling_drops_late_startup_reply_and_manual_check_still_works() {
    let ui = setup(true);
    assert_eq!(requests(), 1);
    let vm = ui.global::<SettingsVm>();
    vm.invoke_update_check_toggled(false);
    reply(0, "999.0.0");
    assert_eq!(status(), Status::Off);
    assert!(PENDING.with(|pending| pending.borrow().is_none()));
    assert!(!vm.get_update_available());
    assert_eq!(notices(), 0);
    mock_elapsed_time(EVERY);
    assert_eq!(requests(), 1);
    vm.invoke_update_check_requested();
    assert_eq!(requests(), 2);
    reply(1, "999.1.0");
    assert_eq!(status(), Status::Available("999.1.0".into()));
    assert!(vm.get_update_available());
    assert_eq!(notices(), 0);
}

#[test]
fn re_enabling_replaces_the_watch_and_supersedes_in_flight_reply() {
    let ui = setup(true);
    let vm = ui.global::<SettingsVm>();
    mock_elapsed_time(Duration::from_secs(10));
    vm.invoke_update_check_toggled(false);
    vm.invoke_update_check_toggled(true);
    assert_eq!(requests(), 2);
    reply(1, "999.1.0");
    reply(0, "999.0.0");
    assert_eq!(status(), Status::Available("999.1.0".into()));
    assert_eq!(notices(), 0);
    mock_elapsed_time(EVERY - Duration::from_secs(1));
    assert_eq!(requests(), 2);
    mock_elapsed_time(Duration::from_secs(1));
    assert_eq!(requests(), 3);
}

#[test]
fn startup_check_still_notifies_once() {
    let _ui = setup(true);
    assert_eq!(requests(), 1);
    reply(0, "999.0.0");
    assert_eq!(notices(), 1);
    mock_elapsed_time(EVERY);
    assert_eq!(requests(), 2);
    reply(1, "999.1.0");
    assert_eq!(notices(), 1);
}
