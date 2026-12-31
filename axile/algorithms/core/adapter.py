"""Python 算法插件。只有 drive 在宿主线程运行，协程只读写本实例的消息队列。"""

from __future__ import annotations

import asyncio
import json
from concurrent.futures import Future
from itertools import count
from math import isfinite
from queue import Empty, SimpleQueue
from threading import Lock, Thread
from weakref import ref

import axile.trace as trace_context
from axile.algorithms.core.base import _readonly, resolve_algorithm_metadata
from axile.algorithms.core.context import AlgorithmContext, DirectContext, ExecutionError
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
    """每个实例有独立的 asyncio 循环。宿主是唯一能提交和撤回交易请求的一方。"""

    def __init__(self, config, symbol, rules):
        self.meta, self.params = _resolve(config)
        self.symbol = symbol.decode()
        self.rules = _readonly(json.loads(rules))
        self.serial = count(1)
        self.outbox = SimpleQueue()
        self.pending = {}
        self.sync = {}
        self.lock = Lock()
        self.closed = False
        self.thread = self.wake = None
        self.events = []
        self.settling = False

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
        """同步 API 只阻塞调用协程的线程，宿主使用与异步请求相同的协议。"""
        with self.lock:
            request = self._request(op, **params)
            future = Future()
            self.sync[request["id"]] = future
            self.post(request)
        return self._check(op, future.result())

    async def wait(self, op, **params):
        """将一个协程等待与一个 ABI 请求绑定，取消时撤回对应请求。"""
        self._flush_memory()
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

    def _serve(self, start):
        try:
            with asyncio.Runner(loop_factory=lambda: self.loop):
                self.root = self.loop.create_task(self._run(start))
                self._settle()
                self.loop.run_until_complete(self.root)
            error = {}
        except BaseException as exc:
            if self.closed:
                return
            try:
                error = _failure(exc)
            except BaseException:
                # Even a broken exception property must unblock the host.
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
        # sim 只在本帧所有协程让出控制权后推进虚拟时间。
        if not self.wake and not self.settling:
            self.settling = True
            self.loop.call_soon(self._idle, 4096)

    def _idle(self, budget):
        if self.loop._ready:
            if budget == 0:
                self.root.cancel("算法连续同步唤醒超限")
                return
            self.loop.call_soon(self._idle, budget - 1)
        else:
            self.settling = False
            if self.pending and not self.root.done():
                self.outbox.put(None)

    def drive(self, raw, wake):
        """交付同批结果，按请求顺序取出本轮动作。实盘没有待发动作时立即返回。"""
        event = json.loads(raw)
        event["data"] = json.loads(event["data"]) if event["data"] else None
        if self.thread is None:
            self.wake = wake
            self.loop = asyncio.new_event_loop() if wake else asyncio.SelectorEventLoop()
            self.thread = Thread(target=self._serve, args=(event,), name="axile-algorithm")
            self.thread.start()
        elif event["id"]:
            if event["quote"]:
                event["lease"] = _Lease(self, event["quote"])
            with self.lock:
                sync = self.sync.pop(event["id"], None)
            if sync is not None:
                sync.set_result(event)
            else:
                self.events.append(event)
        if event["more"]:
            return "[]"
        if self.events:
            if not self.loop.is_closed():
                try:
                    self.loop.call_soon_threadsafe(self._deliver, self.events)
                except RuntimeError:
                    if not self.loop.is_closed():
                        raise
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
            if action["op"] == "finish" or action["id"] in self.sync and action["op"] != "release":
                break
        return json.dumps(batch, allow_nan=False)

    def close(self):
        """先解除同步等待再取消协程，退出后不再调用宿主。"""
        with self.lock:
            if self.closed:
                return
            self.closed = True
            for future in self.sync.values():
                future.cancel()
            self.sync.clear()
        if self.thread:
            if not self.loop.is_closed():
                try:
                    self.loop.call_soon_threadsafe(lambda: self.root.cancel())
                except RuntimeError:
                    pass
            self.thread.join()
        self.wake = None
