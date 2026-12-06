//! Media Foundation's plain functions, loaded at run time
//!
//! The program must not import `mfplat.dll`. Windows N and KN without the
//! Media Feature Pack have no such DLL, and Windows refuses to start a
//! program that imports a DLL it doesn't have: the user would get an
//! error box instead of AAC from the other decoders. So the four `MF*`
//! functions used are looked up here, with `GetProcAddress`.
//!
//! **Nothing else may call one of the `windows` crate's own `MF*`
//! functions**: each of those imports `mfplat.dll`. COM methods (the
//! `IMF*` interfaces) and `CoCreateInstance` (from `ole32.dll`, which
//! every Windows has) are fine. A test reads the program's imports to
//! make sure.
//!
//! Every use of the `windows` crate stays in this folder, so that a newer
//! version of it changes these files only.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::OnceLock;

use windows::core::{s, w, Interface, HRESULT};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFMediaType, IMFSample, MFSTARTUP_LITE, MF_VERSION,
};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

type Startup = unsafe extern "system" fn(version: u32, flags: u32) -> HRESULT;
type Create = unsafe extern "system" fn(object: *mut *mut c_void) -> HRESULT;
type CreateBuffer = unsafe extern "system" fn(max_length: u32, buffer: *mut *mut c_void) -> HRESULT;

/// Media Foundation, started for the life of the program
pub(crate) struct Mf {
    create_media_type: Create,
    create_sample: Create,
    create_memory_buffer: CreateBuffer,
}

impl Mf {
    /// Loads `mfplat.dll` from the system folder, starts Media Foundation
    /// and keeps the program's multithreaded apartment (MTA) up.
    ///
    /// `MFShutdown` is never called: Media Foundation stays started for as
    /// long as the program runs, as libfdk-aac stays loaded. Stopping it
    /// at exit while another thread may still decode is the bigger risk.
    pub(super) fn start() -> Result<Self, String> {
        // SAFETY: the system's own DLL, from the system folder only
        let library =
            unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|error| format!("no mfplat.dll: {error}"))?;
        // (The DLL is never unloaded: the functions below stay valid)

        // SAFETY: each name is looked up in that DLL, and cast to the
        // signature Microsoft's headers give it (`mfapi.h`)
        let (startup, create_media_type, create_sample, create_memory_buffer) = unsafe {
            let find = |name| GetProcAddress(library, name);
            let (Some(startup), Some(media_type), Some(sample), Some(buffer)) = (
                find(s!("MFStartup")),
                find(s!("MFCreateMediaType")),
                find(s!("MFCreateSample")),
                find(s!("MFCreateMemoryBuffer")),
            ) else {
                return Err("mfplat.dll lacks a function".to_string());
            };
            type Found = unsafe extern "system" fn() -> isize;
            (
                std::mem::transmute::<Found, Startup>(startup),
                std::mem::transmute::<Found, Create>(media_type),
                std::mem::transmute::<Found, Create>(sample),
                std::mem::transmute::<Found, CreateBuffer>(buffer),
            )
        };

        // LITE: no sockets. E_NOTIMPL here means no Media Foundation.
        // SAFETY: a plain call, from an ordinary thread
        unsafe { startup(MF_VERSION, MFSTARTUP_LITE) }
            .ok()
            .map_err(|error| format!("MFStartup: {error}"))?;

        // The decoder is a free-threaded COM object, for the MTA. While the
        // MTA is kept up, a thread that never set up COM (ours: the probe
        // and decode threads) is in it, implicitly, and can use the
        // decoder with no `CoInitializeEx` of its own. The cookie is
        // dropped: the MTA stays up until the program ends.
        // SAFETY: a plain call
        unsafe { CoIncrementMTAUsage() }
            .map_err(|error| format!("CoIncrementMTAUsage: {error}"))?;

        Ok(Self {
            create_media_type,
            create_sample,
            create_memory_buffer,
        })
    }

    /// `MFCreateMediaType`
    pub(super) fn media_type(&self) -> windows::core::Result<IMFMediaType> {
        let mut raw = null_mut();
        // SAFETY: on success the function gives a new reference, which
        // `from_raw` takes over
        unsafe {
            (self.create_media_type)(&mut raw).ok()?;
            Ok(IMFMediaType::from_raw(raw))
        }
    }

    /// `MFCreateSample`
    pub(super) fn sample(&self) -> windows::core::Result<IMFSample> {
        let mut raw = null_mut();
        // SAFETY: as above
        unsafe {
            (self.create_sample)(&mut raw).ok()?;
            Ok(IMFSample::from_raw(raw))
        }
    }

    /// `MFCreateMemoryBuffer`
    pub(super) fn memory_buffer(&self, max_length: u32) -> windows::core::Result<IMFMediaBuffer> {
        let mut raw = null_mut();
        // SAFETY: as above
        unsafe {
            (self.create_memory_buffer)(max_length, &mut raw).ok()?;
            Ok(IMFMediaBuffer::from_raw(raw))
        }
    }
}

/// Media Foundation, if this Windows has it: started by the first call.
/// Says in the log why not.
pub(super) fn media_foundation() -> Option<&'static Mf> {
    static MF: OnceLock<Option<Mf>> = OnceLock::new();
    MF.get_or_init(|| match Mf::start() {
        Ok(mf) => Some(mf),
        Err(error) => {
            log::debug!("Media Foundation: {error}");
            None
        }
    })
    .as_ref()
}

#[cfg(test)]
pub(super) mod imports {
    //! The DLLs a program imports, read from its PE import directory

    /// The names of the DLLs the program at `exe` imports, lower case:
    /// its import directory and its delay-load one
    pub(crate) fn of(exe: &[u8]) -> Option<Vec<String>> {
        let u16_at = |at: usize| Some(u16::from_le_bytes(exe.get(at..at + 2)?.try_into().ok()?));
        let u32_at = |at: usize| Some(u32::from_le_bytes(exe.get(at..at + 4)?.try_into().ok()?));
        let pe = u32_at(0x3C)? as usize;
        if exe.get(pe..pe + 4)? != b"PE\0\0" {
            return None;
        }
        let coff = pe + 4;
        let sections = u16_at(coff + 2)? as usize;
        let optional = coff + 20;
        let optional_size = u16_at(coff + 16)? as usize;
        // The data directories: after 96 bytes of PE32, 112 of PE32+
        let directories = optional
            + match u16_at(optional)? {
                0x10B => 96,
                0x20B => 112,
                _ => return None,
            };
        let section_table = optional + optional_size;
        // A virtual address in the file
        let offset = |rva: u32| -> Option<usize> {
            (0..sections).find_map(|n| {
                let at = section_table + n * 40;
                let (size, address, raw) = (u32_at(at + 8)?, u32_at(at + 12)?, u32_at(at + 20)?);
                (address..address + size)
                    .contains(&rva)
                    .then(|| (rva - address + raw) as usize)
            })
        };
        let name_at = |rva: u32| -> Option<String> {
            let at = offset(rva)?;
            let len = exe.get(at..)?.iter().position(|&b| b == 0)?;
            Some(String::from_utf8_lossy(&exe[at..at + len]).to_ascii_lowercase())
        };

        let mut names = Vec::new();
        // (directory, size of an entry, where its name is in an entry)
        for (directory, entry_size, name_field) in [(1, 20, 12), (13, 32, 4)] {
            let rva = u32_at(directories + directory * 8)?;
            if rva == 0 {
                continue;
            }
            let mut at = offset(rva)?;
            loop {
                let name = u32_at(at + name_field)?;
                if name == 0 {
                    break;
                }
                names.push(name_at(name)?);
                at += entry_size;
            }
        }
        Some(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `dll` (lower case) is one that only Windows with Media
    /// Foundation has: `mfplat.dll`, `mf.dll`, `mfreadwrite.dll` and the
    /// rest of the `mf*` family, the renderer and the decoder itself. As
    /// `packaging/windows/imports.ps1` has it.
    fn is_media_foundation(dll: &str) -> bool {
        dll.starts_with("mf") || dll == "evr.dll" || dll == "msauddecmft.dll"
    }

    #[test]
    fn the_program_does_not_import_media_foundation() {
        let exe = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let names = imports::of(&exe).expect("the test program's imports");
        // The reader works: every Windows program imports kernel32
        assert!(names.iter().any(|name| name == "kernel32.dll"), "{names:?}");
        let found: Vec<_> = names
            .iter()
            .filter(|dll| is_media_foundation(dll))
            .collect();
        assert!(
            found.is_empty(),
            "the program imports {found:?}: Windows N without the Media Feature Pack would not start it"
        );
    }

    #[test]
    fn media_foundations_dlls_are_told_from_the_others() {
        for dll in ["mfplat.dll", "mf.dll", "mfreadwrite.dll", "mfcore.dll"] {
            assert!(is_media_foundation(dll), "{dll}");
        }
        assert!(is_media_foundation("evr.dll") && is_media_foundation("msauddecmft.dll"));
        for dll in ["kernel32.dll", "ole32.dll", "combase.dll", "winmm.dll"] {
            assert!(!is_media_foundation(dll), "{dll}");
        }
    }

    #[test]
    fn a_program_that_imports_media_foundation_is_caught() {
        // Windows' own media player process imports mfplat.dll
        let windir = std::env::var("windir").unwrap_or_else(|_| r"C:\Windows".to_string());
        let path = std::path::Path::new(&windir).join(r"System32\mfpmp.exe");
        let Ok(exe) = std::fs::read(&path) else {
            // (Not a skip that CI fails on: the reader is checked on the
            // test program itself too)
            eprintln!("note: no {} to check the import reader on", path.display());
            return;
        };
        let names = imports::of(&exe).expect("mfpmp.exe's imports");
        assert!(names.iter().any(|name| name == "mfplat.dll"), "{names:?}");
        assert!(names.iter().any(|name| is_media_foundation(name)));
    }

    #[test]
    fn media_foundation_starts_once() {
        let first = media_foundation().map(|mf| mf as *const Mf);
        assert_eq!(first, media_foundation().map(|mf| mf as *const Mf));
    }
}
