"""二进制 gRPC-Web 帧转换；消息负载对 HTTP 层不透明。"""

import grpc
from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import StreamingResponse

from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.account_runtime.transport import Busy
from axile.server.connection_runtime import matches_session

router = APIRouter()


def _frame(flag: int, payload: bytes) -> bytes:
    return bytes([flag]) + len(payload).to_bytes(4, "big") + payload


async def _request(request: Request, limit: int = 1024) -> bytes:
    body = bytearray()
    async for chunk in request.stream():
        if len(body) + len(chunk) > limit:
            raise HTTPException(413)
        body.extend(chunk)
    if len(body) < 5 or body[0] or int.from_bytes(body[1:5], "big") != len(body) - 5:
        raise HTTPException(400)
    return bytes(body[5:])


async def _response(account_id: int, method: str, payload: bytes):
    code = grpc.StatusCode.OK
    try:
        process = await get_supervisor().get(
            account_id, wait=method not in {"Execute", "Terminate", "SaveCorrections", "RepairHistory"}
        )
        if not matches_session(process.binding):
            raise ConnectionError
        # HTTP/2 的响应流同时兼容一元调用；传输来源由代理标记，不采信浏览器元数据。
        call = process.channel.unary_stream(f"/axile.account.v1.AccountService/{method}")(
            payload, metadata=(("x-axile-transport", "grpc-web"),)
        )
        try:
            async for reply in call:
                if not matches_session(process.binding):
                    code = grpc.StatusCode.UNAVAILABLE
                    break
                yield _frame(0, reply)
        finally:
            call.cancel()
            if method == "Execute":
                # 清仓可能已提交停调度，即使回包丢失也只按持久化状态清理任务。
                from axile.server.execution.scheduler import reconcile_stopped_job

                await reconcile_stopped_job(account_id)
    except Busy:
        code = grpc.StatusCode.ABORTED
    except LookupError:
        code = grpc.StatusCode.NOT_FOUND
    except ValueError:
        code = grpc.StatusCode.FAILED_PRECONDITION
    except ConnectionError:
        code = grpc.StatusCode.UNAVAILABLE
    except grpc.aio.AioRpcError as exc:
        code = exc.code()
    except Exception:
        code = grpc.StatusCode.INTERNAL
    yield _frame(0x80, f"grpc-status: {code.value[0]}\r\n".encode("ascii"))


@router.post("/runtime/{account_id}/axile.account.v1.AccountService/{method}", response_class=StreamingResponse)
async def proxy(account_id: int, method: str, request: Request) -> StreamingResponse:
    """只接收单帧未压缩请求，不转发浏览器元数据。"""
    if not method.isascii() or not method.isidentifier():
        raise HTTPException(404)
    media = request.headers.get("content-type", "").partition(";")[0].strip().lower()
    if media not in {"application/grpc-web", "application/grpc-web+proto"}:
        raise HTTPException(415)
    limit = 4 << 20 if method in {"SaveCorrections", "RepairHistory"} else 1024
    return StreamingResponse(
        _response(account_id, method, await _request(request, limit)),
        media_type=media,
        headers={"Cache-Control": "no-store, no-transform", "X-Accel-Buffering": "no"},
    )
