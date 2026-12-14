import asyncio
import os
import sys
import threading

import pytest

import caio

pytestmark = pytest.mark.skipif(sys.platform != "win32", reason="Windows only")


@pytest.mark.parametrize(
    "name", ["windows_iocp_asyncio", "thread_aio_asyncio", "python_aio_asyncio"],
)
async def test_position_and_access(tmp_path, name):
    backend = getattr(caio, name)
    assert backend is not None
    path = tmp_path / "data.bin"
    path.write_bytes(bytes(range(128)))
    async with backend.AsyncioContext(max_requests=8) as ctx:
        with path.open("r+b", buffering=0) as file:
            file.seek(3)
            fd = file.fileno()
            assert await ctx.read(4, fd, 19) == bytes(range(19, 23))
            assert file.tell() == 3
            await asyncio.gather(*(ctx.write(bytes([63 - i]), fd, i) for i in range(64)))
            assert file.tell() == 3
            assert await ctx.read(4, fd, 127) == b"\x7f"
            assert await ctx.read(4, fd, 128) == b""
            assert file.tell() == 3
        with path.open("rb") as file, pytest.raises((OSError, SystemError)):
            await ctx.write(b"x", file.fileno(), 0)
        fd = os.open(path, os.O_WRONLY)
        try:
            with pytest.raises((OSError, SystemError)):
                await ctx.read(1, fd, 0)
        finally:
            os.close(fd)
    assert path.read_bytes() == bytes(reversed(range(64))) + bytes(range(64, 128))


def test_iocp_cancel_and_close(tmp_path):
    backend = caio.windows_iocp
    assert backend is not None
    context = backend.Context(max_requests=32)
    path = tmp_path / "data.bin"
    path.write_bytes(b"a" * 4096)
    with path.open("rb") as file:
        observed = []
        ops = [backend.Operation.read(4096, file.fileno(), 0) for _ in range(32)]
        for index, op in enumerate(ops):
            op.set_callback(lambda result, i=index: observed.append(i))
        assert context.submit(*ops) == len(ops)
        for op in ops:
            context.cancel(op)
        context.close()
        context.close()
        assert sorted(observed) == list(range(len(ops)))
        assert all(op.completed and op.context is None for op in ops)
        assert all(op.error == 995 or op.get_value() == b"a" * 4096 for op in ops)
        with pytest.raises(RuntimeError):
            context.submit(backend.Operation.read(1, file.fileno(), 0))


def test_iocp_close_from_callback(tmp_path):
    backend = caio.windows_iocp
    context = backend.Context()
    done = threading.Event()

    def close(result):
        context.close()
        done.set()

    with (tmp_path / "data.bin").open("wb") as file:
        op = backend.Operation.write(b"x", file.fileno(), 0)
        op.set_callback(close)
        assert context.submit(op) == 1
        assert done.wait(5)
        assert op.get_value() == 1


@pytest.mark.parametrize("name", ["windows_iocp", "thread_aio"])
def test_queued_write_keeps_original_file(tmp_path, name):
    backend = getattr(caio, name)
    opts = {"pool_size": 1} if name == "thread_aio" else {}
    context = backend.Context(max_requests=3, **opts)
    entered = threading.Event()
    release = threading.Event()
    path = tmp_path / "original"
    other = tmp_path / "other"

    def pause(result):
        entered.set()
        release.wait(5)

    with path.open("wb") as file, other.open("wb") as replacement:
        fd = file.fileno()
        first = backend.Operation.write(b"a", fd, 0)
        first.set_callback(pause)
        second = backend.Operation.write(b"b", fd, 1)
        try:
            assert context.submit(first) == 1
            assert entered.wait(5)
            assert context.submit(second) == 1
            os.dup2(replacement.fileno(), fd)
            third = backend.Operation.write(b"c", fd, 0)
            assert context.submit(third) == 1
        finally:
            release.set()
            context.close()
    assert second.get_value() == 1
    assert path.read_bytes() == b"ab"
    assert third.get_value() == 1
    assert other.read_bytes() == b"c"


async def test_iocp_io_without_executor(tmp_path, monkeypatch):
    def reject(*args):
        pytest.fail("A file transfer used the event loop executor")

    async with caio.windows_iocp_asyncio.AsyncioContext() as ctx:
        monkeypatch.setattr(ctx.loop, "run_in_executor", reject)
        with (tmp_path / "data.bin").open("w+b") as file:
            fd = file.fileno()
            assert await ctx.write(b"abc", fd, 0) == 3
            assert await ctx.read(3, fd, 0) == b"abc"


def test_python_pool_close_with_pending_work():
    for _ in range(50):
        ctx = caio.python_aio.Context(pool_size=2)
        done = threading.Event()
        ctx._submit_file(done.set)
        ctx.close()
        ctx.pool.join()
        assert done.is_set()
