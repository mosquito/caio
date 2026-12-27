import abc
import asyncio
import os
import typing
from functools import partial

from . import abstract

ContextType = type[abstract.AbstractContext]
OperationType = type[abstract.AbstractOperation]
FilePath = str | bytes | os.PathLike[str] | os.PathLike[bytes]


async def wait_completion(
    future: asyncio.Future,
) -> asyncio.CancelledError | None:
    """Wait for the future to finish, even if the caller cancels the task.

    Return the first cancellation request or None. If the future fails
    or is cancelled, raise its exception. Read the value with future.result().
    """
    cancelled = None
    if future.done():
        # A fast worker can finish before wrap_future returns. Give a
        # pending cancellation a chance to reach the owner of the result.
        try:
            await asyncio.sleep(0)
        except asyncio.CancelledError as error:
            cancelled = error
    while not future.done():
        try:
            await asyncio.shield(future)
        except asyncio.CancelledError as error:
            if future.cancelled():
                raise
            if cancelled is None:
                cancelled = error
    future.result()
    return cancelled


class AsyncioContextBase(abc.ABC):
    MAX_REQUESTS_DEFAULT = 512
    CONTEXT_CLASS: ContextType
    OPERATION_CLASS: OperationType

    def __init__(self, max_requests=None, loop=None, deferred=False, **kwargs):
        max_requests = max_requests or self.MAX_REQUESTS_DEFAULT
        self.loop = loop or asyncio.get_event_loop()
        # Opt-in: batch multiple submissions into one syscall instead of
        # flushing/submitting eagerly after each one. Only linux_aio's and
        # linux_uring's adapters actually act on this (see their own
        # _submit_op/_on_submitted overrides) - it's a no-op elsewhere.
        self.deferred = deferred
        self.semaphore = asyncio.BoundedSemaphore(max_requests)
        self._closed = False
        self._filesystem_operations = 0
        self.context = self._create_context(max_requests, **kwargs)

    def _create_context(self, max_requests, **kwargs):
        return self.CONTEXT_CLASS(max_requests=max_requests, **kwargs)

    def _destroy_context(self):
        return

    async def __aenter__(self):
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        self.close()

    def close(self):
        if self._closed:
            return
        if self._filesystem_operations:
            raise RuntimeError("cannot close context with outstanding filesystem operations")
        self._destroy_context()
        self._closed = True

    async def submit(self, op):
        if not isinstance(op, self.OPERATION_CLASS):
            raise ValueError("Operation object expected")  # noqa: TRY004 (pre-existing public exception type, not changing it here)

        future = self.loop.create_future()
        op.set_callback(partial(self._on_done, future))

        async with self.semaphore:
            self._submit_op(op, future)
            self._on_submitted()

            try:
                await future
            except asyncio.CancelledError:
                try:
                    self.context.cancel(op)
                except ValueError:
                    pass
                raise
            return op.get_value()

    def _submit_op(self, op, future):
        """Default: submit immediately and raise on rejection right away.
        Subclasses may defer submission (batching) - in that case they must
        resolve `future` with an exception instead if it's later rejected."""
        if self.context.submit(op) != 1:
            raise OSError("Operation was not submitted")

    def _on_submitted(self):
        """Hook called after each op is placed in the context's queue.
        Subclasses can override to implement batched submission (deferred flush).
        """

    def _on_done(self, future, result):
        """
        In general case impossible predict current thread and the thread
        of event loop. So have to use `call_soon_threadsave` the result setter.
        """

        if future.done():
            return

        self.loop.call_soon_threadsafe(
            lambda: future.done() or future.set_result(True),
        )

    def read(
        self, nbytes: int, fd: int,
        offset: int, priority: int = 0,
    ) -> typing.Awaitable[bytes]:
        return self.submit(
            self.OPERATION_CLASS.read(nbytes, fd, offset, priority),
        )

    def write(
        self, payload: bytes, fd: int,
        offset: int, priority: int = 0,
    ) -> typing.Awaitable[int]:
        return self.submit(
            self.OPERATION_CLASS.write(payload, fd, offset, priority),
        )

    def fsync(self, fd: int) -> typing.Awaitable:
        return self.submit(self.OPERATION_CLASS.fsync(fd))

    def fdsync(self, fd: int) -> typing.Awaitable:
        return self.submit(self.OPERATION_CLASS.fdsync(fd))

    async def _acquire_file_slot(self, *, closing=False):
        if self._closed:
            raise RuntimeError("context is closed")
        self._filesystem_operations += 1
        try:
            if closing:
                # Once close starts, cancellation must not leave the fd open.
                admission = self.loop.create_task(self.semaphore.acquire())
                return await wait_completion(admission)
            await self.semaphore.acquire()
        except BaseException as error:
            self._filesystem_operations -= 1
            if closing and isinstance(error, Exception):
                raise abstract.CloseError(error, fd_closed=False) from error
            raise

    def _release_file_slot(self, future=None):
        try:
            self.semaphore.release()
        finally:
            self._filesystem_operations -= 1

    @abc.abstractmethod
    async def open(self, path: FilePath, flags: int, mode: int = 0o666) -> int:
        """Return a non-inheritable descriptor. Close it if the caller cancels."""
        raise NotImplementedError

    @abc.abstractmethod
    async def close_file(self, fd: int) -> None:
        """Wait for close to finish before reporting cancellation."""
        raise NotImplementedError

    @abc.abstractmethod
    async def stat(
        self, path_or_fd: FilePath | int, *, follow_symlinks: bool = True,
    ) -> os.stat_result:
        """Return the file status for a path or descriptor."""
        raise NotImplementedError

    @abc.abstractmethod
    async def truncate(self, fd: int, length: int = 0) -> None:
        """Set the file size in bytes."""
        raise NotImplementedError
