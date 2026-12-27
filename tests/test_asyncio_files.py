import asyncio
import os
import stat

import aiomisc
import pytest
from conftest import import_backend_or_skip

from caio import wait_completion
from caio.abstract import CloseError
from caio.asyncio_base import AsyncioContextBase


def test_file_methods_are_required():
    assert {"open", "close_file", "stat", "truncate"} <= (
        AsyncioContextBase.__abstractmethods__
    )


@aiomisc.timeout(5)
async def test_wait_completion_preserves_cancellation():
    future = asyncio.get_running_loop().create_future()
    task = asyncio.create_task(wait_completion(future))
    await asyncio.sleep(0)
    task.cancel("first")
    await asyncio.sleep(0)
    task.cancel("second")
    future.set_result(42)
    cancelled = await task
    assert isinstance(cancelled, asyncio.CancelledError)
    assert cancelled.args == ("first",)
    assert future.result() == 42


@aiomisc.timeout(5)
async def test_file_operations(async_context, tmp_path):
    path = tmp_path / "file"
    fd = await async_context.open(path, os.O_CREAT | os.O_RDWR, 0o600)
    try:
        assert not os.get_inheritable(fd)
        assert await async_context.write(b"abcdef", fd, 0) == 6
        await async_context.truncate(fd, 3)
        assert await async_context.read(6, fd, 0) == b"abc"
        assert (await async_context.stat(fd)).st_size == 3
        assert (await async_context.stat(path)).st_size == 3
        await async_context.truncate(fd)
        assert os.fstat(fd).st_size == 0
    finally:
        await async_context.close_file(fd)
    with pytest.raises(OSError):
        os.fstat(fd)


@pytest.mark.skipif(os.name == "nt", reason="Windows can restrict symlink creation")
@aiomisc.timeout(5)
async def test_stat_symlink(async_context, tmp_path):
    link = tmp_path / "link"
    link.symlink_to(tmp_path / "missing")
    info = await async_context.stat(link, follow_symlinks=False)
    assert stat.S_ISLNK(info.st_mode)
    with pytest.raises(FileNotFoundError):
        await async_context.stat(link)


@aiomisc.timeout(5)
async def test_missing_file(async_context, tmp_path):
    path = tmp_path / "missing"
    with pytest.raises(FileNotFoundError):
        await async_context.open(path, os.O_RDONLY)
    with pytest.raises(FileNotFoundError):
        await async_context.stat(path)


@aiomisc.timeout(5)
async def test_cancel_close_before_admission(async_context_maker, tmp_path):
    async with async_context_maker(max_requests=1) as context:
        fd = os.open(tmp_path / "file", os.O_CREAT | os.O_RDWR)
        async with context.semaphore:
            task = asyncio.create_task(context.close_file(fd))
            await asyncio.sleep(0)
            task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        with pytest.raises(OSError):
            os.fstat(fd)


@aiomisc.timeout(5)
async def test_closed_context(async_context, tmp_path):
    async_context.close()
    with pytest.raises(RuntimeError):
        await async_context.open(tmp_path / "file", os.O_CREAT | os.O_RDWR)
    assert not (tmp_path / "file").exists()


@aiomisc.timeout(5)
async def test_close_error(async_context):
    with pytest.raises(CloseError) as caught:
        await async_context.close_file(-1)
    assert caught.value.fd_closed is None


@pytest.fixture(
    params=["thread_aio", "python_aio", "linux_aio", "windows_iocp"],
)
async def worker_context(request, monkeypatch):
    backend = import_backend_or_skip(f"caio.{request.param}_asyncio")
    async with backend.AsyncioContext(max_requests=1) as context:
        if request.param in ("thread_aio", "python_aio"):
            def reject_executor(*args):
                pytest.fail("The backend must use its own pool")

            monkeypatch.setattr(context.loop, "run_in_executor", reject_executor)
        yield context


@pytest.mark.parametrize("reject_cleanup", [False, True])
@aiomisc.timeout(5)
async def test_cancel_open(worker_context, tmp_path, monkeypatch, reject_cleanup):
    submit = worker_context._schedule
    opened = []

    def cancel_after_submit(func, *args):
        if reject_cleanup and func is os.close:
            raise RuntimeError("queue full")
        future = submit(func, *args)
        if func is os.open:
            opened.append(future)
            asyncio.current_task().cancel()
        return future

    monkeypatch.setattr(worker_context, "_schedule", cancel_after_submit)
    task = asyncio.create_task(worker_context.open(
        tmp_path / "file", os.O_CREAT | os.O_RDWR,
    ))
    with pytest.raises(asyncio.CancelledError):
        await task
    fd = opened[0].result()
    with pytest.raises(OSError):
        os.fstat(fd)
    assert not worker_context.semaphore.locked()


@pytest.mark.parametrize("stage", ["acquire", "submit"])
@aiomisc.timeout(5)
async def test_rejected_close(worker_context, tmp_path, monkeypatch, stage):
    def reject(*args):
        raise RuntimeError("queue full")

    with (tmp_path / "file").open("wb") as file:
        if stage == "acquire":
            monkeypatch.setattr(worker_context.semaphore, "acquire", reject)
        else:
            monkeypatch.setattr(worker_context, "_schedule", reject)
        with pytest.raises(CloseError) as caught:
            await worker_context.close_file(file.fileno())
        assert caught.value.fd_closed is False
        assert os.fstat(file.fileno()).st_size == 0


@aiomisc.timeout(5)
async def test_cancel_close_with_reused_fd(worker_context, tmp_path, monkeypatch):
    context = worker_context
    submit = context._schedule
    submitted = context.loop.create_future()
    completion = context.loop.create_future()

    def hold_completion(func, *args):
        submitted.set_result(submit(func, *args))
        return completion

    async def close(fd):
        with pytest.raises(asyncio.CancelledError) as caught:
            await context.close_file(fd)
        assert caught.value.args == ("first",)

    monkeypatch.setattr(context, "_schedule", hold_completion)
    with (tmp_path / "other").open("wb") as other:
        fd = os.open(tmp_path / "file", os.O_CREAT | os.O_RDWR)
        task = asyncio.create_task(close(fd))
        operation = await submitted
        await operation
        with pytest.raises(OSError):
            os.fstat(fd)
        os.dup2(other.fileno(), fd)
    try:
        for message in ("first", "second"):
            task.cancel(message)
            await asyncio.sleep(0)
            assert not task.done()
        with pytest.raises(RuntimeError):
            context.close()
        completion.set_result(None)
        await task
        assert os.fstat(fd).st_size == 0
    finally:
        os.close(fd)


@aiomisc.timeout(5)
async def test_cancel_open_already_done(tmp_path, monkeypatch):
    backend = import_backend_or_skip("caio.linux_aio_asyncio")
    async with backend.AsyncioContext(max_requests=1) as context:
        opened = []

        def complete_before_cancel(func, *args):
            future = asyncio.get_running_loop().create_future()
            future.set_result(func(*args))
            if func is os.open:
                opened.append(future.result())
                asyncio.current_task().cancel()
            return future

        monkeypatch.setattr(context, "_schedule", complete_before_cancel)
        task = asyncio.create_task(context.open(
            tmp_path / "file", os.O_CREAT | os.O_RDWR,
        ))
        with pytest.raises(asyncio.CancelledError):
            await task
        with pytest.raises(OSError):
            os.fstat(opened[0])
