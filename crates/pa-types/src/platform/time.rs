//! Local wall-clock helpers: a safe wrapper over POSIX `localtime_r`,
//! with a windows-gnu fall-through that reports no local offset. Lives in
//! pa-types alongside the other cross-platform `unsafe` wrappers, so the
//! workspace's `unsafe_code = "forbid"` policy stays in force everywhere
//! else.

/// Resolve the host's local-time offset (in seconds east of UTC) and the
/// short timezone name (e.g. `CET`) for the given UTC unix seconds.
/// Returns `None` when the host cannot compute a local breakdown (a
/// non-POSIX target, or a failing `localtime_r`).
#[cfg(unix)]
#[must_use]
pub fn local_offset_and_name(unix_secs: i64) -> Option<(i32, String)> {
    // SAFETY: `tm` is zero-initialised before the call, matching
    // POSIX's requirement; `localtime_r` writes the full struct on
    // success; `tm_zone` points at libc-managed static storage, read as
    // a nul-terminated string before the local borrow ends.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let t: libc::time_t = unix_secs as libc::time_t;
        if libc::localtime_r(&raw const t, &raw mut tm).is_null() {
            return None;
        }
        let name = if tm.tm_zone.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(tm.tm_zone)
                .to_string_lossy()
                .into_owned()
        };
        let offset = i32::try_from(tm.tm_gmtoff).unwrap_or(0);
        Some((offset, name))
    }
}

#[cfg(not(unix))]
#[must_use]
pub fn local_offset_and_name(_unix_secs: i64) -> Option<(i32, String)> {
    // windows-gnu has no uniformly stable libc path to tm_gmtoff / tm_zone.
    // The TUI renders UTC in that case; a rebuild without this fallback
    // can be revisited once we commit to a Windows tz crate.
    None
}
