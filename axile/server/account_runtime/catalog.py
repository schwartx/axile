"""主进程共享合约目录。账户串行提出资料需求，柜台查询使用独立的原生 unary RPC。"""

from __future__ import annotations

import asyncio
import concurrent.futures
import json
from collections.abc import Callable
from functools import cache
from itertools import batched
from uuid import uuid4

import grpc
from loguru import logger

from axile.executor.instrument_catalog import (
    CatalogError,
    CatalogLimits,
    catalog_deadline,
    catalog_keys,
    catalog_remaining,
)
from axile.executor.instrument_catalog_records import Instrument, catalog_date
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.core.db import database_path
from axile.server.portfolio_runner import QUERY_BATCH_SIZE


def wire(row: Instrument) -> pb.Instrument:
    """保留可选规格和交易接口静态扩展。"""
    return pb.Instrument(
        exchange=row.exchange,
        symbol=row.symbol,
        kind=row.kind,
        multiplier=row.multiplier,
        tick=row.tick,
        expiry=row.expiry,
        extra_json=json.dumps(dict(row.extra), allow_nan=False).encode(),
    )


def instrument(row: pb.Instrument) -> Instrument:
    """缺少规格的合约仍然可以参与目录搜索。"""
    return Instrument(
        row.exchange,
        row.symbol,
        row.kind,
        row.multiplier if row.HasField("multiplier") else None,
        row.tick if row.HasField("tick") else None,
        row.expiry,
        json.loads(row.extra_json),
    )


class CatalogProvider:
    """对接现有同步 SDK。只有交易线程等待资料，gRPC 循环继续服务柜台来源。"""

    def __init__(self, account) -> None:
        self.loop = asyncio.get_running_loop()
        self.account = account
        self.last_execution = ""
        self._priority = None
        self.broker_type = ""
        self.epoch = ""
        self.query: Callable[[list[str] | None], list[Instrument]] | None = None
        self._stream = None
        self._serial = asyncio.Lock()
        self._connected = asyncio.Event()

    async def serve(self, context) -> None:
        """每个流只允许一问一答。超时或取消后整流作废，迟到响应无法被复用。"""
        if self._stream is not None:
            await context.abort(grpc.StatusCode.ALREADY_EXISTS, "目录已有订阅")
        ended = asyncio.Event()
        self._stream = context, ended
        self._connected.set()
        try:
            await self._exchange(pb.CatalogDemand())
            await ended.wait()
        finally:
            self._connected.clear()
            self._stream = None

    async def update_priority(self, *, preheat=False) -> None:
        """复用已建立的目录流更新来源优先级，未连接时由下一次注册携带。"""
        if not preheat and self._priority == (self.account.is_started, self.last_execution):
            return
        if not self.epoch or not self._connected.is_set():
            return
        try:
            async with asyncio.timeout(2):
                await self._exchange(pb.CatalogDemand())
        except Exception:
            logger.exception("目录优先级更新失败，等待下一次资料请求")

    def end_stream(self) -> None:
        """账户资源释放后让当前 RPC 正常返回。"""
        if self._stream is not None:
            self._stream[1].set()

    async def _exchange(self, demand):
        async with self._serial:
            await asyncio.wait_for(self._connected.wait(), 5)
            if self._stream is None or self._stream[1].is_set():
                raise CatalogError("合约目录连接已结束")
            context, ended = self._stream
            demand.source_epoch = self.epoch
            demand.broker_type = self.broker_type
            demand.enabled = self.account.is_started
            demand.last_execution = self.last_execution
            demand.as_of = catalog_date()
            if self.epoch and demand.enabled and not demand.symbols:
                from axile.server.execution.catalog_preheat import preheat_window

                if window := preheat_window():
                    demand.preheat_session = window[0]
            try:
                await context.write(demand)
                reply = await context.read()
                if not isinstance(reply, pb.CatalogReply):
                    raise CatalogError("合约目录连接已结束")
            except BaseException:
                ended.set()
                raise
            self._priority = demand.enabled, demand.last_execution
            if reply.error:
                raise CatalogError(reply.error, reply.reason_code, causes=json.loads(reply.causes_json))
            return reply

    def _request(self, demand, timeout, checkpoint=None):
        deadline = catalog_deadline(timeout)
        future = asyncio.run_coroutine_threadsafe(self._exchange(demand), self.loop)
        try:
            while True:
                if checkpoint:
                    checkpoint()
                remaining = catalog_remaining(deadline)
                try:
                    return future.result(timeout=min(remaining or 0.1, 0.1))
                except concurrent.futures.TimeoutError:
                    if future.done():
                        return future.result()
        finally:
            future.cancel()

    def contract_parameters(self, account_id, symbols):
        """经现有目录流请求另一个账户提供的只读参数。"""
        parameters = {}
        for batch in batched(symbols, QUERY_BATCH_SIZE):
            reply = self._request(pb.CatalogDemand(parameter_account_id=account_id, symbols=batch), 60)
            parameters.update(json.loads(reply.parameters_json))
        return parameters

    def bind(self, query: Callable[[list[str] | None], list[Instrument]], *, broker_type: str = "") -> None:
        """绑定每次实际登录的来源身份。"""
        self.epoch, self.query, self.broker_type = uuid4().hex, query, broker_type
        self._request(pb.CatalogDemand(), 5)

    def close(self) -> None:
        """旧查询回调即刻失效，关闭时允许主进程已经退出。"""
        self.epoch, self.query = "", None
        if self._connected.is_set():
            try:
                self._request(pb.CatalogDemand(), 5)
            except Exception:
                logger.warning("目录来源已关闭，等待主进程注销")

    def ensure(self, symbols, checkpoint=None, timeout=None, *, require_specs=False):
        """读取共享合约资料。"""
        return self.ensure_with_status(symbols, checkpoint, timeout, require_specs=require_specs)[0]

    def ensure_with_status(self, symbols, checkpoint=None, timeout=None, *, require_specs=False, cache_only=False):
        """缺省等待时限由共享目录统一决定。"""
        keys = catalog_keys(symbols)
        demand = pb.CatalogDemand(
            symbols=list(dict.fromkeys(keys.values())),
            timeout=timeout,
            require_specs=require_specs,
            cache_only=cache_only,
        )
        reply = self._request(demand, timeout, checkpoint)
        return {raw: instrument(reply.rows[key]) for raw, key in keys.items()}, reply.waited_for_fill

    def fetch(self, request):
        """只允许已绑定会话执行实际查询。"""
        query = self.query
        if query is None or self.epoch != request.source_epoch:
            raise CatalogError("合约来源已经失效")
        rows = query(None if request.full else list(request.symbols))
        if self.query is not query:
            raise CatalogError("合约来源已经切换")
        return pb.Instruments(rows=[wire(row) for row in rows])


@cache
def get_catalog() -> _core.InstrumentCatalog:
    """在线交易目录和已保存规格由原生主管隔离持有。"""
    limits = CatalogLimits.from_env()
    return _core.InstrumentCatalog(database_path(), limits.ensure, limits.demand_source, limits.source, limits.refresh)
