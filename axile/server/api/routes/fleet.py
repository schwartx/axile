"""按账户路由 WebSocket 订阅。订阅号仅在当前连接内有效，业务载荷由账户进程解释。"""

import asyncio
from urllib.parse import urlsplit

import grpc
from fastapi import APIRouter, WebSocket, WebSocketDisconnect
from google.protobuf.message import DecodeError

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import get_supervisor

router = APIRouter()


async def _forward(supervisor, request, send):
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
            watch = process.channel.unary_stream("/axile.account.v1.AccountService/Watch")
            call = watch(request.payload, metadata=(("x-axile-transport", "websocket"),))
            try:
                async for payload in call:
                    if supervisor.current(account_id) is not process:
                        break
                    await send(request, payload)
                    unavailable = False
            except grpc.aio.AioRpcError as exc:
                if exc.code() in (grpc.StatusCode.INVALID_ARGUMENT, grpc.StatusCode.PERMISSION_DENIED):
                    await send(request, None)
                    return
            finally:
                call.cancel()
            if not unavailable:
                await send(request, None)
                unavailable = True
            if supervisor.current(account_id) is process:
                await asyncio.sleep(1)
    finally:
        supervisor.listeners.discard(changed.set)


@router.websocket("/fleet")
async def fleet(socket: WebSocket):
    """单独取消子流，断开连接时释放该订阅者的全部子流。"""
    origin = socket.headers.get("origin")
    if origin and urlsplit(origin).netloc != socket.headers["host"]:
        await socket.close(code=1008)
        return
    await socket.accept()
    supervisor = get_supervisor()
    streams = {}
    writer = asyncio.Lock()

    async def send(request, payload):
        frame = pb.FleetFrame(account_id=request.account_id, subscription_id=request.subscription_id, payload=payload)
        async with writer:
            await socket.send_bytes(frame.SerializeToString())

    try:
        async with asyncio.TaskGroup() as group:
            try:
                while True:
                    message = await socket.receive()
                    if message["type"] == "websocket.disconnect":
                        break
                    data = message.get("bytes")
                    if data is None or len(data) > 1024:
                        await socket.close(code=1003)
                        break
                    if not data:
                        async with writer:
                            await socket.send_bytes(b"")
                        continue
                    request = pb.FleetFrame.FromString(data)
                    key = request.account_id, request.subscription_id
                    if min(key) <= 0:
                        await socket.close(code=1008)
                        break
                    if previous := streams.pop(key, None):
                        previous.cancel()
                    if request.HasField("payload"):
                        streams[key] = group.create_task(_forward(supervisor, request, send))
            except DecodeError:
                await socket.close(code=1007)
            finally:
                for task in streams.values():
                    task.cancel()
    except* WebSocketDisconnect:
        pass
