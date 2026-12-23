//! The review timeline's callback wiring (task127): track scrub/zoom/pan,
//! range handles, markers, transport, volume, and the keyboard map. Moved
//! verbatim out of `main`; the state and renderers live in `review`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crossbeam_channel::Sender;
use livia::capture::CaptureController;
use livia::playback::PlaybackCommand;
use livia::settings::AppSettings;
use livia::ui_state::auto_capture;
use livia::ui_state::export as ex;
use livia::ui_state::lifecycle;
use livia::ui_state::playback as pb;
use livia::ui_state::timeline::{self as tl, Viewport};
use livia::ui_state::toast::Toast;
use slint::{ComponentHandle, ModelRc};

use super::review::{
    hide_feedback_after, init_review_labels, render_review, render_stage_feedback,
    set_track_volume, Review, MARKER_LEAVE,
};
use super::settings_page::{commit_settings, push_auto_capture_list, settings_snapshot};
use super::tr_locale;
use super::{AppWindow, Cmd, ReviewVm};

/// Borderless full screen (task152). Four routes reach this -- the `F` key, the
/// overlay button, Escape, and a stage double-click -- so the window call and
/// the VM flag that drives the chrome guards are paired in one place. The
/// `.slint` `Window.full-screen` property is deliberately not used: the Rust
/// API is the one the winit backend answers to.
pub(super) fn set_fullscreen(ui: &AppWindow, on: bool, settings: &Mutex<AppSettings>) {
    // Task1580: the one funnel all four routes pass through, so this is where a
    // log can say when the stage stopped being downscaled.
    tracing::info!(target: "task1580_stage", fullscreen = on, "fullscreen toggled");
    ui.window().set_fullscreen(on);
    ui.global::<ReviewVm>().set_fullscreen(on);
    // round7 section 2-8: the right panel folds away in full screen, and comes
    // back to whatever the stored preference says on the way out. The same
    // derivation runs in `render_review`, but nothing necessarily renders on a
    // full-screen toggle -- which left a panel opened beforehand sitting there
    // with its toggle now disabled, and no way to close it (task1030).
    ui.global::<ReviewVm>()
        .set_panel_open(!on && settings_snapshot(settings).review_panel_open);
}

/// The panel hands the edge across as an int, because a slint callback carries
/// no enum: 0 is 開始, anything else 終了 (round8 §2).
fn range_edge(edge: i32) -> tl::RangeEdge {
    if edge == 0 {
        tl::RangeEdge::Start
    } else {
        tl::RangeEdge::End
    }
}

/// The handle drag's mode, as `tl::range_follow` wants it: `Some(edge)` for
/// a boundary (task3160). The band's middle drag, which followed with `None`,
/// went with the 確定ステップ (t260927-7d08). A mode slint never assigned --
/// the `-1` a release sends when the gesture never moved -- has no follow at
/// all, which is the outer `None`.
#[allow(clippy::option_option)]
fn range_drag_follow_edge(mode: i32) -> Option<Option<tl::RangeEdge>> {
    match mode {
        0 => Some(Some(tl::RangeEdge::Start)),
        1 => Some(Some(tl::RangeEdge::End)),
        _ => None,
    }
}

/// `i` / `o` (task3050): a boundary to the playhead, through
/// `tl::move_range_edge`'s clamp and without a seek -- the playhead is already
/// standing where the boundary is going, and re-seeking to it would break a
/// playback that is running.
fn range_edge_to_playhead(review: &mut Review, edge: tl::RangeEdge) {
    let Some(snapshot) = review.snapshot.clone() else {
        return;
    };
    let Some(range) = review.range else {
        return;
    };
    let Some(moved) = tl::move_range_edge(
        &snapshot,
        range,
        edge,
        review.position,
        tl::min_frame_100ns(),
    ) else {
        return;
    };
    review.range = Some(moved);
    review.quick = -1;
    // task4230: keep playing past the end just put under the playhead (`o`,
    // the end row's button). `i` arms it too, harmlessly: its playhead is
    // inside, so release (4) drops it on the next poll.
    // t260926-c0b3: a live park counts as playing -- see `pb::arms_end_hold`.
    review.hold_at_end = review.arms_end_hold().then_some(moved);
}

/// Every timeline handler has the same shape: borrow the review state, do the
/// thing, then re-render the pane.
///
/// The context comes in as a macro *parameter* rather than being read from the
/// enclosing scope, which is what lets the handlers live in more than one
/// function: `macro_rules!` resolves a bare `ui` at the definition site, so a
/// macro that read one could never be moved out of the function that had it.
///
/// The same hygiene keeps the macro's own clones (`weak`, `review_rc`, the
/// models, `settings`) out of the body's reach: a body that needs one more
/// handle -- the controller, the toast line, a settings clone of its own --
/// clones it into a local before the invocation and the closure moves it in.
///
/// A body that `return`s leaves the closure before the render, so a handler
/// that bails early (no snapshot, a row that is gone) draws nothing.
macro_rules! review_handler {
    ($ctx:expr, $setter:ident, |$ui:ident, $review:ident $(, $arg:ident)*| $body:block) => {{
        let ctx = $ctx;
        let weak = ctx.ui.as_weak();
        let review_rc = ctx.review.clone();
        let models = ctx.models.clone();
        let settings = ctx.settings.clone();
        ctx.ui.global::<ReviewVm>().$setter(move |$($arg),*| {
            let Some($ui) = weak.upgrade() else { return Default::default() };
            let mut $review = review_rc.borrow_mut();
            let result = $body;
            let current = settings_snapshot(&settings);
            render_review(&$ui, &mut $review, &models, &current);
            result
        });
    }};
}
pub(super) use review_handler;

/// task3400: `review_handler!` with the scrub's stopwatch around it.
///
/// The point of the measurement is to compare a range drag against a scrub
/// with **one ruler**, and `on_track_moved` times from handler entry through
/// `render_review`. Timing inside a `review_handler!` body cannot reach that
/// far -- the macro runs `settings_snapshot` and `render_review` *after*
/// `$body` -- so the two moving handlers get this variant instead of being
/// unrolled by hand the way `on_track_moved` is.
///
/// Counts only while `range_dragging`, i.e. inside the press/release bracket
/// `on_range_drag_changed` owns (task3160). That bracket is what resets and
/// reports the `drag_*` fields, exactly as `on_track_pressed` /
/// `on_track_released` do for the scrub -- and the two gestures are mutually
/// exclusive, so they can share the fields.
///
/// A body that bails early (no snapshot, no range, mode off) skips the render
/// and the count, which is the same shape `on_track_moved` has: a move that
/// did nothing is not a move that cost something.
macro_rules! review_drag_handler {
    ($ctx:expr, $setter:ident, |$ui:ident, $review:ident $(, $arg:ident)*| $body:block) => {{
        let ctx = $ctx;
        let weak = ctx.ui.as_weak();
        let review_rc = ctx.review.clone();
        let models = ctx.models.clone();
        let settings = ctx.settings.clone();
        ctx.ui.global::<ReviewVm>().$setter(move |$($arg),*| {
            let started = Instant::now();
            let Some($ui) = weak.upgrade() else { return Default::default() };
            let mut $review = review_rc.borrow_mut();
            let result = $body;
            let current = settings_snapshot(&settings);
            render_review(&$ui, &mut $review, &models, &current);
            if $review.range_dragging {
                $review.drag_moves += 1;
                $review.drag_handler_nanos += started.elapsed().as_nanos();
            }
            result
        });
    }};
}

/// What every review handler needs to rebuild the pane after it runs. Built
/// once in `wire_pages` and handed to both `wire`s (this file's and
/// `review_stage`'s).
#[derive(Clone, Copy)]
pub(super) struct HandlerCtx<'a> {
    pub(super) ui: &'a AppWindow,
    pub(super) review: &'a Rc<RefCell<Review>>,
    pub(super) models: &'a super::ReviewModels,
    pub(super) settings: &'a Arc<Mutex<AppSettings>>,
    /// The corner toasts, for the handlers' failures (t260928-bae5).
    pub(super) status_line: &'a Rc<RefCell<Toast>>,
}

/// Wires the timeline handlers.
pub(super) fn wire(
    ctx: HandlerCtx<'_>,
    cmd_tx: &Sender<Cmd>,
    controller: &CaptureController,
    stop_requests: &super::StopRequests,
) {
    init_review_labels(ctx.ui);
    let vm = ctx.ui.global::<ReviewVm>();
    let super::ReviewModels {
        ruler,
        gaps,
        markers,
        marker_rows,
    } = ctx.models;
    vm.set_ruler_ticks(ModelRc::from(ruler.clone()));
    vm.set_gaps(ModelRc::from(gaps.clone()));
    vm.set_markers(ModelRc::from(markers.clone()));
    vm.set_marker_rows(ModelRc::from(marker_rows.clone()));

    wire_scrub(ctx, cmd_tx);
    wire_range_handles(ctx);
    wire_marker_jumps(ctx);
    wire_marker_edits(ctx, controller);
    wire_capsule_stop(ctx, cmd_tx, controller, stop_requests);
    wire_transport(ctx);
    wire_range_presets(ctx);
    wire_panel_switches(ctx);
    wire_mixer(ctx);
    wire_keys(ctx);

    let (review, models, settings) = (ctx.review.clone(), ctx.models.clone(), ctx.settings.clone());
    ELSEWHERE.with(|slot| *slot.borrow_mut() = Some((review, models, settings)));
}

thread_local! {
    /// What `marker_added_elsewhere` needs, kept on the UI thread: a write
    /// from another thread arrives through `upgrade_in_event_loop`, which can
    /// only carry `Send` values, and the review state is not one.
    static ELSEWHERE: RefCell<Option<Elsewhere>> = const { RefCell::new(None) };
}

type Elsewhere = (
    Rc<RefCell<Review>>,
    super::ReviewModels,
    Arc<Mutex<AppSettings>>,
);

/// A marker added from outside the review screen (the MCP server's
/// `add_marker`, t261103-d3d4). The screen's markers are its own copy, edited
/// in place by its own writes rather than re-fetched; this mirrors the same
/// add-then-name onto it when that session is the one loaded. Elsewhere the
/// next load reads it from the catalog.
pub(super) fn marker_added_elsewhere(
    ui: &AppWindow,
    session: &str,
    time_100ns: i64,
    label: String,
    comment: String,
) {
    ELSEWHERE.with(|slot| {
        let slot = slot.borrow();
        let Some((review_rc, models, settings)) = slot.as_ref() else {
            return;
        };
        let mut review = review_rc.borrow_mut();
        if session_id(&review).as_deref() != Some(session) {
            return;
        }
        livia::ring_buffer::insert_marker(review.markers_mut(), time_100ns);
        if let Some(marker) = review
            .markers_mut()
            .iter_mut()
            .find(|marker| marker.time_100ns == time_100ns)
        {
            marker.label = label;
            marker.comment = comment;
        }
        let current = settings_snapshot(settings);
        render_review(ui, &mut review, models, &current);
    });
}

/// A marker write the controller refused: an error toast (t260928-bae5 F5 --
/// the notice card it used to go to had no close button), and `status` keeps
/// the text for the control port's log line.
fn marker_failed(ui: &AppWindow, line: &Rc<RefCell<Toast>>, review: &mut Review, text: &str) {
    super::publish_error(ui, line, text, "");
    review.status = Some(text.to_owned());
}

/// The stage session's id, which every marker write is addressed to.
fn session_id(review: &Review) -> Option<String> {
    review
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.session_id.clone())
}

/// The marker under a list row: its time and the session it belongs to.
fn marker_at_row(review: &Review, row: i32) -> Option<(i64, String)> {
    let time = review.visible_markers.get(row as usize).copied()?;
    Some((time, session_id(review)?))
}

/// The marker list's writes: rename, comment, delete, add.
fn wire_marker_edits(ctx: HandlerCtx<'_>, controller: &CaptureController) {
    {
        let (controller, line) = (controller.clone(), ctx.status_line.clone());
        review_handler!(ctx, on_marker_renamed, |ui, review, row, label| {
            let Some((time, session_id)) = marker_at_row(&review, row) else {
                return;
            };
            // Mirrors the change locally instead of re-fetching, same as
            // React: a refetch would answer for the recording session.
            match controller.update_marker(&session_id, time, label.to_string(), None) {
                Ok(()) => {
                    if let Some(marker) = review
                        .markers_mut()
                        .iter_mut()
                        .find(|marker| marker.time_100ns == time)
                    {
                        marker.label = label.to_string();
                    }
                    review.status = None;
                }
                Err(_) => {
                    marker_failed(&ui, &line, &mut review, tl::marker_save_error(tr_locale()))
                }
            }
        });
    }

    // t261009-0251: the comment field under a row. Rides the rename's path
    // (`MarkerRenamed` carries both) with the name the marker already has.
    {
        let (controller, line) = (controller.clone(), ctx.status_line.clone());
        review_handler!(ctx, on_marker_commented, |ui, review, row, text| {
            let Some((time, session_id)) = marker_at_row(&review, row) else {
                return;
            };
            let Some((label, old)) = review
                .markers()
                .iter()
                .find(|marker| marker.time_100ns == time)
                .map(|marker| (marker.label.clone(), marker.comment.clone()))
            else {
                return;
            };
            // The field reports on every blur and close; one that changes
            // nothing writes no record.
            let comment = livia::ring_buffer::normalize_comment(&text).unwrap_or_default();
            if comment == old {
                return;
            }
            match controller.update_marker(&session_id, time, label, Some(comment.clone())) {
                Ok(()) => {
                    if let Some(marker) = review
                        .markers_mut()
                        .iter_mut()
                        .find(|marker| marker.time_100ns == time)
                    {
                        marker.comment = comment;
                    }
                    review.status = None;
                }
                Err(_) => marker_failed(
                    &ui,
                    &line,
                    &mut review,
                    tl::marker_comment_save_error(tr_locale()),
                ),
            }
        });
    }

    {
        let (controller, line) = (controller.clone(), ctx.status_line.clone());
        // The leaving marker's own re-render, a timer later: owned handles,
        // since the macro's are out of the body's reach.
        let later = (
            ctx.ui.as_weak(),
            ctx.review.clone(),
            ctx.models.clone(),
            ctx.settings.clone(),
        );
        review_handler!(ctx, on_marker_removed, |ui, review, row| {
            let Some((time, session_id)) = marker_at_row(&review, row) else {
                return;
            };
            match controller.delete_marker(&session_id, time) {
                Ok(()) => {
                    // Drawn as `leaving` for its exit, then dropped. The
                    // timer renders too: a finished session has no drain.
                    if let Some(gone) = review
                        .markers()
                        .iter()
                        .find(|m| m.time_100ns == time)
                        .cloned()
                    {
                        review
                            .markers_mut()
                            .retain(|marker| marker.time_100ns != time);
                        review.leaving_markers_mut().push(gone);
                        let (weak, review_rc, models, settings) = later.clone();
                        slint::Timer::single_shot(MARKER_LEAVE, move || {
                            let Some(ui) = weak.upgrade() else { return };
                            let mut review = review_rc.borrow_mut();
                            review
                                .leaving_markers_mut()
                                .retain(|m| m.time_100ns != time);
                            let current = settings_snapshot(&settings);
                            render_review(&ui, &mut review, &models, &current);
                        });
                    }
                    review.status = None;
                }
                Err(_) => marker_failed(
                    &ui,
                    &line,
                    &mut review,
                    tl::marker_delete_error(tr_locale()),
                ),
            }
        });
    }

    {
        let (controller, line) = (controller.clone(), ctx.status_line.clone());
        review_handler!(ctx, on_add_marker, |ui, review| {
            let Some(session_id) = session_id(&review) else {
                return;
            };
            let time = review.position;
            match controller.add_marker(&session_id, time) {
                Ok(()) => {
                    livia::ring_buffer::insert_marker(review.markers_mut(), time);
                    review.status = None;
                }
                Err(_) => marker_failed(&ui, &line, &mut review, tl::marker_add_error(tr_locale())),
            }
        });
    }
}

/// A volume or mute change the stored settings now hold, handed to playback.
///
/// Touching the volume at all is the user taking the audio over from the
/// start-of-recording mute, and what they set has to survive it -- so the
/// override is dropped without being replayed.
fn apply_volume(review: &mut Review, next: &AppSettings) {
    review.live_mute = None;
    review.send(PlaybackCommand::SetVolume {
        percent: next.volume_percent,
        muted: next.muted,
    });
}

/// The master volume bar and its mute, and the per-track mixer (task1300).
fn wire_mixer(ctx: HandlerCtx<'_>) {
    // ---------- the track mixer (task1300), the 音量 tab's ----------
    // Per-track, and *only* per-track: the master volume above still
    // applies to the mix. Saved per target since t261003-83d3, so the next
    // session of the same target opens with it.
    review_handler!(ctx, on_track_volume_changed, |ui, review, track, ratio| {
        let Ok(track) = usize::try_from(track) else {
            return;
        };
        let percent = (f64::from(ratio) * 100.0).round() as i64;
        // Moving the fader is how a muted track comes back, the same
        // way the master bar below unmutes (t260922).
        set_track_volume(&mut review, track, |slot| {
            slot.0 = percent;
            slot.1 = false;
        });
        // Memory only: this fires on every pointer move of a drag.
        // The save waits for `track-volume-committed` (t261025-ea25).
    });

    {
        let review_rc = ctx.review.clone();
        let settings = ctx.settings.clone();
        ctx.ui
            .global::<ReviewVm>()
            .on_track_volume_committed(move |track, _ratio| {
                let Ok(track) = usize::try_from(track) else {
                    return;
                };
                // Remembered per target (t261003-83d3, decision 11), once per
                // gesture: `track-volume-changed` already holds the level.
                super::review_volume::save_level(&review_rc.borrow(), &settings, track);
            });
    }

    {
        let store = ctx.settings.clone();
        review_handler!(ctx, on_track_mute_toggled, |ui, review, track| {
            let Ok(track) = usize::try_from(track) else {
                return;
            };
            set_track_volume(&mut review, track, |slot| slot.1 = !slot.1);
            super::review_volume::save_level(&review, &store, track);
        });
    }

    {
        let store = ctx.settings.clone();
        review_handler!(ctx, on_volume_changed, |ui, review, ratio| {
            // Memory only: this fires on every pointer move of a drag, and
            // `volume-committed` saves what it leaves here (t261025-ea25).
            let next = {
                let Ok(mut current) = store.lock() else {
                    return;
                };
                current.volume_percent = (f64::from(ratio) * 100.0).round() as i64;
                current.muted = false;
                current.clone()
            };
            apply_volume(&mut review, &next);
        });
    }

    {
        let settings = ctx.settings.clone();
        ctx.ui
            .global::<ReviewVm>()
            .on_volume_committed(move |_ratio| {
                commit_settings(&settings, |_| {});
            });
    }

    {
        let store = ctx.settings.clone();
        review_handler!(ctx, on_mute_toggled, |ui, review| {
            // The button reads muted while the override is up, so the press
            // that takes it down is a request to *hear* -- flipping the
            // stored setting as well would mute what the user just unmuted.
            let armed = review.live_mute.is_some();
            let next = commit_settings(&store, |current| {
                if !armed {
                    current.muted = !current.muted;
                }
            });
            apply_volume(&mut review, &next);
        });
    }
}

/// Pointer work on the track itself: press, drag, release, leave, wheel.
///
/// Scrub: seek on every move, deliberately without React's 150ms throttle --
/// measuring that this holds is task127's main goal. The per-drag counters
/// are logged at release.
fn wire_scrub(ctx: HandlerCtx<'_>, cmd_tx: &Sender<Cmd>) {
    let HandlerCtx {
        ui,
        review,
        models,
        settings,
        ..
    } = ctx;
    review_handler!(ctx, on_track_pressed, |ui, review, ratio, shift| {
        let Some(viewport) = review.viewport() else {
            return;
        };
        let raw = viewport.time_from_ratio(ratio as f64);
        // Shift: the drag sweeps a range (t260928-88a2). With one already
        // there, the edge nearer the press jumps to it and follows the drag;
        // otherwise the press is one end. The playhead scrubs along as without.
        review.sweep_anchor = shift.then(|| tl::sweep_anchor(review.range, raw));
        if let Some(anchor) = review.sweep_anchor {
            let swept = review
                .snapshot
                .as_ref()
                .and_then(|snapshot| tl::sweep_range(snapshot, anchor, raw, tl::min_frame_100ns()));
            if let Some(range) = swept {
                review.range = Some(range);
                review.quick = -1;
            }
        }
        review.pointer_ratio = Some(ratio);
        review.dragging = true;
        review.drag_started = Some(Instant::now());
        review.drag_moves = 0;
        review.drag_seeks = 0;
        review.drag_handler_nanos = 0;
        review.seek_clamped(raw, false);
        review.drag_seeks += 1;
        review.hover = Some(raw);
    });

    // Only while zoomed: unzoomed the track is the whole recording and there
    // is nowhere to slide it to.
    review_handler!(ctx, on_track_pan_pressed, |ui, review, ratio| {
        if review.dragging {
            return;
        }
        review.pan_anchor = review.zoom.map(|zoom| (ratio, zoom));
    });

    // Unrolled rather than `review_handler!`: the stopwatch runs from entry
    // through `render_review`, which a macro body cannot reach (task3400).
    {
        let weak = ui.as_weak();
        let review_rc = review.clone();
        let models = models.clone();
        let settings = settings.clone();
        let cmd_tx = cmd_tx.clone();
        ui.global::<ReviewVm>()
            .on_track_moved(move |ratio, inside| {
                let started = Instant::now();
                let Some(ui) = weak.upgrade() else { return };
                let mut review = review_rc.borrow_mut();
                if !scrub_move(&mut review, ratio, inside, &cmd_tx) {
                    return;
                }
                let current = settings_snapshot(&settings);
                render_review(&ui, &mut review, &models, &current);
                if review.dragging {
                    review.drag_handler_nanos += started.elapsed().as_nanos();
                }
            });
    }

    review_handler!(ctx, on_track_released, |ui, review, ratio| {
        if review.pan_anchor.take().is_some() || !review.dragging {
            return;
        }
        let Some(viewport) = review.viewport() else {
            return;
        };
        // The order is load-bearing since task3650, do not swap it: the release
        // seek is issued while `dragging` is still true, so it is caught by the
        // same gate as the moves before it and stops where the user let go.
        // Clearing the flag first would wrap on release -- which is 案(b), the
        // option the user rejected on 2026-09-08.
        //
        // Playing and released where the last seek went: skipped. The engine
        // has been playing on from that seek for as long as the button was
        // held, and a precise seek to the same spot threw it back by exactly
        // that long -- the visible hitch on every track click. Playing, the
        // coarse seek already walks to the exact frame by dropping late ones,
        // which is why `arm_settle` skips the same confirm.
        if !(review.playing && review.pointer_ratio == Some(ratio)) {
            review.seek_clamped(viewport.time_from_ratio(ratio as f64), true);
        }
        review.dragging = false;
        review.sweep_anchor = None;
        if let Some(started) = review.drag_started.take() {
            let elapsed = started.elapsed().as_secs_f64();
            if review.drag_moves > 0 && elapsed > 0.0 {
                // The numbers AC2 asks for: seeks/s vs React's 150ms
                // throttle ceiling (~6.7/s), and the handler cost itself.
                tracing::info!(
                    target: "task127_scrub",
                    moves = review.drag_moves,
                    seeks = review.drag_seeks,
                    duration_ms = (elapsed * 1000.0) as u64,
                    seeks_per_sec = format!("{:.1}", review.drag_seeks as f64 / elapsed).as_str(),
                    avg_handler_us =
                        review.drag_handler_nanos / u128::from(review.drag_moves) / 1000,
                    "scrub drag finished"
                );
            }
        }
    });

    review_handler!(ctx, on_track_exited, |ui, review| {
        if !review.dragging {
            review.hover = None;
        }
    });

    review_handler!(ctx, on_track_cancelled, |ui, review| {
        review.pan_anchor = None;
        review.dragging = false;
        review.sweep_anchor = None;
        review.hover = None;
    });

    review_handler!(
        ctx,
        on_track_wheel,
        |ui, review, ratio, delta_y, ctrl, shift| {
            if !ctrl && !shift {
                return false;
            }
            let Some(snapshot) = review.snapshot.clone() else {
                return false;
            };
            let current = review.zoom.unwrap_or_else(|| Viewport::full(&snapshot));
            if shift && !ctrl {
                // slint's wheel delta is positive scrolling up -- inverted
                // from the browser's deltaY, so forward pan is negative here.
                let direction = if delta_y < 0.0 { 1 } else { -1 };
                review.zoom = Some(tl::pan(&snapshot, current, direction));
            } else {
                // Wheel up (positive) zooms in, matching ctrl+wheel page zoom.
                review.zoom = tl::zoom_at(&snapshot, current, ratio as f64, delta_y > 0.0);
            }
            true
        }
    );
}

/// One pointer move over the track: the sweep, the scrub seek and the hover
/// preview. `false` when the move does nothing -- no viewport, or a hover
/// outside the track with no drag -- and so costs no render.
fn scrub_move(review: &mut Review, ratio: f32, inside: bool, cmd_tx: &Sender<Cmd>) -> bool {
    // Right-drag pan: the grabbed point stays under the pointer.
    if let Some((pressed, grabbed)) = review.pan_anchor {
        let Some(snapshot) = review.snapshot.as_ref() else {
            return false;
        };
        let delta = ((pressed - ratio) as f64 * grabbed.duration_100ns as f64).round() as i64;
        review.zoom = Some(tl::pan_by(snapshot, grabbed, delta));
        return true;
    }
    let Some(viewport) = review.viewport() else {
        return false;
    };
    if !review.dragging && !inside {
        return false;
    }
    review.pointer_ratio = Some(ratio);
    let raw = viewport.time_from_ratio(ratio as f64);
    // The range first, so the seek below lands on its edge, not
    // outside it (t260928-88a2).
    if let (true, Some(anchor)) = (review.dragging, review.sweep_anchor) {
        let swept = review
            .snapshot
            .as_ref()
            .and_then(|snapshot| tl::sweep_range(snapshot, anchor, raw, tl::min_frame_100ns()));
        if let Some(range) = swept {
            review.range = Some(range);
            review.quick = -1;
        }
    }
    if review.dragging {
        review.seek_clamped(raw, false);
        review.drag_moves += 1;
        review.drag_seeks += 1;
    }
    review.hover = Some(raw);
    // Request the covering segment's preview frame once.
    if let Some((session_id, index)) = review.snapshot.as_ref().and_then(|snapshot| {
        snapshot
            .find_covering_segment(raw)
            .map(|segment| (snapshot.session_id.clone(), segment.index))
    }) {
        if !review.thumbnails.contains_key(&index) && review.thumbnails_requested.insert(index) {
            let _ = cmd_tx.send(Cmd::ReviewThumbnail(session_id, index));
        }
    }
    true
}

/// The transport: jump, play, repeat, rate, the time readout and the live
/// chip, plus the range panel's 「再生位置へ合わせる」.
fn wire_transport(ctx: HandlerCtx<'_>) {
    // The playhead only: `range` is untouched. The panel's 開始 / 終了 values,
    // pressed (t260927-7d08 -- they replaced the transport's two jumps).
    // 開始 / 終了's 「再生位置へ合わせる」 (t260928-88a2): `i` / `o` as buttons.
    review_handler!(ctx, on_range_set_to_playhead, |ui, review, start| {
        let edge = if start {
            tl::RangeEdge::Start
        } else {
            tl::RangeEdge::End
        };
        range_edge_to_playhead(&mut review, edge);
    });

    review_handler!(ctx, on_jump_range, |ui, review, to_start| {
        let Some(snapshot) = review.snapshot.clone() else {
            return;
        };
        let (start, end) = tl::range_jump_targets(&snapshot, review.range);
        review.seek_clamped(if to_start { start } else { end }, true);
    });

    review_handler!(ctx, on_play_toggled, |ui, review| {
        review.toggle_play();
    });

    // The track reports its own width so `tl::gap_mark` can decide, in
    // Rust, whether a seam gets one rule or two (task171).
    review_handler!(ctx, on_track_resized, |ui, review, width| {
        review.track_width_px = width;
    });

    review_handler!(ctx, on_repeat_toggled, |ui, review| {
        review.repeat = !review.repeat;
    });

    review_handler!(ctx, on_time_display_toggled, |ui, review| {
        review.show_remaining = !review.show_remaining;
    });

    review_handler!(ctx, on_rate_selected, |ui, review, index| {
        let index = (index.max(0) as usize).min(tl::PLAYBACK_RATES.len() - 1);
        let rate = tl::PLAYBACK_RATES[index];
        review.rate = rate;
        review.follow = review.follow.apply(pb::FollowEvent::Rate(rate));
        review.send(PlaybackCommand::SetRate(rate));
    });

    // t260926-cc7e: the chip's 「>> 最新へ」 half. The .slint side only
    // offers it while the mode is off; asked again here because a click can
    // cross the recording stopping.
    review_handler!(ctx, on_follow_live_clicked, |ui, review| {
        if review.recording {
            review.follow_live("chip");
        }
    });
}

/// The range panel's 全体 / 15 / 30 / 60 秒 chips.
fn wire_range_presets(ctx: HandlerCtx<'_>) {
    // task3870 (design round19 §2-3), the DS SegmentedControl since
    // t260927-7d08: 15 / 30 / 60 秒, after 全体 (t260929-40a4). The end is where
    // the playhead is standing and the start is N seconds before it, so this
    // is the 「再生位置に合わせる」 family rather than `on_marker_ranged`'s --
    // and like that family it does not seek. A marker's range starts somewhere
    // the user is not, which is why that one moves the playhead; here the
    // playhead is already on the end the chip just named, and seeking would
    // interrupt a playback the user is watching.
    //
    // Index 0 is 全体 (t260929-40a4): the whole range, exactly as `load_review`
    // opens on it -- `quick == 0`, so it grows with a recording again
    // (task390), and no end latch, which the load clears too. The playhead
    // stays where it is; nothing else the load resets belongs to the range.
    //
    // The rest are indices into `RECENT_CHIP_SECONDS` shifted past 全体
    // (`tl::range_preset_at`); anything else is ignored. `clamp_range` is
    // what refuses the range that cannot exist -- the playhead
    // at the very head of the recording, or an end that has been pruned away --
    // and a refusal leaves the selection exactly as it was. Nothing is saved:
    // the chip only decides what the range is.
    review_handler!(ctx, on_range_preset_clicked, |ui, review, index| {
        apply_range_preset(&mut review, index);
    });
}

/// One range chip pressed (see `wire_range_presets`). Leaves the selection as
/// it was when the index names no chip or the range cannot exist.
fn apply_range_preset(review: &mut Review, index: i32) {
    let Some(preset) = tl::range_preset_at(index) else {
        return;
    };
    let Some(snapshot) = review.snapshot.clone() else {
        return;
    };
    match preset {
        tl::RangePreset::Whole => {
            review.range = Some(snapshot.next_range(None, true, tl::min_frame_100ns()));
            review.quick = 0;
            review.hold_at_end = None;
        }
        tl::RangePreset::Recent(seconds) => {
            // Capped at `live_edge - 1` like every other range this file builds
            // (`next_range`'s live range, `quick_range`, `marker_range`'s `high`):
            // `snap_to_recorded_time` tests `time < segment.end`, so the live edge
            // itself is not a recorded time and `clamp_range` would answer `None`.
            // `review.position` is not guaranteed to be under it -- UI seeks go
            // through `classify_seek`, which caps, but the engine's own status is
            // what fills this field while playback runs on -- and the chip pressed
            // while parked at the end of the recording is the most natural press
            // there is. `recent_range` stays unclamped: the recording's ends are
            // the caller's business, which is what makes the pure function's
            // boundary cases statable.
            let end = review.position.min(snapshot.live_edge_100ns - 1);
            let (start, end) = tl::recent_range(end, seconds);
            let Some(range) = snapshot.clamp_range(start, end, tl::min_frame_100ns()) else {
                return;
            };
            review.range = Some(range);
            review.chip = Some((index, range));
            // A hand-picked range stops following the live edge, as every
            // other deliberate range change does.
            review.quick = -1;
            // task4230: the chip's end is the playhead, so keep playing past it.
            review.hold_at_end = review.arms_end_hold().then_some(range);
        }
    }
}

/// The panel's own switches: open/closed, full screen, 起動時に自動録画.
fn wire_panel_switches(ctx: HandlerCtx<'_>) {
    let HandlerCtx { ui, settings, .. } = ctx;
    // The panel's open/closed state is a setting, not a view flag: it
    // survives a restart (round5 §4-D), so it is written where every other
    // remembered preference is.
    {
        let weak = ui.as_weak();
        let settings = settings.clone();
        ui.global::<ReviewVm>().on_panel_toggled(move |open| {
            let Some(ui) = weak.upgrade() else { return };
            ui.global::<ReviewVm>().set_panel_open(open);
            commit_settings(&settings, |current| current.review_panel_open = open);
        });
    }

    {
        let weak = ui.as_weak();
        let settings = settings.clone();
        ui.global::<ReviewVm>().on_fullscreen_toggled(move || {
            let Some(ui) = weak.upgrade() else { return };
            let on = !ui.window().is_fullscreen();
            set_fullscreen(&ui, on, &settings);
        });
    }

    // Its own clone: `review_handler!` keeps the context's settings behind
    // macro hygiene, so the body cannot borrow the one the macro made.
    let settings_for_autorec = settings.clone();
    let settings_for_limit = settings.clone();
    // 書き出しのサイズの上限 (t261222-a321), remembered like the panel's state.
    review_handler!(ctx, on_size_limit_clicked, |ui, review, index| {
        commit_settings(&settings_for_limit, |current| {
            current.export_size_limit_mb = ex::size_limit_at(index);
        });
    });
    // 起動時に自動録画 (round13 §1): the one door into
    // `autoCaptureExecutables`, moved here from the picker tile (task2340).
    // The macro's trailing `render_review` re-derives the switch from the list
    // that was just written, so nothing here sets it.
    review_handler!(ctx, on_autorec_toggled, |ui, review| {
        let Some(executable) = review
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.target_executable.clone())
        else {
            return;
        };
        // Registering resolves path and display name from the running process
        // (task2560); unregistering needs no metadata, so the snapshot walk is
        // skipped for it. An app already gone registers bare -- the settings
        // row then draws the way it always did.
        let entry = if auto_capture::is_registered(
            &settings_snapshot(&settings_for_autorec).auto_capture_executables,
            &executable,
        ) {
            livia::settings::AutoCaptureApp::named(&*executable)
        } else {
            super::app_meta::resolve_entry(&executable)
        };
        let next = commit_settings(&settings_for_autorec, |current| {
            current.auto_capture_executables =
                auto_capture::toggle(&current.auto_capture_executables, entry);
        });
        let registered = auto_capture::is_registered(&next.auto_capture_executables, &executable);
        tracing::info!(
            target: "task1970_auto_capture",
            event = "auto_capture_registration",
            %executable,
            registered,
            "the review panel's toggle changed the auto-capture list"
        );
        // The settings pane is not re-rendered by anything here, so its list is
        // written directly (see `push_auto_capture_list`).
        push_auto_capture_list(&ui, &settings_for_autorec);
    });
}

/// The review screen's keyboard: the shortcuts the stage answers directly.
///
/// Unrolled rather than `review_handler!`: it renders only a key it handled,
/// and the volume keys drop the borrow around the settings write.
fn wire_keys(ctx: HandlerCtx<'_>) {
    let HandlerCtx {
        ui,
        review,
        models,
        settings,
        ..
    } = ctx;
    {
        let weak = ui.as_weak();
        let review_rc = review.clone();
        let models = models.clone();
        let settings = settings.clone();
        ui.global::<ReviewVm>()
            .on_key_pressed_cb(move |text, shift, control, repeat| {
                let Some(ui) = weak.upgrade() else {
                    return false;
                };
                let mut review = review_rc.borrow_mut();
                // task2540: slint's own `repeat` never arrives on the desktop
                // backend (see `Review::key_down`), so the hold is recognised
                // here -- a press of the key that is already down. Booked
                // before every guard below: a press swallowed by a busy export
                // must not leave a stale key on the state.
                let repeat = repeat || review.key_down.as_deref() == Some(text.as_str());
                review.key_down = Some(text.clone());
                if review.snapshot.is_none() {
                    return false;
                }
                // task2130: the block-out covers the pointer, not the
                // keyboard. Space / f / m / arrows would otherwise walk
                // straight under the cover -- and `f` would fold the panel
                // away with the cancel button in it.
                if ex::is_busy(review.export_status.as_ref()) {
                    return false;
                }
                let current = settings_snapshot(&settings);
                let mut hide_mark = false;
                let handled = match text.as_str() {
                    " " | "k" | "K" => {
                        review.toggle_play();
                        true
                    }
                    "m" | "M" => {
                        // Same rule as the mute button: while the
                        // start-of-recording override is up, this key is
                        // the way *out* of silence, not into it.
                        let armed = review.live_mute.is_some();
                        drop(review);
                        let next = commit_settings(&settings, |current| {
                            if !armed {
                                current.muted = !current.muted;
                            }
                        });
                        let mut review = review_rc.borrow_mut();
                        apply_volume(&mut review, &next);
                        render_review(&ui, &mut review, &models, &next);
                        return true;
                    }
                    // Volume is a persisted setting, so this takes the same
                    // drop -> commit -> re-borrow route the mute key does.
                    "\u{F700}" | "\u{F701}" => {
                        let step = if text.as_str() == "\u{F700}" { 5 } else { -5 };
                        drop(review);
                        let next = commit_settings(&settings, |current| {
                            current.volume_percent = (current.volume_percent + step).clamp(0, 100);
                            current.muted = false;
                        });
                        let mut review = review_rc.borrow_mut();
                        apply_volume(&mut review, &next);
                        render_review(&ui, &mut review, &models, &next);
                        return true;
                    }
                    // Ctrl+S, not a bare S: a bare S is one stray key away
                    // from a saved shot, like the bare Enter was (user, 2026-10-25).
                    "s" | "S" if control => {
                        // Through the same callback the overlay button
                        // uses, so both raise the one corner toast
                        // (task1040) instead of two copies of the save.
                        drop(review);
                        ui.global::<ReviewVm>().invoke_screenshot_save();
                        return true;
                    }
                    other => transport_key(
                        &ui,
                        &mut review,
                        &settings,
                        other,
                        shift,
                        repeat,
                        &mut hide_mark,
                    ),
                };
                if handled {
                    render_review(&ui, &mut review, &models, &current);
                }
                drop(review);
                if hide_mark {
                    hide_feedback_after(&ui, &review_rc);
                }
                handled
            });
    }

    // The release side of the transport keys (task2540): the tap and scan
    // seeks above are coarse, and this is where the precise confirm gets
    // booked once the key comes up. Losing a release to a focus change just
    // parks the stage on the coarse frame -- the next press re-arms.
    {
        let review_rc = review.clone();
        ui.global::<ReviewVm>().on_key_released_cb(move |text| {
            let mut review = review_rc.borrow_mut();
            // Unconditional, and not keyed on `text`: shift coming up during a
            // hold turns `L` back into `l`, so a keyed clear would never match
            // and the next tap would read as a scan step.
            review.key_down = None;
            match text.as_str() {
                "\u{F702}" | "\u{F703}" | "j" | "J" | "l" | "L" => {}
                _ => return,
            }
            if review.snapshot.is_none() || ex::is_busy(review.export_status.as_ref()) {
                return;
            }
            review.key_scan_steps = 0;
            review.key_scan_last = None;
            review.arm_settle(&review_rc);
        });
    }
}

/// The range handles and the band's own drag, plus the track's double click.
fn wire_range_handles(ctx: HandlerCtx<'_>) {
    review_handler!(ctx, on_track_double_clicked, |ui, review| {
        review.zoom = None;
    });

    // React's `updateHandle`: replace one endpoint, keep the result only
    // when `clamp_range` accepts it, and drop the quick-range chip echo --
    // a manual drag yields a range no chip owns.
    review_drag_handler!(ctx, on_handle_moved, |ui, review, kind, ratio, shift| {
        let Some(snapshot) = review.snapshot.as_ref() else {
            return;
        };
        let Some(viewport) = review.viewport() else {
            return;
        };
        let Some((start, end)) = review.range else {
            return;
        };
        // Through `move_range_edge` since task3050, so the drag, the panel's
        // buttons and `i`/`o` all clamp by one rule: a handle pushed past its
        // partner stops one frame short of it instead of freezing where it
        // last was legal.
        if let Some(next) = tl::move_range_edge(
            snapshot,
            (start, end),
            range_edge(kind),
            viewport.time_from_ratio(ratio as f64),
            tl::min_frame_100ns(),
        ) {
            // t260928-faac: judged against the edge as it is at this move, so
            // holding still on the edge while segments land stays "on it".
            if matches!(range_edge(kind), tl::RangeEdge::End) {
                let on_live = tl::end_reaches_live(snapshot, next.1, tl::min_frame_100ns());
                review.range_end_on_live = on_live;
            }
            review.range = Some(next);
            // t260928-b301: moving the start keeps a pinned end pinned; the
            // end's own release decides whether it is pinned again.
            if !(review.quick == tl::QUICK_END_PINNED
                && matches!(range_edge(kind), tl::RangeEdge::Start))
            {
                review.quick = -1;
            }
            // task3160: coarse, like every other scrub -- the exact frame is
            // decoded once by the release below. Shift (t260928-88a2): the
            // playhead rides the handle on every move, not only when pushed.
            let edge = range_edge(kind);
            let target = if shift {
                Some(match edge {
                    tl::RangeEdge::Start => next.0,
                    tl::RangeEdge::End => next.1,
                })
            } else {
                tl::range_follow(next, review.position, Some(edge))
            };
            if let Some(target) = target {
                review.seek_clamped(target, false);
                // Counted at the call site, like the scrub's own seeks: it is
                // the seeks-per-move rate that says whether a range drag asks
                // the engine for more than a scrub does (task3400).
                review.drag_seeks += 1;
            }
        }
    });

    // task3160: the band's drag, bracketed. Pressing pauses so the playhead
    // can be scrubbed along with the boundary instead of racing it, and the
    // release pays that pause back -- now (task3390) whenever the follow left
    // the playhead short of the selection's end, whichever of the three
    // gestures did it, rather than only for 開始端 and 移動.
    //
    // The one gesture that still stays stopped is 終了端 dragged past the
    // playhead: the follow parks it *on* the new end, and resuming there would
    // only flicker -- the next drained frame's `range_guard` says `PauseAtEnd`
    // and stops it again. That, not the edge it came from, is what task3160's
    // 「終了位置で止まったまま」 was protecting; an end edit that leaves the
    // playhead inside the selection now keeps playing (user, 2026-09-07).
    review_handler!(ctx, on_range_drag_changed, |ui, review, on, mode| {
        if on {
            press_range_drag(&mut review);
        } else {
            release_range_drag(&mut review, mode);
        }
    });
}

/// The band grabbed (see `on_range_drag_changed`): arm the counters and pause.
fn press_range_drag(review: &mut Review) {
    review.range_dragging = true;
    // task3400: the same four counters the scrub arms in
    // `on_track_pressed`, so the two gestures are read off one ruler.
    review.drag_started = Some(Instant::now());
    review.drag_moves = 0;
    review.drag_seeks = 0;
    review.drag_handler_nanos = 0;
    review.resume_after_range_drag = review.playing;
    // t260928-faac: seeded from the range as pressed, so a grab that
    // never gets a move accepted releases the way it was.
    review.range_end_on_live =
        review
            .range
            .zip(review.snapshot.as_ref())
            .is_some_and(|((_, end), snapshot)| {
                tl::end_reaches_live(snapshot, end, tl::min_frame_100ns())
            });
    if review.playing {
        review.playing = false;
        review.send(PlaybackCommand::Pause {
            reason: "range_drag",
        });
    }
}

/// The band let go (see `on_range_drag_changed`): report, follow, resume.
fn release_range_drag(review: &mut Review, mode: i32) {
    // The flag stays up until after the follow seek below (user, extending
    // task3650's ruling in person on 2026-09-09). It used to be cleared
    // right here, which is the opposite order to `on_track_released` --
    // 3650's own sweep recorded the asymmetry and what it costs: the
    // release's follow seek ran *outside* task3650's gate, so with repeat
    // on a landing past the end wrapped and the playhead jumped to the
    // selection's head. Both gestures now read the same set at the same
    // moment. What the swap does *not* do is change today's observable
    // behaviour: the press above put `playing` at false, and `seek_plan`
    // answers `Go` on `!playing` before it ever looks at the gate, so on
    // this path the gate is defence in depth (3650's sweep item 4 says the
    // same). It bites the day a release seek runs with playback live.
    // task3400: reported before the follow seek below, and on every
    // release path including `-1`, so the line describes the moves the
    // gesture actually made rather than the release's own precise decode.
    // Same fields and same shape as `task127_scrub`, plus `mode`
    // (0=開始端 / 1=終了端 / 2=移動 / -1=動かなかった) because the three
    // gestures do measurably different work per move.
    if let Some(started) = review.drag_started.take() {
        let elapsed = started.elapsed().as_secs_f64();
        if review.drag_moves > 0 && elapsed > 0.0 {
            tracing::info!(
                target: "task3400_range_drag",
                mode = mode,
                moves = review.drag_moves,
                seeks = review.drag_seeks,
                duration_ms = (elapsed * 1000.0) as u64,
                seeks_per_sec = format!("{:.1}", review.drag_seeks as f64 / elapsed).as_str(),
                avg_handler_us = review.drag_handler_nanos / u128::from(review.drag_moves) / 1000,
                "range drag finished"
            );
        }
    }
    // The latch is spent either way, so a 終了端 drag cannot leave one
    // armed for the next gesture to cash in.
    let resume = std::mem::take(&mut review.resume_after_range_drag);
    let Some(follow_edge) = range_drag_follow_edge(mode) else {
        // `-1`: the gesture never moved (a press the band passes through
        // as a plain seek) or the pointer was cancelled. Nothing was
        // edited, so nothing is followed and the transport goes back to
        // exactly what it was. No follow seek runs on this path, so the
        // flag comes down here instead -- and it must, or the render the
        // macro runs after this body would still draw the band as grabbed.
        review.range_dragging = false;
        if resume {
            review.playing = true;
            review.send(PlaybackCommand::Play);
        }
        return;
    };
    // Unconditional, unlike the moves above: `seek_clamped` moved
    // `review.position` to the classified target while the engine only
    // ever landed on a coarse keyframe, so a release that skipped the
    // precise decode would leave the picture behind the clock. The press
    // paused the transport, so this seek cannot throw back a playing
    // engine -- the case `on_track_released` skips its own for.
    // t260928-b301: the end let go on the live edge while recording stays
    // on it (`tl::QUICK_END_PINNED`). Its end is still moving, so the
    // release neither stops there nor drops a follow that was running.
    // t260928-faac: judged at the handle's last move, not here, and the
    // end put back on the edge as it is now -- segments that landed while
    // the handle was held still must not turn it into a fixed end.
    let pinned_range = if mode == 1 && review.recording {
        review
            .range
            .zip(review.snapshot.as_ref())
            .and_then(|(range, snapshot)| {
                tl::release_pinned_range(
                    snapshot,
                    range,
                    review.range_end_on_live,
                    tl::min_frame_100ns(),
                )
            })
    } else {
        None
    };
    let end_pinned = pinned_range.is_some();
    if end_pinned {
        review.range = pinned_range;
        review.quick = tl::QUICK_END_PINNED;
    }
    let landed_short_of_the_end = if let Some(range) = review.range {
        let position = review.position;
        let target = tl::range_follow(range, position, follow_edge).unwrap_or(position);
        let follow = review.follow;
        review.seek_clamped(target, true);
        if end_pinned {
            review.follow = follow;
        }
        // Asked about `review.position` -- where the seek actually landed
        // -- rather than `target`, for the same reason task3380 asks
        // `pb::seek_plan` about its own landing: `classify_seek`
        // clamps and snaps over gaps, so the request and the result are
        // not always the same tick.
        end_pinned || tl::may_resume_after_range_edit(range, review.position)
    } else {
        // Unreachable while `follow_edge` is `Some` (a handle drag needs a
        // range to have moved), and harmless: with no selection there is
        // no guard to stop playback again.
        true
    };
    // After the seek, exactly as `on_track_released` clears `dragging`
    // after its own.
    review.range_dragging = false;
    if resume && landed_short_of_the_end {
        review.playing = true;
        review.send(PlaybackCommand::Play);
    }
}

/// The markers a click on the track lands on: jump to one, or select around it.
fn wire_marker_jumps(ctx: HandlerCtx<'_>) {
    // A click is now only a jump. It used to open a popover on the bar;
    // naming and deleting moved to the right panel's list (round5 §4-B),
    // where there is room for them and where the colours line up.
    review_handler!(ctx, on_marker_clicked, |ui, review, row| {
        let Some(time) = review.visible_markers.get(row as usize).copied() else {
            return;
        };
        // The second release of a double click on the same pin is not a
        // second jump. 500ms is slint's own double-click interval.
        let now = std::time::Instant::now();
        let repeat = review.last_pin_seek.is_some_and(|(at, t)| {
            t == time && now.duration_since(at) < std::time::Duration::from_millis(500)
        });
        review.last_pin_seek = (!repeat).then_some((now, time));
        if !repeat {
            review.seek_clamped(time, true);
        }
    });

    // task3050: a marker is where something happened, so the useful thing to
    // do with one is to select around it. Unlike the boundary buttons this
    // does move the playhead -- the new range starts somewhere the user is
    // not, and the point of picking it is to watch it.
    review_handler!(ctx, on_marker_ranged, |ui, review, row| {
        let Some(time) = review.visible_markers.get(row as usize).copied() else {
            return;
        };
        let Some(snapshot) = review.snapshot.clone() else {
            return;
        };
        if let Some(range) = tl::marker_range(&snapshot, time, tl::min_frame_100ns()) {
            review.range = Some(range);
            review.quick = -1;
            review.seek_clamped(range.0, true);
        }
    });
}

/// The keys that only move the transport: no settings write and no re-borrow
/// of the review state, which is what keeps them out of the handler's own
/// `drop`/re-borrow dance above.
fn transport_key(
    ui: &AppWindow,
    review: &mut Review,
    settings: &Arc<Mutex<AppSettings>>,
    key: &str,
    shift: bool,
    repeat: bool,
    hide_mark: &mut bool,
) -> bool {
    match key {
        "<" | ">" => {
            let step = if key == "<" { -1 } else { 1 };
            review.rate = tl::shift_playback_rate(review.rate, step);
            review.follow = review.follow.apply(pb::FollowEvent::Rate(review.rate));
            review.send(PlaybackCommand::SetRate(review.rate));
            true
        }
        "," | "." => {
            // Frame step by the encoder's nominal quantum;
            // pausing first is what makes the step visible.
            review.playing = false;
            review.send(PlaybackCommand::Pause {
                reason: "frame_step",
            });
            let step =
                tl::HNS_PER_SECOND / i64::from(settings_snapshot(settings).frame_rate.max(1));
            let direction = if key == "," { -1 } else { 1 };
            let target = review.position + direction * step;
            review.seek_clamped(target, true);
            true
        }
        // Home / End: the two ends of the recording.
        "\u{F729}" | "\u{F72B}" => {
            // t260926-cc7e: End while recording is the chip -- follow, from a
            // pause too. Stopped or in history it is still the end.
            if key == "\u{F72B}" && review.recording && review.snapshot.is_some() {
                review.follow_live("end_key");
                return true;
            }
            let Some(snapshot) = review.snapshot.as_ref() else {
                return false;
            };
            // Read the target out first: `seek_clamped` borrows
            // `review` mutably.
            let target = if key == "\u{F729}" {
                snapshot.start_100ns()
            } else {
                snapshot.live_edge_100ns - 1
            };
            review.seek_clamped(target, true);
            true
        }
        "\u{F702}" | "\u{F703}" | "j" | "J" | "l" | "L" => {
            seek_key(ui, review, key, shift, repeat, hide_mark);
            true
        }
        // task3050: the keyboard half of the two playhead buttons. The
        // caller has already turned away a missing snapshot and a running
        // export, so there is no guard of its own to write.
        "i" | "I" => {
            range_edge_to_playhead(review, tl::RangeEdge::Start);
            true
        }
        "o" | "O" => {
            range_edge_to_playhead(review, tl::RangeEdge::End);
            true
        }
        "f" | "F" => {
            let on = !ui.window().is_fullscreen();
            set_fullscreen(ui, on, settings);
            true
        }
        // One Escape does one thing. The rate menu comes before
        // any of these -- the .slint side takes it first, so it
        // never reaches here (task148).
        "\u{001b}" => match tl::escape_action(ui.window().is_fullscreen(), review.zoom.is_some()) {
            tl::EscapeAction::LeaveFullscreen => {
                set_fullscreen(ui, false, settings);
                true
            }
            tl::EscapeAction::ClearZoom => {
                review.zoom = None;
                true
            }
            tl::EscapeAction::Nothing => false,
        },
        // 0-9 jump to that tenth of the recording, like
        // YouTube's digit keys.
        digit if digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit() => {
            let Some(snapshot) = review.snapshot.as_ref() else {
                return false;
            };
            let target = tl::digit_jump_100ns(snapshot, u32::from(digit.as_bytes()[0] - b'0'));
            review.seek_clamped(target, true);
            true
        }
        _ => false,
    }
}

/// The arrows and j / l: a tap seeks, a held key scans (task2540). Always
/// handled, even when a held key's step falls inside the scan cadence.
fn seek_key(
    ui: &AppWindow,
    review: &mut Review,
    key: &str,
    shift: bool,
    repeat: bool,
    hide_mark: &mut bool,
) {
    let direction = match key {
        "\u{F702}" | "j" | "J" => -1,
        _ => 1,
    };
    let delta = if repeat {
        // Held key (task2540): a 5Hz coarse scan with the stage
        // hold's ramp. The OS repeat arrives at ~30Hz; steps inside
        // the cadence are swallowed (handled, no seek). A stray
        // settle from a released sibling key must not fire mid-hold.
        review.key_settle_timer.stop();
        let now = Instant::now();
        let since = review
            .key_scan_last
            .map(|last| now.duration_since(last).as_millis() as u64);
        if !pb::key_scan_due(since) {
            return;
        }
        review.key_scan_steps += 1;
        review.key_scan_last = Some(now);
        // Arrows and j/l walk the same 5s base while scanning, and
        // shift is ignored: the ramp is the accelerator here.
        direction * pb::key_scan_step_seconds(review.key_scan_steps)
    } else {
        // A fresh tap supersedes both the pending settle confirm
        // and whatever scan the previous hold accumulated
        // (task2540); the release re-arms the settle.
        review.key_settle_timer.stop();
        review.key_scan_steps = 0;
        review.key_scan_last = None;
        let seconds = match key {
            // J/L jump as far as a stage side tap (YouTube's
            // ±10s by default), and are not modified by shift
            // the way the arrows are.
            "j" | "J" | "l" | "L" => pb::stage_tap_seconds(),
            _ if shift => 30,
            _ => 5,
        };
        direction * seconds
    };
    let target = review.position + delta * tl::HNS_PER_SECOND;
    // Coarse (task2540): the nearest clean point shows in ~15ms, so
    // every tap of a flurry moves the picture; the exact frame is
    // decoded by the settle once the key is released.
    let outcome = review.seek_clamped(target, false);
    // Same feedback layer as the stage taps: the
    // keyboard must not be the one path that says
    // nothing when a seek ran off an end (round2 §10).
    let previous = review.stage_feedback;
    review.stage_feedback = Some(pb::fold_tap(previous, outcome, delta));
    render_stage_feedback(ui, review);
    // ...and it comes down on the same schedule too
    // (task1020). Without this the keyboard was the
    // one path that raised a mark and left it up until
    // some other gesture happened to replace it.
    *hide_mark = true;
}

/// The live capsule's own stop (task237, task2030 judgement 4/5).
fn wire_capsule_stop(
    ctx: HandlerCtx<'_>,
    cmd_tx: &Sender<Cmd>,
    controller: &CaptureController,
    stop_requests: &super::StopRequests,
) {
    let HandlerCtx { ui, review, .. } = ctx;
    // ---------- the live capsule's stop (task237, task2030 判断4/5) ----------
    // It stops **the session on the stage** and no other: the review screen
    // only ever shows one recording, and stopping everything from here
    // would take down captures the user cannot even see (round9 §1-3). The
    // one "stop everything" door left is the tray.
    //
    // No confirmation any more (判断4): what has already been recorded is
    // kept, so this destroys nothing, and clicking the target's tile again
    // starts a new capture. The stop toast is the feedback.
    {
        let weak = ui.as_weak();
        let review_rc = review.clone();
        let controller = controller.clone();
        let cmd_tx = cmd_tx.clone();
        let stop_requests = stop_requests.clone();
        ui.global::<ReviewVm>().on_stop_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            let session_id = {
                let mut review = review_rc.borrow_mut();
                if review.stopping {
                    return;
                }
                // The stage's own session, not `stop_async`'s "whatever is
                // running": with two captures those are different answers.
                let Some(session_id) = review
                    .snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.session_id.clone())
                else {
                    return;
                };
                // The 1s poll will confirm it; saying so now is what keeps
                // the chip from offering the same stop twice in between.
                review.stopping = true;
                session_id
            };
            ui.global::<ReviewVm>()
                .set_live_chip_text(lifecycle::live_chip_stopping(tr_locale()).into());
            ui.global::<ReviewVm>().set_live_stopping(true);
            // The stage's session is the loaded one: stopping it ends the
            // `active` protection, so the sweep has to be told (task3970).
            super::shell::stop_one(
                &controller,
                &stop_requests,
                super::shell::StopWhich::One {
                    session_id: &session_id,
                    cmd_tx: &cmd_tx,
                    loaded: super::review::loaded_session_id(&review_rc.borrow()),
                },
                "live_capsule",
            );
        });
    }
}
