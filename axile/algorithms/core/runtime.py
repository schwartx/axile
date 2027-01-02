"""账户内共享 asyncio，实例独占任务及其取消范围。"""

from __future__ import annotations

import asyncio
import inspect
from contextvars import ContextVar
from threading import Lock, Thread
from types import coroutine

from greenlet import getcurrent, greenlet

_owner = ContextVar("axile_plugin", default=None)
_accounts = {}
_lock = Lock()


def suspend(awaitable):
    """保留同步调用栈，直接把每次等待交给当前 asyncio Task。"""
    parent = getcurrent().parent
    if parent is None:
        awaitable.close()
        raise RuntimeError("同步查询需要在算法任务内调用")
    iterator = awaitable.__await__()
    try:
        waiting = next(iterator)
        while True:
            try:
                result = parent.switch(waiting)
            except BaseException as exc:
                waiting = iterator.throw(exc)
            else:
                waiting = iterator.send(result)
    except StopIteration as done:
        return done.value


@coroutine
def _cooperate(coro):
    # 同步读取和普通 await 使用同一个 Task，取消也沿原调用栈传播。
    stack = greenlet(suspend)
    stack.gr_context = getcurrent().gr_context
    waiting = stack.switch(coro)
    while not stack.dead:
        try:
            result = yield waiting
        except BaseException as exc:
            waiting = stack.throw(exc)
        else:
            waiting = stack.switch(result)
    return waiting


async def _run(coro):
    return await _cooperate(coro)


def _task(loop, coro, **kwargs):
    owner = _owner.get()
    if owner is None:
        return asyncio.Task(coro, loop=loop, **kwargs)
    task = asyncio.Task(_run(coro), loop=loop, **kwargs)
    owner.tasks.add(task)
    if owner.closed:
        task.cancel()

    def release(done):
        owner.tasks.discard(done)
        # 外层任务可能在第一次推进前已被撤回。
        if done.cancelled() and inspect.iscoroutine(coro):
            coro.close()

    task.add_done_callback(release)
    return task


class _AccountLoop:
    def __init__(self, simulation):
        self.users = 0
        self.loop = asyncio.SelectorEventLoop() if simulation else asyncio.new_event_loop()
        self.loop.set_task_factory(_task)
        self.thread = Thread(target=self._serve, name="axile-asyncio")
        self.thread.start()
        self.settling = set()

    def _serve(self):
        with asyncio.Runner(loop_factory=lambda: self.loop):
            self.loop.run_forever()

    def settle(self, session):
        # 仿真共用一次空闲检查，避免多个实例互相把对方的检查当作待执行工作。
        if not self.settling:
            self.loop.call_soon(self._idle, 4096)
        self.settling.add(session)

    def _idle(self, budget):
        if self.loop._ready and budget:
            self.loop.call_soon(self._idle, budget - 1)
            return
        sessions, self.settling = self.settling, set()
        for session in sessions:
            if not budget:
                session.root.cancel()
            elif session.pending and not session.closed:
                session.outbox.put(None)


class Scope:
    """只在宿主线程接收工作和关闭，所有任务及子任务均在账户循环内回收。"""

    def __init__(self, account):
        self.account = account
        self.tasks = set()
        self.closed = False
        with _lock:
            if account not in _accounts:
                _accounts[account] = _AccountLoop(account is None)
            self.runtime = _accounts[account]
            self.runtime.users += 1
        self.loop = self.runtime.loop

    def submit(self, coro):
        """携带本实例上下文交付协程，子任务继承同一归属。"""
        token = _owner.set(self)
        try:
            return asyncio.run_coroutine_threadsafe(coro, self.loop)
        finally:
            _owner.reset(token)

    async def _drain(self):
        self.closed = True
        while pending := [task for task in self.tasks if not task.done()]:
            for task in pending:
                task.cancel()
            await asyncio.gather(*pending, return_exceptions=True)

    def close(self):
        """先解除本实例的所有等待，最后一个实例退出时关闭循环。"""
        asyncio.run_coroutine_threadsafe(self._drain(), self.loop).result()
        with _lock:
            self.runtime.users -= 1
            if self.runtime.users:
                return
            del _accounts[self.account]
        self.loop.call_soon_threadsafe(self.loop.stop)
        self.runtime.thread.join()
