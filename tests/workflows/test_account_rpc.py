"""通过原生账户服务验证忙时拒绝和受理幂等。"""

import asyncio
from contextlib import asynccontextmanager
from datetime import datetime

import grpc
import pytest

from axile.brokers.schedule_clock import SCHEDULER_TIMEZONE
from axile.executor.algorithms.utils.clock import get_default_clock, set_default_clock
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.account_pb2_grpc import AccountServiceStub
from axile.server.account_runtime.process import _settings
from axile.server.account_runtime.sdk import BrokerSDK
from axile.server.core import db
from axile.server.execution import receipts
from tests.support._execution_test_support import create_account


@asynccontextmanager
async def account_rpc(path, *, scheduled=False):
    """不开额度确认流，执行会停在交易前，测试可验证此时的受理与终止。"""
    before = get_default_clock()
    point = datetime(2026, 12, 18, 9, 17, tzinfo=SCHEDULER_TIMEZONE)
    clock = _core.AccountClock(int(point.timestamp() * 1_000_000))
    sdk = BrokerSDK()
    settings = _settings()
    set_default_clock(clock)
    try:
        runtime = _core.AccountRuntime.start(str(path), 1, "test", sdk, settings, clock, diagnostic=not scheduled)
        credentials = grpc.composite_channel_credentials(
            grpc.local_channel_credentials(), grpc.access_token_call_credentials("test")
        )
        async with grpc.aio.secure_channel(f"127.0.0.1:{runtime.port}", credentials) as channel:
            stub = AccountServiceStub(channel)
            try:
                yield stub, sdk, clock, runtime.instance_id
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


@pytest.mark.anyio
async def test_busy_account_never_queues_or_replaces_execution(native_database, monkeypatch):
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    create_account(native_database, portfolio_id=None)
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
        assert (await receipts.receipt(first.execution_id)).status.value == "TERMINATED"
