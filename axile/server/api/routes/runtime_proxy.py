"""二进制 gRPC-Web 帧转换；消息负载对 HTTP 层不透明。"""

import asyncio

import grpc
from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import StreamingResponse

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.connection_runtime import matches_session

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
        process = await get_supervisor().get(account_id)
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


async def _watch_active(equity: set[int]):
    """复用一条浏览器连接，仅转发已启动实例的公开 Watch 帧。"""
    queue = asyncio.Queue(maxsize=16)

    async def forward(process):
        watch = process.channel.unary_stream("/axile.account.v1.AccountService/Watch")
        payload = pb.WatchRequest(equity=process.binding.account_id in equity).SerializeToString()
        call = watch(payload, metadata=(("x-axile-transport", "grpc-web"),))
        try:
            async for update in call:
                if not matches_session(process.binding):
                    break
                await queue.put(update)
        except grpc.aio.AioRpcError:
            pass
        finally:
            call.cancel()
        await queue.put(None)

    tasks = [asyncio.create_task(forward(p)) for p in get_supervisor().processes.values() if p.alive()]
    try:
        while tasks:
            frame = await queue.get()
            if frame is None:
                break
            yield _frame(0, frame)
    finally:
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
    yield _frame(0x80, b"grpc-status: 0\r\n")


@router.post("/runtime/{account_id}/axile.account.v1.AccountService/{method}", response_class=StreamingResponse)
async def proxy(account_id: int, method: str, request: Request) -> StreamingResponse:
    """只接收单帧未压缩请求，不转发浏览器元数据。"""
    if not method.isascii() or not method.isidentifier():
        raise HTTPException(404)
    media = request.headers.get("content-type", "").partition(";")[0].strip().lower()
    if media not in {"application/grpc-web", "application/grpc-web+proto"}:
        raise HTTPException(415)
    payload = await _request(request)
    if account_id == 0 and method == "Watch":
        try:
            equity = {int(key) for key in request.headers.get("x-equity-accounts", "").split(",") if key}
        except ValueError as exc:
            raise HTTPException(400) from exc
        frames = _watch_active(equity)
    else:
        frames = _response(account_id, method, payload)
    return StreamingResponse(
        frames,
        media_type=media,
        headers={"Cache-Control": "no-store, no-transform", "X-Accel-Buffering": "no"},
    )
