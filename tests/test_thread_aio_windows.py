"""
Windows CRT tests for thread_aio.
"""
import ctypes
import os
import sys
import threading

import pytest


def test_invalid_parameter_handler_is_not_process_wide(tmp_path):
    """File operations must preserve the process-wide CRT error handler."""
    if sys.platform != "win32":
        pytest.skip("Windows-only (thread_aio's CRT invalid-parameter-handler path)")

    from caio import thread_aio

    if thread_aio is None:
        pytest.skip("thread_aio backend not available on this platform")

    handler_t = ctypes.CFUNCTYPE(
        None, ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_uint, ctypes.c_size_t,
    )
    ucrt = ctypes.CDLL("ucrtbase")
    ucrt._set_invalid_parameter_handler.restype = handler_t
    ucrt._set_invalid_parameter_handler.argtypes = [handler_t]

    @handler_t
    def my_handler(expression, function, file, line, reserved):
        pass

    previous = ucrt._set_invalid_parameter_handler(my_handler)
    try:
        path = tmp_path / "data.bin"
        path.write_bytes(b"hello")
        fd = os.open(str(path), os.O_RDONLY)
        try:
            ctx = thread_aio.Context(max_requests=4)
            op = thread_aio.Operation.read(5, fd, 0)
            done = threading.Event()
            op.set_callback(lambda _r: done.set())
            ctx.submit(op)
            assert done.wait(timeout=5.0), "operation never completed"
            assert bytes(op.get_value()) == b"hello"
        finally:
            os.close(fd)

        # Read back the CURRENT process-wide handler (re-installing
        # my_handler as a side effect, which is fine - we restore the real
        # previous one in `finally` regardless).
        current = ucrt._set_invalid_parameter_handler(my_handler)
        current_ptr = ctypes.cast(current, ctypes.c_void_p).value
        my_handler_ptr = ctypes.cast(my_handler, ctypes.c_void_p).value
        assert current_ptr == my_handler_ptr, (
            "a thread_aio operation must not replace the process-wide invalid-parameter handler"
        )
    finally:
        ucrt._set_invalid_parameter_handler(previous)
