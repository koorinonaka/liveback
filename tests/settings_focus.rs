//! The settings page's buttons that go, or give way to another, once pressed:
//! slint drops the key focus of a control that goes (2026-12-28, the user).
//! The focus has to land on what stands in its place, and the key that pressed
//! the button, still held, must not press that too -- on a list's × it would
//! empty the list.
//!
//! The page is the real one; the handlers below stand in for the app's, and
//! change the lists the way `replace_rows` does (rows rewritten in place, the
//! spare ones taken off the end), since that decides which button goes.
//!
//! One `#[test]`: the testing backend is a process-wide platform, set once.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

slint::slint! {
    import { SettingsPane, SettingsVm } from "ui/settings.slint";
    import { ConfirmDialog } from "ui/controls.slint";
    export { SettingsVm }

    export component Harness inherits Window {
        width: 900px;
        height: 800px;
        in property <bool> away;
        out property <bool> at-start: before.has-focus;
        public function start() {
            before.focus();
        }
        before := FocusScope {
            height: 0;
        }
        if !root.away: SettingsPane { }
        // As app.slint mounts it.
        if SettingsVm.confirm-title != "": ConfirmDialog {
            title: SettingsVm.confirm-title;
            cancelled => {
                SettingsVm.confirm-key-down = self.key-down;
                SettingsVm.buffer-confirm-cancelled();
            }
            accepted => {
                SettingsVm.confirm-key-down = self.key-down;
                SettingsVm.buffer-confirm-accepted();
            }
        }
    }
}

struct Page {
    ui: Harness,
    // What the presses since the last `take` asked for.
    log: Rc<RefCell<Vec<String>>>,
    // Off while `find` presses its way down the page: asked, nothing changes.
    armed: Rc<Cell<bool>>,
    wrong: RefCell<Vec<String>>,
}

impl Page {
    fn down(&self, k: Key) {
        self.ui
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
        self.pass(16);
    }

    fn up(&self, k: Key) {
        self.ui
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
        self.pass(16);
    }

    fn tap(&self, k: Key) {
        self.down(k);
        self.up(k);
    }

    /// Down, repeating as Windows does, and up.
    fn hold(&self, k: Key) {
        for _ in 0..4 {
            self.down(k);
        }
        self.up(k);
    }

    fn pass(&self, ms: u64) {
        for _ in 0..ms.div_ceil(16) {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
        }
    }

    fn take(&self) -> String {
        self.log.take().join(", ")
    }

    /// Tabs down the page to the control whose press asks for `what`.
    fn find(&self, what: &str) {
        self.armed.set(false);
        for stop in 1..80 {
            self.ui.invoke_start();
            for _ in 0..stop {
                self.tap(Key::Tab);
            }
            self.tap(Key::Space);
            if self.take() == what {
                self.armed.set(true);
                return;
            }
        }
        panic!("no Tab stop asks for {what}");
    }

    /// All of them, not the first: each is a button of its own.
    fn asked(&self, case: &str, want: &str) {
        let got = self.take();
        if got != want {
            self.wrong
                .borrow_mut()
                .push(format!("{case}: asked for [{got}], not [{want}]"));
        }
    }
}

fn target(name: &str, kind: i32) -> AutoCaptureEntry {
    AutoCaptureEntry {
        executable: name.into(),
        kind,
        key: if kind == 1 { "" } else { name }.into(),
        ..Default::default()
    }
}

fn sound(extra: i32) -> VolumeRowVm {
    VolumeRowVm {
        name: "sound".into(),
        kind: 1,
        extra,
        track: -1,
        ..Default::default()
    }
}

/// `replace_rows`' way of taking one out.
fn take_out<T: Clone + 'static>(rows: &ModelRc<T>, gone: impl Fn(&T) -> bool) {
    let rows = rows.as_any().downcast_ref::<VecModel<T>>().unwrap();
    let left: Vec<T> = rows.iter().filter(|row| !gone(row)).collect();
    for (index, row) in left.iter().enumerate() {
        rows.set_row_data(index, row.clone());
    }
    while rows.row_count() > left.len() {
        rows.remove(rows.row_count() - 1);
    }
}

fn page() -> Page {
    let page = Page {
        ui: Harness::new().unwrap(),
        log: Default::default(),
        armed: Default::default(),
        wrong: Default::default(),
    };
    page.ui.show().unwrap();
    let vm = page.ui.global::<SettingsVm>();

    // `on!(callback, [its arguments], what it asks for, what it then does)`.
    macro_rules! on {
        ($set:ident, [$($arg:ident),*], $what:expr, $then:expr) => {{
            let (weak, log, armed) = (page.ui.as_weak(), page.log.clone(), page.armed.clone());
            vm.$set(move |$($arg),*| {
                log.borrow_mut().push($what);
                if armed.get() {
                    let ui = weak.unwrap();
                    #[allow(clippy::redundant_closure_call)]
                    ($then)(ui.global::<SettingsVm>());
                }
            });
        }};
    }
    let nothing = |_: SettingsVm| {};

    on!(
        on_auto_capture_removed,
        [name],
        format!("x {name}"),
        |vm: SettingsVm| {
            take_out(&vm.get_auto_capture_executables(), |row| {
                row.executable == name
            })
        }
    );
    on!(
        on_auto_capture_folder_removed,
        [path],
        format!("x {path}"),
        |vm: SettingsVm| {
            take_out(&vm.get_auto_capture_executables(), |row| {
                row.executable == path
            })
        }
    );
    on!(
        on_auto_capture_folder_add,
        [],
        "add a folder".into(),
        nothing
    );
    on!(
        on_audio_target_removed,
        [key],
        format!("x {key}"),
        |vm: SettingsVm| take_out(&vm.get_audio_targets(), |row| row.key == key)
    );
    on!(on_audio_row_toggled, [key], format!("open {key}"), nothing);
    on!(
        on_audio_removed,
        [extra],
        format!("x sound {extra}"),
        |vm: SettingsVm| {
            take_out(&vm.get_audio_rows(), |row| row.extra == extra);
            // An app's row goes with its last sound; 画面全体 stays.
            let key = vm.get_audio_open_key();
            if vm.get_audio_rows().row_count() == 1 && key != "screen" {
                vm.set_audio_open_key("".into());
                vm.set_audio_rows(Default::default());
                take_out(&vm.get_audio_targets(), |row| row.key == key);
            }
        }
    );
    {
        let (weak, log) = (page.ui.as_weak(), page.log.clone());
        vm.on_audio_add_opened(move || {
            log.borrow_mut().push("add a sound".into());
            weak.unwrap().global::<SettingsVm>().set_audio_adding(false);
        });
    }
    on!(on_update_check_requested, [], "check".into(), nothing);
    // `run_update`: 更新 gives way while the download runs.
    on!(
        on_update_requested,
        [],
        "update".into(),
        |vm: SettingsVm| vm.set_update_available(false)
    );
    on!(
        on_retention_toggled,
        [field, _on],
        format!("limit {field}"),
        nothing
    );
    let settled = |vm: SettingsVm| vm.set_retention_pending_text("".into());
    on!(on_retention_confirmed, [], "confirm".into(), settled);
    on!(on_retention_reverted, [], "revert".into(), settled);
    on!(on_buffer_change, [], "change".into(), |vm: SettingsVm| vm
        .set_confirm_title("Move?".into()));
    let closed = |vm: SettingsVm| vm.set_confirm_title("".into());
    on!(on_buffer_confirm_accepted, [], "ok".into(), closed);
    on!(on_buffer_confirm_cancelled, [], "cancel".into(), closed);
    on!(on_buffer_open, [], "open the buffer".into(), nothing);
    on!(on_clip_open, [], "open the clips".into(), nothing);
    on!(
        on_buffer_reset_clicked,
        [],
        "reset the buffer".into(),
        |vm: SettingsVm| vm.set_buffer_modified(false)
    );
    on!(
        on_clip_reset_clicked,
        [],
        "reset the clips".into(),
        |vm: SettingsVm| vm.set_clip_modified(false)
    );

    vm.set_buffer_change_enabled(true);
    page
}

#[test]
fn a_button_that_goes_hands_the_key_focus_on() {
    i_slint_backend_testing::init_no_event_loop();
    let page = page();
    let vm = page.ui.global::<SettingsVm>();
    use Key::{Return, Space};

    // 自動録画's ×: the next row's, the previous one's, then フォルダを追加.
    vm.set_auto_capture_executables(ModelRc::new(VecModel::from(vec![
        target("a", 0),
        target("b", 0),
        target("c", 1),
    ])));
    page.find("x b");
    page.hold(Return);
    page.asked("x on a middle row, held", "x b");
    page.hold(Space);
    page.asked("the row after it", "x c");
    page.hold(Return);
    page.asked("the row before the last", "x a");
    page.hold(Return);
    page.asked("the emptied list", "add a folder");

    // 音声's ×: 画面全体 has none, so its chevron.
    vm.set_audio_targets(ModelRc::new(VecModel::from(vec![
        target("screen", 2),
        target("d", 3),
        target("e", 3),
    ])));
    page.find("x e");
    page.hold(Return);
    page.asked("x on the last app, held", "x e");
    page.hold(Return);
    page.asked("the app before it", "x d");
    page.hold(Return);
    page.asked("only the whole screen left", "open screen");

    // A page entered again builds that row anew: the turn it had is over.
    page.ui.invoke_start();
    page.ui.set_away(true);
    page.pass(100);
    page.ui.set_away(false);
    page.pass(100);
    assert!(page.ui.get_at_start(), "the new page took the key focus");

    // The open row's ×: the sound before it, then トラックを追加.
    vm.set_audio_open_key("screen".into());
    vm.set_audio_rows(ModelRc::new(VecModel::from(vec![
        sound(-1),
        sound(0),
        sound(1),
    ])));
    page.find("x sound 1");
    page.hold(Return);
    page.asked("x on the last sound, held", "x sound 1");
    page.hold(Return);
    page.asked("the sound before it", "x sound 0");
    page.hold(Return);
    page.asked("no sound left", "add a sound");

    // An app's row goes with its last sound: as its own ×.
    vm.set_audio_targets(ModelRc::new(VecModel::from(vec![
        target("screen", 2),
        target("d", 3),
        target("e", 3),
    ])));
    vm.set_audio_open_key("d".into());
    vm.set_audio_rows(ModelRc::new(VecModel::from(vec![sound(-1), sound(0)])));
    page.find("x sound 0");
    page.hold(Return);
    page.asked("x on an app's only sound, held", "x sound 0");
    page.hold(Return);
    page.asked("the app after it", "x e");

    // 更新を確認 and 更新 share one place. The answer comes from the network,
    // with the key still down: it must not start the update.
    page.find("check");
    page.down(Return);
    vm.set_update_available(true);
    page.pass(16);
    page.hold(Return);
    page.asked("an update found, held", "check");
    page.hold(Return);
    page.asked("the found update", "update");
    page.hold(Return);
    page.asked("the check again", "check");

    // The held-back limit's two: the switch above them.
    vm.set_retention_pending_text("3 recordings".into());
    page.find("revert");
    page.hold(Return);
    page.asked("the limit taken back, held", "revert");
    page.hold(Return);
    page.asked("the limit's switch", "limit 2");
    vm.set_retention_pending_text("3 recordings".into());
    page.find("revert");
    page.tap(Key::Backtab);
    page.down(Return);
    page.pass(3000);
    page.hold(Return);
    page.asked("the limit confirmed, held", "confirm");
    page.hold(Return);
    page.asked("the limit's switch after it", "limit 2");

    // The folder dialog's two: back to 変更….
    for (key, what) in [(Return, "ok"), (Key::Escape, "cancel")] {
        page.find("change");
        page.tap(Return);
        page.asked("the folder dialog's opener", "change");
        page.tap(Key::Tab);
        page.hold(key);
        page.asked("the folder dialog, held", what);
        page.tap(Return);
        page.asked("after the folder dialog", "change");
        vm.set_confirm_title("".into());
        page.pass(16);
    }

    // 既定に戻す of the two folders: 開く. A refused one stays put.
    vm.set_buffer_modified(true);
    vm.set_clip_modified(true);
    for folder in ["buffer", "clips"] {
        let reset = format!("reset the {folder}");
        page.find(&reset);
        page.armed.set(false);
        page.tap(Return);
        page.asked("a refused reset", &reset);
        page.armed.set(true);
        page.hold(Return);
        page.asked("a reset, held", &reset);
        page.hold(Space);
        page.asked("after the reset", &format!("open the {folder}"));
    }

    let wrong = page.wrong.take();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
