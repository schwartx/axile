"""主进程为每个账户实例复用一条双向业务订阅流。"""

import asyncio
from contextlib import asynccontextmanager
from itertools import count

import grpc

from axile.server.account_runtime import account_pb2 as pb


class WatchStream:
    """内部编号独立于浏览器。同一账户的慢订阅者只保留最新一帧。"""

    def __init__(self):
        self._ids = count(1)
        self._routes = {}
        self._changed = asyncio.Event()
        self._call = None
        self._reader = None

    @asynccontextmanager
    async def subscribe(self, stub, payload):
        """首个订阅打开流，最后一个退出时立即关闭。"""
        key = next(self._ids)
        inbox = asyncio.Queue(maxsize=1)
        self._routes[key] = payload, inbox
        self._changed.set()
        try:
            if self._call is None:
                self._call = stub.Watch(self._requests(), metadata=(("x-axile-transport", "websocket"),))
                self._reader = asyncio.create_task(self._receive(self._call))
            yield inbox
        finally:
            self._routes.pop(key, None)
            self._changed.set()
            if not self._routes and self._call is not None:
                self._call.cancel()
                self._call = None
                await asyncio.gather(self._reader, return_exceptions=True)

    async def _requests(self):
        sent = set()
        while True:
            await self._changed.wait()
            self._changed.clear()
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

    async def _receive(self, call):
        failure = None
        try:
            async for frame in call:
                if route := self._routes.get(frame.request_id):
                    self._deliver(route[1], frame)
        except grpc.aio.AioRpcError as exc:
            if exc.code() in (grpc.StatusCode.INVALID_ARGUMENT, grpc.StatusCode.PERMISSION_DENIED):
                failure = pb.RuntimeFrame(status=exc.code().value[0])
        finally:
            if self._call is call:
                self._call = None
                for _, inbox in self._routes.values():
                    self._deliver(inbox, failure)
                self._routes.clear()
