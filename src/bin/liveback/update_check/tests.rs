use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};

use super::*;

type Reply = Box<dyn FnOnce(Result<update::Release, String>)>;
type StoreReply = Box<dyn FnOnce(Result<bool, String>)>;

thread_local! {
    pub(super) static REPLIES: RefCell<Vec<Option<Reply>>> = const { RefCell::new(Vec::new()) };
    pub(super) static STORE_REPLIES: RefCell<Vec<StoreReply>> = const { RefCell::new(Vec::new()) };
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

pub(super) fn notify_store_update(_ui: &AppWindow) {
    NOTICES.with(|notices| notices.borrow_mut().push("store".to_owned()));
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

fn store_reply(found: Result<bool, String>) {
    let callback = STORE_REPLIES.with(|replies| replies.borrow_mut().remove(0));
    callback(found);
}

fn store_requests() -> usize {
    STORE_REPLIES.with(|replies| replies.borrow().len())
}

/// The Store closes the running app to update it, so a notice during a
/// recording would invite the user to cut that recording off.
#[test]
fn a_store_update_waits_for_the_recording_to_stop_and_notifies_once() {
    init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    let recording = Arc::new(AtomicBool::new(true));
    let read = Arc::clone(&recording);
    wire_store(&ui, Arc::new(move || read.load(Ordering::SeqCst)));
    store_reply(Ok(true));
    for _ in 0..30 {
        mock_elapsed_time(STOP_POLL);
    }
    assert_eq!(notices(), 0, "still recording");
    recording.store(false, Ordering::SeqCst);
    mock_elapsed_time(STOP_POLL);
    assert_eq!(notices(), 1, "stopped");
    mock_elapsed_time(EVERY);
    assert_eq!((notices(), store_requests()), (1, 0));
}

#[test]
fn an_idle_store_build_notifies_at_once_and_keeps_asking_until_then() {
    init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    wire_store(&ui, Arc::new(|| false));
    store_reply(Ok(false));
    assert_eq!(notices(), 0);
    mock_elapsed_time(EVERY);
    store_reply(Ok(true));
    assert_eq!(notices(), 1);
    mock_elapsed_time(EVERY);
    assert_eq!((notices(), store_requests()), (1, 0));
}

/// A press answers on the line beside the button, never with a notification,
/// and leaves one automatic check a day behind it.
#[test]
fn the_store_builds_button_answers_on_its_own_line() {
    init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    wire_store(&ui, Arc::new(|| false));
    let vm = ui.global::<SettingsVm>();
    vm.invoke_update_check_requested();
    assert_eq!(store_requests(), 1, "the launch check is still out");
    store_reply(Ok(false));
    assert_eq!(status(), Status::UpToDate);

    vm.invoke_update_check_requested();
    assert_eq!(status(), Status::Checking);
    mock_elapsed_time(EVERY);
    assert_eq!(store_requests(), 1, "one check at a time");
    store_reply(Err("offline".into()));
    assert_eq!(
        (status(), vm.get_update_available()),
        (Status::Failed, false)
    );

    mock_elapsed_time(EVERY);
    assert_eq!(
        store_requests(),
        1,
        "a failed check does not end the daily one"
    );
    store_reply(Ok(false));

    vm.invoke_update_check_requested();
    store_reply(Ok(true));
    assert_eq!(
        (status(), vm.get_update_available(), notices()),
        (Status::StoreAvailable, true, 0)
    );
    mock_elapsed_time(EVERY);
    assert_eq!((notices(), store_requests()), (0, 0));
}
