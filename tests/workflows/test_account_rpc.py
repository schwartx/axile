"""通过原生账户服务验证忙时拒绝和受理幂等。"""

import asyncio
from contextlib import asynccontextmanager
from datetime import datetime
from functools import partial
from threading import Event

import grpc
import pytest

from axile.account.process import _settings
from axile.algorithms.utils.clock import SCHEDULER_TIMEZONE, get_default_clock, set_default_clock
from axile.main.execution import receipts
from axile.shared._native import _core
from axile.shared.core import db
from axile.shared.protocol import account_pb2 as pb
from axile.shared.protocol.account_pb2_grpc import AccountServiceStub
from tests.support._execution_test_support import create_account


@asynccontextmanager
async def account_rpc(path, *, scheduled=False):
    """使用隔离的本机账户服务和可控交易时钟。"""
    before = get_default_clock()
    point = datetime(2026, 12, 18, 9, 17, tzinfo=SCHEDULER_TIMEZONE)
    clock = _core.AccountClock(int(point.timestamp() * 1_000_000))
    settings = _settings()
    set_default_clock(clock)
    try:
        runtime = _core.AccountWorker.start(str(path), 1, "test", settings, clock, diagnostic=not scheduled)
        credentials = grpc.composite_channel_credentials(
            grpc.local_channel_credentials(), grpc.access_token_call_credentials("test")
        )
        async with grpc.aio.secure_channel(f"127.0.0.1:{runtime.port}", credentials) as channel:
            stub = AccountServiceStub(channel)
            try:
                yield stub, runtime, clock, runtime.instance_id
            finally:
                await stub.Terminate(pb.TerminateRequest(), timeout=3)
                async with asyncio.timeout(5):
                    while True:
                        try:
                            await stub.Shutdown(pb.Empty())
                            break
                        except grpc.aio.AioRpcError as exc:
                            if exc.code() != grpc.StatusCode.ABORTED:
                                raise
                            await asyncio.sleep(0.01)
                await asyncio.to_thread(runtime.wait)
    finally:
        set_default_clock(before)


def tq_account(native_database, monkeypatch):
    """为隔离账户服务提供本地模拟配置。"""
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    create_account(
        native_database,
        broker_type="tq",
        portfolio_id=None,
        account_config={"account_mode": "sim", "tq_username": "test", "tq_password": "test"},
    )


def hold_connection(release):
    """在连接阶段保持执行占用，直到测试发出终止命令。"""
    release.wait(5)
    raise ConnectionError("测试连接结束")


@pytest.mark.anyio
async def test_busy_account_never_queues_or_replaces_execution(native_database, monkeypatch):
    tq_account(native_database, monkeypatch)
    release = Event()
    monkeypatch.setattr("axile.brokers.tq.broker.TQBroker.connect", partial(hold_connection, release))
    async with account_rpc(native_database) as (stub, *_):
        web = (("x-axile-transport", "websocket"),)
        request = pb.ExecuteRequest(kind=pb.ExecuteRequest.REBALANCE, trigger_source="scheduler", command_id="a" * 32)
        with pytest.raises(grpc.aio.AioRpcError) as denied:
            await stub.Execute(request, metadata=web)
        assert denied.value.code() == grpc.StatusCode.INVALID_ARGUMENT
        request.trigger_source = "manual"
        first = await stub.Execute(request, metadata=web)
        known = await stub.GetExecution(pb.ExecutionQuery(execution_id=request.command_id), metadata=web)
        assert known.execution_id == first.execution_id != request.command_id
        clear = pb.ExecuteRequest(command_id="clear", kind=pb.ExecuteRequest.CLEAR_POSITIONS, trigger_source="manual")
        with pytest.raises(grpc.aio.AioRpcError) as busy:
            await stub.Execute(clear)
        assert busy.value.code() == grpc.StatusCode.ABORTED
        with pytest.raises(grpc.aio.AioRpcError) as busy:
            await stub.Execute(
                pb.ExecuteRequest(kind=pb.ExecuteRequest.REBALANCE, trigger_source="manual", command_id="new")
            )
        assert busy.value.code() == grpc.StatusCode.ABORTED
        assert await stub.Execute(request, metadata=web) == first
        assert [r.execution_id for r in await receipts.open_receipts(1)] == [first.execution_id]
        await stub.Terminate(pb.TerminateRequest(execution_id=first.execution_id))
        release.set()
        assert (await receipts.receipt(first.execution_id)).status.value == "TERMINATED"
