//! Small shared helpers: logging and file-name timestamps.

use std::fs::File;
use std::io::Write as _;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use std::sync::MutexGuard;

/// Rotate `app.log` to `app.log.old` on startup once it exceeds 5 MB so the log
/// never grows unboundedly.
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

static LOG_FILE: Mutex<Option<File>> = Mutex::new(None);

pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub fn log_file_path() -> std::path::PathBuf {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|h| std::path::PathBuf::from(h).join("Library/Logs/Cuting/app.log"))
            .unwrap_or_else(|| std::env::temp_dir().join("cuting-app.log"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("APPDATA"))
            .map(|d| std::path::PathBuf::from(d).join("Cuting").join("logs").join("app.log"))
            .unwrap_or_else(|| std::env::temp_dir().join("Cuting").join("app.log"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::temp_dir().join("cuting-app.log")
    }
}

fn open_log_file() -> Option<File> {
    let path = log_file_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let _ = std::fs::rename(&path, path.with_extension("log.old"));
    }
    std::fs::OpenOptions::new().create(true).append(true).open(path).ok()
}

pub fn log(args: std::fmt::Arguments) {
    let line = format!("{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"), args);
    eprintln!("{line}");
    let Ok(mut guard) = LOG_FILE.lock() else { return };
    // Reopen if an external cleaner unlinked `~/Library/Logs/Cuting/app.log`
    // while the menu-bar app stayed running.
    if guard.is_none() || !log_file_path().exists() {
        *guard = open_log_file();
    }
    if let Some(file) = guard.as_mut() {
        let _ = writeln!(file, "{line}");
    }
}

/// Timestamp for generated file names, e.g. `2026-11-25 15.30.45`.
pub fn file_stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H.%M.%S").to_string()
}

/// Lock a mutex even if a previous holder panicked, so one bad request can't
/// wedge the whole app.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Ask the platform allocator to return freed empty large blocks (e.g., 5K
/// frame buffers and long-screenshot canvases) to the OS immediately.
pub fn release_unused_memory() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: `zone = null` applies to all zones; `goal = 0` releases all
        // reclaimable empty pages. Standard public API in macOS `<malloc/malloc.h>`.
        unsafe {
            malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Memory::{GetProcessHeap, HeapCompact, HEAP_FLAGS};
        // SAFETY: compacting the default process heap is thread-safe and returns
        // coalesced free blocks to the OS without paging out active code pages.
        unsafe {
            if let Ok(heap) = GetProcessHeap() {
                let _ = HeapCompact(heap, HEAP_FLAGS(0));
            }
        }
    }
}

#[macro_export]
macro_rules! clog {
    ($($arg:tt)*) => { $crate::util::log(format_args!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_unused_memory_is_safe_after_large_alloc() {
        let big = vec![42u8; 16 * 1024 * 1024];
        std::hint::black_box(&big);
        drop(big);
        release_unused_memory();
    }
}
