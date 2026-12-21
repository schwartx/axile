"""本机 gRPC 参数和每次启动独立的调用凭证。"""

from __future__ import annotations

import json

import grpc
from google.protobuf.descriptor_pb2 import MethodOptions

from axile.server._native._core import Busy as Busy
from axile.server.account_runtime import account_pb2 as pb
from axile.server.connection_state import AccountConnectionUnavailable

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
