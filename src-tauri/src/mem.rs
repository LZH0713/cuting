//! Large pixel buffer backed by OS virtual-memory pages (`mmap` on macOS,
//! `VirtualAlloc` on Windows).
//!
//! Why not plain `Vec<u8>`? Multi-megabyte buffers (5K display frames, pinned
//! screenshots, stitched long-screenshot canvases) can linger in allocator
//! caches (`xzone malloc` on macOS 15+, CRT heap segments on Windows), leaving
//! 100–200 MB of dirty footprint after every screenshot or closed pin. Direct
//! virtual page allocations return 100% of physical pages to the OS kernel the
//! moment the buffer drops.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::ptr::{self, NonNull};

/// Threshold above which buffers use direct OS virtual memory instead of the
/// system allocator. Keeps small test buffers and thumbnails cheap while
/// routing every real display frame, pin, and PNG decode buffer through OS pages.
const MMAP_THRESHOLD: usize = 256 * 1024;

#[cfg(unix)]
mod os_vm {
    use std::ptr;

    const PROT_READ: i32 = 0x01;
    const PROT_WRITE: i32 = 0x02;
    const MAP_PRIVATE: i32 = 0x0002;
    #[cfg(target_os = "macos")]
    const MAP_ANON: i32 = 0x1000;
    #[cfg(not(target_os = "macos"))]
    const MAP_ANON: i32 = 0x0020;
    const MAP_FAILED: *mut std::ffi::c_void = !0usize as *mut std::ffi::c_void;

    unsafe extern "C" {
        fn mmap(
            addr: *mut std::ffi::c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: i64,
        ) -> *mut std::ffi::c_void;
        fn munmap(addr: *mut std::ffi::c_void, len: usize) -> i32;
    }

    pub unsafe fn alloc_zeroed(cap: usize) -> Option<ptr::NonNull<u8>> {
        // SAFETY: anonymous private read-write mapping; kernel hands back zeroed pages.
        let raw = unsafe { mmap(ptr::null_mut(), cap, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0) };
        if raw == MAP_FAILED || raw.is_null() {
            None
        } else {
            ptr::NonNull::new(raw.cast::<u8>())
        }
    }

    pub unsafe fn free(ptr: ptr::NonNull<u8>, cap: usize) {
        // SAFETY: `ptr` came from `mmap` with length `cap` and is unmapped exactly once.
        unsafe {
            munmap(ptr.as_ptr().cast(), cap);
        }
    }
}

#[cfg(windows)]
mod os_vm {
    use std::ptr;
    use windows::Win32::System::Memory::{
        VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
    };

    pub unsafe fn alloc_zeroed(cap: usize) -> Option<ptr::NonNull<u8>> {
        // SAFETY: `VirtualAlloc` with `MEM_COMMIT | MEM_RESERVE` returns zero-initialized pages.
        let raw = unsafe { VirtualAlloc(None, cap, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        ptr::NonNull::new(raw.cast::<u8>())
    }

    pub unsafe fn free(ptr: ptr::NonNull<u8>, _cap: usize) {
        // SAFETY: `ptr` came from `VirtualAlloc` and `dwSize = 0` with `MEM_RELEASE` frees the entire region.
        unsafe {
            let _ = VirtualFree(ptr.as_ptr().cast(), 0, MEM_RELEASE);
        }
    }
}

enum Storage {
    Heap(Vec<u8>),
    Mmap { ptr: NonNull<u8>, len: usize, cap: usize },
}

// SAFETY: `PixelBuf` uniquely owns its `mmap` region and exposes it only
// through Rust's standard `&self` / `&mut self` aliasing rules, just like `Vec<u8>`.
unsafe impl Send for Storage {}
unsafe impl Sync for Storage {}

impl Drop for Storage {
    fn drop(&mut self) {
        if let Storage::Mmap { ptr, cap, .. } = *self {
            if cap > 0 {
                // SAFETY: `ptr` came from `os_vm::alloc_zeroed(cap)` and is freed exactly once.
                unsafe {
                    os_vm::free(ptr, cap);
                }
            }
        }
    }
}

/// Contiguous byte buffer for RGBA8 images that immediately returns large
/// allocations to macOS on drop.
pub struct PixelBuf {
    storage: Storage,
}

impl PixelBuf {
    pub fn empty() -> Self {
        Self { storage: Storage::Heap(Vec::new()) }
    }

    /// Allocate `len` zeroed bytes (`mmap` when `len >= MMAP_THRESHOLD`).
    pub fn zeroed(len: usize) -> Self {
        if len < MMAP_THRESHOLD {
            return Self { storage: Storage::Heap(vec![0u8; len]) };
        }
        Self::alloc_mmap(len, len)
    }

    fn alloc_mmap(len: usize, cap: usize) -> Self {
        let cap = cap.max(len).max(MMAP_THRESHOLD);
        // SAFETY: OS virtual allocation returns zero-initialized pages.
        let Some(ptr) = (unsafe { os_vm::alloc_zeroed(cap) }) else {
            // Extreme fallback: fall back to heap rather than aborting.
            let mut v = vec![0u8; len];
            v.reserve(cap.saturating_sub(len));
            return Self { storage: Storage::Heap(v) };
        };
        Self { storage: Storage::Mmap { ptr, len, cap } }
    }

    pub fn from_slice(src: &[u8]) -> Self {
        let mut out = Self::zeroed(src.len());
        out.copy_from_slice(src);
        out
    }

    /// Take ownership of `vec`, migrating it to `mmap` if it is large so its
    /// heap backing can be freed right away rather than held by `PixelBuf`.
    pub fn from_vec(vec: Vec<u8>) -> Self {
        if vec.len() < MMAP_THRESHOLD {
            Self { storage: Storage::Heap(vec) }
        } else {
            Self::from_slice(&vec)
        }
    }

    pub fn len(&self) -> usize {
        match &self.storage {
            Storage::Heap(v) => v.len(),
            Storage::Mmap { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn as_slice(&self) -> &[u8] {
        match &self.storage {
            Storage::Heap(v) => v.as_slice(),
            Storage::Mmap { ptr, len, .. } => {
                // SAFETY: `ptr` is valid for `len <= cap` initialized bytes.
                unsafe { std::slice::from_raw_parts(ptr.as_ptr(), *len) }
            }
        }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        match &mut self.storage {
            Storage::Heap(v) => v.as_mut_slice(),
            Storage::Mmap { ptr, len, .. } => {
                // SAFETY: `&mut self` guarantees exclusive access to `len <= cap` bytes.
                unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), *len) }
            }
        }
    }

    /// Append `extra` bytes (used by `scroll::Stitched`), growing exponentially
    /// in `mmap` space once above `MMAP_THRESHOLD` and immediately unmapping
    /// the old mapping.
    pub fn extend_from_slice(&mut self, extra: &[u8]) {
        if extra.is_empty() {
            return;
        }
        let old_len = self.len();
        let new_len = old_len + extra.len();
        match &mut self.storage {
            Storage::Heap(v) if new_len < MMAP_THRESHOLD => {
                v.extend_from_slice(extra);
                return;
            }
            Storage::Mmap { ptr, len, cap } if new_len <= *cap => {
                // SAFETY: `old_len + extra.len() <= cap` and non-overlapping.
                unsafe {
                    ptr::copy_nonoverlapping(extra.as_ptr(), ptr.as_ptr().add(old_len), extra.len());
                }
                *len = new_len;
                return;
            }
            _ => {}
        }
        let next_cap = new_len.max(old_len.saturating_mul(2)).max(MMAP_THRESHOLD);
        let mut next = Self::alloc_mmap(new_len, next_cap);
        next[..old_len].copy_from_slice(self.as_slice());
        next[old_len..].copy_from_slice(extra);
        *self = next;
    }

    /// Truncate logical length (e.g. PNG decoder returning fewer bytes than
    /// `output_buffer_size`). Never reallocates.
    pub fn truncate(&mut self, new_len: usize) {
        match &mut self.storage {
            Storage::Heap(v) => v.truncate(new_len),
            Storage::Mmap { len, .. } => {
                if new_len < *len {
                    *len = new_len;
                }
            }
        }
    }

    #[cfg(test)]
    fn is_mmap(&self) -> bool {
        matches!(self.storage, Storage::Mmap { .. })
    }
}

impl Default for PixelBuf {
    fn default() -> Self {
        Self::empty()
    }
}

impl From<Vec<u8>> for PixelBuf {
    fn from(v: Vec<u8>) -> Self {
        Self::from_vec(v)
    }
}

impl Clone for PixelBuf {
    fn clone(&self) -> Self {
        Self::from_slice(self.as_slice())
    }
}

impl Deref for PixelBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl DerefMut for PixelBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

impl AsRef<[u8]> for PixelBuf {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for PixelBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq<[u8]> for PixelBuf {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_slice() == other
    }
}

impl PartialEq<Vec<u8>> for PixelBuf {
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl fmt::Debug for PixelBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PixelBuf").field("len", &self.len()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_uses_heap_and_large_uses_mmap() {
        let small = PixelBuf::zeroed(1024);
        assert!(!small.is_mmap());
        assert_eq!(small.len(), 1024);

        let mut large = PixelBuf::zeroed(512 * 1024);
        assert!(large.is_mmap());
        assert_eq!(large.len(), 512 * 1024);
        large[0] = 42;
        large[512 * 1024 - 1] = 99;
        assert_eq!(large[0], 42);
        assert_eq!(large[512 * 1024 - 1], 99);
    }

    #[test]
    fn extend_promotes_to_mmap_and_preserves_bytes() {
        let mut buf = PixelBuf::from_slice(&[1, 2, 3, 4]);
        assert!(!buf.is_mmap());
        let chunk = vec![7u8; 300 * 1024];
        buf.extend_from_slice(&chunk);
        assert!(buf.is_mmap());
        assert_eq!(buf.len(), 4 + 300 * 1024);
        assert_eq!(&buf[0..4], &[1, 2, 3, 4]);
        assert_eq!(buf[4], 7);
        assert_eq!(buf[buf.len() - 1], 7);
        // Second append stays in-place inside capacity.
        buf.extend_from_slice(&[9, 8]);
        assert_eq!(&buf[buf.len() - 2..], &[9, 8]);
        buf.truncate(6);
        assert_eq!(buf.len(), 6);
        assert_eq!(&buf[..], &[1, 2, 3, 4, 7, 7]);
    }
}
