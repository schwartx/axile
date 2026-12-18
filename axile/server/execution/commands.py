"""主管只发送一次执行命令；回包丢失时凭请求标识查证。"""

from uuid import uuid4

import grpc
from loguru import logger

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
