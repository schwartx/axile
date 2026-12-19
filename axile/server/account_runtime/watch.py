"""主进程为每个账户实例复用一条双向流。编号零只在进程间传递变化来源。"""

import asyncio
from contextlib import asynccontextmanager
from itertools import count

import grpc

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.changes import background


class WatchStream:
    """内部编号独立于浏览器。同一账户的慢订阅者只保留最新一帧。"""

    def __init__(self):
        self._ids = count(1)
        self._routes = {}
        self._changed = asyncio.Event()
        self._pending = set()

    @asynccontextmanager
    async def subscribe(self, payload):
        """只改动一个订阅，零业务订阅时仍能交付后台待办。"""
        key = next(self._ids)
        inbox = asyncio.Queue(maxsize=1)
        self._routes[key] = payload, inbox
        self._changed.set()
        try:
            yield inbox
        finally:
            self._routes.pop(key, None)
            self._changed.set()

    def invalidate(self, source):
        """合并同一来源的提交。"""
        self._pending.add(source)
        self._changed.set()

    async def _requests(self):
        yield pb.RuntimeFrame(method="ready")
        sent = set()
        self._changed.set()
        while True:
            await self._changed.wait()
            self._changed.clear()
            while self._pending:
                yield pb.RuntimeFrame(method=self._pending.pop())
            for key in sent.difference(self._routes):
                yield pb.RuntimeFrame(request_id=key)
                sent.remove(key)
            for key in self._routes.keys() - sent:
                if key in self._routes:
                    yield pb.RuntimeFrame(request_id=key, payload=self._routes[key][0])
                    sent.add(key)

    @staticmethod
    def _deliver(inbox, frame):
        if inbox.full():
            inbox.get_nowait()
        inbox.put_nowait(frame)

    async def run(self, process, analysis):
        """同一通道断开时撤销旧帧，重建后各订阅直接重读当前值。"""
        account_id = process.binding.account_id
        while process.alive():
            call = process.stub.Watch(self._requests(), metadata=(("x-axile-transport", "websocket"),))
            try:
                async for frame in call:
                    if not frame.request_id:
                        background(account_id, frame.method, analysis)
                    elif route := self._routes.get(frame.request_id):
                        self._deliver(route[1], frame)
            except grpc.aio.AioRpcError:
                pass
            finally:
                call.cancel()
                for _, inbox in self._routes.values():
                    self._deliver(inbox, None)
                self._routes.clear()
            if process.alive():
                await asyncio.sleep(0.2)
