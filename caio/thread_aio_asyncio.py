from ._worker_asyncio import WorkerContext
from .thread_aio import Context, Operation


class AsyncioContext(WorkerContext):
    MAX_REQUESTS_DEFAULT = 512
    OPERATION_CLASS = Operation
    CONTEXT_CLASS = Context
