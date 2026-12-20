//! Executable-memory allocation abstraction for the JITs.
//!
//! Unix: `mmap`/`mprotect`/`munmap` (with `MAP_JIT` + the
//! `pthread_jit_write_protect_np` toggle on macOS/aarch64).
//! Windows: direct `kernel32` FFI (`VirtualAlloc`/`VirtualProtect`/
//! `VirtualFree`/`FlushInstructionCache`, no extra crate dependency).
//!
//! All allocation functions return a null pointer on failure instead
//! of a sentinel, so callers map null to their platform fallback.

use std::ptr;

#[cfg(unix)]
use std::ffi::c_void;

#[cfg(windows)]
use std::ffi::c_void;

#[cfg(windows)]
const MEM_COMMIT: u32 = 0x1000;
#[cfg(windows)]
const MEM_RESERVE: u32 = 0x2000;
#[cfg(windows)]
const MEM_RELEASE: u32 = 0x8000;
#[cfg(windows)]
const PAGE_READWRITE: u32 = 0x04;
#[cfg(windows)]
const PAGE_EXECUTE_READ: u32 = 0x20;
#[cfg(windows)]
const PAGE_EXECUTE_READWRITE: u32 = 0x40;

#[cfg(windows)]
unsafe extern "system" {
    fn VirtualAlloc(
        address: *mut c_void,
        size: usize,
        allocation_type: u32,
        protect: u32,
    ) -> *mut c_void;
    fn VirtualProtect(
        address: *mut c_void,
        size: usize,
        new_protect: u32,
        old_protect: *mut u32,
    ) -> i32;
    fn VirtualFree(address: *mut c_void, size: usize, free_type: u32) -> i32;
    fn FlushInstructionCache(
        process: *mut c_void,
        base_address: *const c_void,
        length: usize,
    ) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn GetSystemInfo(system_info: *mut u8);
}

/// OS page size (>= 4096). Windows `VirtualAlloc` commits at page
/// granularity and reserves at 64 KiB granularity internally, so
/// page-rounded sizes work there as-is.
pub(crate) fn page_size() -> usize {
    #[cfg(unix)]
    {
        let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if ps > 0 {
            return (ps as usize).max(4096);
        }
        4096
    }
    #[cfg(windows)]
    {
        // SYSTEM_INFO.dwPageSize is the u32 at offset 4 on both
        // 32-bit and 64-bit Windows layouts.
        let mut buf = [0u8; 64];
        unsafe { GetSystemInfo(buf.as_mut_ptr()) };
        let ps = u32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        if ps > 0 { ps.max(4096) } else { 4096 }
    }
    #[cfg(not(any(unix, windows)))]
    {
        4096
    }
}

/// Allocate `size` bytes readable+writable (not executable).
/// Returns null on failure.
#[allow(dead_code)] // unused on macOS/aarch64 (MAP_JIT RWX path); tested there
pub(crate) unsafe fn alloc_rw(size: usize) -> *mut u8 {
    #[cfg(unix)]
    {
        let base = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return ptr::null_mut();
        }
        return base as *mut u8;
    }
    #[cfg(windows)]
    {
        let base = unsafe {
            VirtualAlloc(
                ptr::null_mut(),
                size,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        return base as *mut u8;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = size;
        ptr::null_mut()
    }
}

/// Allocate `size` bytes readable+writable+executable.
/// Returns null on failure (callers may fall back to RW -> RX pages).
pub(crate) unsafe fn alloc_rwx(size: usize) -> *mut u8 {
    #[cfg(all(unix, target_os = "macos", target_arch = "aarch64"))]
    {
        let base = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return ptr::null_mut();
        }
        return base as *mut u8;
    }
    #[cfg(all(unix, not(all(target_os = "macos", target_arch = "aarch64"))))]
    {
        let base = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return ptr::null_mut();
        }
        return base as *mut u8;
    }
    #[cfg(windows)]
    {
        let base = unsafe {
            VirtualAlloc(
                ptr::null_mut(),
                size,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        };
        return base as *mut u8;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = size;
        ptr::null_mut()
    }
}

/// Make `[base, base+size)` readable+executable. False on failure.
#[allow(dead_code)] // unused on macOS/aarch64 (MAP_JIT RWX path); tested there
pub(crate) unsafe fn protect_rx(base: *mut u8, size: usize) -> bool {
    #[cfg(unix)]
    {
        return unsafe {
            libc::mprotect(base as *mut c_void, size, libc::PROT_READ | libc::PROT_EXEC)
        } == 0;
    }
    #[cfg(windows)]
    {
        let mut old: u32 = 0;
        return unsafe { VirtualProtect(base as *mut c_void, size, PAGE_EXECUTE_READ, &mut old) }
            != 0;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (base, size);
        false
    }
}

/// Release an allocation from [`alloc_rw`]/[`alloc_rwx`]. `size` is
/// needed by `munmap`; `VirtualFree(MEM_RELEASE)` ignores it and
/// requires `base` to be the allocation base (always true here).
pub(crate) unsafe fn free(base: *mut u8, size: usize) {
    #[cfg(unix)]
    unsafe {
        libc::munmap(base as *mut c_void, size);
    }
    #[cfg(windows)]
    unsafe {
        VirtualFree(base as *mut c_void, 0, MEM_RELEASE);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (base, size);
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    fn pthread_jit_write_protect_np(enabled: std::ffi::c_int);
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
}

/// Begin writing generated code into JIT memory: drops the macOS
/// aarch64 JIT write-protect; no-op on other platforms (Windows RWX
/// pages are directly writable).
pub(crate) unsafe fn begin_jit_write() {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    unsafe {
        pthread_jit_write_protect_np(0);
    }
}

/// Finish writing generated code into `[base, base+len)`: restores
/// macOS JIT write-protect + invalidates its icache, flushes the
/// instruction cache on Windows, no-op elsewhere (x86 is coherent).
pub(crate) unsafe fn end_jit_write(base: *mut u8, len: usize) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    unsafe {
        pthread_jit_write_protect_np(1);
        sys_icache_invalidate(base as *mut c_void, len);
    }
    #[cfg(windows)]
    unsafe {
        // GetCurrentProcess returns a pseudo-handle; not closable.
        FlushInstructionCache(GetCurrentProcess(), base as *const c_void, len);
    }
    #[cfg(not(any(all(target_os = "macos", target_arch = "aarch64"), windows)))]
    {
        let _ = (base, len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_size_is_sane() {
        let ps = page_size();
        assert!(ps >= 4096 && ps % 4096 == 0, "page_size={ps}");
    }

    #[test]
    fn rwx_alloc_is_writable_and_releasable() {
        let size = page_size();
        let base = unsafe { alloc_rwx(size) };
        assert!(!base.is_null(), "alloc_rwx failed");
        unsafe {
            // MAP_JIT pages (macOS/aarch64) are write-protected by
            // default: writes must go through begin/end_jit_write,
            // exactly like the production emit paths.
            begin_jit_write();
            ptr::write_bytes(base, 0xAB, 64);
            end_jit_write(base, 64);
            assert_eq!(*base, 0xAB);
            assert_eq!(*base.add(63), 0xAB);
            free(base, size);
        }
    }

    #[test]
    fn rw_to_rx_roundtrip() {
        let size = page_size();
        let base = unsafe { alloc_rw(size) };
        assert!(!base.is_null(), "alloc_rw failed");
        unsafe {
            base.write(0x42);
            assert!(protect_rx(base, size), "protect_rx failed");
            assert_eq!(*base, 0x42);
            free(base, size);
        }
    }

    // `mov eax, 42; ret` (x86_64) / `mov x0, 42; ret` (aarch64).
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn generated_code_executes() {
        #[cfg(target_arch = "x86_64")]
        const CODE: [u8; 6] = [0xB8, 42, 0, 0, 0, 0xC3];
        #[cfg(target_arch = "aarch64")]
        const CODE: [u8; 8] = [0x40, 0x05, 0x80, 0xD2, 0xC0, 0x03, 0x5F, 0xD6];
        let size = page_size();
        let base = unsafe { alloc_rwx(size) };
        assert!(!base.is_null(), "alloc_rwx failed");
        unsafe {
            begin_jit_write();
            ptr::copy_nonoverlapping(CODE.as_ptr(), base, CODE.len());
            end_jit_write(base, CODE.len());
            let f: extern "C" fn() -> i64 = std::mem::transmute(base as *const ());
            assert_eq!(f(), 42);
            free(base, size);
        }
    }
}
