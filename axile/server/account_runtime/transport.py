"""本机 gRPC 参数和每次启动独立的调用凭证。"""

from __future__ import annotations

import asyncio
import json
from types import SimpleNamespace

import grpc
from google.protobuf.descriptor_pb2 import MethodOptions
from google.protobuf.message import DecodeError
from loguru import logger

from axile.executor.instrument_catalog import CatalogError
from axile.server._native._core import Busy
from axile.server.account_runtime import account_pb2 as pb
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.error_details import exception_details

PROTOCOL_VERSION = 30
# protobuf 3.20 的纯 Python 运行时不会自动注册自定义选项。
if hasattr(MethodOptions, "RegisterExtension"):
    MethodOptions.RegisterExtension(pb.runtime_access)
_SERVICE = pb.DESCRIPTOR.services_by_name["AccountService"]
RUNTIME_METHODS = {
    f"/{_SERVICE.full_name}/{method.name}": access
    for method in _SERVICE.methods
    if (access := MethodOptions.FromString(method.GetOptions().SerializeToString()).Extensions[pb.runtime_access])
}


def encode(value) -> bytes:
    """保留现有公开 JSON 的整数、可选字段及原始时间精度。"""
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()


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


def _status(exc):
    if getattr(exc, "reason_code", None) == "CTP_NOT_INITIALIZED":
        return grpc.StatusCode.FAILED_PRECONDITION, "柜台尚未初始化"
    if isinstance(exc, Busy):
        return grpc.StatusCode.ABORTED, str(exc)
    if isinstance(exc, TimeoutError):
        return grpc.StatusCode.DEADLINE_EXCEEDED, "交易接口操作超时"
    if isinstance(exc, (ConnectionError, CatalogError)):
        return grpc.StatusCode.FAILED_PRECONDITION, "账户会话或合约来源不可用"
    if isinstance(exc, LookupError):
        return grpc.StatusCode.NOT_FOUND, "未找到对应账户记录"
    if isinstance(exc, NotImplementedError):
        return grpc.StatusCode.UNIMPLEMENTED, "交易接口不支持此操作"
    if isinstance(exc, (ValueError, DecodeError)):
        return grpc.StatusCode.INVALID_ARGUMENT, "请求参数或账户身份无效"
    return grpc.StatusCode.INTERNAL, "操作未完成，请核对账户状态"


class AccountServer:
    """tonic 持有传输层，账户循环只运行协议中声明的业务处理函数。"""

    def __init__(self, service):
        self.service = service
        self.handlers = []

    def add_generic_rpc_handlers(self, handlers):
        """保留本地回放入口注册的额外内部方法。"""
        self.handlers.extend(handlers)

    def listen(self, database, token, socket=None):
        """只把浏览器准入清单交给原生端点。"""
        return self.service.runtime.listen(database, token, set(RUNTIME_METHODS), socket)

    async def serve(self, server):
        """每个 RPC 独立执行。远端关闭时撤销对应任务，交易受理仍由账户接管。"""
        tasks = {}
        async with asyncio.TaskGroup() as group:
            while True:
                key, call = await server.receive()
                if call is None:
                    if task := tasks.get(key):
                        task.cancel()
                else:
                    task = group.create_task(self._invoke(call))
                    tasks[key] = task
                    task.add_done_callback(lambda _, k=key: tasks.pop(k, None))
                del call

    async def _invoke(self, call):
        try:
            if call.method == "Watch":
                await self.service.Watch(call)
            elif call.method == "ShareCatalog":
                await self.service.runtime.catalog.serve(call)
            elif call.method == "Execute":
                result = await self.service.Execute(call)
                call.finish(result.SerializeToString())
            elif method := _SERVICE.methods_by_name.get(call.method):
                request = getattr(pb, method.input_type.name).FromString(call.data)
                result = await getattr(self.service, call.method)(request, call)
                call.finish(result.SerializeToString())
            else:
                await self._extension(call)
        except Exception as exc:
            if not call.cancelled():
                code, message = _status(exc)
                if code == grpc.StatusCode.INTERNAL:
                    logger.exception("账户操作失败 method={}", call.method)
                details = exception_details(exc)
                details["retry_after"] = getattr(exc, "retry_after", 0)
                call.fail(code.value[0], message, json.dumps(details, ensure_ascii=False).encode())
        finally:
            call.finish(None)

    async def _extension(self, call):
        for handler in self.handlers:
            if method := handler.service(SimpleNamespace(method=call.method)):
                call.finish(await method.unary_unary(call.data, call))
                return
        call.fail(grpc.StatusCode.UNIMPLEMENTED.value[0], "未知账户方法", None)
