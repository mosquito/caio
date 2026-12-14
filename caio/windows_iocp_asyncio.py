from ._worker_asyncio import WorkerContext
from .windows_iocp import Context, Operation


class AsyncioContext(WorkerContext):
    OPERATION_CLASS = Operation
    CONTEXT_CLASS = Context

    def _schedule(self, func, *args):
        return self.loop.run_in_executor(None, func, *args)
