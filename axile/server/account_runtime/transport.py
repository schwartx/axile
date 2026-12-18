"""本机 gRPC 参数和每次启动独立的调用凭证。"""

from __future__ import annotations

import json
import secrets
from collections.abc import Awaitable

import grpc
from google.protobuf.descriptor_pb2 import MethodOptions
from loguru import logger

from axile.executor.instrument_catalog import CatalogError
from axile.server.account_runtime import account_pb2 as pb
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.error_details import exception_details

PROTOCOL_VERSION = 15
# protobuf 3.20 的纯 Python 运行时不会自动注册自定义选项。
if hasattr(MethodOptions, "RegisterExtension"):
    MethodOptions.RegisterExtension(pb.grpc_web)
_SERVICE = pb.DESCRIPTOR.services_by_name["AccountService"]
_WEB_METHODS = frozenset(
    f"/{_SERVICE.full_name}/{method.name}"
    for method in _SERVICE.methods
    if MethodOptions.FromString(method.GetOptions().SerializeToString()).Extensions[pb.grpc_web]
)


def is_web(metadata) -> bool:
    """代理固定添加传输标记，不转发浏览器提供的元数据。"""
    return ("x-axile-transport", "grpc-web") in metadata


def encode(value) -> bytes:
    """保留现有公开 JSON 的整数、可选字段及原始时间精度。"""
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()


class Busy(RuntimeError):
    """当前操作不能与已受理的账户任务并发。"""


class AccountRPCError(RuntimeError):
    """保留柜台的机器码、原始诊断和重试时间。"""

    def __init__(self, error):
        self.execution_error = error.details()
        fields = json.loads(dict(error.trailing_metadata() or ()).get("axile-error-bin", b"{}"))
        self.reason_code = fields.get("code")
        self.technical_detail = fields.get("technical_detail")
        self.formatted_traceback = fields.get("traceback")
        self.retry_after = fields.get("retry_after", 0)
        self.error_scope = fields.get("error_scope")
        self.diagnostics = fields.get("diagnostics")
        self.retryable = fields.get("retryable", False)
        self.error_id = fields.get("error_id")
        self.exception_type = fields.get("exception_type")
        super().__init__(self.execution_error)


async def submit_execution(
    account_id: int, request: pb.ExecuteRequest | pb.ClearPositionsRequest
) -> pb.ExecutionAccepted:
    """同一账户串行提交；回包丢失时只核对原始 ID，绝不重发。"""
    from axile.server.account_runtime.supervisor import get_supervisor
    from axile.server.execution.supplements import account_lock

    async with account_lock(account_id):
        handle = await get_supervisor().get(account_id, for_execution=True)
        method = handle.stub.ClearPositions if isinstance(request, pb.ClearPositionsRequest) else handle.stub.Execute
        return await confirm_execution(account_id, request.execution_id, method(request, timeout=15))


async def confirm_execution(account_id: int, key: str, call: Awaitable[pb.ExecutionAccepted]) -> pb.ExecutionAccepted:
    """回包丢失时只按原始 ID 核对受理凭据，绝不重发。"""
    from axile.server.execution.receipts import receipt, sync_account_live

    try:
        accepted = await call
    except grpc.aio.AioRpcError as error:
        known = await receipt(key, account_id)
        if not known or known.account_id != account_id:
            logger.error("执行受理未确认，禁止自动重发 account_id={} execution_id={}", account_id, key)
            raise RuntimeError(f"执行受理未确认，请核对执行 {key}，请勿重复提交") from error
        accepted = pb.ExecutionAccepted(
            execution_id=known.execution_id,
            outcome=pb.ExecutionAccepted.CREATED if key == known.execution_id else pb.ExecutionAccepted.COALESCED,
        )
    if accepted.outcome in (pb.ExecutionAccepted.CREATED, pb.ExecutionAccepted.COALESCED):
        try:
            await sync_account_live(account_id)
        except Exception:
            logger.exception("受理后更新执行投影失败 account_id={}", account_id)
    return accepted


async def rpc(method, request, *, timeout: float | None = 30):
    """将只读和管理 RPC 的原生状态转换为已有 HTTP 业务异常，不重试。"""
    try:
        return await method(request, timeout=timeout)
    except grpc.aio.AioRpcError as exc:
        if exc.code() == grpc.StatusCode.DEADLINE_EXCEEDED:
            raise TimeoutError(exc.details()) from exc
        error = AccountRPCError(exc)
        if exc.code() == grpc.StatusCode.FAILED_PRECONDITION and not error.reason_code:
            raise AccountConnectionUnavailable(
                error.execution_error, cause=error, retry_after=error.retry_after
            ) from exc
        raise error from exc


OPTIONS = (
    ("grpc.enable_retries", 0),
    ("grpc.max_metadata_size", 1 << 20),
    ("grpc.max_send_message_length", 64 << 20),
    ("grpc.max_receive_message_length", 64 << 20),
)


class Authorization(grpc.aio.ServerInterceptor):
    """鉴权发生在读取业务请求之前，未授权的流也不能订阅。"""

    def __init__(self, token: str):
        self.authorization = f"Bearer {token}"

    async def intercept_service(self, continuation, handler_call_details):
        """把可处理的准入错误映射到原生状态，SDK 异常原文留在进程内。"""
        supplied = dict(handler_call_details.invocation_metadata).get("authorization", "")
        if not isinstance(supplied, str) or not secrets.compare_digest(self.authorization, supplied):

            async def reject(request, context):
                await context.abort(grpc.StatusCode.UNAUTHENTICATED, "账户凭证无效")

            return grpc.stream_stream_rpc_method_handler(reject)
        if is_web(handler_call_details.invocation_metadata) and handler_call_details.method not in _WEB_METHODS:

            async def deny(request, context):
                await context.abort(grpc.StatusCode.PERMISSION_DENIED, "该操作不支持 gRPC-Web")

            return grpc.stream_stream_rpc_method_handler(deny)
        handler = await continuation(handler_call_details)
        if handler is None or (method := handler.unary_unary) is None:
            return handler

        async def invoke(request, context):
            try:
                return await method(request, context)
            except Exception as exc:
                details = exception_details(exc)
                details["retry_after"] = getattr(exc, "retry_after", 0)
                context.set_trailing_metadata((("axile-error-bin", json.dumps(details, ensure_ascii=False).encode()),))
                if getattr(exc, "reason_code", None) == "CTP_NOT_INITIALIZED":
                    await context.abort(grpc.StatusCode.FAILED_PRECONDITION, "柜台尚未初始化")
                if isinstance(exc, Busy):
                    await context.abort(grpc.StatusCode.ABORTED, str(exc))
                if isinstance(exc, TimeoutError):
                    await context.abort(grpc.StatusCode.DEADLINE_EXCEEDED, "渠道操作超时")
                if isinstance(exc, (ConnectionError, CatalogError)):
                    await context.abort(grpc.StatusCode.FAILED_PRECONDITION, "账户会话或合约来源不可用")
                if isinstance(exc, LookupError):
                    await context.abort(grpc.StatusCode.NOT_FOUND, "未找到对应账户记录")
                if isinstance(exc, NotImplementedError):
                    await context.abort(grpc.StatusCode.UNIMPLEMENTED, "渠道不支持此操作")
                if isinstance(exc, ValueError):
                    await context.abort(grpc.StatusCode.INVALID_ARGUMENT, "请求参数或账户身份无效")
                logger.exception("账户操作失败 method={}", handler_call_details.method)
                await context.abort(grpc.StatusCode.INTERNAL, "操作未完成，请核对账户状态")

        return grpc.unary_unary_rpc_method_handler(invoke, handler.request_deserializer, handler.response_serializer)
