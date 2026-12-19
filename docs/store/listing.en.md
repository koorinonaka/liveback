# Microsoft Store listing (English)

The text to paste into Partner Center's Store listing for English (en-us). The feature wording follows the English text of the landing page (`site/index.html`). The structure matches the Japanese listing (`listing.ja.md`), which explains each field's role.

## Product name

Liveback

## Short description

Rewind to a moment ago without stopping the recording. Recording starts when a registered game or app launches, and you can export just the scenes you want to keep as an MP4.

## Description

The Description field is plain text. Paste only what is inside the code block, so the line breaks survive.

```text
Liveback is a Windows 11 recorder that lets you look back while it keeps recording. Rewind the timeline to catch a great play or a scene you missed, without stopping the recording.

Record
• Recording starts when a registered game or app launches.
• Liveback starts at sign-in and stays in the tray, so nothing goes unrecorded.
• It records with your GPU's hardware encoder (H.264, AV1), so your game or work barely feels it.
• Record one app or the entire screen, at 30, 60 or 120 fps.
• Switch between a ring buffer that keeps only the last stretch and unlimited recording that runs until you stop it.
• Record the app's sound and add other apps or your microphone, or record every app's sound.

Look back
• Rewind the timeline without stopping the recording.
• Press Ctrl+Shift+R to add a marker at a moment you want to find again.
• Search your recording history.

Export and keep
• Select a range and export just that part as an MP4.
• Add a comment to a range you keep as a clip.
• Protect the recordings you want to keep.

Privacy
Liveback collects no personal information. Recordings stay on this PC and are never sent anywhere. The Store version makes no network connections, and the Store keeps it up to date.

The interface is in English or Japanese.
```

## Product features (one per line)

The field shows these as a bulleted list, so paste each line without the leading "- ".

- Look back without stopping the recording
- Add a marker with Ctrl+Shift+R
- Starts recording when a registered app launches
- Starts at sign-in and stays in the tray
- GPU hardware encoding (H.264, AV1)
- One app or the entire screen at 30, 60 or 120 fps
- Ring buffer or unlimited recording
- Mix in other apps or your microphone
- Export just the selected range as an MP4
- Clip comments, history search, protected recordings
- No personal information collected, no network connections
- English and Japanese interface

## What's new in this version

Goes into the "What's new in this version" field. Add one line starting with `<version>: ` for every version. After a tag, `.github/workflows/store.yml` reads that version's line and fills it in.

1.3.8: Auto-capture now also records the second window when you launch another copy of a registered app. Fixed auto-capture not starting for a registered app launched while another app is being recorded, black thumbnails for recordings that open on a black screen, and distorted thumbnails for windows that are not 16:9. The recording list, the clip list, review and export also run lighter.

1.3.7: Recording, the recording list, review and export repeat less work and run lighter. AV1 recording on NVIDIA GPUs now uses the fastest encoder setting. Fixed auto-capture recording a dialog shown in front at launch instead of the app's main window, recordings not being restored on the next launch after a crash right after recording started, and other issues.

1.3.6: Recording, the recording list, review and export repeat less work and run lighter. AV1 recording on NVIDIA GPUs now uses the fastest encoder setting. Fixed recordings not being restored on the next launch after a crash right after recording started, along with other fixes.

## Search terms (up to 7)

1. game recorder
2. screen recorder
3. replay
4. instant replay
5. clip
6. capture
7. recording

## Screenshots

Upload the four images in `docs/store/screenshots/en/` (1680×940 each) in this order. To shoot them again, run `.agents/tools/shoot-store.ps1 -Lang en`.
Each one is the product's own screen as captured, not scaled up or composited.
The recorded content is an animation the author wrote (`.agents/tools/scene-target.rs`). No other company's game or app appears on screen.

1. `1-review.png`: Reviewing a scene while it records, with a marker and the export panel
2. `2-history.png`: History in thumbnail view, with a live recording and one with markers
3. `3-clips.png`: Clips, one with a comment
4. `4-settings.png`: Settings > Recording (ring buffer, retention, frame rate)

## Other fields

- Privacy policy URL: https://koorinonaka.github.io/liveback/privacy.html
- Website: https://koorinonaka.github.io/liveback/
- Support contact: https://github.com/koorinonaka/liveback/issues
- Copyright and trademark info: © 2026 koorinonaka
