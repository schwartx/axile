"""总览多路复用。相同订阅共享子流，每个浏览器每个账户只待发一个完整帧。"""

import asyncio
from collections import OrderedDict

import grpc
from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import StreamingResponse
from google.protobuf.message import DecodeError
from loguru import logger

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.api.routes.runtime_proxy import _frame, _request
from axile.server.connection_runtime import matches_session

router = APIRouter(prefix="/fleet/axile.account.v1.FleetService")
_readers = {}
_FATAL = {
    grpc.StatusCode.PERMISSION_DENIED,
    grpc.StatusCode.UNAUTHENTICATED,
    grpc.StatusCode.INVALID_ARGUMENT,
    grpc.StatusCode.UNIMPLEMENTED,
    grpc.StatusCode.NOT_FOUND,
    grpc.StatusCode.FAILED_PRECONDITION,
}


async def _query(request, message):
    media = request.headers.get("content-type", "").partition(";")[0].strip().lower()
    if media not in {"application/grpc-web", "application/grpc-web+proto"}:
        raise HTTPException(415)
    try:
        return media, message.FromString(await _request(request, 65536))
    except DecodeError as exc:
        raise HTTPException(400) from exc


async def _forward(process, method, subscribers):
    binding = process.binding
    delay = 1
    while matches_session(binding):
        try:
            watch = process.channel.unary_stream(f"/axile.account.v1.AccountService/{method}")
            call = watch(b"", metadata=(("x-axile-transport", "grpc-web"),))
            try:
                stream = aiter(call)
                while matches_session(binding):
                    async with asyncio.timeout(10):
                        update = await anext(stream, None)
                    if update is None or not matches_session(binding):
                        break
                    for publish in subscribers:
                        publish(binding, update)
                    delay = 1
            finally:
                call.cancel()
        except grpc.aio.AioRpcError as exc:
            logger.warning("账户订阅中断 account_id={} code={}", binding.account_id, exc.code())
            if exc.code() in _FATAL:
                return
        except Exception:
            logger.exception("账户订阅读取失败 account_id={}", binding.account_id)
        if matches_session(binding):
            await asyncio.sleep(delay)
            delay = min(30, delay * 2)


def _notice(binding, method, *, unavailable=False):
    identity = dict(account_id=binding.account_id, instance_id=binding.instance_id)
    if method == "WatchEquity":
        return pb.EquitySample(**identity).SerializeToString()
    return pb.AccountSummary(**identity, watch_unavailable=unavailable).SerializeToString()


def _subscribe(process, method, publish):
    binding = process.binding
    key = binding, method
    if key not in _readers:
        subscribers = set()
        task = asyncio.create_task(_forward(process, method, subscribers))
        _readers[key] = task, subscribers

        def finished(done):
            if not done.cancelled() and (error := done.exception()):
                logger.error("账户订阅异常退出 account_id={} error={}", binding.account_id, type(error).__name__)
            if _readers.get(key, (None,))[0] is done:
                del _readers[key]
                if matches_session(binding):
                    for notify in subscribers:
                        notify(binding, _notice(binding, method, unavailable=True))

        task.add_done_callback(finished)
    _readers[key][1].add(publish)


def _unsubscribe(binding, method, publish):
    key = binding, method
    if key in _readers:
        task, subscribers = _readers[key]
        subscribers.discard(publish)
        if not subscribers:
            del _readers[key]
            task.cancel()


async def _watch_active(method, ids):
    supervisor = get_supervisor()
    ready = asyncio.Event()
    dirty = True
    bindings = set()
    pending = OrderedDict()

    def refresh():
        nonlocal dirty
        dirty = True
        ready.set()

    def publish(binding, data):
        # 热点账户覆盖自身旧帧，不改变其他账户的发送顺序。
        pending[binding.account_id] = binding, data
        ready.set()

    supervisor.listeners.add(refresh)
    try:
        yield _frame(0, pb.AccountSummary(reset=True).SerializeToString() if ids is None else b"")
        while True:
            ready.clear()
            if dirty:
                dirty = False
                wanted = {
                    p.binding: p for k, p in supervisor.processes.items() if p.alive() and (ids is None or k in ids)
                }
                for binding in bindings - wanted.keys():
                    _unsubscribe(binding, method, publish)
                    publish(binding, None)
                for binding in wanted.keys() - bindings:
                    _subscribe(wanted[binding], method, publish)
                bindings = set(wanted)
            while pending and not dirty:
                _, (binding, frame) = pending.popitem(last=False)
                if frame is None:
                    frame = _notice(binding, method)
                elif not matches_session(binding):
                    continue
                yield _frame(0, frame)
            try:
                await asyncio.wait_for(ready.wait(), 20)
            except TimeoutError:
                yield _frame(0, b"")
    finally:
        supervisor.listeners.discard(refresh)
        for binding in bindings:
            _unsubscribe(binding, method, publish)


def _stream(media, method, ids=None):
    return StreamingResponse(
        _watch_active(method, ids),
        media_type=media,
        headers={"Cache-Control": "no-store, no-transform", "X-Accel-Buffering": "no"},
    )


@router.post("/Watch", response_class=StreamingResponse)
async def watch_fleet(request: Request) -> StreamingResponse:
    """固定概览，跟随所有已启动账户。"""
    media, _ = await _query(request, pb.Empty)
    return _stream(media, "WatchSummary")


@router.post("/WatchEquity", response_class=StreamingResponse)
async def watch_equity(request: Request) -> StreamingResponse:
    """只为明确需要估值的账户申请行情。"""
    media, query = await _query(request, pb.EquityAccounts)
    return _stream(media, "WatchEquity", set(query.ids))
