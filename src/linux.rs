use super::*;
use io_uring::{
    opcode as op,
    types::{Fd, FsyncFlags},
    IoUring, Probe,
};
use std::{
    collections::HashMap,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::{Duration, Instant},
};

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    if let Ok(ctx) = abi::io_setup(1) {
        abi::io_destroy(ctx)?;
        m.add_class::<AioContext>()?;
    }
    if let Ok(ring) = IoUring::new(1) {
        let mut probe = Probe::new();
        let probed = ring.submitter().register_probe(&mut probe).is_ok();
        if probed && !probe.is_supported(op::Read::CODE) {
            return Ok(());
        }
        m.add(
            "FTRUNCATE_SUPPORTED",
            probed && probe.is_supported(op::Ftruncate::CODE),
        )?;
        m.add("SQPOLL_ALLOWED", sqpoll_ring(1).is_ok())?;
        m.add_class::<RingContext>()?;
    }
    Ok(())
}

fn sqpoll_ring(n: u32) -> io::Result<IoUring> {
    let ring = IoUring::builder().setup_sqpoll(1000).build(n)?;
    if !ring.params().is_feature_sqpoll_nonfixed() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(ring)
}

fn eventfd() -> io::Result<OwnedFd> {
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn poll(fd: i32) -> io::Result<u64> {
    let mut count = 0u64;
    if unsafe { libc::read(fd, (&mut count as *mut u64).cast(), 8) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(count)
}

fn limits(max: u32, min: u32) -> PyResult<()> {
    if max > 1 << 20 {
        return Err(PyOverflowError::new_err("too many requests"));
    }
    if min > max {
        return Err(PyValueError::new_err("min_requests exceeds max_requests"));
    }
    Ok(())
}

type Pending = HashMap<u64, Py<Operation>>;

fn visit_ops(pending: &Pending, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
    for op in pending.values() {
        visit.call(op)?
    }
    Ok(())
}

/// Submit file operations to the linux AIO interface.
#[pyclass(frozen, weakref, module = "caio.linux_aio")]
pub struct AioContext {
    id: abi::AioContextT,
    fd: OwnedFd,
    #[pyo3(get)]
    max_requests: u32,
    pending: Mutex<Pending>,
}

impl Drop for AioContext {
    fn drop(&mut self) {
        let _ = abi::io_destroy(self.id);
    }
}

#[pymethods]
impl AioContext {
    #[new]
    #[pyo3(signature=(max_requests=32))]
    fn new(max_requests: u32) -> PyResult<Self> {
        let fd = eventfd()?;
        Ok(Self {
            id: abi::io_setup(max_requests)?,
            fd,
            max_requests,
            pending: Mutex::new(HashMap::new()),
        })
    }
    #[getter]
    fn fileno(&self) -> i32 {
        self.fd.as_raw_fd()
    }
    fn poll(&self) -> io::Result<u64> {
        poll(self.fileno())
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        if let Ok(p) = self.pending.try_lock() {
            visit_ops(&p, visit)?
        }
        Ok(())
    }
    #[pyo3(signature=(*ops))]
    fn submit(slf: &Bound<'_, Self>, ops: Vec<Py<Operation>>) -> PyResult<usize> {
        let ctx = slf.get();
        let mut pending = ctx.pending.lock().unwrap();
        let mut batch = Vec::with_capacity(ops.len());
        let mut accepted = Vec::with_capacity(ops.len());
        if ops.iter().any(|op| op.get().is_filesystem()) {
            return Err(PyTypeError::new_err(
                "expected a read, write or sync operation",
            ));
        }
        for op in &ops {
            let o = op.get();
            let mut s = o.state.lock().unwrap();
            if s.submitted {
                continue;
            }
            let mut cb = abi::Iocb::zeroed();
            cb.aio_data = op.as_ptr() as u64;
            cb.aio_lio_opcode = match o.kind {
                Kind::Read => abi::IOCB_CMD_PREAD,
                Kind::Write => abi::IOCB_CMD_PWRITE,
                Kind::Sync => abi::IOCB_CMD_FSYNC,
                Kind::DataSync => abi::IOCB_CMD_FDSYNC,
                _ => unreachable!(),
            };
            cb.aio_reqprio = o.priority;
            cb.aio_fildes = o.fileno as u32;
            cb.aio_buf = s.buffer() as u64;
            cb.aio_nbytes = o.nbytes as u64;
            cb.aio_offset = o.offset as i64;
            cb.aio_flags = abi::IOCB_FLAG_RESFD;
            cb.aio_resfd = ctx.fileno() as u32;
            s.submitted = true;
            s.context = Some(slf.clone().into_any().unbind());
            // Keep the address of the control block stable for io_cancel.
            let block = s.iocb.insert(Box::new(cb));
            batch.push(std::ptr::from_mut(block.as_mut()));
            accepted.push(op);
        }
        if batch.is_empty() {
            return Ok(0);
        }
        let result = unsafe { abi::io_submit(ctx.id, &batch) };
        let n = result.as_ref().copied().unwrap_or(0);
        for (i, op) in accepted.into_iter().enumerate() {
            if i < n {
                pending.insert(op.as_ptr() as u64, op.clone_ref(slf.py()));
            } else {
                let mut s = op.get().state.lock().unwrap();
                s.iocb = None;
                s.context = None;
                s.submitted = false;
            }
        }
        result.map_err(|e| match e.raw_os_error() {
            Some(libc::EAGAIN) => PyOverflowError::new_err("AIO queue is full [EAGAIN]"),
            Some(libc::EBADF) => PyValueError::new_err("Invalid file descriptor [EBADF]"),
            Some(libc::EFAULT) => PyValueError::new_err("Invalid AIO buffer [EFAULT]"),
            Some(libc::EINVAL) => PyValueError::new_err("Invalid AIO request [EINVAL]"),
            _ => PySystemError::new_err(e.to_string()),
        })
    }
    fn cancel(&self, operation: &Bound<'_, Operation>) -> PyResult<i64> {
        let key = operation.as_ptr() as u64;
        let mut pending = self.pending.lock().unwrap();
        if !pending.contains_key(&key) {
            return Err(PyValueError::new_err(
                "operation does not belong to this context",
            ));
        }
        let mut state = operation.get().state.lock().unwrap();
        let cb = state.iocb.as_deref_mut().unwrap();
        let event = unsafe { abi::io_cancel(self.id, cb) }
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
        pending.remove(&key);
        drop(state);
        drop(pending);
        operation.get().finish(operation.py(), event.res, false);
        Ok(event.res)
    }
    #[pyo3(signature=(max_requests=512,min_requests=0,timeout=0))]
    fn process_events(
        &self,
        py: Python<'_>,
        max_requests: u32,
        min_requests: u32,
        timeout: i32,
    ) -> PyResult<usize> {
        limits(max_requests, min_requests)?;
        if max_requests == 0 {
            return Ok(0);
        }
        let read = || {
            abi::io_getevents(
                self.id,
                min_requests as usize,
                max_requests as usize,
                (timeout >= 0).then_some(libc::timespec {
                    tv_sec: timeout as _,
                    tv_nsec: 0,
                }),
            )
        };
        let events = if min_requests > 0 && timeout != 0 {
            py.detach(read)
        } else {
            read()
        }?;
        let n = events.len();
        for event in events {
            let op = self.pending.lock().unwrap().remove(&event.data);
            if let Some(op) = op {
                op.get().finish(py, event.res, false)
            }
        }
        Ok(n)
    }
}

struct Ring {
    io: IoUring,
    fd: OwnedFd,
    pending: Pending,
}

impl Ring {
    fn drain(&mut self, max: usize) -> Vec<(Py<Operation>, i64)> {
        let mut done = Vec::new();
        for c in self.io.completion() {
            if let Some(op) = self.pending.remove(&c.user_data()) {
                done.push((op, c.result() as i64));
                if done.len() == max {
                    break;
                }
            }
        }
        done
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        while !self.pending.is_empty() {
            if let Err(e) = self.io.submit_and_wait(1) {
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // The kernel can still use the buffers after a failed wait.
                std::mem::forget(std::mem::take(&mut self.pending));
                return;
            }
            for (op, result) in self.drain(usize::MAX) {
                if op.get().opens_file() && result >= 0 {
                    unsafe {
                        libc::close(result as i32);
                    }
                }
            }
        }
    }
}

/// Submit file operations to io_uring.
#[pyclass(frozen, weakref, module = "caio.linux_uring")]
pub struct RingContext {
    ring: Mutex<Option<Ring>>,
    #[pyo3(get)]
    max_requests: u32,
    #[pyo3(get)]
    sqpoll: bool,
}

fn closed() -> PyErr {
    PyRuntimeError::new_err("context is closed")
}
fn overflow() -> PyErr {
    PyOverflowError::new_err("submission queue is full")
}

#[pymethods]
impl RingContext {
    #[new]
    #[pyo3(signature=(max_requests=32,sqpoll=false))]
    fn new(max_requests: u32, sqpoll: bool) -> PyResult<Self> {
        let fd = eventfd()?;
        let io = if sqpoll {
            sqpoll_ring(max_requests).or_else(|_| IoUring::new(max_requests))?
        } else {
            IoUring::new(max_requests)?
        };
        io.submitter().register_eventfd(fd.as_raw_fd())?;
        Ok(Self {
            sqpoll: io.params().is_setup_sqpoll(),
            max_requests,
            ring: Mutex::new(Some(Ring {
                io,
                fd,
                pending: HashMap::new(),
            })),
        })
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        if let Ok(g) = self.ring.try_lock() {
            if let Some(r) = g.as_ref() {
                visit_ops(&r.pending, visit)?
            }
        }
        Ok(())
    }
    #[getter]
    fn fileno(&self) -> PyResult<i32> {
        Ok(self
            .ring
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(closed)?
            .fd
            .as_raw_fd())
    }
    fn poll(&self) -> PyResult<u64> {
        let g = self.ring.lock().unwrap();
        Ok(poll(g.as_ref().ok_or_else(closed)?.fd.as_raw_fd())?)
    }
    fn close(&self) -> PyResult<()> {
        let mut g = self.ring.lock().unwrap();
        if g.as_ref().is_some_and(|r| !r.pending.is_empty()) {
            return Err(PyRuntimeError::new_err("operations are still pending"));
        }
        g.take();
        Ok(())
    }
    #[pyo3(signature=(*ops))]
    fn submit(slf: &Bound<'_, Self>, ops: Vec<Py<Operation>>) -> PyResult<usize> {
        let ctx = slf.get();
        let mut g = ctx.ring.lock().unwrap();
        let r = g.as_mut().ok_or_else(closed)?;
        let mut sq = r.io.submission();
        let mut count = 0;
        for op in &ops {
            let o = op.get();
            let mut s = o.state.lock().unwrap();
            if s.submitted {
                continue;
            }
            if r.pending.len() >= ctx.max_requests as usize {
                return Err(overflow());
            }
            // SQPOLL can publish a completion before it updates the queue head.
            if ctx.sqpoll && sq.is_full() {
                drop(sq);
                r.io.submit()?;
                r.io.submitter().squeue_wait()?;
                sq = r.io.submission();
            }
            let fd = Fd(o.fileno);
            let entry = match o.kind {
                Kind::Read => op::Read::new(fd, s.buffer(), o.nbytes)
                    .offset(o.offset)
                    .ioprio(o.priority as u16)
                    .build(),
                Kind::Write => op::Write::new(fd, s.buffer(), o.nbytes)
                    .offset(o.offset)
                    .ioprio(o.priority as u16)
                    .build(),
                Kind::Sync => op::Fsync::new(fd).build(),
                Kind::DataSync => op::Fsync::new(fd).flags(FsyncFlags::DATASYNC).build(),
                _ => o.file.as_ref().unwrap().entry.clone(),
            };
            let key = op.as_ptr() as u64;
            // Keep each buffer alive until the matching completion arrives.
            unsafe { sq.push(&entry.user_data(key)) }.map_err(|_| overflow())?;
            s.submitted = true;
            s.context = Some(slf.clone().into_any().unbind());
            r.pending.insert(key, op.clone_ref(slf.py()));
            count += 1;
        }
        Ok(count)
    }
    fn cancel(&self, operation: &Bound<'_, Operation>) -> PyResult<usize> {
        let mut g = self.ring.lock().unwrap();
        let r = g.as_mut().ok_or_else(closed)?;
        if operation.get().is_filesystem() {
            return Ok(0);
        }
        let entry = op::AsyncCancel::new(operation.as_ptr() as u64)
            .build()
            .user_data(0);
        unsafe { r.io.submission().push(&entry) }.map_err(|_| overflow())?;
        r.io.submit()?;
        Ok(0)
    }
    fn flush(&self, py: Python<'_>) -> PyResult<usize> {
        let done = {
            let mut g = self.ring.lock().unwrap();
            let r = g.as_mut().ok_or_else(closed)?;
            r.io.submit()?;
            r.drain(usize::MAX)
        };
        Ok(deliver(py, done))
    }
    #[pyo3(signature=(max_requests=512,min_requests=0,timeout=0))]
    fn process_events(
        &self,
        py: Python<'_>,
        max_requests: u32,
        min_requests: u32,
        timeout: i32,
    ) -> PyResult<usize> {
        limits(max_requests, min_requests)?;
        if max_requests == 0 {
            return Ok(0);
        }
        let start = Instant::now();
        let mut n = 0;
        loop {
            let (done, wait) = {
                let mut g = self.ring.lock().unwrap();
                let r = g.as_mut().ok_or_else(closed)?;
                let done = r.drain(max_requests as usize - n);
                let wait = if n + done.len() < min_requests as usize && timeout != 0 {
                    Some(r.fd.try_clone()?)
                } else {
                    None
                };
                (done, wait)
            };
            n += deliver(py, done);
            let Some(fd) = wait else { break };
            let ms = if timeout < 0 {
                -1
            } else {
                let left = Duration::from_secs(timeout as u64).saturating_sub(start.elapsed());
                if left.is_zero() {
                    break;
                }
                left.as_millis().min(i32::MAX as u128) as i32
            };
            let mut p = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = py.detach(|| unsafe { libc::poll(&mut p, 1, ms) });
            if ready == 0 {
                break;
            }
            if ready < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e.into());
                }
            } else {
                let _ = poll(fd.as_raw_fd());
                let g = self.ring.lock().unwrap();
                if g.as_ref().ok_or_else(closed)?.pending.is_empty() {
                    break;
                }
            }
        }
        Ok(n)
    }
}

fn deliver(py: Python<'_>, done: Vec<(Py<Operation>, i64)>) -> usize {
    let n = done.len();
    for (op, result) in done {
        op.get().finish(py, result, false)
    }
    n
}
