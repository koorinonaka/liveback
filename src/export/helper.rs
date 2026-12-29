use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use super::failure::{self, Failure};
use serde::{Deserialize, Serialize};

use super::part_writer::export_part_reporting;
use super::{AudioMix, ExportDiagnostics, ExportFailure, ExportPart};
use crate::capture;

// Export helper子プロセス契約:
// - 起動: 自分自身を `--livia-export-helper` 引数付きで再起動する(`run_helper_if_requested`)。
// - stdin: `ExportHelperRequest` を JSON 1 個 + 改行で 1 回だけ渡す。最初の part の子は
//   セグメントの読み出し前に起動する。渡さずに stdin を閉じると、子は自分で終わる。
// - stdout: NDJSON で `ExportHelperMessage` を流す。順序は
//   `Heartbeat`(`HELPER_HEARTBEAT`=250ms間隔で任意回数) → `Phase`(任意) → `Result`(必ず最後に1回)。
// - 親側タイムアウト: feed中は `HELPER_FEED_TIMEOUT`=15s、finalize中は `HELPER_FINALIZE_TIMEOUT`=60s、
//   いずれもハートビートが途切れたら親が異常終了とみなす。
// - 終了コード: `Result{ok:true}` → 0、それ以外(`Result{ok:false}` や `Phase` で終わる異常系) → 1。
// - 失敗時のクリーンアップ責任は `PublishGuard`(`committed` が立たない限り Drop で partial/final を削除)。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportHelperRequest {
    part: ExportPart,
    partial: PathBuf,
    /// The track levels and the clip flag (t261003-b713). The child reads no
    /// settings, so the parent sends what the mixdown needs.
    #[serde(default)]
    audio_mix: AudioMix,
    /// See [`super::ExportRequest::size_limit_bytes`].
    #[serde(default)]
    size_limit_bytes: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
enum ExportHelperMessage {
    Heartbeat,
    Phase {
        finalize: bool,
    },
    /// How far into this part the writer has got, in 100ns from the part's
    /// start (task1350). Throttled by the helper -- see `HELPER_PROGRESS`.
    Progress {
        into_part_100ns: i64,
    },
    Result {
        ok: bool,
        diagnostics: Option<ExportDiagnostics>,
        /// A kind, not a sentence (t261101-5ff3): the parent words it in its
        /// own locale, so the child needs none.
        error: Option<Failure>,
    },
}

const HELPER_HEARTBEAT: Duration = Duration::from_millis(250);
/// How often the helper is allowed to report progress inside a part. A sample
/// is a few milliseconds of media, so reporting each one would put thousands of
/// lines a second down a pipe whose reader also drives the UI; 150ms is well
/// under what a moving bar needs and well over what the loop costs.
const HELPER_PROGRESS: Duration = Duration::from_millis(150);
const HELPER_FEED_TIMEOUT: Duration = Duration::from_secs(15);
const HELPER_FINALIZE_TIMEOUT: Duration = Duration::from_secs(60);

pub fn run_helper_if_requested() -> bool {
    if !std::env::args_os().any(|arg| arg == "--livia-export-helper") {
        return false;
    }
    // The helper returns before `configure_logging`, so without this its
    // failure details (`ui_state::export_failure`) would go nowhere. stderr,
    // never stdout: stdout is the JSON channel. The parent logs what arrives.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .try_init();
    let result = (|| -> Result<ExportDiagnostics, ExportFailure> {
        // Made while the parent still reads the segments: the request arrives
        // only after them. A failure is reported where the device is needed.
        let device = capture::create_d3d_device()
            .ok()
            .map(|(device, context, _)| (device, context));
        let request: ExportHelperRequest = serde_json::from_reader(std::io::stdin())
            .map_err(|error| ExportFailure::new(failure::helper_request_malformed(error)))?;
        // Dropping the sender ends the heartbeat at once: a sleep here made
        // every export wait out what was left of its interval.
        let (heartbeat_stop, heartbeat_stopped) = mpsc::channel::<()>();
        let output = Arc::new(Mutex::new(std::io::stdout()));
        let heartbeat_output = output.clone();
        let heartbeat = thread::spawn(move || loop {
            let message = serde_json::to_string(&ExportHelperMessage::Heartbeat).unwrap();
            if let Ok(mut output) = heartbeat_output.lock() {
                let _ = writeln!(output, "{message}");
                let _ = output.flush();
            }
            if heartbeat_stopped.recv_timeout(HELPER_HEARTBEAT)
                != Err(mpsc::RecvTimeoutError::Timeout)
            {
                break;
            }
        });
        let mut diagnostics = ExportDiagnostics::default();
        let phase_output = output.clone();
        let phase = |finalize| {
            let message = serde_json::to_string(&ExportHelperMessage::Phase { finalize }).unwrap();
            if let Ok(mut output) = phase_output.lock() {
                let _ = writeln!(output, "{message}");
                let _ = output.flush();
            }
        };
        let progress_output = output.clone();
        let last_progress = Mutex::new(Instant::now() - HELPER_PROGRESS);
        let progress = |into_part_100ns: i64| {
            if let Ok(mut last) = last_progress.lock() {
                if last.elapsed() < HELPER_PROGRESS {
                    return;
                }
                *last = Instant::now();
            }
            let message =
                serde_json::to_string(&ExportHelperMessage::Progress { into_part_100ns }).unwrap();
            if let Ok(mut output) = progress_output.lock() {
                let _ = writeln!(output, "{message}");
                let _ = output.flush();
            }
        };
        let result = export_part_reporting(
            &request.part,
            &request.partial,
            &request.audio_mix,
            request.size_limit_bytes,
            super::part_writer::PartContext {
                cancel: &AtomicBool::new(false),
                diagnostics: &mut diagnostics,
                progress: Some(&progress),
            },
            Some(&phase),
            device,
        )
        .map(|_| diagnostics);
        drop(heartbeat_stop);
        let _ = heartbeat.join();
        result
    })();
    let message = match result {
        Ok(diagnostics) => ExportHelperMessage::Result {
            ok: true,
            diagnostics: Some(diagnostics),
            error: None,
        },
        Err(error) => ExportHelperMessage::Result {
            ok: false,
            diagnostics: None,
            error: Some(error.failure),
        },
    };
    let _ = writeln!(
        std::io::stdout(),
        "{}",
        serde_json::to_string(&message).unwrap()
    );
    let _ = std::io::stdout().flush();
    std::process::exit(match message {
        ExportHelperMessage::Result { ok: true, .. } => 0,
        _ => 1,
    });
}

/// Drains the helper's stderr on its own thread, so an OS-level crash (no
/// panic message, no `Result` message) still surfaces something to report.
fn capture_stderr(child: &mut std::process::Child) -> Arc<Mutex<String>> {
    let captured = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        let captured = captured.clone();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Ok(mut captured) = captured.lock() {
                    captured.push_str(&line);
                    captured.push('\n');
                }
            }
        });
    }
    captured
}

/// Kills the helper and removes the partial file it was writing. Cancellation
/// and the heartbeat timeout both end this way.
fn abort_helper(child: &mut std::process::Child, partial: &Path) {
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_file(partial);
}

/// What the helper's last message means for the caller. No `Result` message at
/// all means it died without going through its own error-reporting path, so the
/// exit status and whatever it wrote to stderr are all there is to report.
fn helper_outcome(
    received: &Arc<Mutex<Option<ExportHelperMessage>>>,
    child: &mut std::process::Child,
    stderr_captured: &Arc<Mutex<String>>,
) -> Result<ExportDiagnostics, ExportFailure> {
    match received.lock().ok().and_then(|mut message| message.take()) {
        Some(ExportHelperMessage::Result {
            ok: true,
            diagnostics: Some(diagnostics),
            ..
        }) => Ok(diagnostics),
        Some(ExportHelperMessage::Result {
            error: Some(error), ..
        }) => {
            // The detail behind the helper's plain sentence is on its stderr.
            // ponytail: waits for exit, not for the reader thread's last line;
            // join the thread if lines go missing.
            let _ = child.wait();
            let stderr = stderr_captured
                .lock()
                .map(|captured| captured.clone())
                .unwrap_or_default();
            tracing::warn!(stderr = %stderr.trim(), "export helper failed");
            Err(ExportFailure::new(failure::helper_failed(error)))
        }
        _ => {
            // No ExportHelperMessage::Result arrived at all: the helper died
            // without going through its own error-reporting path (an OS-level
            // crash, not a Rust panic or a normal error return). Report the
            // exit status and any captured stderr, since previously this
            // case surfaced no information beyond a bare "結果を返さず終了
            // しました".
            let status = child
                .wait()
                .map(|status| status.to_string())
                .unwrap_or_else(failure::helper_wait_failed);
            let stderr = stderr_captured
                .lock()
                .map(|captured| captured.clone())
                .unwrap_or_default();
            let stderr_suffix = if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(", stderr={}", stderr.trim())
            };
            Err(ExportFailure::new(failure::helper_exited_without_result(
                status,
                stderr_suffix,
            )))
        }
    }
}

/// Starts a helper that waits for its request on stdin. Dropped without one,
/// it reads the end of the pipe and exits.
pub(super) fn spawn_helper() -> Result<std::process::Child, ExportFailure> {
    let executable = std::env::current_exe()
        .map_err(|error| ExportFailure::new(failure::helper_path_failed(error)))?;
    Command::new(executable)
        .arg("--livia-export-helper")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| ExportFailure::new(failure::helper_spawn_failed(error)))
}

pub(super) fn export_part_in_helper(
    mut child: std::process::Child,
    part: &ExportPart,
    partial: &Path,
    audio_mix: &AudioMix,
    size_limit_bytes: Option<u64>,
    cancel: &AtomicBool,
    progress: &dyn Fn(i64),
) -> Result<ExportDiagnostics, ExportFailure> {
    // Captures stderr so an OS-level crash (no panic message, no
    // ExportHelperMessage::Result) at least surfaces raw stderr output plus
    // the exit status, instead of the previous bare "結果を返さず終了しました"
    // with no diagnostic information at all.
    let stderr_captured = capture_stderr(&mut child);
    let request = ExportHelperRequest {
        part: part.clone(),
        partial: partial.to_path_buf(),
        audio_mix: audio_mix.clone(),
        size_limit_bytes,
    };
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| ExportFailure::new(failure::helper_stdin_failed()))?;
    serde_json::to_writer(&mut stdin, &request)
        .map_err(|error| ExportFailure::new(failure::helper_request_send_failed(error)))?;
    stdin
        .write_all(b"\n")
        .map_err(|error| ExportFailure::new(failure::helper_request_send_failed(error)))?;
    drop(stdin);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ExportFailure::new(failure::helper_stdout_failed()))?;
    let last_heartbeat = Arc::new(Mutex::new(Instant::now()));
    let timeout = Arc::new(Mutex::new(HELPER_FEED_TIMEOUT));
    let received = Arc::new(Mutex::new(None));
    let reader_heartbeat = last_heartbeat.clone();
    let reader_timeout = timeout.clone();
    let reader_received = received.clone();
    // The reader thread cannot hold the caller's closure (it is not `Send`),
    // so progress arrives through a slot the main loop below drains.
    let reported = Arc::new(Mutex::new(None::<i64>));
    let reader_reported = reported.clone();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            match serde_json::from_str::<ExportHelperMessage>(&line) {
                Ok(ExportHelperMessage::Heartbeat) => {
                    if let Ok(mut latest) = reader_heartbeat.lock() {
                        *latest = Instant::now();
                    }
                }
                Ok(ExportHelperMessage::Phase { finalize }) => {
                    if let Ok(mut timeout) = reader_timeout.lock() {
                        *timeout = if finalize {
                            HELPER_FINALIZE_TIMEOUT
                        } else {
                            HELPER_FEED_TIMEOUT
                        };
                    }
                }
                Ok(ExportHelperMessage::Progress { into_part_100ns }) => {
                    if let Ok(mut slot) = reader_reported.lock() {
                        *slot = Some(into_part_100ns);
                    }
                }
                Ok(result @ ExportHelperMessage::Result { .. }) => {
                    if let Ok(mut slot) = reader_received.lock() {
                        *slot = Some(result);
                    }
                    break;
                }
                Err(_) => break,
            }
        }
    });
    loop {
        // Whatever the helper last said, at the loop's own pace rather than
        // the helper's: one publish per turn, not one per message.
        if let Some(into_part_100ns) = reported.lock().ok().and_then(|mut slot| slot.take()) {
            progress(into_part_100ns);
        }
        if cancel.load(Ordering::Acquire) {
            abort_helper(&mut child, partial);
            return Err(ExportFailure::cancelled());
        }
        let timeout_limit = timeout
            .lock()
            .map(|value| *value)
            .unwrap_or(HELPER_FEED_TIMEOUT);
        let elapsed = last_heartbeat
            .lock()
            .map(|latest| latest.elapsed())
            .unwrap_or(timeout_limit);
        if elapsed > timeout_limit {
            abort_helper(&mut child, partial);
            return Err(ExportFailure::new(failure::helper_heartbeat_stopped()));
        }
        if child
            .try_wait()
            .map_err(|error| ExportFailure::new(failure::helper_status_failed(error)))?
            .is_some()
        {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = reader.join();
    helper_outcome(&received, &mut child, &stderr_captured)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::TrackLevel;

    /// t261003-b713, t261222-a321: the levels, the clip flag and the size limit reach the child exactly as
    /// the parent sent them -- through the same JSON the pipe carries -- and a
    /// request without them (an older parent) reads as "no levels, not a clip".
    #[test]
    fn the_audio_mix_survives_the_trip_to_the_helper() {
        let audio_mix = AudioMix {
            levels: vec![
                TrackLevel {
                    volume_percent: 40,
                    muted: false,
                },
                TrackLevel {
                    volume_percent: 100,
                    muted: true,
                },
            ],
            mix_only: true,
        };
        let request = ExportHelperRequest {
            part: ExportPart {
                start_100ns: 0,
                end_100ns: 1,
                segments: Vec::new(),
            },
            partial: PathBuf::from("x.partial"),
            audio_mix: audio_mix.clone(),
            size_limit_bytes: Some(10_000_000),
        };
        let json = serde_json::to_string(&request).unwrap();
        let back: ExportHelperRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.audio_mix, audio_mix);
        assert_eq!(back.size_limit_bytes, Some(10_000_000));

        let mut old: serde_json::Value = serde_json::from_str(&json).unwrap();
        old.as_object_mut().unwrap().remove("audioMix");
        old.as_object_mut().unwrap().remove("sizeLimitBytes");
        let back: ExportHelperRequest = serde_json::from_value(old).unwrap();
        assert_eq!(back.audio_mix, AudioMix::default());
        assert_eq!(back.size_limit_bytes, None);
    }

    /// t261101-5ff3: the child sends its failure as a kind and the parent
    /// words it, so every kind has to come back out of the pipe's JSON as the
    /// same kind -- a variant whose serde shape drifts would reach the screen
    /// as the wrong sentence, or as no result at all.
    #[test]
    fn every_failure_survives_the_trip_back_from_the_helper() {
        for sent in Failure::ALL {
            let json = serde_json::to_string(&ExportHelperMessage::Result {
                ok: false,
                diagnostics: None,
                error: Some(sent),
            })
            .unwrap();
            let back: ExportHelperMessage = serde_json::from_str(&json).unwrap();
            let ExportHelperMessage::Result {
                error: Some(received),
                ..
            } = back
            else {
                panic!("{json}");
            };
            assert_eq!(received, sent, "{json}");
        }
    }
}
