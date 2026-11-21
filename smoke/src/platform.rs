//! The platform functions wasmtime's "custom platform" expects its embedder
//! to provide (see `wasmtime-platform.h` in wasmtime's `min-platform`
//! example). In the real system the kernel implements these; here they are
//! backed by the host OS so the same wasmtime configuration can be exercised
//! without a kernel.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

const WASMTIME_PROT_READ: u32 = 1 << 0;
const WASMTIME_PROT_WRITE: u32 = 1 << 1;
const WASMTIME_PROT_EXEC: u32 = 1 << 2;

fn prot(flags: u32) -> libc::c_int {
    let mut prot = libc::PROT_NONE;
    if flags & WASMTIME_PROT_READ != 0 {
        prot |= libc::PROT_READ;
    }
    if flags & WASMTIME_PROT_WRITE != 0 {
        prot |= libc::PROT_WRITE;
    }
    if flags & WASMTIME_PROT_EXEC != 0 {
        prot |= libc::PROT_EXEC;
    }
    prot
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_mmap_new(size: usize, prot_flags: u32, ret: *mut *mut u8) -> i32 {
    let ptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            size,
            prot(prot_flags),
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return errno();
    }
    unsafe { *ret = ptr.cast() };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_mmap_remap(addr: *mut u8, size: usize, prot_flags: u32) -> i32 {
    let ptr = unsafe {
        libc::mmap(
            addr.cast(),
            size,
            prot(prot_flags),
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED { errno() } else { 0 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_munmap(ptr: *mut u8, size: usize) -> i32 {
    if unsafe { libc::munmap(ptr.cast(), size) } != 0 {
        errno()
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_mprotect(ptr: *mut u8, size: usize, prot_flags: u32) -> i32 {
    if unsafe { libc::mprotect(ptr.cast(), size, prot(prot_flags)) } != 0 {
        return errno();
    }
    // Freshly written machine code must be made visible to the instruction
    // stream before it runs. This is the embedder's job on a custom platform,
    // and it is not optional on aarch64.
    if prot_flags & WASMTIME_PROT_EXEC != 0 {
        flush_icache(ptr, size);
    }
    0
}

#[cfg(target_vendor = "apple")]
fn flush_icache(ptr: *mut u8, size: usize) {
    unsafe extern "C" {
        fn sys_icache_invalidate(start: *mut c_void, len: usize);
    }
    unsafe { sys_icache_invalidate(ptr.cast(), size) }
}

#[cfg(all(not(target_vendor = "apple"), target_arch = "aarch64"))]
fn flush_icache(ptr: *mut u8, size: usize) {
    unsafe extern "C" {
        fn __clear_cache(start: *mut c_void, end: *mut c_void);
    }
    unsafe { __clear_cache(ptr.cast(), ptr.add(size).cast()) }
}

#[cfg(all(not(target_vendor = "apple"), not(target_arch = "aarch64")))]
fn flush_icache(_ptr: *mut u8, _size: usize) {}

#[unsafe(no_mangle)]
pub extern "C" fn wasmtime_page_size() -> usize {
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

/// Copy-on-write memory images are optional: returning success with a null
/// image tells wasmtime to initialize memories by copying instead.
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

const TLS_SLOTS: usize = 8;

thread_local! {
    static TLS: [Cell<*mut u8>; TLS_SLOTS] = const { [const { Cell::new(ptr::null_mut()) }; TLS_SLOTS] };
}

#[unsafe(no_mangle)]
pub extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    TLS.with(|tls| tls[slot].get())
}

#[unsafe(no_mangle)]
pub extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    TLS.with(|tls| tls[slot].set(ptr))
}

type TrapHandler =
    extern "C" fn(ip: usize, fp: usize, has_faulting_addr: bool, faulting_addr: usize);

static TRAP_HANDLER: OnceLock<TrapHandler> = OnceLock::new();

/// Hardware faults are delivered to wasmtime here. In the real system this is
/// the kernel's exception vector; on a hosted OS it is a signal handler.
extern "C" fn on_signal(signo: libc::c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    let (ip, fp) = unsafe { ip_and_fp(context) };
    let has_faulting_addr = signo == libc::SIGSEGV || signo == libc::SIGBUS;
    let faulting_addr = if has_faulting_addr {
        unsafe { (*info).si_addr() as usize }
    } else {
        0
    };

    // Does not return if the fault was a wasm trap: wasmtime resumes its own
    // exception handler instead.
    TRAP_HANDLER.get().unwrap()(ip, fp, has_faulting_addr, faulting_addr);

    // Not a wasm trap. Restore the default action so the fault, when the
    // instruction is retried, terminates the process.
    unsafe { libc::signal(signo, libc::SIG_DFL) };
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe fn ip_and_fp(context: *mut c_void) -> (usize, usize) {
    let cx = context.cast::<libc::ucontext_t>();
    let state = unsafe { &(*(*cx).uc_mcontext).__ss };
    (state.__pc as usize, state.__fp as usize)
}

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
unsafe fn ip_and_fp(context: *mut c_void) -> (usize, usize) {
    let cx = context.cast::<libc::ucontext_t>();
    let state = unsafe { &(*(*cx).uc_mcontext).__ss };
    (state.__rip as usize, state.__rbp as usize)
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
unsafe fn ip_and_fp(context: *mut c_void) -> (usize, usize) {
    let cx = context.cast::<libc::ucontext_t>();
    let mcx = unsafe { &(*cx).uc_mcontext };
    (mcx.pc as usize, mcx.regs[29] as usize)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe fn ip_and_fp(context: *mut c_void) -> (usize, usize) {
    let cx = context.cast::<libc::ucontext_t>();
    let gregs = unsafe { &(*cx).uc_mcontext.gregs };
    (
        gregs[libc::REG_RIP as usize] as usize,
        gregs[libc::REG_RBP as usize] as usize,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmtime_init_traps(handler: TrapHandler) -> i32 {
    TRAP_HANDLER.get_or_init(|| handler);

    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_signal as *const () as usize;
    // SA_NODEFER: a handled trap leaves the handler by resuming elsewhere, not
    // by returning, so the signal must not be left blocked.
    action.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
    unsafe { libc::sigemptyset(&mut action.sa_mask) };

    for signo in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL] {
        if unsafe { libc::sigaction(signo, &action, ptr::null_mut()) } != 0 {
            return errno();
        }
    }
    0
}
