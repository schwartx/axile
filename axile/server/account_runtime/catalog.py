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
    InstrumentCatalog,
    catalog_deadline,
    catalog_remaining,
)
from axile.executor.instrument_catalog_records import Instrument
from axile.server.account_runtime import account_pb2 as pb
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
    query = None
    registered = None
    try:
        async for demand in stream:
            key = process.binding.account_id
            enabled = demand.enabled
            recent = max(_priorities.get(key, ""), demand.last_execution)
            _priorities[key] = recent
            current = demand.source_epoch, enabled, recent
            if current != registered:
                epoch = demand.source_epoch
                source = f"{process.instance_id}:{epoch}" if epoch else None
                if source != process.source:
                    if process.source:
                        catalog.unregister(process.source)
                    process.source = source
                    query = source_query(process, epoch, asyncio.get_running_loop()) if source else None
                registered = current
                if source and query:
                    catalog.register(
                        source, query, broker_type=demand.broker_type, enabled=enabled, last_execution=recent
                    )
            if enabled and process.source and not demand.symbols:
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
                            source_name=process.source,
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
        if process.source:
            catalog.unregister(process.source)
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
