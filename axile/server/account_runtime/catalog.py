"""主进程共享合约目录。账户串行提出资料需求，柜台查询使用独立的原生 unary RPC。"""

from __future__ import annotations

import asyncio
import concurrent.futures
import json
from functools import cache
from uuid import uuid4

import grpc
from loguru import logger

from axile.executor.instrument_catalog import (
    CatalogError,
    InstrumentCatalog,
    Query,
    catalog_deadline,
    catalog_query_scope,
    catalog_remaining,
)
from axile.executor.instrument_catalog_records import Instrument
from axile.server.account_runtime import account_pb2 as pb


def wire(row: Instrument) -> pb.Instrument:
    """保留可选规格和渠道静态扩展。"""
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
        self.channel = ""
        self.epoch = ""
        self.query: Query | None = None
        self.updated = self.loop.time()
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
            demand.channel = self.channel
            demand.enabled = self.account.is_started
            demand.last_execution = self.last_execution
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
        reply = self._request(pb.CatalogDemand(parameter_account_id=account_id, symbols=symbols), 60)
        return json.loads(reply.parameters_json)

    def bind(self, query: Query, *, channel: str = "") -> None:
        """绑定每次实际登录的来源身份。"""
        self.epoch, self.query, self.channel = uuid4().hex, query, channel
        self._request(pb.CatalogDemand(), 5)

    def close(self) -> None:
        """旧查询回调即刻失效，关闭时允许主进程已经退出。"""
        self.epoch, self.query = "", None
        if self._connected.is_set():
            try:
                self._request(pb.CatalogDemand(), 5)
            except Exception:
                logger.warning("目录来源已关闭，等待主进程注销")

    def progress(self, phase: str) -> None:
        """仅真实初始化进度可延长登录预算。"""
        self.updated = self.loop.time()

    def ensure(self, symbols, checkpoint=None, timeout=None, *, require_specs=False):
        """读取共享合约资料。"""
        return self.ensure_with_status(symbols, checkpoint, timeout, require_specs=require_specs)[0]

    def ensure_with_status(self, symbols, checkpoint=None, timeout=None, *, require_specs=False, cache_only=False):
        """保留等待补齐标志、交易检查点和请求预算。"""
        if timeout is None and not require_specs:
            timeout = 15.0
        demand = pb.CatalogDemand(symbols=symbols, timeout=timeout, require_specs=require_specs, cache_only=cache_only)
        reply = self._request(demand, timeout, checkpoint)
        return {key: instrument(row) for key, row in reply.rows.items()}, reply.waited_for_fill

    def fetch(self, request, timeout):
        """只允许已绑定会话执行实际查询。"""
        query = self.query
        if query is None or self.epoch != request.source_epoch:
            raise CatalogError("合约来源已经失效")
        with catalog_query_scope(catalog_deadline(timeout)):
            rows = query(None if request.full else list(request.symbols), timeout)
        if self.query is not query:
            raise CatalogError("合约来源已经切换")
        return pb.Instruments(rows=[wire(row) for row in rows])


_priorities: dict[int, str] = {}


@cache
def get_catalog() -> InstrumentCatalog:
    """主进程所有账户、预热和信号查询共享同一目录。"""
    return InstrumentCatalog()


async def close_catalog():
    """所有账户进程退出后释放共享目录。"""
    await asyncio.to_thread(get_catalog().close)
    get_catalog.cache_clear()
    _priorities.clear()


def _register(process, enabled, recent):
    if process.source:
        source, channel, epoch = process.source
        get_catalog().register(
            source,
            source_query(process, epoch, asyncio.get_running_loop()),
            channel=channel,
            enabled=enabled,
            last_execution=recent,
        )


async def share_catalog(process):
    """流失联只重建目录来源，不重发交易 RPC。"""
    while process.alive():
        try:
            await _share(process)
        except grpc.aio.AioRpcError:
            pass
        await asyncio.sleep(0.5)


async def _share(process):
    from axile.server.execution.catalog_preheat import arm_catalog_preheat

    catalog = get_catalog()
    stream = process.stub.ShareCatalog()
    source = None
    registered = None
    try:
        async for demand in stream:
            key = process.binding.account_id
            enabled = demand.enabled
            recent = max(_priorities.get(key, ""), demand.last_execution)
            _priorities[key] = recent
            current = demand.source_epoch, enabled, recent
            if current != registered:
                if source:
                    catalog.unregister(source)
                registered = current
                source = f"{process.instance_id}:{demand.source_epoch}" if demand.source_epoch else None
                process.source = (source, demand.channel, demand.source_epoch) if source else None
                _register(process, enabled, recent)
            if enabled and source and not demand.symbols:
                arm_catalog_preheat()
            reply = pb.CatalogReply()
            if demand.symbols:
                try:
                    if demand.HasField("parameter_account_id"):
                        from axile.server.account_runtime.supervisor import get_supervisor

                        provider = get_supervisor().current(demand.parameter_account_id)
                        if provider is None or provider is process:
                            raise ValueError("合约参数来源账户不可用")
                        parameters = await provider.stub.GetSignalParameters(
                            pb.Symbols(symbols=demand.symbols), timeout=60
                        )
                        reply.parameters_json = parameters.parameters_json
                    else:
                        rows, waited = await asyncio.to_thread(
                            catalog.ensure_with_status,
                            list(demand.symbols),
                            timeout=demand.timeout if demand.HasField("timeout") else None,
                            source_name=source,
                            require_specs=demand.require_specs,
                            cache_only=demand.cache_only,
                        )
                        for key, row in rows.items():
                            reply.rows[key].CopyFrom(wire(row))
                        reply.waited_for_fill = waited
                except Exception as exc:
                    reply.error = str(exc)
                    reply.reason_code = getattr(exc, "reason_code", "CATALOG.UNAVAILABLE")
                    reply.causes_json = json.dumps(getattr(exc, "causes", [])).encode()
            await stream.write(reply)
    finally:
        stream.cancel()
        if source:
            catalog.unregister(source)
        process.source = None


def source_query(process, epoch, loop):
    """主目录只持有同代账户的只读合约查询。"""

    async def fetch(symbols, timeout):
        request = pb.InstrumentsRequest(source_epoch=epoch, symbols=symbols, full=symbols is None)
        return await process.stub.GetInstruments(request, timeout=timeout)

    def query(symbols, timeout):
        future = asyncio.run_coroutine_threadsafe(fetch(symbols, timeout), loop)
        try:
            return [instrument(row) for row in future.result(timeout=timeout).rows]
        except (grpc.RpcError, TimeoutError) as exc:
            future.cancel()
            raise CatalogError(
                "柜台合约查询未完成", "CATALOG.TIMEOUT" if isinstance(exc, TimeoutError) else "CATALOG.UNAVAILABLE"
            ) from exc

    return query
