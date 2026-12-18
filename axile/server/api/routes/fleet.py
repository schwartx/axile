"""总览独立订阅：复用浏览器连接，不为订阅启动账户进程。"""

import asyncio

import grpc
from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import StreamingResponse
from google.protobuf.message import DecodeError

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.api.routes.runtime_proxy import _frame, _request
from axile.server.connection_runtime import matches_session

router = APIRouter()


async def _watch_active(equity: set[int]):
    """复用一条浏览器连接，仅转发已启动实例的公开 Watch 帧。"""
    queue = asyncio.Queue(maxsize=16)

    supervisor = get_supervisor()
    readers = {}

    async def forward(process):
        binding = process.binding
        watch = process.channel.unary_stream("/axile.account.v1.AccountService/Watch")
        payload = pb.WatchRequest(equity=binding.account_id in equity).SerializeToString()
        while matches_session(binding):
            call = watch(payload, metadata=(("x-axile-transport", "grpc-web"),))
            try:
                async for update in call:
                    if not matches_session(binding):
                        break
                    await queue.put((binding, update))
            except grpc.aio.AioRpcError:
                pass
            finally:
                call.cancel()
            if matches_session(binding):
                await asyncio.sleep(1)
        await queue.put((binding, None))

    async def follow():
        while True:
            started = supervisor.started
            for process in supervisor.processes.values():
                if process.alive() and process.instance_id not in readers:
                    readers[process.instance_id] = asyncio.create_task(forward(process))
            await started.wait()

    follower = asyncio.create_task(follow())
    try:
        # 空首帧使没有运行账户的浏览器也能确认订阅已建立。
        yield _frame(0, pb.AccountUpdate(reset=True).SerializeToString())
        while True:
            binding, frame = await queue.get()
            if frame is None:
                readers.pop(binding.instance_id, None)
                frame = pb.AccountUpdate(
                    account_id=binding.account_id, instance_id=binding.instance_id
                ).SerializeToString()
            elif not matches_session(binding):
                continue
            yield _frame(0, frame)
    finally:
        tasks = [follower, *readers.values()]
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)


@router.post("/fleet/axile.account.v1.FleetService/Watch", response_class=StreamingResponse)
async def watch_fleet(request: Request) -> StreamingResponse:
    """只允许选择权益采样账户，子流始终使用 Web 权限。"""
    media = request.headers.get("content-type", "").partition(";")[0].strip().lower()
    if media not in {"application/grpc-web", "application/grpc-web+proto"}:
        raise HTTPException(415)
    try:
        query = pb.FleetRequest.FromString(await _request(request, 65536))
    except DecodeError as exc:
        raise HTTPException(400) from exc
    return StreamingResponse(
        _watch_active(set(query.equity_accounts)),
        media_type=media,
        headers={"Cache-Control": "no-store, no-transform", "X-Accel-Buffering": "no"},
    )
