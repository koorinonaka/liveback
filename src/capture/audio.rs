//! Windows 11 Application Loopback capture.  Nothing here ever falls back from one
//! scope to another on its own -- see `AudioSource`, whose three variants are each
//! chosen explicitly by the caller. A microphone is only ever recorded on an extra
//! track the user added (t261002-577c, `run_extra_track`), and never in place of a
//! device that is missing.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use std::time::Instant;

use crossbeam_channel::Sender;

use crate::encoder::aac::{
    frames_to_100ns, AacEncoder, AacUnit, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE,
};
/// Device-position discontinuities larger than this many frames (1 second at
/// `AUDIO_SAMPLE_RATE`) are reported via telemetry instead of being filled with synthetic
/// silence. A hole this large more likely signals a capture/device glitch than a quiet
/// moment in the game, and silently manufacturing a full second of audio would mask it.
pub(crate) const MAX_SYNTHETIC_SILENCE_GAP_FRAMES: u64 = AUDIO_SAMPLE_RATE as u64;
/// How long the endpoint has to stay quiet before `run_event_driven_capture`
/// starts manufacturing silence for it (task410).
///
/// Comfortably longer than the 200ms `wait_for_period_event` timeout, so one
/// period event running late is never mistaken for an idle endpoint.
pub(crate) const IDLE_SILENCE_START_100NS: i64 = 3_000_000;

#[derive(Default, Debug)]
pub(crate) struct AudioRecoveryState {
    reinitializations: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioPollFailureAction {
    ReinitializeOnce,
    StopSafely,
}

impl AudioRecoveryState {
    pub(crate) fn on_poll_failure(&mut self) -> AudioPollFailureAction {
        if self.reinitializations == 0 {
            self.reinitializations = 1;
            AudioPollFailureAction::ReinitializeOnce
        } else {
            AudioPollFailureAction::StopSafely
        }
    }

    pub(crate) fn reinitializations(&self) -> u32 {
        self.reinitializations
    }
}

mod loopback;
#[cfg(test)]
use loopback::AudioPacket;
pub(crate) use loopback::ProcessLoopbackAudioCapture;
pub use loopback::{microphone_name, microphones};

use super::types::ExtraTrackSource;
use crate::settings::{ExtraAudioSource, TargetAudio};

/// The extra tracks a recording of this target starts with (t261002-577c):
/// the enabled applications in the order they were added, then the enabled
/// microphones. No applications when "record other applications too" is on
/// or the target is a screen -- both already record every application, and
/// a second copy on its own track would play twice (decision 8).
pub fn planned_extras(
    target: Option<&TargetAudio>,
    capture_all_audio: bool,
    monitor: bool,
) -> Vec<ExtraTrackSource> {
    let enabled: Vec<&ExtraAudioSource> = target
        .map(|target| {
            target
                .extras
                .iter()
                .filter(|extra| extra.enabled)
                .map(|extra| &extra.source)
                .collect()
        })
        .unwrap_or_default();
    let apps = enabled.iter().filter_map(|source| match source {
        ExtraAudioSource::App { name, .. } if !capture_all_audio && !monitor => {
            Some(ExtraTrackSource::App(name.clone()))
        }
        _ => None,
    });
    let mics = enabled.iter().filter_map(|source| match source {
        ExtraAudioSource::Mic { device_id, .. } => Some(ExtraTrackSource::Mic(device_id.clone())),
        _ => None,
    });
    apps.chain(mics).collect()
}

/// Fits a running recording's extra tracks to what is wanted now
/// (t261002-577c, decisions 6 and 7): a wanted sound the session lacks is
/// appended (a track is never removed or reordered), and every track records
/// only while it is wanted. Returns each track's on/off, in track order.
///
/// A microphone on another device takes over the track of a microphone no
/// longer wanted instead of appending one, so picking devices does not grow
/// the session a track per pick (2026-10-03 ruling).
pub(crate) fn merge_extras(
    session: &mut Vec<ExtraTrackSource>,
    desired: &[ExtraTrackSource],
) -> Vec<bool> {
    for source in desired {
        if session.contains(source) {
            continue;
        }
        let reuse = matches!(source, ExtraTrackSource::Mic(_))
            .then(|| {
                session.iter().position(|known| {
                    matches!(known, ExtraTrackSource::Mic(_)) && !desired.contains(known)
                })
            })
            .flatten();
        match reuse {
            Some(track) => session[track] = source.clone(),
            None => session.push(source.clone()),
        }
    }
    session
        .iter()
        .map(|source| desired.contains(source))
        .collect()
}

/// How often an extra track looks for its source again: the same one-second
/// cadence the picker's process poll runs at.
const EXTRA_TRACK_PROBE: std::time::Duration = std::time::Duration::from_secs(1);

/// One extra track for the whole recording (t261002-577c). Unlike
/// `run_event_driven_capture` it never ends early and never reports
/// `Stopped`: the fMP4 sink interleaves every stream, so a track that stops
/// advancing backs the recording up until the sink refuses video too
/// (task410). With no source -- the application not running, the microphone
/// unplugged or not permitted, or the track switched off -- it records
/// silence, and every second it looks again: a new process id or a returning
/// device is picked up, and a vanished one dropped. `shared` is read at each
/// look too: a microphone moved to another device reopens on it (2026-10-03).
pub(crate) fn run_extra_track(
    shared: &Mutex<ExtraTrackSource>,
    track: usize,
    aac: &AacEncoder,
    active: &Arc<AtomicBool>,
    events: &Sender<(usize, AudioWorkerEvent)>,
    stop: &Arc<AtomicBool>,
) {
    crate::com::init_mta();
    let mut idle = IdleSilence::new();
    // The capture and what it was opened on: a process id, or 0 for a device.
    let mut capture: Option<(ProcessLoopbackAudioCapture, u32)> = None;
    let mut next_probe = Instant::now();
    // What the last `extra_audio_track_source` line said. An unplugged device
    // fails to open again every second, and the retry must stay -- it is what
    // picks the device up when it returns -- but the line is written only when
    // the answer changes.
    let mut logged_capturing: Option<bool> = None;
    let mut source = shared
        .lock()
        .map(|now| now.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
    while !stop.load(Ordering::Relaxed) {
        if Instant::now() >= next_probe {
            next_probe = Instant::now() + EXTRA_TRACK_PROBE;
            if let Ok(now) = shared.lock() {
                if *now != source {
                    source = now.clone();
                    logged_capturing = None;
                    if let Some((old, _)) = capture.take() {
                        old.stop();
                    }
                }
            }
            let wanted = if active.load(Ordering::Relaxed) {
                match &source {
                    ExtraTrackSource::App(name) => {
                        super::targets::first_process_id_for_executable(name)
                    }
                    ExtraTrackSource::Mic(_) => Some(0),
                }
            } else {
                None
            };
            if capture.as_ref().map(|(_, on)| *on) != wanted {
                if let Some((old, _)) = capture.take() {
                    old.stop();
                }
                if let Some(on) = wanted {
                    let started = match &source {
                        ExtraTrackSource::App(_) => ProcessLoopbackAudioCapture::start(on),
                        ExtraTrackSource::Mic(id) => {
                            ProcessLoopbackAudioCapture::start_microphone(id.as_deref())
                        }
                    };
                    match started {
                        Ok(started) => capture = Some((started, on)),
                        Err(error) => tracing::debug!(
                            event = "extra_audio_track_unavailable",
                            track,
                            source = ?source,
                            %error,
                            "an extra audio track's source would not start; recording silence"
                        ),
                    }
                }
                if logged_capturing != Some(capture.is_some()) {
                    logged_capturing = Some(capture.is_some());
                    tracing::info!(
                        event = "extra_audio_track_source",
                        track,
                        source = ?source,
                        capturing = capture.is_some(),
                        "an extra audio track switched what it records"
                    );
                }
            }
        }
        let mut packets = Vec::new();
        match capture.as_mut() {
            Some((live, _)) => {
                match poll_normalized(live) {
                    Ok(mut polled) => {
                        // Silence already covers up to the cursor; a packet
                        // from before it would run time backwards. Only here:
                        // the target's track never mixes sources, so it has
                        // nothing to drop (behaviour kept as it was).
                        polled.retain(|packet| !idle.covers(packet.timestamp_100ns));
                        packets = polled;
                    }
                    Err(error) => {
                        // A device pulled out, a session ended: back to
                        // silence, and the next probe tries again.
                        tracing::info!(
                            event = "extra_audio_track_lost",
                            track,
                            source = ?source,
                            %error,
                            "an extra audio track lost its source; recording silence"
                        );
                        if let Some((old, _)) = capture.take() {
                            old.stop();
                        }
                        next_probe = Instant::now() + EXTRA_TRACK_PROBE;
                    }
                }
            }
            None => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
        if let Some(batch) = idle.batch(packets) {
            if send_encoded(aac, track, batch, events).is_none() {
                break;
            }
        }
    }
    if let Some((live, _)) = capture.take() {
        live.stop();
    }
}

/// What one recording's single audio track listens to (task1430).
///
/// One variant per way the app can be pointed at sound, decided once at start
/// and used for both the throwaway trial and the capture thread, so the two can
/// never disagree about what is being recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioSource {
    /// The capture target and its child processes -- the default, and what
    /// every recording did before the "record other applications too" toggle.
    SelectedProcess(u32),
    /// Everything except Liveback itself: the toggle turned on. One mixed
    /// track, because the API can exclude exactly one process tree and that
    /// one has to be ours -- otherwise the review playback running during a
    /// recording would be recorded back into it.
    AllAppsExceptSelf,
    /// The default render endpoint's whole mix (task165). A monitor has no
    /// process to point at, so this is what screen recording always uses,
    /// toggle or not.
    SystemMix,
}

impl AudioSource {
    /// The one place a `CaptureConfig` becomes an audio source (task2020).
    ///
    /// The capture worker decides what to record; `CaptureController::start`
    /// decides whether a second recording may have it at all. Two copies of
    /// this if/else would mean the thing judged and the thing recorded could
    /// drift apart, so both call this.
    ///
    /// A screen has no owning process, so its sound is the system's whatever
    /// the toggle says (task165); the toggle only chooses between the target's
    /// tree and everything-but-Liveback (task1430).
    pub(crate) fn for_config(config: &super::types::CaptureConfig) -> Self {
        if config.kind == super::targets::CaptureTargetKind::Monitor {
            Self::SystemMix
        } else if config.capture_all_audio {
            Self::AllAppsExceptSelf
        } else {
            Self::SelectedProcess(config.process_id)
        }
    }

    pub(crate) fn start(self) -> windows::core::Result<ProcessLoopbackAudioCapture> {
        match self {
            Self::SelectedProcess(process_id) => ProcessLoopbackAudioCapture::start(process_id),
            Self::AllAppsExceptSelf => ProcessLoopbackAudioCapture::start_excluding_self(),
            Self::SystemMix => ProcessLoopbackAudioCapture::start_system(),
        }
    }
}

/// One capture tick's worth of already-normalized PCM, ready for the AAC encoder.
/// Normalizing on the capture thread (not the main capture loop) keeps
/// `ProcessLoopbackAudioCapture`'s COM objects, which that thread owns exclusively, off the
/// main thread entirely.
pub(crate) struct NormalizedAudioPacket {
    pub(crate) timestamp_100ns: i64,
    pub(crate) pcm: Vec<f32>,
}

/// Lifecycle events from `run_event_driven_capture`, mirroring what the old inline
/// `audio_capture.poll()` call site in `capture.rs` observed directly via `Result` and
/// `AudioRecoveryState`.
pub(crate) enum AudioWorkerEvent {
    Packets(Vec<EncodedAudioPacket>),
    Reinitialized {
        reinitializations: u32,
    },
    Stopped(windows::core::Error),
    /// The track's AAC encoder failed; the thread has ended. The capture
    /// worker fails the recording with it, as it did when it encoded inline.
    EncodeFailed(windows::core::Error),
}

/// One packet, already AAC-encoded on its audio thread (t261025-cec6): the
/// encode used to run on the capture worker, ~8ms of every second at 120fps.
/// Only the encode moved -- ordering (`pending_aac`) and the drop of audio
/// before the first video frame (task2060) stay with the worker and the muxer.
pub(crate) struct EncodedAudioPacket {
    pub(crate) timestamp_100ns: i64,
    /// Just past this packet's last captured frame, on the same clock. What
    /// the worker measures arrival lateness against (t261108-4f53): an idle
    /// fill *starts* 300ms+ in the past by construction, but ends near now.
    pub(crate) end_100ns: i64,
    pub(crate) units: Vec<AacUnit>,
    /// The loudest sample, for the waveform (t261222-013d). Only the target's
    /// track has one, so only track 0 pays for looking.
    pub(crate) peak: Option<f32>,
}

/// How long one `send_encoded` spent encoding and then in `events.send`, which
/// blocks while the worker's channel is full (t261108-4f53).
#[derive(Clone, Copy, Default)]
struct SendTiming {
    encode: Duration,
    send: Duration,
}

/// Encodes `batch` and sends it on. `None` ends the thread: the worker is
/// gone, or the encoder failed (then `EncodeFailed` has been sent).
fn send_encoded(
    aac: &AacEncoder,
    track: usize,
    batch: Vec<NormalizedAudioPacket>,
    events: &Sender<(usize, AudioWorkerEvent)>,
) -> Option<SendTiming> {
    let started = Instant::now();
    let encoded = batch
        .into_iter()
        .map(|packet| {
            crate::insight_scope!("aac_encode");
            let frames = (packet.pcm.len() / usize::from(AUDIO_CHANNELS)) as u64;
            Ok(EncodedAudioPacket {
                timestamp_100ns: packet.timestamp_100ns,
                end_100ns: packet.timestamp_100ns + frames_to_100ns(frames, AUDIO_SAMPLE_RATE),
                units: aac.encode_units(&packet.pcm, packet.timestamp_100ns)?,
                peak: (track == 0).then(|| {
                    packet
                        .pcm
                        .iter()
                        .fold(0.0, |peak, sample| sample.abs().max(peak))
                }),
            })
        })
        .collect::<windows::core::Result<Vec<_>>>();
    let encode = started.elapsed();
    match encoded {
        Ok(packets) => {
            let sending = Instant::now();
            events
                .send((track, AudioWorkerEvent::Packets(packets)))
                .ok()?;
            Some(SendTiming {
                encode,
                send: sending.elapsed(),
            })
        }
        Err(error) => {
            let _ = events.send((track, AudioWorkerEvent::EncodeFailed(error)));
            None
        }
    }
}

/// The audio thread's half of t261108-4f53: says when this thread, rather than
/// the worker, is what kept audio from the worker. One `warn!` a second at
/// most, only when a turn was slow:
///
/// - `body_ms`: from one `poll_normalized` returning to the next one starting,
///   i.e. the encode plus `events.send` (a full channel blocks there).
/// - `wait_ms` with packets: WASAPI itself handed audio over late. A wait
///   that timed out with nothing is a quiet target, not a delay, and is left
///   out -- on a silent target that is every turn (200ms timeout).
///
/// `gap_frames` is what the poll *after* the slow turn found missing in the
/// device position: audio WASAPI overwrote while this thread was away.
struct AudioTurnProbe {
    last_entered: Option<Instant>,
    last_returned: Option<Instant>,
    sent_packets: usize,
    timing: SendTiming,
    last_report: Option<Instant>,
}

impl AudioTurnProbe {
    fn new() -> Self {
        Self {
            last_entered: None,
            last_returned: None,
            sent_packets: 0,
            timing: SendTiming::default(),
            last_report: None,
        }
    }

    /// Records the batch the turn after `polled` sent.
    fn sent(&mut self, packets: usize, timing: SendTiming) {
        self.sent_packets = packets;
        self.timing = timing;
    }

    /// One `poll_normalized` that ran from `entered` to `returned`.
    fn polled(&mut self, entered: Instant, returned: Instant, packets: usize, gap_frames: u64) {
        let body = self
            .last_returned
            .map_or(Duration::ZERO, |previous| entered.duration_since(previous));
        let interval = self
            .last_entered
            .map_or(Duration::ZERO, |previous| entered.duration_since(previous));
        let wait = returned.duration_since(entered);
        let slow =
            body > Duration::from_millis(100) || (packets > 0 && wait > Duration::from_millis(100));
        if slow
            && self
                .last_report
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
        {
            self.last_report = Some(Instant::now());
            tracing::warn!(
                target: "t261108_4f53_audio_gap",
                interval_ms = interval.as_millis() as u64,
                body_ms = body.as_millis() as u64,
                encode_ms = self.timing.encode.as_millis() as u64,
                send_ms = self.timing.send.as_millis() as u64,
                sent_packets = self.sent_packets,
                wait_ms = wait.as_millis() as u64,
                polled_packets = packets,
                gap_frames,
                "the audio thread took long between two polls"
            );
        }
        self.last_entered = Some(entered);
        self.last_returned = Some(returned);
        self.sent_packets = 0;
        self.timing = SendTiming::default();
    }
}

/// Task088 Step4: drives one `ProcessLoopbackAudioCapture` on the calling thread via its own
/// WASAPI period event, independent of video frame arrival -- see below for why
/// that decoupling is required. Meant
/// to run for the lifetime of one capture session on a dedicated `std::thread` spawned by
/// `capture.rs`; returns when `stop` fires or the audio session fails unrecoverably (after
/// one reinitialize attempt, matching the previous inline recovery policy in
/// `AudioRecoveryState`).
/// `source` is what this track listens to, decided by the worker before the
/// thread is spawned (see `AudioSource`); the same value drives the reinitialize
/// path below, so recovery never quietly changes scope.
/// `track` labels every event this thread sends, so the worker loop can tell
/// them apart in the channel it shares with the sink's other streams. Track 0
/// is the capture target -- the only track a recording gets since task1430.
///
/// Task088: `poll()` used to be driven only by WGC video frame arrival (called once per
/// accepted frame in `capture.rs`'s main loop), not a fixed timer. Video frames on a
/// static/sparse scene can arrive hundreds of ms apart (real measurement against a static
/// window: consistently ~250ms). Requesting a larger `hnsBufferDuration` in `Initialize`
/// does not help: measured with `GetBufferSize()` after `Initialize(hnsBufferDuration =
/// 10_000_000 /* 1s */)`, this process-loopback virtual endpoint still reports only 480
/// frames (10ms) allocated -- it ignores the requested size. And even independent of that,
/// frames returned per `poll()` call plateaued at ~1400-1500 (about 30ms) regardless of how
/// long the previous call was, with no `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY` ever set --
/// audio simply vanishes once more than ~30ms accumulates unread. The fix is event-driven
/// capture (`AUDCLNT_STREAMFLAGS_EVENTCALLBACK`) on a dedicated thread independent of video
/// frame arrival, so `poll()` is called roughly once per WASAPI engine period regardless of
/// what the video side is doing.
pub(crate) fn run_event_driven_capture(
    source: AudioSource,
    track: usize,
    aac: &AacEncoder,
    events: &Sender<(usize, AudioWorkerEvent)>,
    stop: &Arc<AtomicBool>,
) {
    let start = || source.start();
    // This is a bare `std::thread::spawn` thread (see `capture.rs`'s spawn site) with no COM
    // apartment of its own yet. Every other thread in this codebase that touches COM
    // (`run_capture`'s worker thread; every audio test in this file) calls this first --
    // skipping it here left `ProcessLoopbackAudioCapture::start`'s `ActivateAudioInterfaceAsync`/
    // `CoTaskMemAlloc`/`PROPVARIANT` calls running on an uninitialized apartment, which surfaced
    // as an intermittent `STATUS_ACCESS_VIOLATION` under load rather than a clean, immediate
    // failure.
    crate::com::init_mta();
    // Created here, not by the caller: `IAudioClient`/`IAudioCaptureClient` are COM
    // interfaces and not `Send`, so the capture must be built on the same thread that uses
    // it. `capture.rs` only does a throwaway trial `start()` on its own thread beforehand to
    // decide whether an audio track exists at all.
    let mut idle = IdleSilence::new();
    let mut capture = match start() {
        Ok(capture) => capture,
        Err(error) => {
            let _ = events.send((track, AudioWorkerEvent::Stopped(error)));
            return;
        }
    };
    let mut recovery = AudioRecoveryState::default();
    let mut probe = AudioTurnProbe::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        // A timeout reaches the idle fill too (`poll_normalized`). Skipping it
        // is what left the audio track empty while video piled up, until the
        // fMP4 sink refused the next video sample and the capture died ~1.6s in
        // (task410).
        let entered = Instant::now();
        let polled = poll_normalized(&mut capture);
        match polled {
            Ok(packets) => {
                probe.polled(
                    entered,
                    Instant::now(),
                    packets.len(),
                    capture.last_poll_gap_frames(),
                );
                if let Some(batch) = idle.batch(packets) {
                    let sent = batch.len();
                    let Some(timing) = send_encoded(aac, track, batch, events) else {
                        break;
                    };
                    probe.sent(sent, timing);
                }
            }
            Err(error) => match recovery.on_poll_failure() {
                AudioPollFailureAction::ReinitializeOnce => {
                    match start() {
                        Ok(reinitialized) => {
                            capture.stop();
                            capture = reinitialized;
                            let _ = events.send((
                                track,
                                AudioWorkerEvent::Reinitialized {
                                    reinitializations: recovery.reinitializations(),
                                },
                            ));
                        }
                        Err(error) => {
                            // Stop the original capture before bailing: it is
                            // still running (no Drop impl), and leaving it
                            // leaks the audio client and its period event.
                            capture.stop();
                            let _ = events.send((track, AudioWorkerEvent::Stopped(error)));
                            return;
                        }
                    }
                }
                AudioPollFailureAction::StopSafely => {
                    let _ = events.send((track, AudioWorkerEvent::Stopped(error)));
                    break;
                }
            },
        }
    }
    capture.stop();
}

/// `block_align` bytes of PCM per frame, all zero: silence for `AUDCLNT_BUFFERFLAGS_SILENT`
/// packets and for interpolated device-position gaps alike.
fn zero_pcm(frames: u32, block_align: usize) -> Vec<u8> {
    vec![0u8; frames as usize * block_align]
}

/// Gap in frames between the end of the previously seen packet and `device_position_frames`,
/// or `None` when there is no prior packet to compare against (first packet after
/// `start`/reinit) or the position did not advance past the expected continuation point.
fn device_position_gap_frames(
    last_end_frames: Option<u64>,
    device_position_frames: u64,
) -> Option<u64> {
    let last_end = last_end_frames?;
    (device_position_frames > last_end).then(|| device_position_frames - last_end)
}

/// Whether a device-position gap of `gap_frames` should be filled with synthetic silence,
/// versus left unfilled and reported (see `MAX_SYNTHETIC_SILENCE_GAP_FRAMES`).
fn should_interpolate_gap(gap_frames: u64) -> bool {
    gap_frames <= MAX_SYNTHETIC_SILENCE_GAP_FRAMES
}

/// How many frames of silence an endpoint that has delivered nothing for
/// `silent_for_100ns` owes the encoder, or `None` while it is too early to say
/// (task410).
///
/// **`MAX_SYNTHETIC_SILENCE_GAP_FRAMES` deliberately does not apply here.**
/// That cap exists so a *running* stream's device-position discontinuity is
/// reported rather than painted over -- a second of missing audio between two
/// real packets is a glitch worth seeing. An endpoint nobody is playing
/// through is not glitching; it is legitimately silent, and it can stay that
/// way for the whole recording. Capping this would put the failure back:
/// after one second the audio track would stop advancing again, and the fMP4
/// sink would stop accepting video.
///
/// The failure it exists to prevent: the sink interleaves the two tracks, so
/// a video-only stream of samples backs up until `ProcessSample` returns
/// `MF_E_NOTACCEPTING` and the capture dies about 1.6 seconds in. Nothing in
/// the recording is wrong at that point -- the endpoint is just quiet.
pub(crate) fn idle_silence_frames(silent_for_100ns: i64) -> Option<u32> {
    if silent_for_100ns < IDLE_SILENCE_START_100NS {
        return None;
    }
    let frames = (silent_for_100ns as i128 * AUDIO_SAMPLE_RATE as i128) / 10_000_000;
    (frames > 0).then(|| frames.min(i128::from(u32::MAX)) as u32)
}

/// Tracks where the audio timeline has got to, so an idle endpoint can be
/// handed contiguous silence rather than a hole.
///
/// The cursor is a timestamp on the same QPC-based clock WASAPI stamps packets
/// with and WGC stamps frames with (`MFGetSystemTime`), so silence lands where
/// the missing audio would have.
struct IdleSilence {
    /// Just past the end of the last audio delivered, or `None` before any.
    cursor_100ns: Option<i64>,
    /// When that cursor was set, for measuring how long the quiet has lasted.
    cursor_at: Instant,
    ledger: SilenceLedger,
}

impl IdleSilence {
    fn new() -> Self {
        Self {
            cursor_100ns: None,
            cursor_at: Instant::now(),
            ledger: SilenceLedger::new(),
        }
    }

    /// What one turn sends: the real audio, taking the timeline back, or --
    /// when there is none -- the silence the quiet has earned so far, if any.
    fn batch(&mut self, packets: Vec<NormalizedAudioPacket>) -> Option<Vec<NormalizedAudioPacket>> {
        if packets.is_empty() {
            return self.fill().map(|silence| vec![silence]);
        }
        self.observe(&packets);
        Some(packets)
    }

    /// Real audio arrived: the timeline is theirs again.
    fn observe(&mut self, packets: &[NormalizedAudioPacket]) {
        let Some(last) = packets.last() else {
            return;
        };
        // `normalize_to_f32` always returns interleaved stereo at
        // `AUDIO_SAMPLE_RATE`, whatever the device's own format is.
        let frames = (last.pcm.len() / usize::from(AUDIO_CHANNELS)) as u64;
        self.cursor_100ns = Some(last.timestamp_100ns + frames_to_100ns(frames, AUDIO_SAMPLE_RATE));
        self.cursor_at = Instant::now();
    }

    /// Whether audio starting at `timestamp_100ns` would land on time already
    /// delivered (by silence, or an earlier source). A millisecond of slack so
    /// rounding never drops a contiguous packet.
    fn covers(&self, timestamp_100ns: i64) -> bool {
        self.cursor_100ns
            .is_some_and(|cursor| timestamp_100ns + 10_000 < cursor)
    }

    /// A silent packet covering the quiet so far, or `None` if it is too soon.
    fn fill(&mut self) -> Option<NormalizedAudioPacket> {
        let silent_for_100ns = (self.cursor_at.elapsed().as_nanos() / 100) as i64;
        let frames = idle_silence_frames(silent_for_100ns)?;
        let start_100ns = match self.cursor_100ns {
            Some(cursor) => cursor,
            // Nothing has ever arrived -- the case that used to kill the
            // capture. Anchor to now minus what is about to be emitted, so the
            // first silence ends at the present rather than starting there.
            None => unsafe {
                windows::Win32::Media::MediaFoundation::MFGetSystemTime()
                    - frames_to_100ns(u64::from(frames), AUDIO_SAMPLE_RATE)
            },
        };
        let duration = frames_to_100ns(u64::from(frames), AUDIO_SAMPLE_RATE);
        self.cursor_100ns = Some(start_100ns + duration);
        self.cursor_at = Instant::now();
        if let Some(total) = self.ledger.add(u64::from(frames)) {
            tracing::info!(
                event = "audio_idle_synthetic_silence",
                cumulative_idle_silence_frames = total,
                "the audio endpoint is quiet; filling the track with synthetic silence"
            );
        }
        Some(NormalizedAudioPacket {
            timestamp_100ns: start_100ns,
            pcm: vec![0.0; frames as usize * usize::from(AUDIO_CHANNELS)],
        })
    }
}

/// A running total of synthetic silence, and when it is next worth a log
/// line: about once per second of audio (`AUDIO_SAMPLE_RATE` frames), so a
/// long silent stretch is visible in `liveback.log` without a line per packet
/// (packets can arrive every ~10ms). The idle fill and the device-gap fill
/// each keep one and write their own line.
struct SilenceLedger {
    total_frames: u64,
    next_log_frames: u64,
}

impl SilenceLedger {
    fn new() -> Self {
        Self {
            total_frames: 0,
            next_log_frames: u64::from(AUDIO_SAMPLE_RATE),
        }
    }

    /// Adds `frames`; returns the new total when a log line is due.
    fn add(&mut self, frames: u64) -> Option<u64> {
        self.total_frames += frames;
        if self.total_frames < self.next_log_frames {
            return None;
        }
        self.next_log_frames = self.total_frames + u64::from(AUDIO_SAMPLE_RATE);
        Some(self.total_frames)
    }
}

/// One wait on the capture's period event and whatever it delivered, in the
/// recorded format. A 200ms timeout, not INFINITE: without it a stream that
/// stops signaling (device removed, session ended) would block the thread past
/// `stop`. A timeout is an empty batch, not a skipped turn (task410): "no
/// period event" and "an event with no packets" are the two ways a silent
/// endpoint looks, and both have to reach the idle fill.
fn poll_normalized(
    capture: &mut ProcessLoopbackAudioCapture,
) -> windows::core::Result<Vec<NormalizedAudioPacket>> {
    let packets = if capture.wait_for_period_event(200) {
        capture.poll()?
    } else {
        Vec::new()
    };
    Ok(packets
        .iter()
        .map(|packet| NormalizedAudioPacket {
            timestamp_100ns: packet.timestamp_100ns,
            pcm: capture.normalize_to_f32(packet),
        })
        .collect())
}

pub(crate) fn drift_100ns(audio_timestamp_100ns: i64, video_timestamp_100ns: i64) -> i64 {
    audio_timestamp_100ns - video_timestamp_100ns
}

#[cfg(test)]
mod tests {
    use super::*;
    /// COM on this thread and a loopback capture pointed at our own process:
    /// what every test below needs before it can poke at one.
    fn started_loopback() -> ProcessLoopbackAudioCapture {
        crate::test_support::com_init_mta();
        ProcessLoopbackAudioCapture::start(std::process::id())
            .expect("Application Loopback activation and PCM initialization")
    }
    /// Task198: a monitor has no process to point at, so its sound is the
    /// default render endpoint's whole mix. Shared mode accepts only that
    /// device's own format, which is why this path asks `GetMixFormat` -- and
    /// why it has to hand `Initialize` the original allocation rather than a
    /// `WAVEFORMATEX`-sized copy of it. Failing here is invisible in the app:
    /// the trial in `worker.rs` just sets `audio_available = false` and the
    /// recording comes out with no audio track at all.
    #[test]
    fn system_loopback_starts_on_the_default_render_endpoint() {
        crate::test_support::com_init_mta();
        let capture = ProcessLoopbackAudioCapture::start_system()
            .expect("system loopback activation on the default render endpoint");
        capture.stop();
    }

    /// Task1430: the "record other applications too" toggle's whole mechanism.
    /// `EXCLUDE_TARGET_PROCESS_TREE` pointed at this process is the only way to
    /// get every other application's sound on one track without the review
    /// playback Liveback itself makes during a recording being recorded back
    /// into it. If this activation is not available, the toggle silently
    /// records nothing at all -- the trial in `worker.rs` just reports
    /// `audio_unavailable` and the recording comes out mute.
    #[test]
    fn excluding_self_activates_the_same_process_loopback_device() {
        crate::test_support::com_init_mta();
        let capture = AudioSource::AllAppsExceptSelf
            .start()
            .expect("EXCLUDE_TARGET_PROCESS_TREE activation and PCM initialization");
        capture.stop();
    }

    /// Task410. A default render endpoint nobody is playing through never
    /// produces a packet, so the audio track never advances -- and because the
    /// fMP4 sink interleaves, video stopped being accepted about 1.6 seconds
    /// in and the whole capture died. The fix is to notice the quiet and fill
    /// it; this is the noticing, with WASAPI left out of it.
    #[test]
    fn an_endpoint_that_stays_quiet_earns_synthetic_silence() {
        // Too soon to tell an idle endpoint from a late period event: the wait
        // itself is 200ms, so nothing under that can mean anything.
        assert_eq!(idle_silence_frames(0), None);
        assert_eq!(idle_silence_frames(2_000_000), None);
        assert_eq!(idle_silence_frames(IDLE_SILENCE_START_100NS - 1), None);

        // At the threshold and beyond, the frame count is the quiet converted
        // at the encoder's rate.
        assert_eq!(
            idle_silence_frames(IDLE_SILENCE_START_100NS),
            Some(AUDIO_SAMPLE_RATE * 3 / 10)
        );
        assert_eq!(
            idle_silence_frames(10_000_000),
            Some(AUDIO_SAMPLE_RATE),
            "one second of quiet is one second of frames"
        );

        // And it keeps going: the one-second interpolation cap is for gaps in
        // a *running* stream, and applying it here would let the audio track
        // stall again -- which is the whole bug.
        let ten_minutes = 600 * 10_000_000;
        assert_eq!(
            idle_silence_frames(ten_minutes),
            Some(AUDIO_SAMPLE_RATE * 600)
        );
        assert!(
            u64::from(idle_silence_frames(ten_minutes).unwrap()) > MAX_SYNTHETIC_SILENCE_GAP_FRAMES
        );
    }
    /// The running total of synthetic silence is worth a line about once per
    /// second of audio: not before, once on reaching it, and not again until
    /// the next second -- never a line per ~10ms packet.
    #[test]
    fn the_silence_ledger_logs_once_per_second_of_audio() {
        let second = u64::from(AUDIO_SAMPLE_RATE);
        let mut ledger = SilenceLedger::new();
        assert_eq!(ledger.add(second - 1), None);
        assert_eq!(ledger.add(1), Some(second));
        assert_eq!(ledger.add(second - 1), None);
        assert_eq!(ledger.add(1), Some(2 * second));
    }

    /// Task088 regression: capture used to be driven only by `poll()` calls the video
    /// capture loop made on accepted-frame arrival (`capture.rs`), so on a source with sparse
    /// video (WGC frame starvation on a static/quiet scene) audio silently accumulated past
    /// what the ~30ms effective endpoint buffer could hold between polls and was dropped.
    /// Nothing in this test ever calls `poll()` -- the only thing driving capture is
    /// `run_event_driven_capture`'s own WASAPI period event, on its own dedicated thread.
    /// If that decoupling regresses (event registration removed, thread not driven by the
    /// event), this test times out instead of observing any `Packets` event.
    #[test]
    fn run_event_driven_capture_delivers_packets_with_no_external_poll_caller() {
        crate::test_support::com_init_mta();
        let _runtime = crate::encoder::MfRuntime::start().expect("Media Foundation runtime");
        let aac = AacEncoder::create().expect("Windows system AAC MFT");
        let (tx, rx) = crossbeam_channel::bounded(64);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let source = AudioSource::SelectedProcess(std::process::id());
        let handle = std::thread::spawn(move || {
            run_event_driven_capture(source, 0, &aac, &tx, &stop_for_thread);
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut received_packets = false;
        while Instant::now() < deadline {
            if let Ok((0, AudioWorkerEvent::Packets(_))) =
                rx.recv_timeout(Duration::from_millis(500))
            {
                received_packets = true;
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        assert!(
            received_packets,
            "event-driven capture must deliver packets on its own schedule, independent of \
             any external poll() caller"
        );
    }
    /// t261025-cec6: the encode moved to the audio threads, so an encoder made
    /// on one thread encodes on another and its units cross back as bytes. What
    /// the muxer then gets must be what an inline encode would have handed it:
    /// same units, in order, with the same bytes, time and duration.
    #[test]
    fn aac_units_encoded_on_another_thread_rebuild_the_inline_samples() {
        let _runtime = crate::encoder::MfRuntime::start().expect("Media Foundation runtime");
        let pcm: Vec<Vec<f32>> = (0..40)
            .map(|call| {
                (0..480 * AUDIO_CHANNELS as usize)
                    .map(|index| ((call * 960 + index) as f32 * 0.01).sin() * 0.5)
                    .collect()
            })
            .collect();
        let read = |sample: &windows::Win32::Media::MediaFoundation::IMFSample| unsafe {
            let buffer = sample.ConvertToContiguousBuffer().unwrap();
            let mut data = std::ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut data, None, Some(&mut length)).unwrap();
            let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
            buffer.Unlock().unwrap();
            (
                sample.GetSampleTime().unwrap(),
                sample.GetSampleDuration().unwrap(),
                bytes,
            )
        };
        let inline = AacEncoder::create().expect("Windows system AAC MFT");
        let expected: Vec<_> = pcm
            .iter()
            .enumerate()
            .flat_map(|(call, chunk)| inline.encode_f32(chunk, call as i64 * 100_000).unwrap())
            .map(|sample| read(&sample))
            .collect();
        let moved = AacEncoder::create().expect("a second AAC MFT");
        let input = pcm.clone();
        let units = std::thread::spawn(move || {
            crate::com::init_mta();
            input
                .iter()
                .enumerate()
                .flat_map(|(call, chunk)| moved.encode_units(chunk, call as i64 * 100_000).unwrap())
                .collect::<Vec<_>>()
        })
        .join()
        .unwrap();
        let rebuilt: Vec<_> = units
            .iter()
            .map(|unit| read(&unit.to_sample().unwrap()))
            .collect();
        assert!(!expected.is_empty(), "the inline encode produced units");
        assert_eq!(rebuilt, expected);
    }
    /// Task088 Step2 offline check: does the system AAC MFT carry leftover PCM
    /// across separate `ProcessInput` calls when fed WASAPI-period-sized
    /// (~10ms/~480-frame) chunks, the way `capture.rs`'s real capture loop
    /// does (it drains WASAPI once per incoming video frame, not once per AAC
    /// frame)? If it does, output sample count should track
    /// `total_frames_fed / 1024` closely and this app's own chunking has
    /// nothing to do with the sample-density defect (Task087/088). If it
    /// doesn't, most content silently vanishes instead of accumulating, and
    /// that is the defect site -- no real recording or rebuild needed to
    /// tell the two apart.
    #[test]
    fn aac_mft_output_frame_count_when_fed_small_wasapi_period_chunks() {
        let _runtime = crate::encoder::MfRuntime::start().expect("Media Foundation runtime");
        let encoder = AacEncoder::create().expect("Windows system AAC MFT");
        const FRAMES_PER_CALL: usize = 480; // ~10ms at 48kHz, matching a real WASAPI period
        const CALLS: usize = 40;
        let pcm_per_call = vec![0.0_f32; FRAMES_PER_CALL * AUDIO_CHANNELS as usize];
        let mut total_output_samples = 0usize;
        let mut timestamp_100ns = 0i64;
        let frame_duration_100ns =
            FRAMES_PER_CALL as i64 * 10_000_000 / i64::from(AUDIO_SAMPLE_RATE);
        for _ in 0..CALLS {
            let output = encoder
                .encode_f32(&pcm_per_call, timestamp_100ns)
                .expect("encode_f32 with a small WASAPI-period chunk must not error");
            total_output_samples += output.len();
            timestamp_100ns += frame_duration_100ns;
        }
        let total_frames_fed = FRAMES_PER_CALL * CALLS;
        let expected_output_samples = total_frames_fed / 1024;
        // The MFT holds back up to two frames of lookahead (16 of 18 on the
        // system encoder, measured 2026-09-26); a chunking defect loses most
        // of the content instead, so anything below that is the defect.
        assert!(
            (expected_output_samples - 2..=expected_output_samples).contains(&total_output_samples),
            "Task088 AAC MFT small-chunk carryover: calls={CALLS}, frames_per_call={FRAMES_PER_CALL}, \
             total_frames_fed={total_frames_fed}, expected_output_samples~={expected_output_samples}, \
             actual_output_samples={total_output_samples}"
        );
    }
    #[test]
    fn test_failure_injection_allows_only_one_reinitialization() {
        let mut recovery = AudioRecoveryState::default();
        assert_eq!(
            recovery.on_poll_failure(),
            AudioPollFailureAction::ReinitializeOnce
        );
        assert_eq!(recovery.reinitializations(), 1);
        assert_eq!(
            recovery.on_poll_failure(),
            AudioPollFailureAction::StopSafely
        );
    }
    #[test]
    fn silent_packet_gets_full_frame_count_of_zero_pcm_instead_of_empty_vec() {
        // AUDCLNT_BUFFERFLAGS_SILENT packets used to be dropped as an empty Vec, leaving
        // that span with zero audio fragments (see `poll`). They must instead carry
        // `frames` worth of zeroed PCM so the segment still gets an audio fragment.
        let block_align = 4usize;
        let pcm = zero_pcm(240, block_align);
        assert_eq!(pcm.len(), 240 * block_align);
        assert!(pcm.iter().all(|&byte| byte == 0));
    }
    #[test]
    fn device_position_discontinuity_is_detected_as_a_gap() {
        assert_eq!(device_position_gap_frames(None, 1_000), None);
        assert_eq!(device_position_gap_frames(Some(1_000), 1_000), None);
        assert_eq!(device_position_gap_frames(Some(1_000), 900), None);
        assert_eq!(device_position_gap_frames(Some(1_000), 1_240), Some(240));
    }
    #[test]
    fn gap_within_cap_is_interpolated_gap_beyond_cap_is_not() {
        assert!(should_interpolate_gap(MAX_SYNTHETIC_SILENCE_GAP_FRAMES));
        assert!(!should_interpolate_gap(
            MAX_SYNTHETIC_SILENCE_GAP_FRAMES + 1
        ));
    }
    #[test]
    fn normalize_to_f32_turns_zeroed_pcm_into_silent_samples() {
        let capture = started_loopback();
        let packet = AudioPacket {
            timestamp_100ns: 0,
            frames: 10,
            pcm: zero_pcm(10, 4),
        };
        let samples = capture.normalize_to_f32(&packet);
        assert_eq!(samples.len(), 10 * AUDIO_CHANNELS as usize);
        assert!(samples.iter().all(|&sample| sample == 0.0));
        capture.stop();
    }

    fn registration(entries: &[(ExtraAudioSource, bool)]) -> TargetAudio {
        let mut target = TargetAudio::default();
        for (source, enabled) in entries {
            target.add(source.clone());
            target.extras.last_mut().unwrap().enabled = *enabled;
        }
        target
    }

    fn app(name: &str) -> ExtraAudioSource {
        ExtraAudioSource::App {
            name: name.into(),
            display_name: None,
            path: None,
        }
    }

    fn mic(id: Option<&str>) -> ExtraAudioSource {
        ExtraAudioSource::Mic {
            device_id: id.map(str::to_owned),
            device_name: None,
        }
    }

    /// t261002-577c: the target's own track, then the added applications in
    /// the order they were added, then the microphones -- off entries left
    /// out, and no applications at all when the target's track already
    /// records every application (the toggle, or a screen).
    #[test]
    fn the_extra_tracks_follow_the_registration_apps_first_then_mics() {
        let target = registration(&[
            (mic(None), true),
            (app("Discord.exe"), true),
            (app("off.exe"), false),
            (app("chrome.exe"), true),
            (mic(Some("{usb}")), true),
        ]);
        let all = vec![
            ExtraTrackSource::App("Discord.exe".into()),
            ExtraTrackSource::App("chrome.exe".into()),
            ExtraTrackSource::Mic(None),
            ExtraTrackSource::Mic(Some("{usb}".into())),
        ];
        assert_eq!(planned_extras(Some(&target), false, false), all);
        let mics_only = all[2..].to_vec();
        assert_eq!(
            planned_extras(Some(&target), true, false),
            mics_only,
            "toggle on"
        );
        assert_eq!(
            planned_extras(Some(&target), false, true),
            mics_only,
            "a screen"
        );
        assert_eq!(planned_extras(Some(&target), true, true), mics_only);
        assert!(
            planned_extras(None, false, false).is_empty(),
            "nothing registered"
        );
    }

    /// A handoff starts a new recording on the new target, so what it records
    /// is the new target's registration and none of the old one's.
    #[test]
    fn a_handoff_records_the_new_targets_registration() {
        let launcher = registration(&[(app("Discord.exe"), true)]);
        let game = registration(&[(mic(None), true)]);
        let mut settings = crate::settings::AppSettings::default();
        settings
            .target_audio
            .insert("launcher.exe".into(), launcher);
        settings.target_audio.insert("game.exe".into(), game);
        let key = crate::settings::target_audio_key(Some("Game.exe"), false).unwrap();
        assert_eq!(
            planned_extras(settings.target_audio.get(&key), false, false),
            vec![ExtraTrackSource::Mic(None)]
        );
    }

    /// Mid-recording on/off (decisions 6 and 7): switching a sound on appends
    /// its track after the existing ones, switching it off keeps the track and
    /// only marks it silent, and switching it on again reuses the same track.
    #[test]
    fn switching_sounds_mid_recording_appends_and_never_removes_a_track() {
        let a = ExtraTrackSource::App("a.exe".into());
        let m = ExtraTrackSource::Mic(None);
        let b = ExtraTrackSource::App("b.exe".into());
        let mut session = vec![a.clone(), m.clone()];
        assert_eq!(
            merge_extras(&mut session, &[a.clone(), m.clone()]),
            [true, true]
        );
        // on: b is new and lands last, even though apps usually precede mics
        assert_eq!(
            merge_extras(&mut session, &[a.clone(), b.clone(), m.clone()]),
            [true, true, true]
        );
        assert_eq!(session, [a.clone(), m.clone(), b.clone()]);
        // off: the track stays, silent
        assert_eq!(
            merge_extras(&mut session, std::slice::from_ref(&m)),
            [false, true, false]
        );
        assert_eq!(session.len(), 3);
        // on again: the same track, no fourth
        assert_eq!(
            merge_extras(&mut session, &[a.clone(), m]),
            [true, true, false]
        );
        assert_eq!(session.len(), 3);
    }

    /// A device pick moves the microphone's track to the new device; a second
    /// microphone wanted alongside still gets its own.
    #[test]
    fn picking_another_microphone_reuses_its_track() {
        let a = ExtraTrackSource::App("a.exe".into());
        let default = ExtraTrackSource::Mic(None);
        let usb = ExtraTrackSource::Mic(Some("usb".into()));
        let mut session = vec![a.clone(), default.clone()];
        assert_eq!(
            merge_extras(&mut session, &[a.clone(), usb.clone()]),
            [true, true]
        );
        assert_eq!(session, [a.clone(), usb.clone()]);
        // back to the default: still the same track
        merge_extras(&mut session, &[a.clone(), default.clone()]);
        assert_eq!(session, [a.clone(), default.clone()]);
        // both wanted: the second one is appended
        assert_eq!(
            merge_extras(&mut session, &[a.clone(), default.clone(), usb.clone()]),
            [true, true, true]
        );
        assert_eq!(session, [a, default, usb]);
    }
}
