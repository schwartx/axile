"""取消调用方时，原生写操作必须先结束。"""

import asyncio
import threading

import pytest

from axile.server import native_store


@pytest.mark.anyio
async def test_cancellation_drains_worker_before_return():
    entered, release = threading.Event(), threading.Event()

    caller = asyncio.create_task(native_store.native_call(lambda: entered.set() or release.wait(2)))
    try:
        assert await asyncio.to_thread(entered.wait, 1)
        for _ in range(2):
            caller.cancel()
            await asyncio.sleep(0)
            assert not caller.done()
    finally:
        release.set()
    with pytest.raises(asyncio.CancelledError):
        await caller
