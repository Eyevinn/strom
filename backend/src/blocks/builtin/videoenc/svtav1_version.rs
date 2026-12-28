//! The version of the SVT-AV1 library that `svtav1enc` loaded.
//!
//! The live settings depend on it: SVT-AV1 4.x deadlocks with
//! `hierarchical-levels=2` under load, and 3.x and older refuse 1 (#1252). The
//! library exports `svt_av1_get_version()`; the plugin's dependencies are not
//! in the global symbol table, so on Unix the symbol is looked up through the
//! plugin file, which is already loaded (`RTLD_NOLOAD`: never load anything).
//! No version is ever an error: the caller falls back to the setting every
//! release accepts.

use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::OnceLock;
use tracing::{debug, info};

/// `(major, minor, patch)` of an SVT-AV1 release.
pub(super) type SvtAv1Version = (u32, u32, u32);

/// Parse the string `svt_av1_get_version()` returns: `v2.3.0`, `3.0.2`,
/// `v4.2.0-12-gabcdef0`. Anything that does not start with `major.minor` is
/// `None`, such as the bare commit hash some Windows builds report
/// (`5162dfb`).
pub(super) fn parse_svtav1_version(text: &str) -> Option<SvtAv1Version> {
    let text = text.trim();
    let text = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    let end = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let mut parts = text[..end].split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    // A missing patch number is 0; a present but empty or oversized one is
    // not a version.
    let patch = match parts.next() {
        None => 0,
        Some(p) => p.parse().ok()?,
    };
    Some((major, minor, patch))
}

/// The version of the library behind `encoder` (an `svtav1enc`), read once.
/// `None` when it cannot be determined; the value is cached for the process.
pub(super) fn svtav1_library_version(encoder: &gst::Element) -> Option<SvtAv1Version> {
    static VERSION: OnceLock<Option<SvtAv1Version>> = OnceLock::new();
    *VERSION.get_or_init(|| {
        let plugin_file = encoder
            .factory()
            .and_then(|factory| factory.plugin())
            .and_then(|plugin| plugin.filename());
        let text = read_version_text(plugin_file.as_deref());
        let version = text.as_deref().and_then(parse_svtav1_version);
        match (&text, version) {
            (_, Some((major, minor, patch))) => {
                info!("SVT-AV1 library version {major}.{minor}.{patch}");
            }
            (Some(text), None) => debug!("SVT-AV1 version {text:?} is not major.minor.patch"),
            (None, None) => debug!("SVT-AV1 version could not be read"),
        }
        version
    })
}

/// Call `const char *svt_av1_get_version(void)` at `addr` and copy the string.
///
/// # Safety
/// `addr` must be the address of `svt_av1_get_version` in a library that stays
/// loaded for the duration of the call.
#[cfg(any(unix, windows))]
unsafe fn call_version_fn(addr: *mut std::ffi::c_void) -> Option<String> {
    type VersionFn = unsafe extern "C" fn() -> *const std::ffi::c_char;
    // SAFETY: the caller guarantees `addr` is that function, whose C
    // signature is `const char *(void)`.
    let func = unsafe { std::mem::transmute::<*mut std::ffi::c_void, VersionFn>(addr) };
    // SAFETY: the function takes no arguments.
    let ptr = unsafe { func() };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: a non-null result is a NUL-terminated static string; it is
    // copied before the caller can unload the library.
    let text = unsafe { std::ffi::CStr::from_ptr(ptr) };
    Some(text.to_string_lossy().into_owned())
}

#[cfg(unix)]
fn read_version_text(plugin_file: Option<&std::path::Path>) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;

    let symbol = std::ffi::CString::new("svt_av1_get_version").ok()?;

    if let Some(path) = plugin_file {
        let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `cpath` is a valid NUL-terminated string. RTLD_NOLOAD only
        // returns a handle if the file is already loaded, otherwise NULL; it
        // never loads or runs a library.
        let handle = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD) };
        if !handle.is_null() {
            // SAFETY: `handle` is a live handle and `symbol` is a valid
            // C string. dlsym on a handle searches the library and its
            // dependencies, where libSvtAv1Enc is.
            let addr = unsafe { libc::dlsym(handle, symbol.as_ptr()) };
            let text = if addr.is_null() {
                None
            } else {
                // SAFETY: the symbol is `svt_av1_get_version`, and `handle`
                // keeps the library loaded until the dlclose below.
                unsafe { call_version_fn(addr) }
            };
            // SAFETY: `handle` came from dlopen above and is closed once. This
            // drops only the reference just taken; the plugin stays loaded.
            unsafe { libc::dlclose(handle) };
            if text.is_some() {
                return text;
            }
        }
    }

    // The library may be in the global symbol table (linked into the binary,
    // or loaded with RTLD_GLOBAL).
    // SAFETY: `symbol` is a valid C string; RTLD_DEFAULT only reads the global
    // table.
    let addr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr()) };
    if addr.is_null() {
        return None;
    }
    // SAFETY: the symbol is `svt_av1_get_version` in a loaded library.
    unsafe { call_version_fn(addr) }
}

#[cfg(windows)]
fn read_version_text(_plugin_file: Option<&std::path::Path>) -> Option<String> {
    // Every loaded module is asked for the export, as for the GStreamer RTP
    // symbols.
    let addr = crate::gst::rtp_hdrext::lookup("svt_av1_get_version")?;
    // SAFETY: the symbol is `svt_av1_get_version` in a loaded module.
    unsafe { call_version_fn(addr) }
}

#[cfg(not(any(unix, windows)))]
fn read_version_text(_plugin_file: Option<&std::path::Path>) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_strings() {
        assert_eq!(parse_svtav1_version("v2.3.0"), Some((2, 3, 0)));
        assert_eq!(parse_svtav1_version("3.0.2"), Some((3, 0, 2)));
        assert_eq!(parse_svtav1_version("v4.2.0"), Some((4, 2, 0)));
        assert_eq!(parse_svtav1_version("  V4.10.1\n"), Some((4, 10, 1)));
    }

    #[test]
    fn parses_describe_suffix_and_missing_patch() {
        assert_eq!(parse_svtav1_version("v4.0.1-12-gabcdef0"), Some((4, 0, 1)));
        assert_eq!(parse_svtav1_version("v4.0"), Some((4, 0, 0)));
    }

    #[test]
    fn unparseable_versions_are_none() {
        // A bare commit hash, as the Windows build reports (#1252).
        assert_eq!(parse_svtav1_version("5162dfb"), None);
        assert_eq!(parse_svtav1_version("SVT-AV1 lib 5162dfb"), None);
        assert_eq!(parse_svtav1_version("v4"), None);
        assert_eq!(parse_svtav1_version("4."), None);
        assert_eq!(parse_svtav1_version("v.3"), None);
        assert_eq!(parse_svtav1_version("4.x.1"), None);
        assert_eq!(parse_svtav1_version("99999999999.1.0"), None);
        assert_eq!(parse_svtav1_version(""), None);
    }
}
