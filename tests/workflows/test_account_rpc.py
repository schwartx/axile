"""通过原生账户服务验证忙时拒绝和受理幂等。"""

import asyncio
from contextlib import asynccontextmanager
from datetime import datetime
from functools import partial
from threading import Event
from types import SimpleNamespace

import grpc
import pytest
from google.protobuf import symbol_database

from axile.account.process import _settings
from axile.algorithms.utils.clock import SCHEDULER_TIMEZONE, get_default_clock, set_default_clock
from axile.shared._native import _core
from axile_protocol import account_pb2 as pb
from tests.conftest import native_store_call
from tests.support._execution_test_support import create_account


def account_stub(channel):
    """从协议描述绑定测试用 RPC，生产包无需 Python gRPC 客户端。"""
    service = pb.DESCRIPTOR.services_by_name["AccountService"]
    symbols = symbol_database.Default()
    stub = SimpleNamespace()
    modes = {True: "stream", False: "unary"}
    for method in service.methods:
        request = modes[method.client_streaming]
        response = modes[method.server_streaming]
        bind = getattr(channel, f"{request}_{response}")
        call = bind(
            f"/{service.full_name}/{method.name}",
            request_serializer=symbols.GetSymbol(method.input_type.full_name).SerializeToString,
            response_deserializer=symbols.GetSymbol(method.output_type.full_name).FromString,
        )
        setattr(stub, method.name, call)
    return stub


async def when_idle(method, request):
    """后台维护或结果提交可能短暂占用账户，只等待明确拒绝的请求。"""
    async with asyncio.timeout(5):
        call = method(request)
        while await call.code() == grpc.StatusCode.ABORTED:
            await asyncio.sleep(0.01)
            call = method(request)
        return await call


async def shutdown(stub):
    await stub.Terminate(pb.TerminateRequest(), timeout=3)
    await when_idle(stub.Shutdown, pb.Empty())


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
            stub = account_stub(channel)
            try:
                yield stub, runtime, clock, runtime.instance_id
            finally:
                await shutdown(stub)
                await asyncio.to_thread(runtime.wait)
    finally:
        set_default_clock(before)


def tq_account(native_database):
    """为隔离账户服务提供本地模拟配置。"""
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
    tq_account(native_database)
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
        for command, kind in (("clear", pb.ExecuteRequest.CLEAR_POSITIONS), ("new", pb.ExecuteRequest.REBALANCE)):
            with pytest.raises(grpc.aio.AioRpcError) as busy:
                await stub.Execute(pb.ExecuteRequest(command_id=command, kind=kind, trigger_source="manual"))
            assert busy.value.code() == grpc.StatusCode.ABORTED
        assert await stub.Execute(request, metadata=web) == first
        active = await asyncio.to_thread(native_store_call, native_database, "execution_receipts", {"account_id": 1})
        assert [row["execution_id"] for row in active] == [first.execution_id]
        await stub.Terminate(pb.TerminateRequest(execution_id=first.execution_id))
        release.set()
        receipt = await asyncio.to_thread(
            native_store_call, native_database, "execution_receipt", {"execution_id": first.execution_id}
        )
        assert receipt["status"] == "TERMINATED"
