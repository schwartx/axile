"""本机 gRPC 参数和每次启动独立的调用凭证。"""

from __future__ import annotations

import secrets

import grpc
from loguru import logger

from axile.executor.instrument_catalog import CatalogError
from axile.server.account_runtime.runtime import Busy

OPTIONS = (
    ("grpc.enable_retries", 0),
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
        if not secrets.compare_digest(self.authorization, supplied):

            async def reject(request, context):
                await context.abort(grpc.StatusCode.UNAUTHENTICATED, "账户凭证无效")

            return grpc.stream_stream_rpc_method_handler(reject)
        handler = await continuation(handler_call_details)
        if handler is None or handler.request_streaming or handler.response_streaming:
            return handler

        async def invoke(request, context):
            try:
                return await handler.unary_unary(request, context)
            except Busy as exc:
                await context.abort(grpc.StatusCode.ABORTED, str(exc))
            except TimeoutError:
                await context.abort(grpc.StatusCode.DEADLINE_EXCEEDED, "渠道操作超时")
            except (ConnectionError, CatalogError):
                await context.abort(grpc.StatusCode.FAILED_PRECONDITION, "账户会话或合约来源不可用")
            except LookupError:
                await context.abort(grpc.StatusCode.NOT_FOUND, "未找到对应账户记录")
            except NotImplementedError:
                await context.abort(grpc.StatusCode.UNIMPLEMENTED, "渠道不支持此操作")
            except ValueError:
                await context.abort(grpc.StatusCode.INVALID_ARGUMENT, "请求参数或账户身份无效")
            except Exception as exc:
                if getattr(exc, "reason_code", None) == "CTP_NOT_INITIALIZED":
                    context.set_trailing_metadata((("axile-reason", "CTP_NOT_INITIALIZED"),))
                    await context.abort(grpc.StatusCode.FAILED_PRECONDITION, "柜台尚未初始化")
                logger.exception("账户操作失败 method={}", handler_call_details.method)
                await context.abort(grpc.StatusCode.INTERNAL, "操作未完成，请核对账户状态")

        return handler._replace(unary_unary=invoke)
