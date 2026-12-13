Python wrapper for AIO
======================

Python bindings for async file I/O on Linux and a pure-Python/thread fallback
for other platforms.

Three backends are available:

| Backend         | Kernel | Notes                                                      |
|-----------------|--------|------------------------------------------------------------|
| `linux_uring`   | ≥ 5.6  | io_uring - shared ring buffers, zero-syscall completions   |
| `linux_aio`     | ≥ 4.18 | kernel AIO (`io_submit` / `io_getevents`), `O_DIRECT` only |
| `thread_aio`    | any    | pthreads pool, portable                                    |
| `python_aio`    | any    | pure Python, no C extension required                       |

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

All four asyncio backends support `open`, `stat`, `truncate`, and `close_file`.
Use a path or a file descriptor with `stat`. Use `close_file(fd)` to close
a descriptor. Use `close()` to stop the context.

The thread backends use their own pools for these operations.
`linux_aio` uses the event loop executor. `linux_uring` uses the executor
only for `truncate` if the kernel does not confirm support for that operation.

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
(`linux_uring` → `linux_aio` → `thread_aio` → `python_aio`).

To force a specific backend use the `CAIO_IMPL` environment variable:

```bash
CAIO_IMPL=uring   python my_app.py   # linux_uring
CAIO_IMPL=linux   python my_app.py   # linux_aio
CAIO_IMPL=thread  python my_app.py   # thread_aio
CAIO_IMPL=python  python my_app.py   # python_aio
```

Or import a backend directly:

```python
# io_uring (Linux ≥ 5.6)
from caio.linux_uring_asyncio import AsyncioContext

# kernel AIO (Linux ≥ 4.18)
from caio.linux_aio_asyncio import AsyncioContext

# thread pool
from caio.thread_aio_asyncio import AsyncioContext
```

A `default_implementation` file placed next to `caio/__init__.py` (useful for
distro package maintainers) may contain one of `uring`, `linux`, `thread`, or
`python` on its first non-comment line.

Troubleshooting
---------------

### io_uring blocked by seccomp

Containers (Docker, Podman, Kubernetes) often block io_uring via a seccomp
filter. The import will raise `ImportError` with a diagnostic message if
`io_uring_setup(2)` returns `ENOSYS`.

Fix:

```bash
# Docker / Podman
docker run --security-opt seccomp=unconfined ...

# Kubernetes
securityContext:
  seccompProfile:
    type: Unconfined
```

### linux_aio compatibility

`linux_aio` requires kernel ≥ 4.18 and a compatible filesystem.  If it does
not work in your environment you can fall back to `thread` or `python`:

```bash
CAIO_IMPL=thread python my_app.py
```
