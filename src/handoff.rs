//! The one thing a second launch has to say to the first (task580): the path
//! of the `.lvb` it was started for.
//!
//! Single-instance is a named mutex plus an auto-reset event, and an event
//! carries no payload -- it can only say "come forward". So the path travels
//! through a file beside `settings.json`, written before the event is signalled
//! and taken (read *and* removed) by the running instance on its next drain
//! tick. Last write wins: two double-clicks in a row are one raise and one
//! load, which is what the user sees anyway.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Beside `settings.json`, so it lands in a folder the app already owns and
/// already creates.
const OPEN_REQUEST_FILE: &str = "open-request.txt";

fn open_request_path(dir: &Path) -> PathBuf {
    dir.join(OPEN_REQUEST_FILE)
}

/// Leaves `path` for the running instance to pick up. The caller signals the
/// activation event *after* this returns, so a request never arrives before the
/// file it names.
pub fn write_open_request(dir: &Path, path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    write_request(&open_request_path(dir), path.to_string_lossy().as_bytes())
}

/// Through a temp file and a rename (t261101-23dd): a plain `fs::write`
/// truncates first, and a reader landing in that gap took an empty file and
/// removed it, losing the request.
fn write_request(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temp = private_request_path(path, "tmp");
    crate::ring_buffer::store::write_atomic(path, &temp, |file| {
        std::io::Write::write_all(file, bytes)
    })
}

fn private_request_path(path: &Path, suffix: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut private = path.as_os_str().to_owned();
    private.push(format!(".{}-{seq}.{suffix}", std::process::id()));
    PathBuf::from(private)
}

/// The pending request, if any -- read and removed in one go, so a stale file
/// from a crashed launch can only ever be acted on once.
pub fn take_open_request(dir: &Path) -> Option<PathBuf> {
    take_request(&open_request_path(dir)).map(PathBuf::from)
}

/// Claim the request before reading it so cleanup only touches that copy.
fn take_request(path: &Path) -> Option<String> {
    take_request_after_read(path, || {})
}

fn take_request_after_read(path: &Path, after_read: impl FnOnce()) -> Option<String> {
    let claimed = private_request_path(path, "take");
    std::fs::rename(path, &claimed).ok()?;
    let contents = std::fs::read_to_string(&claimed);
    after_read();
    let Ok(contents) = contents else {
        restore_unreadable_request(&claimed, path);
        return None;
    };
    let _ = std::fs::remove_file(claimed);
    let trimmed = contents.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn restore_unreadable_request(claimed: &Path, path: &Path) {
    use windows::core::{HRESULT, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};

    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Ok(dir) = std::fs::canonicalize(parent) else {
        return;
    };
    let source = HSTRING::from(dir.join(claimed.file_name().unwrap()).as_os_str());
    let target = HSTRING::from(dir.join(path.file_name().unwrap()).as_os_str());
    // SAFETY: Both HSTRINGs are NUL-terminated and live through the call.
    // Zero flags preserve any newer request already published at the target.
    let result = unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    };
    if result.is_err_and(|error| {
        [ERROR_FILE_EXISTS, ERROR_ALREADY_EXISTS]
            .iter()
            .any(|code| error.code() == HRESULT::from_win32(code.0))
    }) {
        let _ = std::fs::remove_file(claimed);
    }
}

/// Beside `open-request.txt` and deliberately *not* it (task3750): a control
/// command must not be mistaken for a double-clicked `.lvb`, and the two are
/// drained differently -- the open request only when the running instance was
/// told to come forward, this one on every tick, because raising the window
/// for each command would wreck the very screen state a sweep is inspecting.
const CONTROL_REQUEST_FILE: &str = "control-request.txt";

/// Where a control request lands. Public so the sending half can print the
/// absolute path it wrote: sender and receiver have to be looking at the same
/// filesystem view, and a sandboxed shell whose `%APPDATA%` is shadowed cannot
/// tell from the inside which copy it hit (task3720).
pub fn control_request_path(dir: &Path) -> PathBuf {
    dir.join(CONTROL_REQUEST_FILE)
}

/// Leaves one command line for the running instance. Last write wins and no
/// event is signalled -- the receiver is already polling, and signalling is
/// what raises the window.
pub fn write_control_request(dir: &Path, command: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    write_request(&control_request_path(dir), command.as_bytes())
}

/// The pending control command, read and removed in one go -- same shape as
/// [`take_open_request`], so a command left behind by a crash is acted on at
/// most once.
pub fn take_control_request(dir: &Path) -> Option<String> {
    take_request(&control_request_path(dir))
}

/// The folder the two halves agree on: the one holding `settings.json`.
pub fn request_directory() -> Option<PathBuf> {
    crate::settings::default_path()?
        .parent()
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taking_an_open_request_keeps_the_next_publication() {
        let dir = std::env::temp_dir().join(format!("livia-handoff-next-{}", std::process::id()));
        let wanted = Path::new(r"D:\recordings\first.lvb");
        let next = Path::new(r"D:\recordings\next.lvb");
        write_open_request(&dir, wanted).expect("first publication");

        let first = take_request_after_read(&open_request_path(&dir), || {
            write_open_request(&dir, next).expect("next publication");
        });
        let second = take_open_request(&dir);
        let empty = take_open_request(&dir);
        std::fs::remove_dir_all(&dir).expect("cleanup");

        assert_eq!(first.map(PathBuf::from).as_deref(), Some(wanted));
        assert_eq!(second.as_deref(), Some(next));
        assert!(empty.is_none());
    }

    #[test]
    fn an_open_request_survives_the_trip_and_is_taken_exactly_once() {
        let dir = std::env::temp_dir().join(format!("livia-handoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            take_open_request(&dir).is_none(),
            "no request means nothing to open, not an empty path"
        );

        let wanted = Path::new(r"D:\somewhere else\capture-0000.lvb");
        write_open_request(&dir, Path::new(r"D:\somewhere else\superseded.lvb"))
            .expect("first write");
        write_open_request(&dir, wanted).expect("write");
        assert_eq!(take_open_request(&dir).as_deref(), Some(wanted));
        assert!(
            take_open_request(&dir).is_none(),
            "taking it removes it, so a raise-only launch never re-opens the last file"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// t261101-23dd: a request that cannot be read (here bytes that are not
    /// UTF-8) is left in place, not removed unread -- removing it is how a
    /// command caught mid-write used to vanish. Not a directory or a locked
    /// file: `remove_file` fails on those anyway, so they pass either way.
    #[test]
    fn a_request_that_cannot_be_read_is_not_removed() {
        let dir = std::env::temp_dir().join(format!("livia-unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(control_request_path(&dir), [0xff, 0xfe, 0x00]).expect("write");

        assert!(take_control_request(&dir).is_none());
        assert!(
            control_request_path(&dir).exists(),
            "an unreadable request must survive the take"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_request_does_not_replace_a_newer_publication() {
        let dir =
            std::env::temp_dir().join(format!("livia-handoff-invalid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = control_request_path(&dir);
        std::fs::write(&path, [0xff]).expect("invalid publication");

        let invalid = take_request_after_read(&path, || {
            write_control_request(&dir, "range 12 34.5").expect("newer publication");
        });
        let next = take_control_request(&dir);
        let empty = take_control_request(&dir);
        let files = std::fs::read_dir(&dir).expect("read dir").count();
        std::fs::remove_dir_all(&dir).expect("cleanup");

        assert!(invalid.is_none());
        assert_eq!(next.as_deref(), Some("range 12 34.5"));
        assert!(empty.is_none());
        assert_eq!(files, 0);
    }

    #[test]
    fn a_control_request_survives_the_trip_and_is_taken_exactly_once() {
        let dir = std::env::temp_dir().join(format!("livia-control-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            take_control_request(&dir).is_none(),
            "no request means nothing to do, not an empty command"
        );

        write_control_request(&dir, "range 12 34.5").expect("write");
        assert_eq!(take_control_request(&dir).as_deref(), Some("range 12 34.5"));
        assert!(
            take_control_request(&dir).is_none(),
            "taking it removes it, so one command is never run twice"
        );

        // The two requests share a folder and must not share a file: a control
        // command that arrived as an open request would raise the window, and
        // a double-clicked `.lvb` read as a command would be a refusal line.
        let wanted = Path::new(r"D:\somewhere else\capture-0000.lvb");
        write_open_request(&dir, Path::new(r"D:\somewhere else\superseded.lvb"))
            .expect("first write");
        write_open_request(&dir, wanted).expect("write");
        write_control_request(&dir, "clip かぶらないこと").expect("write");
        assert_eq!(take_open_request(&dir).as_deref(), Some(wanted));
        assert_eq!(
            take_control_request(&dir).as_deref(),
            Some("clip かぶらないこと"),
            "taking the open request must not consume the control one"
        );
        assert_ne!(
            control_request_path(&dir),
            open_request_path(&dir),
            "two requests, two files"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
