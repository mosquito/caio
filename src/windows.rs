use super::*;
use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use windows_sys::Wdk::Foundation::{NtQueryObject, ObjectBasicInformation};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::*;

pub fn descriptor(py: Python<'_>, fd: i32) -> PyResult<OwnedHandle> {
    let raw = py
        .import("msvcrt")?
        .call_method1("get_osfhandle", (fd,))?
        .extract::<isize>()?;
    if matches!(raw, -2..=0) {
        return Err(io::Error::from_raw_os_error(ERROR_INVALID_HANDLE as i32).into());
    }
    // Keep the original file alive if the caller closes the descriptor.
    Ok(unsafe { BorrowedHandle::borrow_raw(raw as HANDLE) }.try_clone_to_owned()?)
}

#[repr(C)]
#[derive(Default)]
struct ObjectInfo {
    attributes: u32,
    access: u32,
    handles: u32,
    pointers: u32,
    reserved: [u32; 10],
}

fn transfer(handle: OwnedHandle, kind: Kind, port: Option<&Port>) -> io::Result<Arc<Transfer>> {
    if matches!(kind, Kind::Sync | Kind::DataSync) {
        return Ok(Arc::new(Transfer {
            source: None,
            file: handle.into(),
            access: 0,
        }));
    }
    let access = if kind == Kind::Read {
        FILE_READ_DATA
    } else {
        FILE_WRITE_DATA
    };
    let raw = handle.as_raw_handle();
    // ReOpenFile can grant more access than the original descriptor permits.
    let mut info = ObjectInfo::default();
    let status = unsafe {
        NtQueryObject(
            raw,
            ObjectBasicInformation,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of::<ObjectInfo>() as u32,
            null_mut(),
        )
    };
    if status < 0 || info.access & access == 0 {
        return Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32));
    }
    // A descriptor number can refer to a different file after close or dup2.
    if let Some(port) = port {
        if let Some(active) = port.queue.lock().unwrap().active.upgrade() {
            if active.access == access
                && active.source.as_ref().is_some_and(|source| unsafe {
                    CompareObjectHandles(raw, source.as_raw_handle()) != 0
                })
            {
                return Ok(active);
            }
        }
    }
    let flags = if port.is_some() {
        FILE_FLAG_OVERLAPPED
    } else {
        0
    };
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let file = unsafe { ReOpenFile(raw, access | SYNCHRONIZE, share, flags) };
    if file == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_handle(file) };
    let active = Arc::new(Transfer {
        source: Some(handle),
        file,
        access,
    });
    if let Some(port) = port {
        if unsafe {
            CreateIoCompletionPort(
                active.file.as_raw_handle(),
                port.handle.as_raw_handle(),
                0,
                0,
            )
        }
        .is_null()
        {
            return Err(io::Error::last_os_error());
        }
        // Release the shared handle as soon as the last transfer completes.
        port.queue.lock().unwrap().active = Arc::downgrade(&active);
    }
    Ok(active)
}

struct Transfer {
    source: Option<OwnedHandle>,
    file: File,
    access: u32,
}

fn failure(e: io::Error) -> i64 {
    -i64::from(e.raw_os_error().unwrap_or(ERROR_GEN_FAILURE as i32))
}

pub fn execute(o: &Operation, handle: OwnedHandle) -> i64 {
    let buf = o.state.lock().unwrap().buffer();
    let len = o.nbytes as usize;
    transfer(handle, o.kind, None)
        .and_then(|active| match o.kind {
            Kind::Read => active.file.seek_read(
                unsafe { std::slice::from_raw_parts_mut(buf, len) },
                o.offset,
            ),
            Kind::Write => active
                .file
                .seek_write(unsafe { std::slice::from_raw_parts(buf, len) }, o.offset),
            _ => active.file.sync_all().map(|_| 0),
        })
        .map(|n| n as i64)
        .unwrap_or_else(failure)
}

struct Request {
    op: Py<Operation>,
    transfer: Arc<Transfer>,
    overlapped: Box<UnsafeCell<OVERLAPPED>>,
}

// The port owns each request until Windows returns its completion packet.
unsafe impl Send for Request {}

#[derive(Default)]
struct Queue {
    pending: HashMap<usize, Request>,
    closed: bool,
    active: Weak<Transfer>,
}

struct Port {
    handle: OwnedHandle,
    queue: Mutex<Queue>,
}

impl Port {
    fn post(&self, ptr: *const OVERLAPPED) -> io::Result<()> {
        if unsafe { PostQueuedCompletionStatus(self.handle.as_raw_handle(), 0, 0, ptr) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn start(&self, request: &Request, buf: *mut u8) -> io::Result<()> {
        let op = request.op.get();
        if matches!(op.kind, Kind::Sync | Kind::DataSync) {
            return self.post(request.overlapped.get());
        }
        let handle = request.transfer.file.as_raw_handle();
        let ptr = request.overlapped.get();
        unsafe {
            let ok = if op.kind == Kind::Read {
                ReadFile(handle, buf, op.nbytes, null_mut(), ptr)
            } else {
                WriteFile(handle, buf, op.nbytes, null_mut(), ptr)
            };
            // Windows sends a packet for an immediate success, too.
            if ok == 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error().map(|n| n as u32) {
                    Some(ERROR_IO_PENDING) => (),
                    Some(ERROR_HANDLE_EOF) if op.kind == Kind::Read => {
                        return self.post(request.overlapped.get())
                    }
                    _ => return Err(err),
                }
            }
        }
        Ok(())
    }

    fn consume(&self) {
        loop {
            let mut bytes = 0;
            let mut key = 0;
            let mut ptr = null_mut();
            let ok = unsafe {
                GetQueuedCompletionStatus(
                    self.handle.as_raw_handle(),
                    &mut bytes,
                    &mut key,
                    &mut ptr,
                    u32::MAX,
                )
            };
            let err = if ok == 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            let request = {
                let mut queue = self.queue.lock().unwrap();
                if ptr.is_null() {
                    if queue.pending.is_empty() && queue.closed {
                        return;
                    }
                    continue;
                }
                queue.pending.remove(&(ptr as usize)).unwrap()
            };
            let op = request.op.get();
            let result = if matches!(op.kind, Kind::Sync | Kind::DataSync) {
                request
                    .transfer
                    .file
                    .sync_all()
                    .map(|_| 0)
                    .unwrap_or_else(failure)
            } else if let Some(e) = err {
                if op.kind == Kind::Read && e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) {
                    0
                } else {
                    failure(e)
                }
            } else {
                i64::from(bytes)
            };
            drop(request.transfer);
            Python::attach(move |py| request.op.get().finish(py, result, false));
            let queue = self.queue.lock().unwrap();
            if queue.closed && queue.pending.is_empty() {
                return;
            }
        }
    }
}

/// Submit file operations to a Windows iocp completion port.
#[pyclass(frozen, weakref, module = "caio.windows_iocp")]
pub struct IocpContext {
    port: Weak<Port>,
    worker: Mutex<Option<JoinHandle<()>>>,
    #[pyo3(get)]
    max_requests: usize,
}

impl Drop for IocpContext {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl IocpContext {
    fn stop(&self) -> io::Result<()> {
        let Some(port) = self.port.upgrade() else {
            return Ok(());
        };
        let mut queue = port.queue.lock().unwrap();
        if !queue.closed {
            port.post(null())?;
            queue.closed = true;
        }
        Ok(())
    }
}

#[pymethods]
impl IocpContext {
    #[new]
    #[pyo3(signature=(max_requests=512))]
    fn new(py: Python<'_>, max_requests: usize) -> PyResult<Py<Self>> {
        if max_requests == 0 {
            return Err(PyValueError::new_err("max_requests must be positive"));
        }
        let raw = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, null_mut(), 0, 1) };
        if raw.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let port = Arc::new(Port {
            handle: unsafe { OwnedHandle::from_raw_handle(raw) },
            queue: Mutex::default(),
        });
        let weak = Arc::downgrade(&port);
        // Keep the thread state between callbacks. Wait for packets outside Python.
        let worker = thread::Builder::new()
            .spawn(move || Python::attach(|py| py.detach(move || port.consume())))?;
        let ctx = Self {
            port: weak,
            worker: Mutex::new(Some(worker)),
            max_requests,
        };
        register_worker(py, Py::new(py, ctx)?)
    }
    #[pyo3(signature=(*ops))]
    fn submit(slf: &Bound<'_, Self>, ops: Vec<Py<Operation>>) -> PyResult<usize> {
        let ctx = slf.get();
        let port = ctx
            .port
            .upgrade()
            .ok_or_else(|| PyRuntimeError::new_err("context is closed"))?;
        let mut count = 0;
        for op in &ops {
            let o = op.get();
            if o.submitted() {
                continue;
            }
            let handle = descriptor(slf.py(), o.fileno)?;
            let transfer = transfer(handle, o.kind, Some(&port))?;
            let mut ov = OVERLAPPED::default();
            ov.Anonymous.Anonymous = OVERLAPPED_0_0 {
                Offset: o.offset as u32,
                OffsetHigh: (o.offset >> 32) as u32,
            };
            let request = Request {
                op: op.clone_ref(slf.py()),
                transfer,
                overlapped: Box::new(UnsafeCell::new(ov)),
            };
            let key = request.overlapped.get() as usize;
            let mut queue = port.queue.lock().unwrap();
            if queue.closed {
                return Err(PyRuntimeError::new_err("context is closed"));
            }
            let mut state = o.state.lock().unwrap();
            if state.submitted {
                continue;
            }
            if queue.pending.len() >= ctx.max_requests {
                return Err(PyOverflowError::new_err("queue is full"));
            }
            port.start(&request, state.buffer())?;
            queue.pending.insert(key, request);
            state.submitted = true;
            state.context = Some(slf.clone().into_any().unbind());
            count += 1;
        }
        Ok(count)
    }

    fn cancel(&self, operation: &Bound<'_, Operation>) -> PyResult<usize> {
        let Some(port) = self.port.upgrade() else {
            return Ok(0);
        };
        let queue = port.queue.lock().unwrap();
        if let Some(r) = queue
            .pending
            .values()
            .find(|r| r.op.as_ptr() == operation.as_ptr())
        {
            if unsafe { CancelIoEx(r.transfer.file.as_raw_handle(), r.overlapped.get()) } == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                    return Err(e.into());
                }
            }
        }
        Ok(0)
    }

    fn close(&self, py: Python<'_>) -> PyResult<()> {
        self.stop()?;
        let worker = self.worker.lock().unwrap().take();
        if let Some(worker) = worker {
            if worker.thread().id() != thread::current().id() {
                py.detach(move || worker.join())
                    .map_err(|_| PyRuntimeError::new_err("completion thread failed"))?;
            }
        }
        Ok(())
    }
}
