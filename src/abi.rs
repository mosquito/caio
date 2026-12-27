use std::io;

pub type AioContextT = libc::c_ulong;

pub const IOCB_CMD_PREAD: u16 = 0;
pub const IOCB_CMD_PWRITE: u16 = 1;
pub const IOCB_CMD_FSYNC: u16 = 2;
pub const IOCB_CMD_FDSYNC: u16 = 3;

pub const IOCB_FLAG_RESFD: u32 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IoEvent {
    pub data: u64,
    pub obj: u64,
    pub res: i64,
    pub res2: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Iocb {
    pub aio_data: u64,
    #[cfg(target_endian = "little")]
    pub aio_key: u32,
    pub aio_rw_flags: i32,
    #[cfg(target_endian = "big")]
    pub aio_key: u32,
    pub aio_lio_opcode: u16,
    pub aio_reqprio: i16,
    pub aio_fildes: u32,
    pub aio_buf: u64,
    pub aio_nbytes: u64,
    pub aio_offset: i64,
    aio_reserved2: u64,
    pub aio_flags: u32,
    pub aio_resfd: u32,
}

impl Iocb {
    pub fn zeroed() -> Self {
        // SAFETY: an all-zero Iocb is a valid bit pattern (all plain
        // integer fields).
        unsafe { std::mem::zeroed() }
    }
}

fn check(result: libc::c_long) -> io::Result<libc::c_long> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

pub fn io_setup(nr_events: u32) -> io::Result<AioContextT> {
    let mut ctx: AioContextT = 0;
    unsafe {
        check(libc::syscall(
            libc::SYS_io_setup,
            nr_events as libc::c_long,
            &mut ctx as *mut AioContextT,
        ))?;
    }
    Ok(ctx)
}

pub fn io_destroy(ctx: AioContextT) -> io::Result<()> {
    unsafe {
        check(libc::syscall(libc::SYS_io_destroy, ctx))?;
    }
    Ok(())
}

/// # Safety
/// Every pointer in `iocbpp` must point to a valid, live `Iocb` for the
/// duration of this call (the kernel reads them synchronously here, then
/// asynchronously until each completes).
pub unsafe fn io_submit(ctx: AioContextT, iocbpp: &[*mut Iocb]) -> io::Result<usize> {
    let result = check(libc::syscall(
        libc::SYS_io_submit,
        ctx,
        iocbpp.len() as libc::c_long,
        iocbpp.as_ptr(),
    ))?;
    Ok(result as usize)
}

/// # Safety
/// `iocb` must be a live in-flight request previously passed to `io_submit`
/// on this same `ctx`.
pub unsafe fn io_cancel(ctx: AioContextT, iocb: *mut Iocb) -> io::Result<IoEvent> {
    let mut event = std::mem::zeroed::<IoEvent>();
    check(libc::syscall(
        libc::SYS_io_cancel,
        ctx,
        iocb,
        &mut event as *mut IoEvent,
    ))?;
    Ok(event)
}

// SYS_io_getevents uses two kernel longs, even when libc uses time64
// on a 32-bit kernel ABI. The x32 ABI shares the x86-64 syscall layout.
#[cfg(target_arch = "x86_64")]
type KernelLong = i64;
#[cfg(not(target_arch = "x86_64"))]
type KernelLong = libc::c_long;

#[repr(C)]
struct KernelTimespec {
    tv_sec: KernelLong,
    tv_nsec: KernelLong,
}

pub fn io_getevents(
    ctx: AioContextT,
    min_nr: usize,
    max_nr: usize,
    timeout: Option<std::time::Duration>,
) -> io::Result<Vec<IoEvent>> {
    let mut events = Vec::new();
    events
        .try_reserve_exact(max_nr)
        .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e.to_string()))?;
    // A signal must not start a new timeout period.
    let deadline = match timeout {
        Some(duration) => {
            let deadline = std::time::Instant::now()
                .checked_add(duration)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("timeout {duration:?} is too large to represent"),
                    )
                })?;
            Some(deadline)
        }
        None => None,
    };

    let result = loop {
        let mut ts = deadline.map(|d| {
            let remaining = d.saturating_duration_since(std::time::Instant::now());
            KernelTimespec {
                tv_sec: remaining.as_secs() as _,
                tv_nsec: remaining.subsec_nanos() as _,
            }
        });
        let ts_ptr = ts
            .as_mut()
            .map(|t| t as *mut KernelTimespec)
            .unwrap_or(std::ptr::null_mut());

        let outcome = unsafe {
            check(libc::syscall(
                libc::SYS_io_getevents,
                ctx,
                min_nr as libc::c_long,
                max_nr as libc::c_long,
                events.as_mut_ptr(),
                ts_ptr,
            ))
        };
        match outcome {
            Ok(n) => break n,
            Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
            Err(e) => return Err(e),
        }
    };

    // The kernel initialized the first result entries.
    unsafe {
        events.set_len(result as usize);
    }
    Ok(events)
}
