//! Giving freed heap memory back to the system (ARCHITECTURE §7), for each platform's allocator.
//!
//! - glibc (Linux): fewer arenas and a fixed mmap threshold ([`tune`]), and `malloc_trim`
//!   ([`trim`]).
//! - macOS: `malloc_zone_pressure_relief` on every zone ([`trim`]); [`tune`] does nothing.
//! - Elsewhere both do nothing.

/// Fewer glibc arenas and an mmap threshold of 1 MiB keep freed memory returnable to the OS.
/// Call it first thing in `main`, before any other thread exists.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn tune() {
    // SAFETY: mallopt only changes allocator tunables; `main` calls this before any other thread
    // exists.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20);
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

/// Nothing to tune for this allocator.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn tune() {}

/// Returns the allocator's free pages to the system.
pub fn trim() {
    lemma_core::heap::trim();
}
