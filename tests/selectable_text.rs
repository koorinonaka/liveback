//! The settings page's static text can be dragged over and copied, and Tab
//! still passes it by (2026-12-27, the user). `Text` has no selection in slint,
//! so the text is a read-only `TextInput` (`SelText` in `ui/controls.slint`);
//! upstream makes each of those a Tab stop, which the vendored `i-slint-core`
//! takes back (`items/text.rs`, search "Vendored fix").
//!
//! One `#[test]`: the testing backend is a process-wide platform, set once.

use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, SharedString};

slint::slint! {
    import { SettingsRow } from "ui/settings_rows.slint";
    import { SelText } from "ui/controls.slint";

    export component Harness inherits Window {
        width: 600px;
        height: 200px;
        out property <string> focused: before.has-focus ? "before"
            : path.has-focus ? "path"
            : after.has-focus ? "after" : "";
        // What was copied, once pasted here.
        out property <string> pasted: after.text;
        public function start() {
            before.focus();
        }
        before := FocusScope {
            y: 0;
            height: 20px;
        }
        SettingsRow {
            y: 20px;
            height: 80px;
            first: true;
            title: "Frame rate";
            description: "How often";
        }
        path := SelText {
            y: 100px;
            height: 20px;
            single-line: true;
            text: "a path";
        }
        after := TextInput {
            y: 120px;
            height: 20px;
        }
    }
}

fn key(ui: &Harness, k: impl Into<SharedString>) {
    let text = k.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn ctrl(ui: &Harness, k: &str) {
    let control = SharedString::from(Key::Control);
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: control.clone(),
    });
    key(ui, k);
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: control });
}

#[test]
fn settings_text_is_dragged_and_copied_but_not_a_tab_stop() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Harness::new().unwrap();
    ui.show().unwrap();

    // Tab: past the row's title and description, not past a read-only field.
    ui.invoke_start();
    key(&ui, Key::Tab);
    assert_eq!(ui.get_focused(), "path");
    key(&ui, Key::Tab);
    assert_eq!(ui.get_focused(), "after");
    key(&ui, Key::Backtab);
    key(&ui, Key::Backtab);
    assert_eq!(ui.get_focused(), "before");

    // A drag from the title's left edge to past its end, then Ctrl+C.
    let (from, to) = (
        LogicalPosition::new(16.0, 50.0),
        LogicalPosition::new(500.0, 50.0),
    );
    let button = PointerEventButton::Left;
    for event in [
        WindowEvent::PointerMoved { position: from },
        WindowEvent::PointerPressed {
            position: from,
            button,
        },
        WindowEvent::PointerMoved { position: to },
        WindowEvent::PointerReleased {
            position: to,
            button,
        },
    ] {
        ui.window().dispatch_event(event);
    }
    ctrl(&ui, "c");

    // Tab goes on from the text that was clicked.
    key(&ui, Key::Tab);
    key(&ui, Key::Tab);
    assert_eq!(ui.get_focused(), "after");
    ctrl(&ui, "v");
    assert_eq!(ui.get_pasted(), "Frame rate");
}
