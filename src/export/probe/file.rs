//! File-backed input for Media Foundation's type-only probe.
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex};

use windows::core::{implement, Ref, HRESULT};
use windows::Win32::Foundation::{E_NOTIMPL, E_POINTER, STG_E_READFAULT, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC, STGM_READ,
    STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
};

// Bounds both the speculative reads before a fallback and the work on bad box layouts.
const READ_LIMIT: u64 = 1024 * 1024;
const BOX_LIMIT: usize = 4096;

pub(super) struct ProbeFile {
    file: File,
    length: u64,
    position: u64,
    bytes_read: u64,
    failed: bool,
}

impl ProbeFile {
    pub(super) fn open(path: &Path) -> Option<Arc<Mutex<Self>>> {
        let mut file = File::open(path).ok()?;
        let length = file.metadata().ok()?.len();
        let bytes_read = check_fragments(&mut file, length)?;
        file.rewind().ok()?;
        Some(Arc::new(Mutex::new(Self {
            file,
            length,
            position: 0,
            bytes_read,
            failed: false,
        })))
    }

    pub(super) fn stream(file: &Arc<Mutex<Self>>) -> IStream {
        FileStream(Arc::clone(file)).into()
    }

    pub(super) fn complete(&self) -> Option<u64> {
        (!self.failed).then_some(self.bytes_read)
    }
}

/// Check every top-level box without reading its payload. The legacy repair
/// must run if any fragment crosses the read grid, even after the first GOP.
fn check_fragments(file: &mut File, length: u64) -> Option<u64> {
    let mut offset = 0u64;
    let mut has_moov = false;
    let mut has_moof = false;
    let mut header = [0u8; 8];
    for boxes in 0..BOX_LIMIT {
        if offset == length {
            return (has_moov && has_moof).then_some(boxes as u64 * 8);
        }
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut header).ok()?;
        let size = u64::from(u32::from_be_bytes(header[..4].try_into().ok()?));
        let end = offset.checked_add(size)?;
        if size < 8 || end > length {
            return None;
        }
        match &header[4..] {
            b"moof" => {
                if crate::encoder::mp4_boxes::fragment_crosses_read_boundary(offset, size) {
                    return None;
                }
                has_moof = true;
            }
            b"moov" => has_moov = true,
            b"ftyp" | b"uuid" | b"pdin" | b"mdat" | b"free" => {}
            _ => return None,
        }
        offset = end;
    }
    None
}

#[implement(IStream)]
struct FileStream(Arc<Mutex<ProbeFile>>);

impl ISequentialStream_Impl for FileStream_Impl {
    fn Read(&self, buffer: *mut c_void, count: u32, read: *mut u32) -> HRESULT {
        unsafe {
            if !read.is_null() {
                read.write(0);
            }
        }
        if count == 0 {
            return S_OK;
        }
        if buffer.is_null() {
            return E_POINTER;
        }
        let Ok(mut state) = self.0.lock() else {
            return STG_E_READFAULT;
        };
        let available = state.length.saturating_sub(state.position);
        let requested = u64::from(count).min(available);
        if state.failed || requested > READ_LIMIT - state.bytes_read {
            state.failed = true;
            return STG_E_READFAULT;
        }
        if requested == 0 {
            return S_FALSE;
        }
        // COM supplies a caller-owned out buffer, which can be uninitialized.
        // Initialize only the range passed to std::io::Read.
        let output = unsafe {
            buffer.cast::<u8>().write_bytes(0, requested as usize);
            std::slice::from_raw_parts_mut(buffer.cast::<u8>(), requested as usize)
        };
        match state.file.read(output) {
            Ok(bytes) => {
                state.bytes_read += bytes as u64;
                state.position += bytes as u64;
                unsafe {
                    if !read.is_null() {
                        read.write(bytes as u32);
                    }
                }
                if bytes as u32 == count {
                    S_OK
                } else {
                    S_FALSE
                }
            }
            Err(_) => {
                state.failed = true;
                STG_E_READFAULT
            }
        }
    }

    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        E_NOTIMPL
    }
}

impl IStream_Impl for FileStream_Impl {
    fn Seek(
        &self,
        offset: i64,
        origin: STREAM_SEEK,
        position: *mut u64,
    ) -> windows::core::Result<()> {
        let from = match origin {
            STREAM_SEEK_SET if offset >= 0 => SeekFrom::Start(offset as u64),
            STREAM_SEEK_CUR => SeekFrom::Current(offset),
            STREAM_SEEK_END => SeekFrom::End(offset),
            _ => return Err(STG_E_READFAULT.into()),
        };
        let mut state = self.0.lock().map_err(|_| STG_E_READFAULT)?;
        state.position = state.file.seek(from).map_err(|_| {
            state.failed = true;
            STG_E_READFAULT
        })?;
        if !position.is_null() {
            unsafe { position.write(state.position) };
        }
        Ok(())
    }

    fn Stat(&self, stat: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
        if stat.is_null() {
            return Err(E_POINTER.into());
        }
        let state = self.0.lock().map_err(|_| STG_E_READFAULT)?;
        unsafe {
            stat.write(STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: state.length,
                grfMode: STGM_READ,
                ..Default::default()
            });
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn CopyTo(
        &self,
        _: Ref<'_, IStream>,
        _: u64,
        _: *mut u64,
        _: *mut u64,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probe_cannot_read_past_its_budget() {
        use std::io::Write;

        let directory = crate::test_support::TmpDir::new("export-probe-cap").create();
        let path = directory.join("segment.mp4");
        let mdat_size = 2 * READ_LIMIT as u32;
        let mut file = File::create(&path).unwrap();
        file.write_all(b"\0\0\0\x08moov\0\0\0\x08moof").unwrap();
        file.write_all(&mdat_size.to_be_bytes()).unwrap();
        file.write_all(b"mdat").unwrap();
        file.set_len(u64::from(mdat_size) + 16).unwrap();
        drop(file);

        let file = ProbeFile::open(&path).unwrap();
        let stream = ProbeFile::stream(&file);
        let budget = (READ_LIMIT - 24) as u32;
        let mut output = vec![0u8; budget as usize];
        let mut read = 0;
        unsafe {
            assert_eq!(
                stream.Read(output.as_mut_ptr().cast(), budget, Some(&mut read)),
                S_OK
            );
            assert_eq!(read, budget);
            assert_eq!(
                stream.Read(output.as_mut_ptr().cast(), 1, Some(&mut read)),
                STG_E_READFAULT
            );
            assert_eq!(read, 0);
        }
        let file = file.lock().unwrap();
        assert_eq!(file.bytes_read, READ_LIMIT);
        assert_eq!(file.complete(), None);
    }
}
