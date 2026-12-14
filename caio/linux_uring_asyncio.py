import asyncio
import errno
import os
from functools import partial

from .abstract import CloseError
from .asyncio_base import AsyncioContextBase, FilePath, wait_completion
from .linux_uring import FTRUNCATE_SUPPORTED, SQPOLL_ALLOWED, Context, Operation


class AsyncioContext(AsyncioContextBase):
    OPERATION_CLASS = Operation
    CONTEXT_CLASS = Context

    def _create_context(self, max_requests, **kwargs):
        # Use the probe result unless the caller supplied a value.
        kwargs.setdefault("sqpoll", SQPOLL_ALLOWED)
        context = super()._create_context(max_requests, **kwargs)
        self.loop.add_reader(context.fileno, self._on_read_event)
        self._flush_scheduled = False
        self._flush_handle = None
        return context

    def _on_done(self, future, result):
        if future.done():
            return
        future.set_result(True)

    def _destroy_context(self):
        fd = self.context.fileno
        self.context.close()
        self.loop.remove_reader(fd)
        if self._flush_handle is not None:
            self._flush_handle.cancel()
            self._flush_handle = None
        self._flush_scheduled = False

    async def submit(self, op):
        if self._closed:
            raise RuntimeError("context is closed")
        if not isinstance(op, Operation):
            return await super().submit(op)
        if op.is_filesystem:
            return await self._submit_filesystem(op)
        async with self.semaphore:
            future = self.loop.create_future()
            self._start_filesystem(op, future)
            self._on_submitted()
            try:
                await future
            except asyncio.CancelledError:
                # Keep the slot until the original request completes.
                if not op.completed:
                    done = self.loop.create_future()
                    op.set_callback(partial(self._on_done, done))
                    try:
                        self.context.cancel(op)
                    except OverflowError:
                        self.context.flush()
                    await wait_completion(done)
                raise
            return op.get_value()

    def _start_filesystem(self, op, future):
        op.set_callback(partial(self._on_done, future))
        self._submit_op(op, future)

    def _flush_filesystem(self):
        try:
            self._on_submitted()
        except (OSError, SystemError, RuntimeError):
            # A published SQE must still settle. flush retries only pending
            # SQEs, never re-submits the operation (especially CLOSE).
            self.context.flush()

    def _start_open_cleanup(self, opened, cleanup, future):
        cleanup.set_callback(partial(self._on_done, future))
        try:
            self._submit_op(cleanup, future)
        except (OSError, OverflowError):
            if not cleanup.submitted:
                self.context.flush()
                self._submit_op(cleanup, future)
        # Transfer only after acceptance, without a Python int allocation.
        opened._take_fd_ownership()

    async def _submit_filesystem(self, op):
        """Before admission cancellation has no effect, except for close.

        After submission all filesystem operations settle before cancellation
        propagates. Side effects may have happened; cancellation is not rollback.
        A successful cancelled open is closed through io_uring before returning.
        Close also settles admission so cancellation cannot leave ownership
        ambiguous once close_file's coroutine has started. CQE errors take
        precedence over cancellation and are never silently retried.
        """
        cancelled = await self._acquire_file_slot(closing=op.closes_file)
        future = None
        active_op = op
        try:
            future = self.loop.create_future()
            self._start_filesystem(op, future)
            self._flush_filesystem()
            completion_cancel = await wait_completion(future)
            cancelled = cancelled or completion_cancel
            if cancelled is not None and op.opens_file and op.error == 0:
                cleanup = Operation.close(op.result)
                future = self.loop.create_future()
                active_op = cleanup
                self._start_open_cleanup(op, cleanup, future)
                self._flush_filesystem()
                await wait_completion(future)
                cleanup.get_value()
                raise cancelled
            value = op.get_value()
            if cancelled is not None:
                raise cancelled
            return value
        except BaseException as error:
            if not active_op.closes_file:
                raise
            fd_closed = active_op.fd_closed
            if isinstance(error, asyncio.CancelledError) and fd_closed is True:
                raise
            raise CloseError(error, fd_closed=fd_closed) from error
        finally:
            if future is not None and not future.done() and active_op.submitted:
                # A fatal flush failure cannot retire a published SQE. Keep
                # admission and the context alive until its real CQE arrives.
                future.add_done_callback(self._release_file_slot)
            else:
                self._release_file_slot()

    async def open(
        self, path: FilePath,
        flags: int, mode: int = 0o666,
    ) -> int:
        """Return a non-inheritable fd owned by the caller; cancelled opens cannot leak it."""
        return await self.submit(Operation.openat(path, flags, mode))

    async def close_file(self, fd: int) -> None:
        """Close exactly once, settling completion before propagating cancellation.

        A task cancelled before this coroutine first runs has not requested a
        close. Owners doing cleanup should shield a started cleanup task.
        Failures raise CloseError. To learn the descriptor's disposition even
        when that exception cannot be allocated, submit Operation.close(fd)
        and read its fd_closed attribute afterwards: retain the descriptor
        only for False; True confirms release and None requires discarding it.
        """
        await self.submit(Operation.close(fd))

    async def stat(
        self, path_or_fd: FilePath | int,
        *, follow_symlinks: bool = True,
    ) -> os.stat_result:
        if isinstance(path_or_fd, int):
            if path_or_fd < 0:
                raise OSError(errno.EBADF, os.strerror(errno.EBADF))
            if not follow_symlinks:
                raise ValueError("stat: cannot use fd and follow_symlinks together")
            op = Operation.statx(b"", dir_fd=path_or_fd, flags=0x1000)  # AT_EMPTY_PATH
        else:
            flags = 0 if follow_symlinks else 0x100  # AT_SYMLINK_NOFOLLOW
            op = Operation.statx(path_or_fd, flags=flags)
        return await self.submit(op)

    async def truncate(self, fd: int, length: int = 0) -> None:
        """Use the executor if the kernel does not confirm FTRUNCATE support."""
        if FTRUNCATE_SUPPORTED:
            await self.submit(Operation.ftruncate(fd, length))
            return

        await self._acquire_file_slot()
        try:
            future = self.loop.run_in_executor(None, os.ftruncate, fd, length)
            cancelled = await wait_completion(future)
            if cancelled is not None:
                raise cancelled
        finally:
            self._release_file_slot()

    async def mkdir(
        self, path: FilePath, mode: int = 0o777,
    ) -> None:
        await self.submit(Operation.mkdirat(path, mode))

    async def unlink(self, path: FilePath) -> None:
        await self.submit(Operation.unlinkat(path))

    async def rmdir(self, path: FilePath) -> None:
        await self.submit(Operation.unlinkat(path, flags=0x200))  # AT_REMOVEDIR

    async def rename(
        self, src: FilePath,
        dst: FilePath,
    ) -> None:
        await self.submit(Operation.renameat(src, dst))

    async def link(
        self, src: FilePath,
        dst: FilePath,
    ) -> None:
        await self.submit(Operation.linkat(src, dst))

    async def symlink(
        self, src: FilePath,
        dst: FilePath,
    ) -> None:
        await self.submit(Operation.symlinkat(src, dst))

    def _on_submitted(self):
        # Check the active mode. The kernel can reject SQPOLL.
        if not self.deferred or self.context.sqpoll:
            self.context.flush()
            return
        # Nothing between submit()'s isinstance check and here ever awaits,
        # so N concurrently-scheduled submits used to each flush their own
        # single SQE back to back - no batching despite N being ready at
        # once. call_soon() defers to the next _run_once() pass, after all
        # of them have written their SQE, so one flush() covers the whole
        # batch - at the cost of one extra event-loop round-trip for a lone
        # unbatched op.
        if not self._flush_scheduled:
            self._flush_scheduled = True
            self._flush_handle = self.loop.call_soon(self._deferred_flush)

    def _deferred_flush(self):
        self._flush_scheduled = False
        self._flush_handle = None
        if not self._closed:
            self.context.flush()

    def _on_read_event(self):
        """Handle completions signalled via the eventfd."""
        # poll() raises BlockingIOError whenever the eventfd's counter
        # reads as zero - possible even right after epoll reported this fd
        # readable (e.g. the kernel coalesces multiple completions into one
        # counter increment, and the ones beyond the first can still be
        # landing in the CQ ring at the moment poll() runs). Letting that
        # exception escape used to skip process_events() entirely for this
        # wakeup - draining is independent of the eventfd count (it reads
        # the CQ ring directly), so a stale/absent counter is never a
        # reason to skip it, only silently stranding whatever was already
        # completed with no other event left to wake this Context up
        # again. Confirmed to actually hang a real (non-tmpfs) benchmark
        # run this way - inline tmpfs completions never exercise this path
        # at all, since they never reach the eventfd in the first place.
        try:
            self.context.poll()
        except BlockingIOError:
            pass
        while self.context.process_events():
            pass
