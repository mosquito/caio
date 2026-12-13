from ._worker_asyncio import WorkerContext
from .python_aio import Context, Operation


class AsyncioContext(WorkerContext):
    OPERATION_CLASS = Operation
    CONTEXT_CLASS = Context
