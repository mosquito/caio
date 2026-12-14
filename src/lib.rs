use pyo3::{
    exceptions::*,
    gc::{PyTraverseError, PyVisit},
    prelude::*,
    types::PyBytes,
    IntoPyObjectExt,
};
use std::sync::Mutex;
#[cfg(target_os = "linux")]
mod abi;
#[cfg(target_os = "linux")]
mod files;
#[cfg(target_os = "linux")]
mod linux;
mod pool;
#[cfg(windows)]
mod windows;

#[pymodule(gil_used = false)]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // Stop workers before Python prevents detached threads from attaching again.
    let workers = m.py().import("weakref")?.getattr("WeakSet")?.call0()?;
    m.py()
        .import("atexit")?
        .call_method1("register", (wrap_pyfunction!(stop_workers, m)?, &workers))?;
    m.add("workers", workers)?;
    m.add_class::<Operation>()?;
    m.add_class::<pool::ThreadContext>()?;
    #[cfg(windows)]
    m.add_class::<windows::IocpContext>()?;
    #[cfg(target_os = "linux")]
    linux::register(m)?;
    Ok(())
}

#[pyfunction]
fn stop_workers(workers: &Bound<'_, PyAny>) -> PyResult<()> {
    for worker in workers.try_iter()? {
        let worker = worker?;
        if let Err(error) = worker.call_method0("close") {
            error.write_unraisable(worker.py(), Some(&worker));
        }
    }
    Ok(())
}

fn register_worker<T: pyo3::PyClass>(py: Python<'_>, context: Py<T>) -> PyResult<Py<T>> {
    py.import("caio._native")?
        .getattr("workers")?
        .call_method1("add", (&context,))?;
    Ok(context)
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Read,
    Write,
    Sync,
    DataSync,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Open,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Close,
    #[cfg(target_os = "linux")]
    Stat,
    #[cfg(target_os = "linux")]
    Metadata,
}

#[derive(Default)]
struct State {
    callback: Option<Py<PyAny>>,
    context: Option<Py<PyAny>>,
    data: Option<Py<PyBytes>>,
    submitted: bool,
    result: Option<i64>,
    posix_worker: bool,
    owned: bool,
    #[cfg(target_os = "linux")]
    iocb: Option<Box<abi::Iocb>>,
}

#[pyclass(frozen, weakref, module = "caio._native")]
struct Operation {
    kind: Kind,
    #[pyo3(get)]
    fileno: i32,
    #[pyo3(get)]
    offset: u64,
    #[pyo3(get)]
    priority: i16,
    nbytes: u32,
    state: Mutex<State>,
    #[cfg(target_os = "linux")]
    file: Option<Box<files::FileOp>>,
}

impl Operation {
    fn new(
        kind: Kind,
        fileno: i32,
        offset: u64,
        priority: i16,
        nbytes: u32,
        data: Option<Py<PyBytes>>,
    ) -> Self {
        Self {
            kind,
            fileno,
            offset,
            priority,
            nbytes,
            state: Mutex::new(State {
                data,
                ..Default::default()
            }),
            #[cfg(target_os = "linux")]
            file: None,
        }
    }

    fn finish(&self, py: Python<'_>, result: i64, worker: bool) {
        let (callback, context, status) = {
            let mut s = self.state.lock().unwrap();
            s.result = Some(result);
            s.posix_worker = cfg!(unix) && worker;
            #[cfg(target_os = "linux")]
            {
                s.iocb = None;
            }
            s.owned = self.opens_file() && result >= 0;
            if worker && self.kind == Kind::Write {
                s.data = None;
            }
            (s.callback.take(), s.context.take(), s.status())
        };
        if let Some(cb) = callback {
            if let Err(e) = cb.call1(py, (status,)) {
                e.write_unraisable(py, Some(cb.bind(py)));
            }
        }
        drop(context);
    }
}

impl State {
    fn status(&self) -> i64 {
        // POSIX workers report -1 on failure. Kernel queues report the negative error code.
        let result = self.result.unwrap_or(0);
        if self.posix_worker {
            result.max(-1)
        } else {
            result
        }
    }

    // The operation keeps these bytes private until the kernel returns the buffer.
    fn buffer(&self) -> *mut u8 {
        self.data
            .as_ref()
            .map_or(std::ptr::null_mut(), |data| unsafe {
                pyo3::ffi::PyBytes_AS_STRING(data.as_ptr())
                    .cast_mut()
                    .cast()
            })
    }
}

impl Drop for Operation {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Ok(s) = self.state.get_mut() {
            if s.owned {
                unsafe {
                    libc::close(s.result.unwrap() as i32);
                }
            }
        }
    }
}

#[pymethods]
impl Operation {
    #[staticmethod]
    #[pyo3(signature=(nbytes,fd,offset,priority=0))]
    fn read(py: Python<'_>, nbytes: u32, fd: i32, offset: u64, priority: i16) -> PyResult<Self> {
        let data = PyBytes::new_with(py, nbytes as usize, |_| Ok(()))?;
        Ok(Self::new(
            Kind::Read,
            fd,
            offset,
            priority,
            nbytes,
            Some(data.unbind()),
        ))
    }
    #[staticmethod]
    #[pyo3(signature=(payload_bytes,fd,offset,priority=0))]
    fn write(
        payload_bytes: Bound<'_, PyAny>,
        fd: i32,
        offset: u64,
        priority: i16,
    ) -> PyResult<Self> {
        let payload_bytes = payload_bytes
            .cast_into::<PyBytes>()
            .map_err(|_| PyValueError::new_err("payload must be bytes"))?;
        let n = payload_bytes
            .as_bytes()
            .len()
            .try_into()
            .map_err(|_| PyOverflowError::new_err("payload too large"))?;
        Ok(Self::new(
            Kind::Write,
            fd,
            offset,
            priority,
            n,
            Some(payload_bytes.unbind()),
        ))
    }
    #[staticmethod]
    #[pyo3(signature=(fd,priority=0))]
    fn fsync(fd: i32, priority: i16) -> Self {
        Self::new(Kind::Sync, fd, 0, priority, 0, None)
    }
    #[staticmethod]
    #[pyo3(signature=(fd,priority=0))]
    fn fdsync(fd: i32, priority: i16) -> Self {
        Self::new(Kind::DataSync, fd, 0, priority, 0, None)
    }

    fn set_callback(&self, callback: Bound<'_, PyAny>) -> PyResult<bool> {
        if !callback.is_callable() {
            return Err(PyTypeError::new_err("callback must be callable"));
        }
        let old = self
            .state
            .lock()
            .unwrap()
            .callback
            .replace(callback.unbind());
        drop(old);
        Ok(true)
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        if let Ok(s) = self.state.try_lock() {
            visit.call(&s.callback)?;
            visit.call(&s.context)?;
        }
        Ok(())
    }
    fn __clear__(&self) {
        let mut s = self.state.lock().unwrap();
        let refs = (s.callback.take(), s.context.take());
        drop(s);
        drop(refs);
    }
    #[getter]
    fn context(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        self.state
            .lock()
            .unwrap()
            .context
            .as_ref()
            .map(|x| x.clone_ref(py))
    }
    #[getter]
    fn payload(&self, py: Python<'_>) -> PyResult<Option<Py<PyBytes>>> {
        let s = self.state.lock().unwrap();
        if s.result.is_none() {
            if s.submitted {
                return Err(PyRuntimeError::new_err("operation in progress"));
            }
            if self.kind == Kind::Read {
                return Ok(None);
            }
        }
        Ok(s.data.as_ref().map(|x| x.clone_ref(py)))
    }
    #[getter]
    fn nbytes(&self) -> i64 {
        // Keep the buffer capacity separate from the number of bytes transferred.
        let state = self.state.lock().unwrap();
        if let Some(n) = state.result {
            if state.posix_worker && self.kind == Kind::Read {
                return state.status();
            }
            if !state.posix_worker && n >= 0 && matches!(self.kind, Kind::Read | Kind::Write) {
                return n;
            }
        }
        i64::from(self.nbytes)
    }
    #[getter]
    fn result(&self) -> i64 {
        self.state.lock().unwrap().status()
    }
    #[getter]
    fn error(&self) -> i64 {
        -self.state.lock().unwrap().result.unwrap_or(0).min(0)
    }
    #[getter]
    fn submitted(&self) -> bool {
        self.state.lock().unwrap().submitted
    }
    #[getter]
    fn completed(&self) -> bool {
        self.state.lock().unwrap().result.is_some()
    }
    #[getter]
    fn opens_file(&self) -> bool {
        self.kind == Kind::Open
    }
    #[getter]
    fn closes_file(&self) -> bool {
        self.kind == Kind::Close
    }
    #[getter]
    fn is_filesystem(&self) -> bool {
        !matches!(
            self.kind,
            Kind::Read | Kind::Write | Kind::Sync | Kind::DataSync
        )
    }
    #[getter]
    fn fd_closed(&self) -> PyResult<Option<bool>> {
        if !self.closes_file() {
            return Err(PyAttributeError::new_err("fd_closed"));
        }
        let s = self.state.lock().unwrap();
        Ok(if !s.submitted {
            Some(false)
        } else {
            s.result.filter(|&n| n == 0).map(|_| true)
        })
    }
    fn _take_fd_ownership(&self) -> PyResult<()> {
        if !std::mem::take(&mut self.state.lock().unwrap().owned) {
            return Err(PyRuntimeError::new_err("no file descriptor to transfer"));
        }
        Ok(())
    }
    fn get_value(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let result = self
            .state
            .lock()
            .unwrap()
            .result
            .ok_or_else(|| PyRuntimeError::new_err("operation has not completed"))?;
        #[cfg(target_os = "linux")]
        if let Some(file) = &self.file {
            return file.value(py, self, result);
        }
        if result < 0 {
            return Err(PySystemError::new_err(
                std::io::Error::from_raw_os_error(-result as i32).to_string(),
            ));
        }
        match self.kind {
            Kind::Read => {
                let data = self.payload(py)?.unwrap();
                if result == self.nbytes as i64 {
                    return Ok(data.into_any());
                }
                Ok(PyBytes::new(py, &data.as_bytes(py)[..result as usize])
                    .unbind()
                    .into_any())
            }
            Kind::Write => result.into_py_any(py),
            _ => Ok(py.None()),
        }
    }
}
