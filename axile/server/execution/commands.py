"""主管只发送一次执行命令；回包丢失时凭请求标识查证。"""

from uuid import uuid4

import grpc
from loguru import logger

from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.account_runtime.transport import Busy
from axile.server.execution.receipts import receipt


async def submit_execution(account_id: int, request: pb.ExecuteRequest) -> pb.ExecutionAccepted:
    """请求标识只供丢包查证，不作为执行标识。"""
    process = await get_supervisor().get(account_id, wait=False)
    key = request.command_id = request.command_id or uuid4().hex
    try:
        return await process.stub.Execute(request, timeout=15)
    except grpc.aio.AioRpcError as error:
        if error.code() == grpc.StatusCode.ABORTED:
            raise Busy(error.details()) from error
        known = await receipt(key, account_id)
        if not known or known.account_id != account_id:
            logger.error("执行受理未确认，禁止自动重发 account_id={} command_id={}", account_id, key)
            raise RuntimeError(f"执行受理未确认，请核对请求 {key}，请勿重复提交") from error
        return pb.ExecutionAccepted(execution_id=known.execution_id)
    finally:
        # 即使回包丢失也只按已提交的配置对齐，不从命令推断清仓成功。
        if request.kind == pb.ExecuteRequest.CLEAR_POSITIONS:
            from axile.server.execution.scheduler import reconcile_stopped_job

            await reconcile_stopped_job(account_id)


async def terminate_account(account, request: pb.TerminateRequest) -> pb.Termination:
    """交易账户统一由账户进程终止；信号账户没有交易进程。"""
    if account.trade_channel == SIGNAL_CHANNEL:
        from axile.server.execution.supplements import cancel_groups

        cancelled = await cancel_groups(account.id, request.reason or "terminated")
        return pb.Termination(supplements_cancelled=cancelled)
    process = await get_supervisor().get(account.id, wait=False)
    try:
        return await process.stub.Terminate(request, timeout=30)
    except grpc.aio.AioRpcError as error:
        if error.code() == grpc.StatusCode.ABORTED:
            raise Busy(error.details()) from error
        raise RuntimeError("终止结果未确认，请核对账户执行状态") from error
