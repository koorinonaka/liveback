//! The settings page's `HotkeyField` from the keyboard, and its reset at rest
//! (2026-12-28, the user).
//!
//! Windows repeats a held key and slint never says so, so without a guard the
//! Enter that arms the field comes back as the chord `Enter`, and the app
//! registers it system-wide.
//!
//! One `#[test]`: the testing backend is a process-wide platform, set once.

use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, SharedString};

slint::slint! {
    import { HotkeyField } from "ui/settings_rows.slint";

    export component Harness inherits Window {
        width: 600px;
        height: 200px;
        in-out property <bool> capturing;
        in-out property <bool> modified;
        out property <int> clicks;
        out property <string> captures;
        out property <int> resets;
        out property <bool> past: after.has-focus;
        public function start() {
            before.focus();
        }
        before := FocusScope {
            y: 0;
            height: 20px;
        }
        HotkeyField {
            y: 40px;
            label: "marker";
            keys: ["F20"];
            chord: "F20";
            capturing: root.capturing;
            modified: root.modified;
            clicked => {
                root.clicks += 1;
                root.capturing = true;
            }
            captured(text, ctrl, alt, shift, meta) => {
                if (!root.capturing) {
                    return false;
                }
                root.captures += text == Key.Return ? "Enter" : text;
                root.capturing = false;
                return true;
            }
            // As the app does: the default is back, so there is nothing left
            // to reset and the button goes.
            reset => {
                root.resets += 1;
                root.modified = false;
            }
        }
        after := FocusScope {
            y: 100px;
            height: 20px;
        }
    }
}

fn down(ui: &Harness, k: impl Into<SharedString>) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
}

fn up(ui: &Harness, k: impl Into<SharedString>) {
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
}

fn key(ui: &Harness, k: Key) {
    down(ui, k);
    up(ui, k);
}

#[test]
fn a_hotkey_field_is_worked_from_the_keyboard_and_reset_at_rest() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Harness::new().unwrap();
    ui.show().unwrap();

    ui.invoke_start();

    // Held: the repeats neither arm it again nor become the chord.
    key(&ui, Key::Tab);
    for _ in 0..3 {
        down(&ui, Key::Return);
    }
    assert!(ui.get_capturing());
    assert_eq!((ui.get_clicks(), ui.get_captures().as_str()), (1, ""));
    up(&ui, Key::Return);

    // Pressed afresh, Enter is a chord like any other, and its repeats do not
    // arm the field it has just left.
    down(&ui, Key::Return);
    down(&ui, Key::Return);
    up(&ui, Key::Return);
    assert!(!ui.get_capturing());
    assert_eq!((ui.get_clicks(), ui.get_captures().as_str()), (1, "Enter"));

    // On the default there is nothing to reset: the next stop is the row's
    // neighbour.
    key(&ui, Key::Tab);
    assert!(ui.get_past());
    key(&ui, Key::Backtab);

    // Off it, the reset is the stop after the field, and the focus it had
    // goes to the field rather than nowhere when it leaves.
    ui.set_modified(true);
    key(&ui, Key::Tab);
    assert!(!ui.get_past());
    key(&ui, Key::Tab);
    assert!(ui.get_past());
    key(&ui, Key::Backtab);
    // Held: the repeats land on the field, which must not take them as its
    // own Enter.
    for _ in 0..3 {
        down(&ui, Key::Return);
    }
    up(&ui, Key::Return);
    assert_eq!((ui.get_resets(), ui.get_clicks()), (1, 1));
    key(&ui, Key::Space);
    assert_eq!(ui.get_clicks(), 2);
}
