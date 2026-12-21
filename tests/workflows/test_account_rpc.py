"""跨语言受理回归。断线重试和忙时的新请求均不能再产生一笔执行。"""

import asyncio
from unittest.mock import AsyncMock

import grpc
import pytest

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import execution
from axile.server.account_runtime.account_pb2_grpc import AccountServiceStub
from axile.server.account_runtime.runtime import AccountRuntime
from axile.server.account_runtime.schedule import market_session
from axile.server.account_runtime.service import AccountService
from axile.server.account_runtime.transport import AccountServer
from axile.server.connection_state import begin_connection_instance
from axile.server.core import db
from axile.server.execution import receipts
from axile.server.repositories import get_account
from tests.support._execution_test_support import create_account


@pytest.fixture
async def account_rpc(native_database, monkeypatch):
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    monkeypatch.setattr(execution, "_run", AsyncMock())
    create_account(native_database, portfolio_id=None)
    account = await get_account(1)
    runtime = AccountRuntime(account, begin_connection_instance(account))
    endpoint = AccountServer(AccountService(runtime))
    server = endpoint.listen(str(native_database), "test")
    serving = asyncio.create_task(endpoint.serve(server))
    credentials = grpc.composite_channel_credentials(
        grpc.local_channel_credentials(), grpc.access_token_call_credentials("test")
    )
    try:
        async with grpc.aio.secure_channel(f"127.0.0.1:{server.port}", credentials) as channel:
            yield runtime, AccountServiceStub(channel)
    finally:
        serving.cancel()
        await asyncio.gather(serving, return_exceptions=True)
        await asyncio.to_thread(server.stop)


@pytest.mark.anyio
async def test_busy_account_never_queues_or_replaces_execution(account_rpc, monkeypatch):
    runtime, stub = account_rpc
    monkeypatch.setattr(AccountRuntime, "ready", property(lambda _: True))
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
    await execution.begin(runtime, first.execution_id, market_session(runtime.config))
    with pytest.raises(grpc.aio.AioRpcError) as busy:
        await stub.Execute(
            pb.ExecuteRequest(kind=pb.ExecuteRequest.REBALANCE, trigger_source="manual", command_id="new")
        )
    assert busy.value.code() == grpc.StatusCode.ABORTED
    assert await stub.Execute(request, metadata=web) == first
    assert [r.execution_id for r in await receipts.open_receipts(1)] == [first.execution_id]
