use super::*;
use crossbeam_channel::{bounded, Sender};
use std::thread::{self, JoinHandle};

enum Job {
    Io {
        op: Py<Operation>,
        #[cfg(windows)]
        handle: std::os::windows::io::OwnedHandle,
    },
    File(Py<PyAny>),
}

fn run(job: Job) {
    match job {
        Job::File(callback) => Python::attach(|py| {
            if let Err(e) = callback.call0(py) {
                e.write_unraisable(py, Some(callback.bind(py)));
            }
        }),
        Job::Io {
            op,
            #[cfg(windows)]
            handle,
        } => {
            #[cfg(unix)]
            let result = execute(op.get());
            #[cfg(windows)]
            let result = windows::execute(op.get(), handle);
            Python::attach(move |py| op.get().finish(py, result, true))
        }
    }
}

struct Pool {
    sender: Sender<Job>,
    workers: Vec<JoinHandle<()>>,
}
impl Drop for Pool {
    fn drop(&mut self) {
        let workers = std::mem::take(&mut self.workers);
        drop(std::mem::replace(&mut self.sender, bounded(0).0));
        if workers
            .iter()
            .any(|w| w.thread().id() == thread::current().id())
        {
            return;
        }
        Python::attach(|py| {
            py.detach(move || {
                for w in workers {
                    let _ = w.join();
                }
            })
        });
    }
}

#[pyclass(frozen, weakref, module = "caio.thread_aio")]
/// Run file operations in a thread pool.
pub struct ThreadContext {
    pool: Mutex<Option<Pool>>,
    #[pyo3(get)]
    max_requests: usize,
    #[pyo3(get)]
    pool_size: usize,
}
#[pymethods]
impl ThreadContext {
    #[new]
    #[pyo3(signature=(max_requests=512,pool_size=8))]
    fn new(py: Python<'_>, max_requests: usize, pool_size: usize) -> PyResult<Py<Self>> {
        if max_requests == 0 || max_requests > 1 << 20 || pool_size == 0 {
            return Err(PyValueError::new_err("invalid pool size"));
        }
        let (sender, receiver) = bounded(max_requests);
        // On Windows with the GIL, a thread state per callback reduces contention.
        #[cfg(windows)]
        let reuse_state = match py.import("sys")?.getattr_opt("_is_gil_enabled")? {
            Some(check) => !check.call0()?.is_truthy()?,
            None => false,
        };
        let mut workers = Vec::new();
        for _ in 0..pool_size {
            let rx = receiver.clone();
            workers.push(thread::Builder::new().spawn(move || {
                let work = move || rx.into_iter().for_each(run);
                #[cfg(windows)]
                if !reuse_state {
                    return work();
                }
                // Detach while the worker waits or does I/O.
                Python::attach(|py| py.detach(work))
            })?);
        }
        let ctx = Self {
            pool: Mutex::new(Some(Pool { sender, workers })),
            max_requests,
            pool_size,
        };
        register_worker(py, Py::new(py, ctx)?)
    }
    fn close(&self) {
        let pool = self.pool.lock().unwrap().take();
        drop(pool);
    }
    fn _submit_file(&self, callback: Bound<'_, PyAny>) -> PyResult<()> {
        if !callback.is_callable() {
            return Err(PyTypeError::new_err("callback must be callable"));
        }
        self.pool
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(closed)?
            .sender
            .try_send(Job::File(callback.unbind()))
            .map_err(|_| full())
    }
    #[pyo3(signature=(*ops))]
    fn submit(slf: &Bound<'_, Self>, ops: Vec<Py<Operation>>) -> PyResult<usize> {
        let mut count = 0;
        for op in &ops {
            if op.get().is_filesystem() {
                return Err(PyTypeError::new_err(
                    "expected a read, write or sync operation",
                ));
            }
            #[cfg(windows)]
            let handle = {
                if op.get().submitted() {
                    continue;
                }
                windows::descriptor(slf.py(), op.get().fileno)?
            };
            let pool = slf.get().pool.lock().unwrap();
            let tx = &pool.as_ref().ok_or_else(closed)?.sender;
            let mut state = op.get().state.lock().unwrap();
            if state.submitted {
                continue;
            }
            tx.try_send(Job::Io {
                op: op.clone_ref(slf.py()),
                #[cfg(windows)]
                handle,
            })
            .map_err(|_| full())?;
            state.context = Some(slf.clone().into_any().unbind());
            state.submitted = true;
            count += 1;
        }
        Ok(count)
    }
    fn cancel(&self, _operation: Py<Operation>) -> usize {
        0
    }
}
fn closed() -> PyErr {
    PyRuntimeError::new_err("context is closed")
}
fn full() -> PyErr {
    PyRuntimeError::new_err("queue is full")
}

#[cfg(unix)]
fn execute(o: &Operation) -> i64 {
    // On 32-bit glibc, off_t may still be 32 bits (e.g. Debian i386).
    #[cfg(not(all(target_os = "linux", target_env = "gnu", target_pointer_width = "32")))]
    use libc::{pread, pwrite};
    #[cfg(all(target_os = "linux", target_env = "gnu", target_pointer_width = "32"))]
    use libc::{pread64 as pread, pwrite64 as pwrite};

    let buf = o.state.lock().unwrap().buffer().cast();
    let result = unsafe {
        match o.kind {
            Kind::Read => pread(o.fileno, buf, o.nbytes as usize, o.offset as _),
            Kind::Write => pwrite(o.fileno, buf, o.nbytes as usize, o.offset as _),
            #[cfg(target_os = "linux")]
            Kind::DataSync => libc::fdatasync(o.fileno) as isize,
            _ => libc::fsync(o.fileno) as isize,
        }
    };
    if result < 0 {
        -(std::io::Error::last_os_error().raw_os_error().unwrap() as i64)
    } else {
        result as i64
    }
}
