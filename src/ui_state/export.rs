//! Export/screenshot state for the slint review screen (task129). The pipeline
//! itself (`crate::export`) is untouched: this only folds the `ExportStatus` it
//! publishes into the handful of strings and flags the screen renders, so the
//! five states the React version distinguished (待機 / 実行中 / 完了 / 失敗 /
//! キャンセル) stay testable without running a job.

use std::collections::VecDeque;
use std::path::PathBuf;

use crate::export::{size_limit, ExportProgress, ExportRequest, ExportState, ExportStatus};
use crate::ui_state::export_failure::text;
use crate::ui_state::locale::Locale;
use crate::ui_state::timeline::{marker_clip_comment, MarkerClip};
use crate::ui_state::toast::{keep_the_tail, ToastVariant};

crate::tr! {
    export_running { ja: "書き出し中", en: "Exporting" }
    /// The pipeline sends this as `error` on a cancel, but the UI must not be
    /// left blank if it ever arrives without one.
    /// 「中止」, the word on the button that asked for it (DS ProgressBar,
    /// t260928-bae5 F5).
    export_cancelled { ja: "書き出しを中止しました", en: "Export stopped" }
    /// The 「中止」 itself was refused (t260928-bae5 F5); the reason is the detail.
    export_abort_failed { ja: "中止できませんでした", en: "The export could not be stopped" }

    reveal_error { ja: "フォルダを開けませんでした", en: "The folder could not be opened" }
    screenshot_error {
        ja: "静止画を保存できませんでした",
        en: "The still could not be saved"
    }
    screenshot_saved { ja: "静止画を保存しました", en: "Still saved" }
    notify_completed { ja: "書き出しが完了しました", en: "Export finished" }
    notify_failed { ja: "書き出しに失敗しました", en: "Export failed" }
    notify_failed_body {
        ja: "書き出し中にエラーが発生しました。",
        en: "Something went wrong during the export."
    }
    export_failed_fallback { ja: "書き出しに失敗しました", en: "The export failed" }
    // ---------- the size limit (t261222-a321) ----------
    size_limit_overline { ja: "書き出しのサイズの上限", en: "Export size limit" }
    size_limit_none { ja: "なし", en: "None" }
    // ---------- clips (task2970) ----------
    /// DS 言葉の表 「クリップを保存しました」 (t260928-bae5 F3).
    clip_saved { ja: "クリップを保存しました", en: "Clip saved" }
    /// A clip that could not be started or did not finish (t260928-bae5 F5);
    /// the reason goes in the detail.
    clip_failed { ja: "クリップを保存できませんでした", en: "The clip could not be saved" }
    /// The video is already on disk when this fires, so it is a warning rather
    /// than a failure: only the comment was lost.
    clip_comment_failed {
        ja: "クリップは保存しましたが、コメントを書けませんでした",
        en: "The clip was saved, but its comment could not be written"
    }
    /// t261222-94d5: the detail under the batch's own count.
    clips_comment_failed {
        ja: "一部のコメントを書けませんでした。",
        en: "Some comments could not be written."
    }
}

/// The size limit row as drawn: なし, then `size_limit::LIMITS_MB`. Index for
/// index what [`size_limit_at`] reads (t261222-a321).
pub fn size_limit_labels(locale: Locale) -> Vec<String> {
    std::iter::once(size_limit_none(locale).to_owned())
        .chain(size_limit::LIMITS_MB.iter().map(|mb| format!("{mb} MB")))
        .collect()
}

/// The limit a press on that row chooses, in MB.
pub fn size_limit_at(index: i32) -> Option<u32> {
    let index = usize::try_from(index).ok()?.checked_sub(1)?;
    size_limit::LIMITS_MB.get(index).copied()
}

/// The row's lit segment.
pub fn size_limit_index(limit_mb: Option<u32>) -> i32 {
    size_limit::LIMITS_MB
        .iter()
        .position(|mb| Some(*mb) == limit_mb)
        .map_or(0, |index| index as i32 + 1)
}

/// Why `range` cannot be exported under the chosen limit, or `None` when it
/// can: said beside the choice, and what refuses the export.
pub fn size_limit_refusal(
    locale: Locale,
    limit_mb: Option<u32>,
    range: Option<(i64, i64)>,
) -> Option<String> {
    let (limit_mb, (start, end)) = limit_mb.zip(range)?;
    let limit = size_limit::limit_bytes(limit_mb);
    if size_limit::fits(limit, end - start) {
        return None;
    }
    let longest = size_limit::longest_seconds(limit);
    let (minutes, seconds) = (longest / 60, longest % 60);
    Some(match locale {
        Locale::Ja => format!(
            "{limit_mb} MB で書き出せるのは {minutes} 分 {seconds} 秒までです。範囲を短くするか上限を変えてください。"
        ),
        Locale::En => format!(
            "{limit_mb} MB holds up to {minutes} min {seconds} s. Shorten the range or change the limit."
        ),
    })
}

/// Whether the comment typed into the clip field may be turned into a job
/// (task2970).
///
/// `editing` is the load-bearing half. Task3430 made the blur a cancel rather
/// than a commit, which removes the loudest way a stale commit used to arrive
/// -- but not the guard's job: the moment an export starts (the whole slot
/// goes behind the block-out) or the session is unloaded, whatever commit is
/// already in flight must not start a second job, or a job against a session
/// that is no longer on screen.
pub fn clip_commit_accepted(editing: bool, has_range: bool, status: Option<&ExportStatus>) -> bool {
    editing && has_range && !is_busy(status)
}

/// What a finished job owes the clip that started it (task2970).
pub struct ClipFinish<'a> {
    /// Every file the job wrote. A selection spanning a gap comes out as
    /// several, and they all get the same comment -- they are one clip.
    pub paths: &'a [std::path::PathBuf],
    /// `None` when the user pressed Enter on an empty field, which is a
    /// deliberate "save it, no comment".
    pub comment: Option<&'a str>,
}

/// `Some` only when `status` is *the* clip job's completion. Matching on the
/// job id rather than on "a clip was asked for recently" is what stops a
/// cancelled draft from being written into the next 指定フォルダに書き出し.
///
/// The caller still clears `pending` on every terminal state; this only decides
/// what to write.
pub fn clip_finish<'a>(
    pending: Option<&'a (String, String)>,
    status: &'a ExportStatus,
) -> Option<ClipFinish<'a>> {
    let comment = pending_for(pending, status)?;
    if status.state != ExportState::Completed {
        return None;
    }
    Some(ClipFinish {
        paths: &status.paths,
        comment: Some(comment).filter(|comment| !comment.is_empty()),
    })
}

/// The pending clip's comment, when `status` is that clip's job.
fn pending_for<'a>(
    pending: Option<&'a (String, String)>,
    status: &ExportStatus,
) -> Option<&'a str> {
    pending
        .filter(|(job_id, _)| job_id == &status.job_id)
        .map(|(_, comment)| comment.as_str())
}

/// What the end of the clip job does to the comment field (t260928-bae5 F18):
/// `Some("")` once it completed -- the comment went into the file -- and the
/// comment itself back after a failure or a cancel, so nothing typed is lost.
/// `None` while it runs, and for any job that is not the clip's.
pub fn clip_comment_after<'a>(
    pending: Option<&'a (String, String)>,
    status: &ExportStatus,
) -> Option<&'a str> {
    let comment = pending_for(pending, status)?;
    match status.state {
        ExportState::Completed => Some(""),
        ExportState::Failed | ExportState::Cancelled => Some(comment),
        ExportState::Running | ExportState::Cancelling => None,
    }
}

/// Whether `status` is the clip job failing, which the corner titles
/// 「クリップを保存できませんでした」 rather than the export's words
/// (t260928-bae5 F5).
pub fn is_clip_failure(pending: Option<&(String, String)>, status: &ExportStatus) -> bool {
    status.state == ExportState::Failed && pending_for(pending, status).is_some()
}

/// 「全マーカーをクリップに保存」 under way (t261222-94d5): the clips still to
/// start, one export job at a time. Everything a clip needs is fixed at the
/// press, so the review screen may move on underneath.
pub struct ClipBatch {
    /// Every clip's request but for its range and its file.
    request: ExportRequest,
    pub app_path: Option<String>,
    left: VecDeque<MarkerClip>,
    total: usize,
    saved: usize,
    stopping: bool,
    comment_failed: bool,
    first_path: Option<PathBuf>,
}

/// What the batch does about a status.
#[derive(Debug, PartialEq, Eq)]
pub enum BatchStep {
    Wait,
    Next,
    End(BatchEnd),
}

#[derive(Debug, PartialEq, Eq)]
pub enum BatchEnd {
    Completed,
    Stopped,
    Failed(String),
}

impl ClipBatch {
    pub fn new(request: ExportRequest, app_path: Option<String>, clips: Vec<MarkerClip>) -> Self {
        Self {
            request,
            app_path,
            total: clips.len(),
            left: clips.into(),
            saved: 0,
            stopping: false,
            comment_failed: false,
            first_path: None,
        }
    }

    /// The next clip's request and comment.
    pub fn next_clip(&mut self) -> Option<(ExportRequest, String)> {
        let clip = self.left.pop_front()?;
        let request = ExportRequest {
            start_100ns: clip.start_100ns,
            end_100ns: clip.end_100ns,
            ..self.request.clone()
        };
        Some((request, marker_clip_comment(&clip.markers)))
    }

    /// 「中止」 is for the whole batch: a job that finishes anyway starts no other.
    pub fn stop(&mut self) {
        self.stopping = true;
    }

    /// `pending` is the clip job in flight, `comment_failed` whether writing
    /// this status's comment failed.
    pub fn on_status(
        &mut self,
        locale: Locale,
        pending: Option<&(String, String)>,
        status: &ExportStatus,
        comment_failed: bool,
    ) -> BatchStep {
        if pending_for(pending, status).is_none() {
            // The pipeline runs one job, so another one's status means ours
            // ended and its outcome was overwritten before it was read (the
            // MCP server started a job in between). Nothing more would come.
            return BatchStep::End(BatchEnd::Failed(text(
                &crate::export::failure::Failure::AlreadyRunning,
                locale,
            )));
        }
        match status.state {
            ExportState::Running | ExportState::Cancelling => BatchStep::Wait,
            ExportState::Completed => {
                self.saved += 1;
                self.comment_failed |= comment_failed;
                if self.first_path.is_none() {
                    self.first_path = status.paths.first().cloned();
                }
                if self.left.is_empty() {
                    BatchStep::End(BatchEnd::Completed)
                } else if self.stopping {
                    BatchStep::End(BatchEnd::Stopped)
                } else {
                    BatchStep::Next
                }
            }
            ExportState::Cancelled => BatchStep::End(BatchEnd::Stopped),
            ExportState::Failed => BatchStep::End(BatchEnd::Failed(match status.error {
                Some(failure) => text(&failure, locale),
                None => export_failed_fallback(locale).to_owned(),
            })),
        }
    }

    /// The first file written, for the toast's フォルダで表示.
    pub fn first_path(&self) -> Option<&std::path::Path> {
        self.first_path.as_deref()
    }
}

/// The progress bar's words: 「書き出し中」, and which clip of how many while a
/// batch runs.
pub fn running_text(locale: Locale, batch: Option<&ClipBatch>) -> String {
    let running = export_running(locale);
    batch.map_or_else(
        || running.to_owned(),
        |batch| {
            format!(
                "{running} {} / {}",
                batch.total - batch.left.len(),
                batch.total
            )
        },
    )
}

/// The one toast a batch ends with.
pub fn batch_toast(locale: Locale, batch: &ClipBatch, end: &BatchEnd) -> CornerToast {
    let (saved, total) = (batch.saved, batch.total);
    let kept = match (saved, locale) {
        (0, _) => String::new(),
        (_, Locale::Ja) => format!("{total} 本のうち {saved} 本は保存しました。"),
        (_, Locale::En) => format!("{saved} of {total} clips were saved."),
    };
    let join = |parts: [&str; 3]| {
        parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(if locale == Locale::Ja { "" } else { " " })
    };
    let comments = if batch.comment_failed {
        clips_comment_failed(locale)
    } else {
        ""
    };
    let (title, detail, variant) = match end {
        BatchEnd::Completed => (
            match (saved, locale) {
                (_, Locale::Ja) => format!("{saved} 本のクリップを保存しました"),
                (1, Locale::En) => "1 clip saved".to_owned(),
                (_, Locale::En) => format!("{saved} clips saved"),
            },
            comments.to_owned(),
            if batch.comment_failed {
                ToastVariant::Warning
            } else {
                ToastVariant::Success
            },
        ),
        BatchEnd::Stopped => (
            export_cancelled(locale).to_owned(),
            join([&kept, comments, ""]),
            ToastVariant::Info,
        ),
        BatchEnd::Failed(reason) => (
            clip_failed(locale).to_owned(),
            join([&kept, comments, reason]),
            ToastVariant::Error,
        ),
    };
    CornerToast {
        title,
        detail,
        variant,
        action: if batch.first_path.is_some() {
            crate::ui_state::shell::control_reveal(locale)
        } else {
            ""
        },
    }
}

/// `running` and `cancelling` both mean "a job owns the pipeline": the button
/// stays a cancel button and a second start must not be offered (the controller
/// would reject it anyway).
///
/// Task2130 made this the whole condition for the block-out cover as well, so
/// the three terminal states below are the only thing that lifts it. Anything
/// that can end a job without landing in one of them leaves the screen dead
/// with the cancel button under a scrim -- which is why the test asserts all
/// five states rather than just the two that answer `true`.
pub fn is_busy(status: Option<&ExportStatus>) -> bool {
    matches!(
        status.map(|status| status.state),
        Some(ExportState::Running) | Some(ExportState::Cancelling)
    )
}

/// Millionths -> whole percent, matching React's
/// `Math.round(ratioMillionths / 10_000)`.
pub fn percent(progress: &ExportProgress) -> u32 {
    ((f64::from(progress.ratio_millionths) / 10_000.0).round() as i64).clamp(0, 100) as u32
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Finished; every written file, so each can get its own reveal button.
    Completed(Vec<String>),
    Failed(String),
    Cancelled(String),
}

/// What to show once the job is no longer running. `None` while it still is,
/// or before anything has been started.
pub fn outcome(locale: Locale, status: Option<&ExportStatus>) -> Option<Outcome> {
    let status = status?;
    match status.state {
        ExportState::Running | ExportState::Cancelling => None,
        ExportState::Completed => Some(Outcome::Completed(
            status
                .paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        )),
        ExportState::Failed => Some(Outcome::Failed(
            status
                .error
                .map(|failure| text(&failure, locale))
                .unwrap_or_else(|| export_failed_fallback(locale).to_owned()),
        )),
        ExportState::Cancelled => Some(Outcome::Cancelled(
            status
                .error
                .map(|failure| text(&failure, locale))
                .unwrap_or_else(|| export_cancelled(locale).to_owned()),
        )),
    }
}

/// What the corner says about a screenshot (task1040) or a clip batch.
pub struct CornerToast {
    pub title: String,
    pub detail: String,
    pub variant: ToastVariant,
    pub action: &'static str,
}

/// A screenshot's outcome as a corner toast. It used to be written to the
/// notice card over the video, which has no expiry at all -- every shot left a
/// line there until the session was reloaded.
///
/// Only the file name goes in the detail: the folder is the same one every
/// time, and フォルダで表示 is what the path is actually for.
pub fn screenshot_toast(locale: Locale, saved: &Result<std::path::PathBuf, String>) -> CornerToast {
    match saved {
        Ok(path) => CornerToast {
            title: screenshot_saved(locale).to_owned(),
            detail: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            variant: ToastVariant::Success,
            action: crate::ui_state::shell::control_reveal(locale),
        },
        // No フォルダで表示: there is nothing at the other end of it. An error
        // also stays up until something replaces it, which is what a failed
        // save deserves over a six-second fade.
        Err(error) => CornerToast {
            title: error.clone(),
            detail: String::new(),
            variant: ToastVariant::Error,
            action: "",
        },
    }
}

/// The OS toast a finished job earns, or `None` for no toast (task130). Ported
/// from the `notifyIfHidden` call in `useExportStatus.ts`, including its
/// suppression of a status that did not change state. The clip-job suppression
/// went with clip saving (task1090).
///
/// Whether the window is focused is the caller's business, as it was React's.
pub fn completion_toast(
    locale: Locale,
    previous: Option<&ExportStatus>,
    next: &ExportStatus,
) -> Option<(&'static str, String)> {
    // The same job polled again is not news; a *second* job that ends the same
    // way is. Comparing the state alone made every export after the first one
    // silent, because the UI can coalesce the running state away and see
    // Completed follow Completed (task169, found while verifying the corner
    // toast).
    if same_job(previous, next) {
        return None;
    }
    match next.state {
        ExportState::Completed => Some((
            notify_completed(locale),
            next.paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(", "),
        )),
        // A body that only repeats the title (`Kind::Failed` is the same
        // sentence in Japanese) says nothing; the generic body says more.
        ExportState::Failed => Some((
            notify_failed(locale),
            next.error
                .map(|failure| text(&failure, locale))
                .filter(|error| error != notify_failed(locale))
                .unwrap_or_else(|| notify_failed_body(locale).to_owned()),
        )),
        _ => None,
    }
}

/// The same job polled again in the same state: not news.
fn same_job(previous: Option<&ExportStatus>, next: &ExportStatus) -> bool {
    previous.is_some_and(|previous| previous.state == next.state && previous.job_id == next.job_id)
}

/// What the corner toast says about a finished job (task169). The screen used
/// to keep a card up for this, with no expiry; the toast is now the only place
/// the outcome is reported, so it has to carry the reveal button too.
#[derive(Debug, PartialEq, Eq)]
pub struct OutcomeToast {
    pub title: &'static str,
    pub detail: String,
    pub variant: ToastVariant,
    /// Empty when there is no written file to open.
    pub action: &'static str,
}

/// The toast elides its detail from the right, which is the end of a path --
/// the half that names the file. Anything longer than this keeps its tail.
/// The detail is one mono line (t260928-5f3b): IBM Plex Mono advances 0.6em,
/// so 11.5px is 6.9px a character and the Toast's 286px text column holds
/// 41. The kept tail and its "…" stay under that; 44 had the tail cut.
const DETAIL_CHARS: usize = 39;

/// [`completion_toast`] widened for the in-app corner (task169): same two
/// suppressions, plus the cancel the OS notification deliberately stays quiet
/// about. A cancel is still worth a line on screen -- the user asked for it,
/// but nothing was written, and the export panel no longer says so.
pub fn outcome_toast(
    locale: Locale,
    previous: Option<&ExportStatus>,
    next: &ExportStatus,
) -> Option<OutcomeToast> {
    if next.state == ExportState::Cancelled {
        if same_job(previous, next) {
            return None;
        }
        return Some(OutcomeToast {
            title: export_cancelled(locale),
            detail: String::new(),
            variant: ToastVariant::Info,
            action: "",
        });
    }
    let (title, detail) = completion_toast(locale, previous, next)?;
    let completed = next.state == ExportState::Completed;
    Some(OutcomeToast {
        title,
        detail: if completed {
            keep_the_tail(&detail, DETAIL_CHARS)
        } else {
            detail
        },
        variant: if completed {
            ToastVariant::Success
        } else {
            ToastVariant::Error
        },
        action: if completed {
            crate::ui_state::shell::control_reveal(locale)
        } else {
            ""
        },
    })
}

#[cfg(test)]
mod tests;
