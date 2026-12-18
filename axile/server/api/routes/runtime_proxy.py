"""二进制 gRPC-Web 帧转换；消息负载对 HTTP 层不透明。"""

import grpc
from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import StreamingResponse

from axile.server.account_runtime.supervisor import existing
from axile.server.connection_runtime import matches_session
from axile.server.repositories import get_account_snapshot

router = APIRouter()


def _frame(flag: int, payload: bytes) -> bytes:
    return bytes([flag]) + len(payload).to_bytes(4, "big") + payload


async def _request(request: Request) -> bytes:
    body = bytearray()
    async for chunk in request.stream():
        if len(body) + len(chunk) > 1024:
            raise HTTPException(413)
        body.extend(chunk)
    if len(body) < 5 or body[0] or int.from_bytes(body[1:5], "big") != len(body) - 5:
        raise HTTPException(400)
    return bytes(body[5:])


async def _response(account_id: int, method: str, payload: bytes):
    code = grpc.StatusCode.OK
    try:
        account = await get_account_snapshot(account_id)
        if account is None or account.archived_at is not None:
            code = grpc.StatusCode.NOT_FOUND
        else:
            process = existing(account)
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
    return StreamingResponse(
        _response(account_id, method, await _request(request)),
        media_type=media,
        headers={"Cache-Control": "no-store, no-transform", "X-Accel-Buffering": "no"},
    )
