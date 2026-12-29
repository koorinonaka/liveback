//! Where the shell is: which pane the rail has selected, and whether the target
//! picker is open on top of it (task169).
//!
//! Round5 puts the rail back (task142 had collapsed it into title-bar buttons
//! over a single review page), so "where am I" is a pane again. The one thing
//! that is *not* a pane is 対象: picking a target is a modal that can open over
//! any of them, which is why it is a separate bool rather than a fourth variant.

/// The panes the rail switches between. 確認 is the default -- the app is
/// for looking at what was recorded, and everything else supports that.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pane {
    #[default]
    Review,
    Sessions,
    Settings,
    /// クリップ (task2980). Appended rather than slotted in beside 履歴, which
    /// is where it sits in the rail: `Pane::Settings` has to stay index 2. Two
    /// places in `ui/app.slint` write that 2 as a literal -- the hotkey blur on
    /// leaving 設定 and the pane's own `if` -- and renumbering would break both
    /// silently. Only the *rail* positions move.
    Clips,
}

impl Pane {
    /// The `.slint` side carries this as an int: slint has no enums shared with
    /// Rust, and an int keeps the view a pure mapping.
    pub fn index(self) -> i32 {
        match self {
            Pane::Review => 0,
            Pane::Sessions => 1,
            Pane::Settings => 2,
            Pane::Clips => 3,
        }
    }

    pub fn from_index(index: i32) -> Pane {
        match index {
            1 => Pane::Sessions,
            2 => Pane::Settings,
            3 => Pane::Clips,
            _ => Pane::Review,
        }
    }
}

/// The width of the window's resize band, in **physical** pixels, for a window
/// at `dpi` (task4120).
///
/// This is the band the user *gets*, not the number handed to slint:
/// `resize_band_slint_px` below is the supply, and since slint 1.18 scales that
/// supply itself the two are only equal at 100%. This one is what the drag
/// measurements and the `resize band set` log line speak in -- task4120's
/// acceptance criteria are stated in physical inset px. The old flat `6px` was
/// 4 logical px at 150% -- half the frame every other window on the desktop
/// has, which is why the edges were hard to grab.
///
/// 8 logical px is `SM_CXSIZEFRAME` + `SM_CXPADDEDBORDER`, i.e. Windows' own
/// frame. Computed rather than read back with `GetSystemMetricsForDpi`, which
/// returns the same 4+4 at 96 and scales the same way: those are syscalls, and
/// the convention here is that testable UI logic lives in `ui_state` as a pure
/// function rather than in the bin (KNOWLEDGE「テストの配置と書き方の規約」).
pub fn resize_band_physical_px(dpi: u32) -> f32 {
    RESIZE_BAND_LOGICAL_PX * dpi as f32 / 96.0
}

/// The number to hand `AppWindow::resize-band-width`, in **logical** px.
///
/// slint 1.18's winit backend scales `resize-border-width` itself before
/// comparing it against physical cursor coordinates
/// (`i-slint-backend-winit-1.18.0/drag_resize_window.rs:15`:
/// `f64::from(border_width.get()) * window.scale_factor()`), so the supply is
/// logical and the same number at every scale. 1.17.1 took the raw value
/// against physical coordinates, which is why task4120 pre-scaled it here; the
/// 1.18 upgrade (486ac99f) left that pre-scaling in place and the band came out
/// `8 * 1.5 * 1.5` = 18 physical px on a 150% desk.
///
/// `dpi` is taken and ignored on purpose. Both callers have one, the band the
/// user *gets* does depend on it (`resize_band_physical_px` above is that
/// number, and it is what the drag measurements read), and a signature without
/// the dpi is an invitation to scale at the call site again -- which is the bug
/// this function exists to name.
pub fn resize_band_slint_px(_dpi: u32) -> f32 {
    RESIZE_BAND_LOGICAL_PX
}

/// The band's width in **logical** px -- the one number both sides of the
/// window edge are allowed to know (task4320).
///
/// Two things need it, and since slint 1.18 they need it in the *same* unit:
/// the window's `resize-border-width` (through `resize_band_slint_px`, which
/// 1.18 scales for winit itself) and the layout's `Tokens.resize-band-inset`,
/// which pulls a flush-right `AppScroll`'s lane this far in from the window edge
/// so the thumb is not sitting in the band. A `length` in a `.slint` layout is
/// logical by definition, so feeding the inset the physical number would move
/// the lane 12 logical px at dpi=144 -- which is why `resize_band_physical_px`
/// must never be the one that reaches either property. Before this const the 8
/// was written twice; the scrollbar overlapped the band because only one of them
/// had been looked at.
pub const RESIZE_BAND_LOGICAL_PX: f32 = 8.0;

/// What pressing a rail button does. 対象 sits between 確認 and 履歴 in the
/// rail but is an action, not a destination: it opens the picker over whatever
/// is showing and leaves the pane alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailAction {
    Show(Pane),
    OpenPicker,
}

/// Rail order, top to bottom: 確認 / 対象 / 履歴 / クリップ, then 設定 at the
/// foot. The rail position and `Pane::index` are deliberately different numbers
/// (task2980) -- see `Pane::Clips`.
pub fn rail_action(index: i32) -> RailAction {
    match index {
        1 => RailAction::OpenPicker,
        2 => RailAction::Show(Pane::Sessions),
        3 => RailAction::Show(Pane::Clips),
        4 => RailAction::Show(Pane::Settings),
        _ => RailAction::Show(Pane::Review),
    }
}

/// Which rail item draws as `current`: the pane, whether or not the picker
/// is open (t260927-4c04, the DS NavRail README -- キャプチャ opens something
/// over the pane and is never a place, so the mark stays where the user is).
/// The open state reaches the rail as the window's own `picker-open`.
pub fn rail_current(pane: Pane) -> i32 {
    match pane {
        Pane::Review => 0,
        Pane::Sessions => 2,
        Pane::Clips => 3,
        Pane::Settings => 4,
    }
}

/// The history pane asks for a fresh session list every time it opens, the way
/// the React overlay's mount effect did -- but only on the transition into it,
/// never on a re-render while it is already showing.
pub fn opens_sessions(previous: Pane, next: Pane) -> bool {
    next == Pane::Sessions && previous != Pane::Sessions
}

/// The clip list is a directory scan with no index behind it (task2980), so it
/// is re-taken on the way into the pane the same way the session list is --
/// which is also what makes a file added or deleted in Explorer show up without
/// restarting the app.
pub fn opens_clips(previous: Pane, next: Pane) -> bool {
    next == Pane::Clips && previous != Pane::Clips
}

/// Whether this change takes `pane` off the screen (task4030). Both searching
/// panes are built under an `if active-pane`, so leaving one destroys its
/// search field; its query is dropped on the same transition so coming back
/// never draws an empty field over a filtered list.
pub fn leaves(previous: Pane, next: Pane, pane: Pane) -> bool {
    previous == pane && next != pane
}

/// What the window draws while a file is held over it (task870, round7 §2-13).
/// Dropping already works (task600); until this, nothing said so while the file
/// was still in the air.
///
/// The name rides along only when the file is one we can open: the refusal is
/// about the extension, not about that particular file, so it says which
/// extension instead of repeating a name the pointer is already holding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DropHint {
    pub accepted: bool,
    pub name: String,
}

crate::tr! {
    drop_accept_title { ja: "離すと確認画面で開きます", en: "Release to open in Review" }
    drop_reject_title { ja: "このファイルは開けません", en: "This file cannot be opened" }
    drop_reject_detail {
        ja: "Liveback のセッション（.lvb）だけを開けます",
        en: "Only Liveback sessions (.lvb) can be opened"
    }
    // Said before Windows' own question about the capture border, which cannot
    // explain itself and defaults to No (Store build only).
    border_consent_title {
        ja: "録画中の黄色い枠を消しますか？",
        en: "Hide the yellow border while recording?"
    }
    border_consent_body {
        ja: "録画しているウィンドウや画面のまわりに、Windows が黄色い枠を表示します。次に出る Windows の確認画面で「はい」を選ぶと、枠を消せます。",
        en: "Windows draws a yellow border around the window or screen being recorded. To hide it, choose Yes when Windows asks next."
    }
    border_consent_next { ja: "次へ", en: "Next" }
    border_consent_later { ja: "あとで", en: "Not now" }
    // The shared controls' own words (`ControlLabels` in `controls.slint`):
    // the Toast's × tooltip, the SearchField's clear button (read aloud
    // only), and a hold row's trailing hint in a menu -- before and while
    // it is held.
    control_close { ja: "閉じる", en: "Close" }
    // Words more than one screen says, one key each (t261025-730e): the
    // history's and the clips' 「フォルダで表示」 and the export toast's button,
    // the stop on the stage / picker tile / LIVE row, the 「…」's accessible
    // name, and the app column / volume panel for a monitor recording.
    control_reveal { ja: "フォルダで表示", en: "Show in folder" }
    control_stop_recording { ja: "録画を止める", en: "Stop recording" }
    control_more_actions { ja: "その他の操作", en: "More actions" }
    control_whole_screen { ja: "画面全体", en: "Entire screen" }
    control_clear { ja: "クリア", en: "Clear" }
    control_hold { ja: "長押し", en: "Hold" }
    control_keep_holding { ja: "押し続ける", en: "Keep holding" }
    // The title bar's caption buttons, read aloud only (t261104-1fe9): the
    // close one takes `control_close`.
    control_minimize { ja: "最小化", en: "Minimize" }
    control_maximize { ja: "最大化", en: "Maximize" }
    control_restore { ja: "元に戻す", en: "Restore" }
}

/// Same test the drop itself applies (`is_container_path`), so what the overlay
/// promises and what the drop accepts can never drift apart.
pub fn drop_hint(path: &std::path::Path) -> DropHint {
    if !crate::ring_buffer::is_container_path(path) {
        return DropHint::default();
    }
    DropHint {
        accepted: true,
        name: path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned(),
    }
}

/// The logical size to hand slint before the window exists so that it comes up
/// at the stored *physical* `width` x `height` on the monitor whose scale is
/// `scale_factor` (t260918-3a94).
///
/// A physical request does not survive: winit creates the window on the
/// primary monitor and only then moves it to the saved position, and a move
/// across a DPI boundary keeps the *logical* size, so 1100x760 physical
/// requested on a 1.5 primary lands as 733x507 on a 1.0 monitor. A logical
/// size is the quantity that move preserves, so dividing by the destination's
/// scale gives back the stored physical size whichever monitor created it.
pub fn restore_logical_size(width: i64, height: i64, scale_factor: f64) -> (f32, f32) {
    let scale = if scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    (
        (width as f64 / scale) as f32,
        (height as f64 / scale) as f32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// winit 0.30 on Windows: the window is sized on the primary (scale
    /// `created`), then moved to the saved monitor (scale `dest`); the move
    /// keeps the logical size (`WM_DPICHANGED`, `old.to_logical(old).to_physical(new)`).
    fn winit_lands_at(physical_at_creation: f64, created: f64, dest: f64) -> f64 {
        let created_px = physical_at_creation.round();
        if created == dest {
            created_px
        } else {
            (created_px / created * dest).round()
        }
    }

    #[test]
    fn restore_logical_size_lands_on_the_stored_physical_size() {
        for created in [1.0, 1.25, 1.5] {
            for dest in [1.0, 1.25, 1.5] {
                for stored in [507_i64, 733, 760, 1100, 1141] {
                    let (w, _) = restore_logical_size(stored, stored, dest);
                    let landed = winit_lands_at(f64::from(w) * created, created, dest);
                    // Moving to a *larger* scale magnifies winit's integer rounding on
                    // the primary (406 px at 1.0 -> 507.5 at 1.25), so one pixel is the
                    // floor there; otherwise the stored size comes back exactly.
                    let slack = if dest > created { 1.0 } else { 0.0 };
                    assert!(
                        (landed - stored as f64).abs() <= slack,
                        "created {created} dest {dest} stored {stored} landed {landed}"
                    );
                }
            }
        }
    }

    /// Control: the model reproduces the measured regression for the old
    /// physical request (1100x760 on a 1.5 primary, restored on a 1.0 monitor).
    #[test]
    fn a_physical_request_is_divided_by_the_primary_scale() {
        assert_eq!(winit_lands_at(1100.0, 1.5, 1.0), 733.0);
        assert_eq!(winit_lands_at(760.0, 1.5, 1.0), 507.0);
    }

    #[test]
    fn the_rail_switches_four_panes_and_opens_the_picker() {
        assert_eq!(rail_action(0), RailAction::Show(Pane::Review));
        assert_eq!(rail_action(1), RailAction::OpenPicker);
        assert_eq!(rail_action(2), RailAction::Show(Pane::Sessions));
        assert_eq!(rail_action(3), RailAction::Show(Pane::Clips));
        assert_eq!(rail_action(4), RailAction::Show(Pane::Settings));
        // Anything the view could not have produced lands on the default pane
        // rather than panicking.
        assert_eq!(rail_action(9), RailAction::Show(Pane::Review));
        assert_eq!(rail_action(-1), RailAction::Show(Pane::Review));
    }

    /// The pin task2980 asks for: クリップ moved 設定 down the rail, and the two
    /// numbers it must not have moved are the settings rail slot and the
    /// settings *pane* index -- `ui/app.slint` writes that 2 out as a literal
    /// twice (the hotkey blur on leaving the pane, and the pane's own `if`), so
    /// a renumbering here would unregister the global hotkeys with nothing
    /// failing.
    #[test]
    fn adding_clips_moved_the_settings_rail_slot_but_not_its_pane_index() {
        assert_eq!(rail_action(4), RailAction::Show(Pane::Settings));
        assert_eq!(rail_current(Pane::Settings), 4);
        assert_eq!(Pane::Settings.index(), 2, "ui/app.slint hard-codes this 2");
        assert_eq!(Pane::from_index(2), Pane::Settings);
        // And the new pane is the one that took the free index.
        assert_eq!(Pane::Clips.index(), 3);
        assert_eq!(rail_current(Pane::Clips), 3);
    }

    /// The whole reason 対象 is not a pane: opening and closing the picker has
    /// to leave the rail exactly where it was. Since t260927-4c04 (決めたこと 1,
    /// the DS NavRail README: 「カーソルは今の画面に残る」) that includes the
    /// mark itself -- the 2026-09-14 ruling that raised it to キャプチャ while
    /// the flyout was out is superseded, and the open state is the window's
    /// own `picker-open`, not an index. So the mark is a function of the pane
    /// alone, and never the キャプチャ slot 1.
    #[test]
    fn the_mark_stays_on_the_pane_while_the_picker_is_open() {
        for (pane, index) in [
            (Pane::Review, 0),
            (Pane::Sessions, 2),
            (Pane::Clips, 3),
            (Pane::Settings, 4),
        ] {
            assert_eq!(rail_current(pane), index);
            assert_ne!(rail_current(pane), 1, "キャプチャ is never a place");
        }
    }

    #[test]
    fn the_session_list_is_requested_once_per_open() {
        assert!(opens_sessions(Pane::Review, Pane::Sessions));
        assert!(opens_sessions(Pane::Settings, Pane::Sessions));
        // Re-rendering while it is already up must not re-request.
        assert!(!opens_sessions(Pane::Sessions, Pane::Sessions));
        assert!(!opens_sessions(Pane::Sessions, Pane::Review));
    }

    /// Same rule for the clip list, and for the same reason: it is a directory
    /// scan, so it has to be re-taken on the way in or Explorer's edits never
    /// show up (task2980).
    #[test]
    fn the_clip_list_is_requested_once_per_open() {
        assert!(opens_clips(Pane::Review, Pane::Clips));
        assert!(opens_clips(Pane::Sessions, Pane::Clips));
        assert!(!opens_clips(Pane::Clips, Pane::Clips));
        assert!(!opens_clips(Pane::Clips, Pane::Sessions));
        // The two lists never answer for each other.
        assert!(!opens_sessions(Pane::Review, Pane::Clips));
        assert!(!opens_clips(Pane::Review, Pane::Sessions));
    }

    /// task4030: the query goes when the field does -- on the way out, and
    /// only on the way out of that pane.
    #[test]
    fn a_pane_is_left_only_on_the_transition_away_from_it() {
        assert!(leaves(Pane::Sessions, Pane::Review, Pane::Sessions));
        assert!(leaves(Pane::Clips, Pane::Sessions, Pane::Clips));
        // Re-selecting the pane that is showing keeps the field, so the query.
        assert!(!leaves(Pane::Sessions, Pane::Sessions, Pane::Sessions));
        assert!(!leaves(Pane::Clips, Pane::Clips, Pane::Clips));
        // Entering is not leaving, and one pane never answers for the other.
        assert!(!leaves(Pane::Review, Pane::Sessions, Pane::Sessions));
        assert!(!leaves(Pane::Clips, Pane::Sessions, Pane::Sessions));
    }

    /// The overlay may only promise what the drop can keep: a container is
    /// named, anything else is refused whatever it is called.
    #[test]
    fn only_a_container_is_named_as_droppable() {
        let hint = drop_hint(Path::new(r"C:\Videos\Liveback\ランク戦 最終ラウンド.lvb"));
        assert!(hint.accepted);
        assert_eq!(hint.name, "ランク戦 最終ラウンド.lvb");
        // Explorer's own casing is not the app's business.
        assert!(drop_hint(Path::new("clip.LVB")).accepted);

        for rejected in ["clip.mp4", "clip.lvb.txt", "clip", r"C:\Videos\Liveback"] {
            let hint = drop_hint(Path::new(rejected));
            assert!(!hint.accepted, "{rejected} is not a container");
            assert!(hint.name.is_empty(), "a refusal names no file");
        }
    }

    /// The DropOverlay's three sentences, as the DS writes them (t260928-1217).
    #[test]
    fn the_drop_overlay_speaks_the_design_systems_three_sentences() {
        use crate::ui_state::locale::Locale;
        assert_eq!(drop_accept_title(Locale::Ja), "離すと確認画面で開きます");
        assert_eq!(drop_reject_title(Locale::Ja), "このファイルは開けません");
        assert_eq!(
            drop_reject_detail(Locale::Ja),
            "Liveback のセッション（.lvb）だけを開けます"
        );
        assert_eq!(drop_accept_title(Locale::En), "Release to open in Review");
        assert_eq!(
            drop_reject_detail(Locale::En),
            "Only Liveback sessions (.lvb) can be opened"
        );
    }

    /// The shared controls' defaults used to be Japanese literals in
    /// `controls.slint`, so an English UI showed 「閉じる」 on a Toast's ×
    /// and 「長押し」 on a hold row. Japanese stays as it was.
    #[test]
    fn the_shared_controls_words_have_an_english_side() {
        use crate::ui_state::locale::Locale;
        assert_eq!(control_close(Locale::Ja), "閉じる");
        assert_eq!(control_clear(Locale::Ja), "クリア");
        assert_eq!(control_hold(Locale::Ja), "長押し");
        assert_eq!(control_keep_holding(Locale::Ja), "押し続ける");
        assert_eq!(control_close(Locale::En), "Close");
        assert_eq!(control_clear(Locale::En), "Clear");
        assert_eq!(control_hold(Locale::En), "Hold");
        assert_eq!(control_keep_holding(Locale::En), "Keep holding");
        assert_eq!(control_minimize(Locale::En), "Minimize");
        assert_eq!(control_maximize(Locale::En), "Maximize");
        assert_eq!(control_restore(Locale::En), "Restore");
    }

    /// The band the user actually gets is the number handed to
    /// `resize-border-width` **times the window's scale factor**: slint 1.18's
    /// winit backend does that multiply itself
    /// (`i-slint-backend-winit-1.18.0/drag_resize_window.rs:15`,
    /// `f64::from(border_width.get()) * window.scale_factor()`).
    ///
    /// Pinning the product rather than the supply is the whole point. dpi=96
    /// cannot tell a logical supply from a physical one -- the two coincide
    /// there -- so a 100%-only test stays green through exactly the regression
    /// this pins: after the 1.18 upgrade (486ac99f) the physical supply task4120
    /// had built for 1.17.1 was scaled a second time and the band came out
    /// `8 * 1.5 * 1.5` = 18 physical px on a 150% desk.
    #[test]
    fn the_band_slint_gets_lands_on_the_os_frame_width_at_every_scale() {
        for (dpi, want_physical) in [(96, 8.0), (120, 10.0), (144, 12.0), (192, 16.0)] {
            let scale = dpi as f32 / 96.0;
            assert_eq!(resize_band_physical_px(dpi), want_physical, "dpi={dpi}");
            assert_eq!(
                resize_band_slint_px(dpi) * scale,
                want_physical,
                "dpi={dpi}: slint scales the supply by {scale}"
            );
        }
    }

    #[test]
    fn the_view_index_round_trips() {
        for pane in [Pane::Review, Pane::Sessions, Pane::Settings, Pane::Clips] {
            assert_eq!(Pane::from_index(pane.index()), pane);
        }
        assert_eq!(Pane::from_index(9), Pane::Review);
        assert_eq!(Pane::from_index(-1), Pane::Review);
    }
}
