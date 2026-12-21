"""按账户路由 WebSocket 请求和订阅。请求号仅在当前连接内有效，业务载荷由账户进程解释。"""

import asyncio
from urllib.parse import urlsplit

import grpc
from fastapi import APIRouter, WebSocket, WebSocketDisconnect
from google.protobuf.message import DecodeError

from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.account_runtime.transport import RUNTIME_METHODS, Busy
from axile.server.api.routes.account_lifecycle import watch_accounts

router = APIRouter()


async def _forward(supervisor, request, send):
    path = f"/axile.account.v1.AccountService/{request.method}"
    access = RUNTIME_METHODS.get(path)
    limit = 4 << 20 if access == pb.IMMEDIATE_LARGE else 1024
    if not access:
        return await send(request, status=grpc.StatusCode.PERMISSION_DENIED.value[0])
    if len(request.payload) > limit:
        return await send(request, status=grpc.StatusCode.RESOURCE_EXHAUSTED.value[0])
    try:
        if request.method == "Watch":
            return await _watch(supervisor, request, send)
        reply = await supervisor.forward(request.account_id, path, request.payload, access == pb.STANDARD)
    except Busy:
        code = grpc.StatusCode.ABORTED
    except LookupError:
        code = grpc.StatusCode.NOT_FOUND
    except ValueError:
        code = grpc.StatusCode.FAILED_PRECONDITION
    except ConnectionError:
        code = grpc.StatusCode.UNAVAILABLE
    except _core.RpcError as exc:
        return await send(request, status=exc.args[0])
    except WebSocketDisconnect:
        raise
    except Exception:
        code = grpc.StatusCode.INTERNAL
    else:
        return await send(request, reply)
    await send(request, status=code.value[0])


async def _watch(supervisor, request, send):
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
            subscription = process.native.subscribe(request.payload)
            try:
                while (frame := await subscription.next()) is not None:
                    status, payload = frame
                    if supervisor.current(account_id) is not process:
                        break
                    if status == grpc.StatusCode.INTERNAL.value[0]:
                        break
                    if status:
                        await send(request, status=status)
                        return
                    await send(request, payload)
                    unavailable = False
            finally:
                subscription.close()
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

    async def send(request, payload=None, status=0):
        frame = pb.RuntimeFrame(
            account_id=request.account_id, request_id=request.request_id, payload=payload, status=status
        )
        async with writer:
            await socket.send_bytes(frame.SerializeToString())

    async def run(key, request):
        try:
            if request.account_id == 0:
                await watch_accounts(request, send)
            else:
                await _forward(supervisor, request, send)
        finally:
            if streams.get(key) is asyncio.current_task():
                del streams[key]

    try:
        async with asyncio.TaskGroup() as group:
            try:
                async for request in _requests(socket, writer):
                    key = request.account_id, request.request_id
                    local = request.account_id == 0 and (
                        not request.HasField("payload") or (request.method == "WatchAccounts" and not request.payload)
                    )
                    if not request.request_id or (request.account_id <= 0 and not local):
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
