caio
====

caio provides asynchronous file I/O for Python 3.10 and later. It has an
asyncio interface and a low-level interface for operations and callbacks.
The Python backend can run without a native extension.

Install caio
------------

```sh
python -m pip install caio
```

Rust implementation
-------------------

One Rust extension replaces the C extensions. Existing asyncio imports still work. Windows now uses IOCP by default. Only source builds require Rust 1.85 or later and Cargo.

See the [comparison of aiofile, aiofiles, aiomisc.io and the standard library](https://github.com/mosquito/caio/blob/master/benchmark/README.md#compare-python-file-libraries).

Backends
--------

| Backend | Platform | File I/O |
|---------|----------|----------|
| `linux_uring` | Linux 5.6 or later | io_uring with optional SQPOLL |
| `linux_aio` | Linux | Kernel AIO with `io_submit` and `io_getevents` |
| `windows_iocp` | Windows | Overlapped I/O with a completion port |
| `thread_aio` | Unix and Windows | Rust worker threads |
| `python_aio` | All | Python worker threads, no native extension required |

Example
-------

```python
import asyncio
import os

from caio import AsyncioContext


async def main():
    async with AsyncioContext() as ctx:
        fd = await ctx.open("test.file", os.O_CREAT | os.O_RDWR | os.O_TRUNC)
        try:
            await asyncio.gather(
                ctx.write(b"Hello ", fd, offset=0),
                ctx.write(b"world", fd, offset=6),
            )
            await ctx.fdsync(fd)
            size = (await ctx.stat(fd)).st_size
            print(await ctx.read(size, fd, offset=0))
            await ctx.truncate(fd, 5)
        finally:
            await ctx.close_file(fd)


asyncio.run(main())
```

All asyncio backends support `open`, `stat`, `truncate`, and `close_file`.
Use a path or a file descriptor with `stat`. Use `close_file(fd)` to close
a descriptor. Use `close()` to stop the context.

The thread backends use their own pools for these four operations.
`linux_aio` and `windows_iocp` use the event loop executor.
`linux_uring` uses the executor for `truncate` only if the kernel does
not confirm support for that operation.

If you cancel an open request, caio closes any descriptor that it receives.
Once `close_file` starts, it waits for the result before it reports cancellation.
If it raises `caio.abstract.CloseError`, keep the descriptor only if
`fd_closed is False`. In all other cases, do not try to close it again.

Use `await caio.wait_completion(future)` to wait through cancellation.
It returns the first `CancelledError` from the waiting task or `None`.
Read the value with `future.result()`. After cleanup, raise the returned
exception if you received one. If the future itself fails or is cancelled,
`wait_completion` raises that exception.

Selecting a backend
-------------------

`from caio import AsyncioContext` picks the best available backend automatically
in this order. On Linux, caio tries `linux_uring` and then `linux_aio`.
On Windows, caio tries `windows_iocp`. The two fallback backends are
`thread_aio` and `python_aio`, in that order.

Set `CAIO_IMPL` before you import caio to select a backend.

```bash
CAIO_IMPL=uring   python my_app.py   # linux_uring
CAIO_IMPL=linux   python my_app.py   # linux_aio
CAIO_IMPL=iocp    python my_app.py   # windows_iocp
CAIO_IMPL=thread  python my_app.py   # thread_aio
CAIO_IMPL=python  python my_app.py   # python_aio
```

You can also import a backend directly.

```python
# io_uring (Linux ≥ 5.6)
from caio.linux_uring_asyncio import AsyncioContext

# kernel AIO (Linux ≥ 4.18)
from caio.linux_aio_asyncio import AsyncioContext

# Windows completion port
from caio.windows_iocp_asyncio import AsyncioContext

# thread pool
from caio.thread_aio_asyncio import AsyncioContext
```

A `default_implementation` file placed next to `caio/__init__.py` (useful for
distro package maintainers) may contain one of `uring`, `linux`, `iocp`, `thread`, or
`python` on its first non-comment line.

Windows file handles
--------------------

`windows_iocp` submits reads and writes with `ReadFile` and `WriteFile`.
One thread per context receives completion packets. This thread also
runs `fsync` and `fdsync`. A slow flush can delay other callbacks.

Both native Windows backends use `ReOpenFile` for reads and writes.
IOCP can share a handle between concurrent requests for the same file.
This keeps the file position of the original descriptor unchanged.
The file must permit shared access. The system can reject a request
if another handle prevents the file from opening again.

Troubleshooting
---------------

### A backend is missing

The Linux backends check kernel support at import time. A container or
a system policy can prevent the creation of a ring. Check the available
backends and the current selection in the same environment as the application.

```sh
python -c "import caio; print(caio.variants, caio.preferred)"
```

If a requested backend is unavailable, caio issues a warning and uses
the default. A direct import of an unavailable backend raises `ImportError`.
If the file system does not support a kernel operation, select a thread
backend before you start the application.

```sh
CAIO_IMPL=thread python my_app.py
CAIO_IMPL=python python my_app.py
```

Backend performance
-------------------

These [benchmarks](https://github.com/mosquito/caio/blob/master/benchmark/README.md#compare-caio-backends)
compare 1 and 64 concurrent requests with 16 KiB blocks on Linux tmpfs.
They measure cached I/O. Writes do not include a sync.

![Backend throughput and write speedup with the GIL](https://media.githubusercontent.com/media/mosquito/caio/master/benchmark/results/backend_comparison_gil.png)

![Backend throughput and write speedup without the GIL](https://media.githubusercontent.com/media/mosquito/caio/master/benchmark/results/backend_comparison_nogil.png)
