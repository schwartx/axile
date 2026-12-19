"""按在线订阅合并 Rust 只读查询，慢客户端单独重连。"""

import asyncio
import json
from collections.abc import AsyncIterator
from dataclasses import dataclass, field

from axile.executor.algorithms.utils.clock import clock_now_us
from axile.server.native_store import native_operation


@dataclass(eq=False)
class Subscription:
    """一个页面当前订阅的账户、起点和待发送事件。"""

    accounts: dict[str, set[int]]
    since: int
    cursors: dict[str, int]
    queue: asyncio.Queue[list[dict] | None] = field(default_factory=lambda: asyncio.Queue(16))


class BrowserFeed:
    """所有在线页面共用一次提交唤醒，按各自水位读取新增事件。"""

    def __init__(self) -> None:
        self.clients: set[Subscription] = set()
        self.changed = asyncio.Event()
        self.task: asyncio.Task | None = None

    async def stream(self, accounts: dict[str, set[int]]) -> AsyncIterator[str]:
        """每次连接先取得新水位，忽略 SSE 自动重连的历史游标。"""
        since = clock_now_us()
        heads = await native_operation("browser_notification_batch", dict.fromkeys(accounts))
        client = Subscription(accounts, since, {k: v["cursor"] for k, v in heads.items()})
        self.clients.add(client)
        self.changed.set()
        if self.task is None:
            self.task = asyncio.create_task(self._run())
        try:
            yield "event: ready\ndata: {}\n\n"
            while True:
                try:
                    batch = await asyncio.wait_for(client.queue.get(), 15)
                except TimeoutError:
                    yield ": ping\n\n"
                    continue
                if batch is None:
                    return
                for event in batch:
                    yield f"data: {json.dumps(event, ensure_ascii=False)}\n\n"
        finally:
            self.clients.discard(client)
            if not self.clients and self.task is not None:
                self.task.cancel()
                self.task = None

    async def _run(self) -> None:
        try:
            while self.clients:
                self.changed.clear()
                clients = list(self.clients)
                queries = {}
                for client in clients:
                    for kind, ids in client.accounts.items():
                        q = queries.setdefault(kind, {"after": client.cursors[kind], "accounts": set()})
                        q["accounts"].update(ids)
                        q["after"] = min(q["after"], client.cursors[kind])
                for query in queries.values():
                    query["accounts"] = sorted(query["accounts"])
                result = await native_operation("browser_notification_batch", queries)
                for client in clients:
                    events = []
                    for kind, ids in client.accounts.items():
                        page = result[kind]
                        events.extend(
                            e
                            for e in page["events"]
                            if e["id"] in ids and e["seq"] > client.cursors[kind] and e["time"] >= client.since
                        )
                        client.cursors[kind] = max(client.cursors[kind], page["cursor"])
                    if events:
                        if client.queue.full():
                            self._disconnect(client)
                        else:
                            client.queue.put_nowait(events)
                if all(len(page["events"]) < 128 for page in result.values()):
                    await self.changed.wait()
        except Exception:
            from loguru import logger

            logger.exception("浏览器通知读取失败")
            for client in list(self.clients):
                self._disconnect(client)
        finally:
            if asyncio.current_task() is self.task:
                self.task = None

    def _disconnect(self, client: Subscription) -> None:
        self.clients.discard(client)
        while not client.queue.empty():
            client.queue.get_nowait()
        client.queue.put_nowait(None)


feed = BrowserFeed()
