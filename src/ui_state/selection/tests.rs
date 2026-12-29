use super::*;

#[test]
fn empty_selection_still_checks_the_anchor_and_drag_base() {
    let mut selection = Selection::default();
    assert!(!selection.needs_reconcile());
    selection.click(&"a", false, false, &[]);
    selection.click(&"a", false, true, &[]);
    assert!(selection.is_empty());
    assert!(selection.needs_reconcile());
    selection.retain(&[]);
    assert!(!selection.needs_reconcile());

    let mut clips = Selection::new(PlainClick::Ignore);
    clips.click(&"b", false, false, &[]);
    assert!(clips.is_empty());
    assert!(clips.needs_reconcile());
    clips.retain(&["a"]);
    assert!(!clips.needs_reconcile());
}

/// The one thing the two screens' policies differ in, and the two modifiers
/// that must not see the difference: from `a` and `c` selected with the
/// anchor on `c`, a click on `b`.
#[test]
fn the_plain_click_policy_decides_only_the_unmodified_click() {
    let order: Vec<String> = ["a", "b", "c", "d"].map(str::to_owned).to_vec();
    let rows: [(PlainClick, bool, bool, ClickOutcome, &[&str]); 6] = [
        (
            PlainClick::Select,
            false,
            false,
            ClickOutcome::Selected,
            &["b"],
        ),
        (PlainClick::Ignore, false, false, ClickOutcome::Expand, &[]),
        (
            PlainClick::Select,
            true,
            false,
            ClickOutcome::Selected,
            &["b", "c"],
        ),
        (
            PlainClick::Ignore,
            true,
            false,
            ClickOutcome::Selected,
            &["b", "c"],
        ),
        (
            PlainClick::Select,
            false,
            true,
            ClickOutcome::Selected,
            &["a", "c", "b"],
        ),
        (
            PlainClick::Ignore,
            false,
            true,
            ClickOutcome::Selected,
            &["a", "c", "b"],
        ),
    ];
    for (plain, shift, ctrl, outcome, expected) in rows {
        let mut selection = Selection::new(plain);
        selection.click(&order[0], false, true, &order);
        selection.click(&order[2], false, true, &order);
        let got = selection.click(&order[1], shift, ctrl, &order);
        let picked: Vec<&str> = selection.selected().iter().map(String::as_str).collect();
        assert_eq!(
            (got, picked.as_slice()),
            (outcome, expected),
            "{plain:?} shift={shift} ctrl={ctrl}"
        );
    }
}

/// Ctrl+Shift with no anchor to range from: each screen keeps the answer its
/// own copy gave before t261025-67ce -- the history toggles, the clip grid
/// takes the row alone.
#[test]
fn ctrl_shift_without_an_anchor_keeps_each_screens_old_answer() {
    let order: Vec<String> = ["a", "b", "c"].map(str::to_owned).to_vec();
    for (plain, expected) in [
        (PlainClick::Select, ["a", "c", "b"].as_slice()),
        (PlainClick::Ignore, ["b"].as_slice()),
    ] {
        let mut selection = Selection::new(plain);
        selection.select_all(&[order[0].clone(), order[2].clone()]);
        selection.click(&order[1], true, true, &order);
        let picked: Vec<&str> = selection.selected().iter().map(String::as_str).collect();
        assert_eq!(picked, expected, "{plain:?}");
    }
}

#[test]
fn bulk_marquee_keeps_base_order_and_deduplicates_before_and_after_shrinking() {
    let order: Vec<_> = (0..64).collect();
    let drag = Rect::from_corners(0.0, 0.0, 1.0, 64.0);
    let rows: Vec<_> = (0..64)
        .chain(0..64)
        .map(|id| (id, Rect::from_corners(0.0, id as f32, 1.0, id as f32 + 1.0)))
        .collect();

    for plain in [PlainClick::Select, PlainClick::Ignore] {
        let mut selection = Selection::new(plain);
        selection.click(&63, false, true, &order);
        selection.click(&8, false, true, &order);
        selection.begin_marquee(true);
        selection.marquee(&rows, drag);
        let expected: Vec<_> = [63, 8]
            .into_iter()
            .chain((0..63).filter(|id| *id != 8))
            .collect();
        assert_eq!(selection.selected(), expected);
        assert_eq!(selection.menu_targets(&40), expected);
        assert_eq!(selection.menu_targets(&64), [64]);

        let shown = &order[9..];
        selection.retain(shown);
        assert_eq!(selection.anchor, None);
        let expected: Vec<_> = [63].into_iter().chain(9..63).collect();
        assert_eq!(selection.selected(), expected);
        {
            let is_selected = selection.membership(order.len());
            assert!(order.iter().all(|id| is_selected(id) == shown.contains(id)));
        }

        let visible_rows = &rows[9..63];
        selection.marquee(visible_rows, Rect::from_corners(0.0, 10.0, 1.0, 13.0));
        assert_eq!(selection.selected(), [63, 10, 11, 12]);
        selection.select_for_menu(&42);
        assert_eq!(selection.selected(), [42]);
        selection.click(&40, true, false, shown);
        assert_eq!(selection.selected(), [40, 41, 42]);
    }
}
