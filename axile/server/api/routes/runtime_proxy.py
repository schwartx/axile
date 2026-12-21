"""WebSocket 校验来源并收发二进制帧，账户路由与订阅由原生主管持有。"""

import asyncio
from urllib.parse import urlsplit

from fastapi import APIRouter, WebSocket, WebSocketDisconnect

from axile.server.account_config import validate_update
from axile.server.account_runtime.supervisor import get_supervisor

router = APIRouter()


@router.websocket("/runtime")
async def runtime_proxy(socket: WebSocket):
    """每条连接单独管理读写，断开时释放其全部订阅。"""
    origin = socket.headers.get("origin")
    if origin and urlsplit(origin).netloc != socket.headers["host"]:
        await socket.close(code=1008)
        return
    await socket.accept()
    channel = get_supervisor().socket()
    writer = asyncio.Lock()

    async def write():
        while True:
            frame = await channel.next()
            async with writer:
                await socket.send_bytes(frame)

    try:
        async with asyncio.TaskGroup() as group:
            task = group.create_task(write())
            try:
                while True:
                    message = await socket.receive()
                    if message["type"] == "websocket.disconnect":
                        break
                    data = message.get("bytes")
                    if data == b"":
                        async with writer:
                            await socket.send_bytes(b"")
                        continue
                    code = 1003 if data is None else channel.receive(data, validate_update)
                    if code:
                        async with writer:
                            await socket.close(code=code)
                        break
            finally:
                task.cancel()
    except* WebSocketDisconnect:
        pass
    finally:
        channel.close()
