//! Hover previews for the clip tiles.

use super::{clip_duration, image_from_rgba, AppWindow, ClipVm, Clips};
use livia::ui_state::clip_player;
use slint::{ComponentHandle, Image};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

#[derive(Default)]
pub(super) struct Storyboard {
    /// The tile under the pointer for the hover storyboard (task3540).
    scrub: Option<Scrub>,
    /// Frames the storyboard thread has decoded and the UI has not filed yet.
    inbox: Arc<Mutex<Vec<StoryboardFrame>>>,
}

pub(super) fn stop_for_open(ui: &AppWindow, clips: &mut Clips, path: &Path) -> i64 {
    let start = clips
        .storyboard
        .scrub
        .as_ref()
        .filter(|scrub| scrub.started && scrub.path == path)
        .and_then(|scrub| {
            let entry = clips.entries.iter().find(|entry| entry.path == path)?;
            let duration = clip_duration(clips, entry)?;
            // Never exactly the end: a seek onto the track's duration is
            // refused (t260913-b4a6).
            Some(((f64::from(scrub.ratio) * duration as f64) as i64).min(duration - 1))
        })
        .unwrap_or(0);
    stop_scrub(ui, clips);
    start
}

/// The hover storyboard's state for the one tile under the pointer (task3540).
struct Scrub {
    tile: i32,
    path: PathBuf,
    modified: SystemTime,
    since: Instant,
    /// `mouse-x / width`, the latest one.
    ratio: f32,
    count: usize,
    /// The tile's physical size, what the frames are shrunk to.
    target: (u32, u32),
    /// Past the dwell: frames are being made and shown.
    started: bool,
    /// Set when the pointer leaves; the thread stops at the next frame.
    cancel: Arc<AtomicBool>,
}

/// One decoded storyboard frame on its way to the UI thread.
struct StoryboardFrame {
    path: PathBuf,
    modified: SystemTime,
    count: usize,
    index: usize,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

fn stop_scrub(ui: &AppWindow, clips: &mut Clips) {
    if let Some(scrub) = clips.storyboard.scrub.take() {
        scrub.cancel.store(true, Ordering::Release);
    }
    let vm = ui.global::<ClipVm>();
    vm.set_scrub_row(-1);
    vm.set_scrub_has_frame(false);
    vm.set_scrub_frame(Image::default());
}

/// The pointer moved over `tile`: start the dwell, or move the scrub. `true`
/// when a new dwell began, which the caller arms a timer for -- a pointer that
/// rests sends no further move.
fn scrub_moved(ui: &AppWindow, clips: &mut Clips, tile: i32, x: f32, width: f32) -> bool {
    if clips.expanded.is_some() || width <= 0.0 {
        return false;
    }
    let Some(entry) = usize::try_from(tile)
        .ok()
        .and_then(|tile| clips.visible().get(tile).copied())
        .and_then(|index| clips.entries.get(index))
        .cloned()
    else {
        return false;
    };
    let ratio = (x / width).clamp(0.0, 1.0);
    let same = clips
        .storyboard
        .scrub
        .as_ref()
        .is_some_and(|scrub| scrub.tile == tile && scrub.path == entry.path);
    if same {
        if let Some(scrub) = clips.storyboard.scrub.as_mut() {
            scrub.ratio = ratio;
        }
    } else {
        // One tile at a time: the old one stops before the new one starts.
        stop_scrub(ui, clips);
        let scale = ui.window().scale_factor();
        clips.storyboard.scrub = Some(Scrub {
            tile,
            path: entry.path.clone(),
            modified: entry.modified,
            since: Instant::now(),
            ratio,
            count: clip_player::storyboard_count(width),
            target: (
                (width * scale).round() as u32,
                (width * 9.0 / 16.0 * scale).round() as u32,
            ),
            started: false,
            cancel: Arc::new(AtomicBool::new(false)),
        });
    }
    advance_scrub(ui, clips);
    !same
}

/// The dwell's timer for the hover that began at `since`. A pointer at rest
/// sends no move, so a start `advance_scrub` declined (the row's `Detail` not
/// in yet, most likely) is asked again every `STORYBOARD_RETRY` while that
/// same hover waits (t260925-2509). It stops when the hover ends or another
/// tile takes over (`stop_scrub` drops it, and a new hover has a new `since`),
/// when it starts, when a tile is expanded, or after `tries_left` asks.
fn arm_scrub_timer(
    weak: slint::Weak<AppWindow>,
    clips_rc: std::rc::Weak<std::cell::RefCell<Clips>>,
    since: Instant,
    delay: Duration,
    tries_left: u32,
) {
    slint::Timer::single_shot(delay, move || {
        let (Some(ui), Some(clips_strong)) = (weak.upgrade(), clips_rc.upgrade()) else {
            return;
        };
        let mut clips = clips_strong.borrow_mut();
        let this = |clips: &Clips| {
            clips
                .storyboard
                .scrub
                .as_ref()
                .filter(|scrub| scrub.since == since)
                .map(|scrub| scrub.started)
        };
        if this(&clips).is_none() {
            return;
        }
        advance_scrub(&ui, &mut clips);
        if clip_player::hover_preview_should_retry(
            this(&clips),
            clips.expanded.is_some(),
            tries_left,
        ) {
            arm_scrub_timer(
                weak,
                clips_rc,
                since,
                clip_player::STORYBOARD_RETRY,
                tries_left - 1,
            );
        }
    });
}

/// Past the dwell: start the frames if they are not running, and show the
/// one under the pointer (or its nearest generated neighbour).
fn advance_scrub(ui: &AppWindow, clips: &mut Clips) {
    let Some(scrub) = clips.storyboard.scrub.as_ref() else {
        return;
    };
    if !scrub.started {
        if clips.expanded.is_some()
            || !clip_player::hover_preview_should_start(
                Some(scrub.since),
                Instant::now(),
                clip_player::STORYBOARD_DWELL,
            )
        {
            return;
        }
        let Some(entry) = clips.entries.iter().find(|e| e.path == scrub.path) else {
            return;
        };
        // Frames are filed on the row's `Detail`; until the worker's answer
        // has made one there is nowhere to put them, so wait for it (the next
        // move, or the dwell timer's retry, re-asks).
        if !clips
            .details
            .get(&scrub.path)
            .is_some_and(|(modified, _)| *modified == scrub.modified)
        {
            return;
        }
        let Some(duration_100ns) = clip_duration(clips, entry) else {
            return;
        };
        let (path, modified, count) = (scrub.path.clone(), scrub.modified, scrub.count);
        let start = clip_player::storyboard_index(scrub.ratio, count);
        // Carry on from an earlier hover: only the holes are asked for.
        let have: Vec<bool> = match clips.details.get(&path) {
            Some((m, detail)) if *m == modified => detail
                .storyboard
                .as_ref()
                .filter(|frames| frames.len() == count)
                .map(|frames| frames.iter().map(Option::is_some).collect())
                .unwrap_or_else(|| vec![false; count]),
            _ => vec![false; count],
        };
        let order: Vec<usize> = clip_player::storyboard_order(start, count)
            .into_iter()
            .filter(|index| !have[*index])
            .collect();
        let target = scrub.target;
        let cancel = scrub.cancel.clone();
        let inbox = clips.storyboard.inbox.clone();
        let weak = ui.as_weak();
        let tile = scrub.tile;
        if let Some(scrub) = clips.storyboard.scrub.as_mut() {
            scrub.started = true;
        }
        ui.global::<ClipVm>().set_scrub_row(tile);
        if !order.is_empty() {
            std::thread::spawn(move || {
                storyboard_thread(StoryboardJob {
                    path,
                    modified,
                    count,
                    order,
                    duration_100ns,
                    target,
                    cancel,
                    inbox,
                    weak,
                })
            });
        }
    }
    show_scrub_frame(ui, clips);
}

fn show_scrub_frame(ui: &AppWindow, clips: &Clips) {
    let Some(scrub) = clips
        .storyboard
        .scrub
        .as_ref()
        .filter(|scrub| scrub.started)
    else {
        return;
    };
    let frame = clips
        .details
        .get(&scrub.path)
        .filter(|(m, _)| *m == scrub.modified)
        .and_then(|(_, detail)| detail.storyboard.as_ref())
        .and_then(|frames| {
            let index = clip_player::storyboard_index(scrub.ratio, frames.len());
            frames[clip_player::storyboard_nearest(frames, index)?].clone()
        });
    let vm = ui.global::<ClipVm>();
    vm.set_scrub_has_frame(frame.is_some());
    vm.set_scrub_frame(frame.unwrap_or_default());
}

/// Files what the storyboard thread has decoded so far.
fn storyboard_ready(ui: &AppWindow, clips: &mut Clips) {
    let frames = std::mem::take(&mut *clips.storyboard.inbox.lock().unwrap());
    for frame in frames {
        let Some((modified, detail)) = clips.details.get_mut(&frame.path) else {
            continue;
        };
        if *modified != frame.modified {
            continue;
        }
        let board = detail
            .storyboard
            .get_or_insert_with(|| vec![None; frame.count]);
        if board.len() != frame.count {
            *board = vec![None; frame.count];
        }
        board[frame.index] = image_from_rgba(frame.width, frame.height, &frame.rgba);
    }
    show_scrub_frame(ui, clips);
}

/// Off the event loop, one per hover: the frames in `order`, each rung to the
/// UI as it lands, stopping as soon as `cancel` is set.
/// One storyboard read, handed to its thread whole: the clip, the frames still
/// missing in the order to read them, and where they go.
struct StoryboardJob {
    path: PathBuf,
    modified: SystemTime,
    count: usize,
    order: Vec<usize>,
    duration_100ns: i64,
    target: (u32, u32),
    cancel: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<StoryboardFrame>>>,
    weak: slint::Weak<AppWindow>,
}

fn storyboard_thread(job: StoryboardJob) {
    let StoryboardJob {
        path,
        modified,
        count,
        order,
        duration_100ns,
        target,
        cancel,
        inbox,
        weak,
    } = job;
    livia::com::init_mta();
    let Ok(_runtime) = livia::encoder::MfRuntime::start() else {
        return;
    };
    let mut reader = match livia::clips::FrameReader::open(&path) {
        Ok(reader) => reader,
        Err(error) => {
            tracing::debug!(%error, "storyboard: clip would not open");
            return;
        }
    };
    for index in order {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let at = clip_player::storyboard_time_at(duration_100ns, index, count);
        let Some((width, height, rgba)) = reader.frame_at(at, target) else {
            continue;
        };
        inbox.lock().unwrap().push(StoryboardFrame {
            path: path.clone(),
            modified,
            count,
            index,
            width,
            height,
            rgba,
        });
        let weak = weak.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.global::<ClipVm>().invoke_storyboard_ready();
        });
    }
}

/// The hover storyboard (task3540). Split out of `wire_player` (t261025-0e3d).
pub(super) fn wire(ui: &AppWindow, clips: &Rc<std::cell::RefCell<Clips>>) {
    // The hover storyboard (task3540).
    {
        let weak = ui.as_weak();
        let clips_rc = clips.clone();
        ui.global::<ClipVm>().on_scrub_moved(move |tile, x, width| {
            let Some(ui) = weak.upgrade() else { return };
            if !scrub_moved(&ui, &mut clips_rc.borrow_mut(), tile, x, width) {
                return;
            }
            let Some(since) = clips_rc
                .borrow()
                .storyboard
                .scrub
                .as_ref()
                .map(|scrub| scrub.since)
            else {
                return;
            };
            arm_scrub_timer(
                weak.clone(),
                Rc::downgrade(&clips_rc),
                since,
                clip_player::STORYBOARD_DWELL,
                clip_player::STORYBOARD_RETRIES,
            );
        });
    }
    {
        let weak = ui.as_weak();
        let clips_rc = clips.clone();
        ui.global::<ClipVm>().on_scrub_left(move |tile| {
            let Some(ui) = weak.upgrade() else { return };
            let mut clips = clips_rc.borrow_mut();
            if clips
                .storyboard
                .scrub
                .as_ref()
                .is_some_and(|scrub| scrub.tile == tile)
            {
                stop_scrub(&ui, &mut clips);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let clips_rc = clips.clone();
        ui.global::<ClipVm>().on_storyboard_ready(move || {
            let Some(ui) = weak.upgrade() else { return };
            storyboard_ready(&ui, &mut clips_rc.borrow_mut());
        });
    }
}
