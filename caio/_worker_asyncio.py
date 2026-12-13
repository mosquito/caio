import asyncio
import os
from contextlib import asynccontextmanager
from functools import partial

from .abstract import CloseError
from .asyncio_base import AsyncioContextBase, FilePath, wait_completion


class WorkerContext(AsyncioContextBase):
    """Run blocking file operations on the backend's worker threads."""

    def _schedule(self, func, *args) -> asyncio.Future:
        loop = self.loop
        future = loop.create_future()

        def run():
            try:
                result = func(*args)
            except BaseException as error:  # noqa: BLE001
                # Send all errors to the caller so the worker can continue.
                loop.call_soon_threadsafe(future.set_exception, error)
            else:
                loop.call_soon_threadsafe(future.set_result, result)

        self.context._submit_file(run)
        return future

    def _destroy_context(self):
        self.context.close()

    @asynccontextmanager
    async def _file_slot(self, *, closing=False):
        cancelled = await self._acquire_file_slot(closing=closing)
        try:
            yield cancelled
        finally:
            self._release_file_slot()

    async def open(self, path: FilePath, flags: int, mode: int = 0o666) -> int:
        async with self._file_slot():
            future = self._schedule(os.open, path, flags, mode)
            cancelled = await wait_completion(future)
            fd = future.result()
            if cancelled is None:
                return fd

            try:
                cleanup = self._schedule(os.close, fd)
            except (RuntimeError, MemoryError, OSError):
                # The queue rejected the request. The caller cannot close this fd.
                os.close(fd)
            else:
                await wait_completion(cleanup)
            raise cancelled

    async def close_file(self, fd: int) -> None:
        async with self._file_slot(closing=True) as cancelled:
            future = None
            try:
                future = self._schedule(os.close, fd)
                completion_cancel = await wait_completion(future)
            except Exception as error:
                raise CloseError(
                    error, fd_closed=False if future is None else None,
                ) from error
            cancelled = cancelled or completion_cancel
            if cancelled is not None:
                raise cancelled

    async def stat(
        self, path_or_fd: FilePath | int, *, follow_symlinks: bool = True,
    ) -> os.stat_result:
        if isinstance(path_or_fd, int):
            if not follow_symlinks:
                raise ValueError("stat: cannot use fd and follow_symlinks together")
            stat = os.fstat
        else:
            stat = partial(os.stat, follow_symlinks=follow_symlinks)
        async with self._file_slot():
            future = self._schedule(stat, path_or_fd)
            cancelled = await wait_completion(future)
            if cancelled is not None:
                raise cancelled
            return future.result()

    async def truncate(self, fd: int, length: int = 0) -> None:
        async with self._file_slot():
            future = self._schedule(os.ftruncate, fd, length)
            cancelled = await wait_completion(future)
            if cancelled is not None:
                raise cancelled
