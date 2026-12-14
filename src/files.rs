use super::*;
use io_uring::{opcode as op, squeue::Entry, types::Fd};
use pyo3::types::PyDict;
use std::{cell::UnsafeCell, ffi::CString};

struct Path {
    bytes: CString,
    name: Py<PyAny>,
}

impl Path {
    fn new(path: &Bound<'_, PyAny>) -> PyResult<Self> {
        let os = path.py().import("os")?;
        let name = os.call_method1("fspath", (path,))?;
        let bytes = os.call_method1("fsencode", (&name,))?;
        Ok(Self {
            bytes: CString::new(bytes.cast::<PyBytes>()?.as_bytes())?,
            name: name.unbind(),
        })
    }
}

pub struct FileOp {
    pub entry: Entry,
    paths: Vec<Path>,
    stat: Option<Box<UnsafeCell<libc::statx>>>,
}

// Only the kernel writes the stat buffer. Readers wait for the completion.
unsafe impl Sync for FileOp {}

impl FileOp {
    fn make(kind: Kind, fd: i32, entry: Entry, paths: Vec<Path>) -> Operation {
        let mut o = Operation::new(kind, fd, 0, 0, 0, None);
        o.file = Some(Box::new(Self {
            entry,
            paths,
            stat: None,
        }));
        o
    }

    pub fn value(&self, py: Python<'_>, o: &Operation, result: i64) -> PyResult<Py<PyAny>> {
        if result < 0 {
            let errno = -result as i32;
            let name = |i: usize| self.paths.get(i).map(|p| p.name.clone_ref(py));
            let message = py
                .import("os")?
                .call_method1("strerror", (errno,))?
                .unbind();
            return Err(PyOSError::new_err((
                errno,
                message,
                name(0),
                py.None(),
                name(1),
            )));
        }
        if o.opens_file() {
            let fd = result.into_py_any(py)?;
            o._take_fd_ownership()?;
            return Ok(fd);
        }
        if let Some(stat) = &self.stat {
            let s = unsafe { &*stat.get() };
            let fields = PyDict::new(py);
            for (key, t) in [
                ("atime", s.stx_atime),
                ("mtime", s.stx_mtime),
                ("ctime", s.stx_ctime),
            ] {
                fields.set_item(
                    format!("st_{key}"),
                    t.tv_sec as f64 + t.tv_nsec as f64 / 1e9,
                )?;
                fields.set_item(
                    format!("st_{key}_ns"),
                    t.tv_sec as i128 * 1_000_000_000 + t.tv_nsec as i128,
                )?;
            }
            fields.set_item("st_rdev", libc::makedev(s.stx_rdev_major, s.stx_rdev_minor))?;
            fields.set_item("st_blksize", s.stx_blksize)?;
            fields.set_item("st_blocks", s.stx_blocks)?;
            let values = (
                s.stx_mode,
                s.stx_ino,
                libc::makedev(s.stx_dev_major, s.stx_dev_minor),
                s.stx_nlink,
                s.stx_uid,
                s.stx_gid,
                s.stx_size,
                s.stx_atime.tv_sec,
                s.stx_mtime.tv_sec,
                s.stx_ctime.tv_sec,
            );
            return Ok(py
                .import("os")?
                .call_method1("stat_result", (values, fields))?
                .unbind());
        }
        Ok(py.None())
    }
}

#[pymethods]
impl Operation {
    #[staticmethod]
    #[pyo3(signature=(path,flags,mode=0o666,*,dir_fd=-100))]
    fn openat(path: &Bound<'_, PyAny>, flags: i32, mode: u32, dir_fd: i32) -> PyResult<Self> {
        let p = Path::new(path)?;
        let entry = op::OpenAt::new(Fd(dir_fd), p.bytes.as_ptr())
            .flags(flags | libc::O_CLOEXEC)
            .mode(mode)
            .build();
        Ok(FileOp::make(Kind::Open, dir_fd, entry, vec![p]))
    }
    #[staticmethod]
    fn close(fd: i32) -> Self {
        FileOp::make(Kind::Close, fd, op::Close::new(Fd(fd)).build(), vec![])
    }
    #[staticmethod]
    #[pyo3(signature=(fd,length=0))]
    fn ftruncate(fd: i32, length: i64) -> Self {
        FileOp::make(
            Kind::Metadata,
            fd,
            op::Ftruncate::new(Fd(fd), length as u64).build(),
            vec![],
        )
    }
    #[staticmethod]
    #[pyo3(signature=(path,*,dir_fd=-100,flags=0,mask=0x7ff))]
    fn statx(path: &Bound<'_, PyAny>, dir_fd: i32, flags: i32, mask: u32) -> PyResult<Self> {
        let p = Path::new(path)?;
        let stat = Box::new(UnsafeCell::new(unsafe {
            std::mem::zeroed::<libc::statx>()
        }));
        let entry = op::Statx::new(Fd(dir_fd), p.bytes.as_ptr(), stat.get().cast())
            .flags(flags)
            .mask(mask)
            .build();
        let mut o = FileOp::make(Kind::Stat, dir_fd, entry, vec![p]);
        o.file.as_mut().unwrap().stat = Some(stat);
        Ok(o)
    }
    #[staticmethod]
    #[pyo3(signature=(path,mode=0o777,*,dir_fd=-100))]
    fn mkdirat(path: &Bound<'_, PyAny>, mode: u32, dir_fd: i32) -> PyResult<Self> {
        let p = Path::new(path)?;
        let entry = op::MkDirAt::new(Fd(dir_fd), p.bytes.as_ptr())
            .mode(mode)
            .build();
        Ok(FileOp::make(Kind::Metadata, dir_fd, entry, vec![p]))
    }
    #[staticmethod]
    #[pyo3(signature=(path,*,dir_fd=-100,flags=0))]
    fn unlinkat(path: &Bound<'_, PyAny>, dir_fd: i32, flags: i32) -> PyResult<Self> {
        let p = Path::new(path)?;
        let entry = op::UnlinkAt::new(Fd(dir_fd), p.bytes.as_ptr())
            .flags(flags)
            .build();
        Ok(FileOp::make(Kind::Metadata, dir_fd, entry, vec![p]))
    }
    #[staticmethod]
    #[pyo3(signature=(src,dst,*,src_dir_fd=-100,dst_dir_fd=-100,flags=0))]
    fn renameat(
        src: &Bound<'_, PyAny>,
        dst: &Bound<'_, PyAny>,
        src_dir_fd: i32,
        dst_dir_fd: i32,
        flags: u32,
    ) -> PyResult<Self> {
        let (a, b) = (Path::new(src)?, Path::new(dst)?);
        let entry = op::RenameAt::new(
            Fd(src_dir_fd),
            a.bytes.as_ptr(),
            Fd(dst_dir_fd),
            b.bytes.as_ptr(),
        )
        .flags(flags)
        .build();
        Ok(FileOp::make(Kind::Metadata, src_dir_fd, entry, vec![a, b]))
    }
    #[staticmethod]
    #[pyo3(signature=(src,dst,*,src_dir_fd=-100,dst_dir_fd=-100,flags=0))]
    fn linkat(
        src: &Bound<'_, PyAny>,
        dst: &Bound<'_, PyAny>,
        src_dir_fd: i32,
        dst_dir_fd: i32,
        flags: i32,
    ) -> PyResult<Self> {
        let (a, b) = (Path::new(src)?, Path::new(dst)?);
        let entry = op::LinkAt::new(
            Fd(src_dir_fd),
            a.bytes.as_ptr(),
            Fd(dst_dir_fd),
            b.bytes.as_ptr(),
        )
        .flags(flags)
        .build();
        Ok(FileOp::make(Kind::Metadata, src_dir_fd, entry, vec![a, b]))
    }
    #[staticmethod]
    #[pyo3(signature=(src,dst,*,dir_fd=-100))]
    fn symlinkat(src: &Bound<'_, PyAny>, dst: &Bound<'_, PyAny>, dir_fd: i32) -> PyResult<Self> {
        let (a, b) = (Path::new(src)?, Path::new(dst)?);
        let entry = op::SymlinkAt::new(Fd(dir_fd), a.bytes.as_ptr(), b.bytes.as_ptr()).build();
        Ok(FileOp::make(Kind::Metadata, dir_fd, entry, vec![a, b]))
    }
}
