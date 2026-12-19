"""按账户路由 WebSocket 请求和订阅。请求号仅在当前连接内有效，业务载荷由账户进程解释。"""

import asyncio
from urllib.parse import urlsplit

import grpc
from fastapi import APIRouter, WebSocket, WebSocketDisconnect
from google.protobuf.message import DecodeError

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.account_runtime.transport import RUNTIME_METHODS, Busy
from axile.server.connection_runtime import matches_session

router = APIRouter()
_METADATA = (("x-axile-transport", "websocket"),)


async def _command(supervisor, request, path, access):
    process = await supervisor.get(request.account_id, wait=access == pb.STANDARD)
    if not matches_session(process.binding):
        raise ConnectionError
    reply = await process.channel.unary_unary(path)(request.payload, metadata=_METADATA)
    if not matches_session(process.binding):
        raise ConnectionError
    return reply


async def _forward(supervisor, request, send):
    path = f"/axile.account.v1.AccountService/{request.method}"
    access = RUNTIME_METHODS.get(path)
    limit = 4 << 20 if access == pb.IMMEDIATE_LARGE else 1024
    if not access:
        return await send(request, status=grpc.StatusCode.PERMISSION_DENIED)
    if len(request.payload) > limit:
        return await send(request, status=grpc.StatusCode.RESOURCE_EXHAUSTED)
    try:
        if request.method == "Watch":
            return await _watch(supervisor, request, path, send)
        reply = await _command(supervisor, request, path, access)
    except asyncio.CancelledError:
        # 账户进程退出时 gRPC 也会取消在途调用，浏览器仍需收到结果未知。
        if asyncio.current_task().cancelling():
            raise
        code = grpc.StatusCode.UNAVAILABLE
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
    except WebSocketDisconnect:
        raise
    except Exception:
        code = grpc.StatusCode.INTERNAL
    else:
        return await send(request, reply)
    await send(request, status=code)


async def _watch(supervisor, request, path, send):
    account_id = request.account_id
    changed = asyncio.Event()
    supervisor.listeners.add(changed.set)
    unavailable = False
    try:
        while True:
            changed.clear()
            process = supervisor.current(account_id)
            if process is None:
                if not unavailable:
                    await send(request, None)
                    unavailable = True
                await changed.wait()
                continue
            watch = process.channel.unary_stream(path)
            call = watch(request.payload, metadata=_METADATA)
            try:
                async for payload in call:
                    if supervisor.current(account_id) is not process:
                        break
                    await send(request, payload)
                    unavailable = False
            except asyncio.CancelledError:
                if asyncio.current_task().cancelling():
                    raise
            except grpc.aio.AioRpcError as exc:
                if exc.code() in (grpc.StatusCode.INVALID_ARGUMENT, grpc.StatusCode.PERMISSION_DENIED):
                    raise
            finally:
                call.cancel()
            if not unavailable:
                await send(request, None)
                unavailable = True
            if supervisor.current(account_id) is process:
                await asyncio.sleep(1)
    finally:
        supervisor.listeners.discard(changed.set)


async def _requests(socket, writer):
    try:
        while True:
            message = await socket.receive()
            if message["type"] == "websocket.disconnect":
                break
            data = message.get("bytes")
            if data is None or len(data) > (4 << 20) + 128:
                await socket.close(code=1003)
                break
            if not data:
                async with writer:
                    await socket.send_bytes(b"")
                continue
            request = pb.RuntimeFrame.FromString(data)
            yield request
    except DecodeError:
        await socket.close(code=1007)


@router.websocket("/runtime")
async def runtime_proxy(socket: WebSocket):
    """单独取消子流，断开连接时释放该订阅者的全部子流。"""
    origin = socket.headers.get("origin")
    if origin and urlsplit(origin).netloc != socket.headers["host"]:
        await socket.close(code=1008)
        return
    await socket.accept()
    supervisor = get_supervisor()
    streams = {}
    writer = asyncio.Lock()

    async def send(request, payload=None, status=grpc.StatusCode.OK):
        frame = pb.RuntimeFrame(
            account_id=request.account_id, request_id=request.request_id, payload=payload, status=status.value[0]
        )
        async with writer:
            await socket.send_bytes(frame.SerializeToString())

    async def run(key, request):
        try:
            await _forward(supervisor, request, send)
        finally:
            if streams.get(key) is asyncio.current_task():
                del streams[key]

    try:
        async with asyncio.TaskGroup() as group:
            try:
                async for request in _requests(socket, writer):
                    key = request.account_id, request.request_id
                    if min(key) <= 0:
                        await socket.close(code=1008)
                        break
                    if not request.HasField("payload"):
                        if task := streams.pop(key, None):
                            task.cancel()
                    elif key in streams:
                        await socket.close(code=1008)
                        break
                    else:
                        streams[key] = group.create_task(run(key, request))
            finally:
                for task in streams.values():
                    task.cancel()
    except* WebSocketDisconnect:
        pass
