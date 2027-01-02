"""Python 算法插件。只有 drive 在宿主线程运行，协程只读写本实例的消息队列。"""

from __future__ import annotations

import asyncio
import json
from itertools import count
from math import isfinite
from queue import Empty, SimpleQueue
from threading import current_thread
from weakref import ref

import axile.trace as trace_context
from axile.algorithms.core.base import _readonly, resolve_algorithm_metadata
from axile.algorithms.core.context import AlgorithmContext, DirectContext, ExecutionError
from axile.algorithms.core.runtime import Scope, suspend
from axile.algorithms.exceptions import AlgorithmParamsError, execution_error_message
from axile.shared._native import _trading
from axile.shared.market_data import MarketDataUnavailableError
from axile.shared.order_param_model import OrderParamModel
from axile.shared.serialization import to_payload


def _resolve(raw):
    config = json.loads(raw)
    meta = resolve_algorithm_metadata(config["method"], config["broker"], OrderParamModel(config["model"]))
    try:
        return meta, meta.parse_params(config["params"])
    except (ValueError, TypeError) as exc:
        raise AlgorithmParamsError(f"算法 '{meta.name}' 的参数非法") from exc


def validate(raw):
    """插件加载时完成注册、柜台和参数检查，返回 Driver 所需的行权标志。"""
    return _resolve(raw)[0].option_exercise


def _failure(exc):
    if isinstance(exc, MemoryError) or getattr(exc, "requires_session_recovery", False):
        return dict(recovery=True)
    if isinstance(exc, ExecutionError):
        return dict(code=exc.code, message=str(exc), blocked=exc.blocked, retry=exc.retry_after)
    if isinstance(exc, MarketDataUnavailableError):
        return dict(code=exc.reason_code, message=str(exc), blocked=True)
    if isinstance(exc, _trading.AccountControlBlockedError):
        return dict(code="COMMON.ACCOUNT_CONTROL.BLOCKED", message=str(exc), blocked=True)
    if isinstance(exc, asyncio.CancelledError):
        return dict(code="COMMON.EXECUTION.CANCELLED", message="策略协程已取消")
    if getattr(exc, "return_code", None) is not None or getattr(exc, "order_rejected", False):
        return dict(code="COMMON.ORDER.REJECTED", message=execution_error_message(exc, "报单"))
    return dict(code="COMMON.EXECUTION.ERROR", message=execution_error_message(exc))


class _Lease:
    """ContextVar 的副本共享一个宿主引用，最后一个使用者退出后排队释放。"""

    def __init__(self, session, ident):
        self.owner = ref(session)
        self.ident = ident

    def __del__(self):
        if (session := self.owner()) is not None and not session.closed:
            session.post(dict(op="release", id=self.ident))


class Session:
    """实例独占请求编号和回执，协程共享账户循环。宿主是唯一能提交和撤回交易请求的一方。"""

    def __init__(self, config, symbol, rules):
        self.meta, self.params = _resolve(config)
        self.symbol = symbol.decode()
        self.rules = _readonly(json.loads(rules))
        self.serial = count(1)
        self.outbox = SimpleQueue()
        self.pending = {}
        self.closed = False
        self.scope = self.wake = None
        self.events = []

    def post(self, request):
        """通知宿主处理排队动作。"""
        self.outbox.put(request)
        if wake := self.wake:
            wake()

    def _request(self, op, **params):
        if self.closed:
            raise asyncio.CancelledError
        deadline = params.get("deadline")
        if deadline is not None:
            if not isfinite(deadline):
                raise ValueError("无效请求截止时间")
            params["deadline"] = max(0.0, deadline)
        return dict(op=op, id=next(self.serial), **params)

    def _check(self, op, event):
        if event["code"] == "COMMON.MARKET_DATA.UNAVAILABLE" and op in (
            "quote",
            "wait_quote",
            "market_trade",
            "volume",
        ):
            reason = event["message"].removeprefix("MarketDataUnavailableError: ")
            raise MarketDataUnavailableError(self.symbol, reason.removeprefix(f"{self.symbol} 行情不可用于交易："))
        if event["code"]:
            raise ExecutionError(event["code"], event["message"], event["blocked"], event["retry"])
        return event

    def read(self, op, **params):
        """即时读取仍由宿主裁决，挂起当前调用栈，允许其他实例继续执行。"""
        query = self._exchange(op, **params)
        if current_thread() is self.scope.runtime.thread:
            return suspend(query)
        return self.scope.submit(query).result()

    async def wait(self, op, **params):
        """在异步交接前持久化本实例记忆。"""
        self._flush_memory()
        return await self._exchange(op, **params)

    async def _exchange(self, op, **params):
        request = self._request(op, **params)
        ident = request["id"]
        future = self.loop.create_future()
        self.pending[ident] = future
        self.post(request)
        self._settle()
        try:
            return self._check(op, await future)
        finally:
            if self.pending.pop(ident, None) is not None and not self.closed:
                self.post(dict(op="withdraw", id=ident))

    def _flush_memory(self):
        # A deadline may end the task while it is waiting on the Driver.
        data = to_payload(self.memory)
        if data != self.saved:
            self.saved = self.read("memory", data=data)["data"]

    async def _run(self, start):
        token = trace_context._leg.set(start["data"].get("leg", 0))
        try:
            self.memory = self.read("memory")["data"]
            self.saved = to_payload(self.memory)
            try:
                context = DirectContext if start["data"].get("direct") else AlgorithmContext
                await context(self, start)._invoke()
            finally:
                if not self.closed:
                    self._flush_memory()
        finally:
            trace_context._leg.reset(token)

    def _finished(self, root):
        try:
            if root.cancelled():
                raise asyncio.CancelledError
            root.result()
            error = {}
        except BaseException as exc:
            if self.closed:
                return
            try:
                error = _failure(exc)
            except BaseException:
                error = dict(recovery=True)
        if not self.closed:
            self.post(self._request("finish", **error))

    def _deliver(self, events):
        for event in events:
            future = self.pending.pop(event["id"], None)
            if future is not None and not future.done():
                future.set_result(event)
        self._settle()

    def _settle(self):
        if not self.wake:
            self.scope.runtime.settle(self)

    def drive(self, raw, wake):
        """在宿主线程交付完整批次。仅仿真等待协程交还当前帧。"""
        event = json.loads(raw)
        event["data"] = json.loads(event["data"]) if event["data"] else None
        if self.scope is None:
            self.wake = wake
            self.scope = Scope(event["data"].get("runtime"))
            self.loop = self.scope.loop
            self.root = self.scope.submit(self._run(event))
            self.root.add_done_callback(self._finished)
        elif event["id"]:
            if event["quote"]:
                event["lease"] = _Lease(self, event["quote"])
            self.events.append(event)
        if event["more"]:
            return "[]"
        if self.events:
            self.loop.call_soon_threadsafe(self._deliver, self.events)
            self.events = []
        batch = []
        while True:
            try:
                action = self.outbox.get(block=self.wake is None)
            except Empty:
                break
            if action is None:
                break
            batch.append(action)
            if action["op"] == "finish":
                break
        return json.dumps(batch, allow_nan=False)

    def close(self):
        """只解除当前实例的请求，迟到结果不会转交其他实例。"""
        if self.closed:
            return
        self.closed = True
        self.wake = None
        if self.scope is not None:
            self.scope.close()
