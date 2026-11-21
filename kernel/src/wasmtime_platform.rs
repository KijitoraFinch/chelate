//! The functions wasmtime's "custom platform" expects its embedder to
//! provide (`wasmtime-platform.h` in wasmtime's `min-platform` example).
//!
//! This is the whole interface between the runtime and the kernel: memory
//! comes from `vm`, and hardware faults are routed to the runtime through the
//! architecture's trap hook.

use crate::arch::paging::{Access, PAGE_SIZE};
use crate::{arch, vm};
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

const PROT_READ: u32 = 1 << 0;
const PROT_WRITE: u32 = 1 << 1;
const PROT_EXEC: u32 = 1 << 2;

const ENOMEM: i32 = 12;
const EINVAL: i32 = 22;

fn access(prot_flags: u32) -> Result<Access, i32> {
    match prot_flags {
        0 => Ok(Access::None),
        PROT_READ => Ok(Access::Read),
        f if f == PROT_READ | PROT_WRITE => Ok(Access::ReadWrite),
        f if f == PROT_READ | PROT_EXEC => Ok(Access::ReadExecute),
        // Memory is never writable and executable at once.
        _ => Err(EINVAL),
    }
}

fn protect(start: usize, size: usize, prot_flags: u32) -> i32 {
    match access(prot_flags) {
        Ok(access) => match vm::protect(start, size, access) {
            Ok(()) => 0,
            Err(vm::OutOfMemory) => ENOMEM,
        },
        Err(errno) => errno,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_mmap_new(size: usize, prot_flags: u32, ret: *mut *mut u8) -> i32 {
    let Ok(start) = vm::reserve(size) else {
        return ENOMEM;
    };
    unsafe { *ret = start as *mut u8 };
    if prot_flags == 0 {
        return 0;
    }
    protect(start, size, prot_flags)
}

/// Replaces the range with fresh zeroed memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_mmap_remap(addr: *mut u8, size: usize, prot_flags: u32) -> i32 {
    vm::release(addr as usize, size);
    if prot_flags == 0 {
        return 0;
    }
    protect(addr as usize, size, prot_flags)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_munmap(ptr: *mut u8, size: usize) -> i32 {
    vm::release(ptr as usize, size);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_mprotect(ptr: *mut u8, size: usize, prot_flags: u32) -> i32 {
    protect(ptr as usize, size, prot_flags)
}

#[unsafe(no_mangle)]
pub extern "C" fn wasmtime_page_size() -> usize {
    PAGE_SIZE
}

/// Copy-on-write memory images are optional: success with a null image tells
/// wasmtime to initialize memories by copying instead.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_memory_image_new(
    _ptr: *const u8,
    _len: usize,
    ret: *mut *mut c_void,
) -> i32 {
    unsafe { *ret = ptr::null_mut() };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_memory_image_map_at(
    _image: *mut c_void,
    _addr: *mut u8,
    _len: usize,
) -> i32 {
    unreachable!("no memory images are ever created")
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_memory_image_free(_image: *mut c_void) {
    unreachable!("no memory images are ever created")
}

// There is one thread of execution, so "thread-local" storage is global.
const TLS_SLOTS: usize = 8;
static TLS: [AtomicPtr<u8>; TLS_SLOTS] = [const { AtomicPtr::new(ptr::null_mut()) }; TLS_SLOTS];

#[unsafe(no_mangle)]
pub extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    TLS[slot].load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    TLS[slot].store(ptr, Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_init_traps(handler: arch::TrapHandler) -> i32 {
    arch::set_trap_handler(handler);
    0
}
