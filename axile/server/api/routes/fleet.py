"""总览多路复用。相同订阅共享子流，每个浏览器每个账户只待发一个完整帧。"""

import asyncio
import secrets
from collections import OrderedDict

import grpc
from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import Response, StreamingResponse
from google.protobuf.message import DecodeError
from loguru import logger

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.api.routes.runtime_proxy import _frame, _request
from axile.server.connection_runtime import matches_session

router = APIRouter(prefix="/fleet/axile.account.v1.FleetService")
_subscriptions = {}
_readers = {}
_FATAL = {
    grpc.StatusCode.PERMISSION_DENIED,
    grpc.StatusCode.UNAUTHENTICATED,
    grpc.StatusCode.INVALID_ARGUMENT,
    grpc.StatusCode.UNIMPLEMENTED,
    grpc.StatusCode.NOT_FOUND,
    grpc.StatusCode.FAILED_PRECONDITION,
}


async def _query(request):
    media = request.headers.get("content-type", "").partition(";")[0].strip().lower()
    if media not in {"application/grpc-web", "application/grpc-web+proto"}:
        raise HTTPException(415)
    try:
        return media, pb.FleetRequest.FromString(await _request(request, 65536))
    except DecodeError as exc:
        raise HTTPException(400) from exc


async def _forward(process, payload, subscribers):
    binding = process.binding
    delay = 1
    while matches_session(binding):
        try:
            watch = process.channel.unary_stream("/axile.account.v1.AccountService/Watch")
            call = watch(payload, metadata=(("x-axile-transport", "grpc-web"),))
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


def _unavailable(binding, publish):
    publish(
        binding,
        pb.AccountUpdate(
            account_id=binding.account_id, instance_id=binding.instance_id, watch_unavailable=True
        ).SerializeToString(),
    )


def _subscribe(key, process, publish):
    binding, payload = key
    if key not in _readers:
        subscribers = set()
        task = asyncio.create_task(_forward(process, payload, subscribers))
        _readers[key] = task, subscribers

        def finished(done):
            if not done.cancelled() and (error := done.exception()):
                logger.error("账户订阅异常退出 account_id={} error={}", binding.account_id, type(error).__name__)
            if _readers.get(key, (None,))[0] is done:
                del _readers[key]
                if matches_session(binding):
                    for notify in subscribers:
                        _unavailable(binding, notify)

        task.add_done_callback(finished)
    _readers[key][1].add(publish)


def _unsubscribe(key, publish):
    if key not in _readers:
        return
    task, subscribers = _readers[key]
    subscribers.discard(publish)
    if not subscribers:
        del _readers[key]
        task.cancel()


def _wanted(supervisor, query):
    accounts, equity, orders = map(set, (query.accounts, query.equity_accounts, query.order_accounts))
    return {
        (p.binding, pb.WatchRequest(summary=True, equity=k in equity, orders=k in orders).SerializeToString()): p
        for k, p in supervisor.processes.items()
        if p.alive() and (not accounts or k in accounts)
    }


async def _watch_active(query):
    supervisor = get_supervisor()
    token = secrets.token_urlsafe(24)
    ready = asyncio.Event()
    dirty = True

    def refresh():
        nonlocal dirty
        dirty = True
        ready.set()

    keys = set()
    pending = OrderedDict()

    def publish(binding, data):
        # 替换旧帧而不移动排队位置，热点账户不能挤占其他账户。
        pending[binding.account_id] = binding, data
        ready.set()

    _subscriptions[token] = query, refresh
    supervisor.listeners.add(refresh)
    try:
        yield _frame(0, pb.AccountUpdate(reset=True, subscription=token).SerializeToString())
        while True:
            ready.clear()
            if dirty:
                dirty = False
                wanted = _wanted(supervisor, _subscriptions[token][0])
                bindings = {key[0] for key in wanted}
                for key in keys - wanted.keys():
                    _unsubscribe(key, publish)
                    binding = key[0]
                    pending.pop(binding.account_id, None)
                    if binding not in bindings:
                        publish(binding, None)
                for key in wanted.keys() - keys:
                    _subscribe(key, wanted[key], publish)
                keys = set(wanted)
            while pending and not dirty:
                _, (binding, frame) = pending.popitem(last=False)
                if frame is None:
                    frame = pb.AccountUpdate(
                        account_id=binding.account_id, instance_id=binding.instance_id
                    ).SerializeToString()
                elif not matches_session(binding):
                    continue
                yield _frame(0, frame)
            try:
                await asyncio.wait_for(ready.wait(), 20)
            except TimeoutError:
                # 没有活跃账户时也保持流可达。
                yield _frame(0, b"")
    finally:
        supervisor.listeners.discard(refresh)
        _subscriptions.pop(token, None)
        for key in keys:
            _unsubscribe(key, publish)


@router.post("/Watch", response_class=StreamingResponse)
async def watch_fleet(request: Request) -> StreamingResponse:
    """首帧返回本次流专用的随机订阅标识。"""
    media, query = await _query(request)
    return StreamingResponse(
        _watch_active(query),
        media_type=media,
        headers={"Cache-Control": "no-store, no-transform", "X-Accel-Buffering": "no"},
    )


@router.post("/Select", response_class=Response)
async def select(request: Request) -> Response:
    """替换订阅范围，仅重建参数变化的子流。"""
    media, query = await _query(request)
    current = _subscriptions.get(query.subscription)
    if not current:
        return Response(_frame(0x80, b"grpc-status: 5\r\n"), media_type=media)
    _subscriptions[query.subscription] = query, current[1]
    current[1]()
    return Response(_frame(0, b"") + _frame(0x80, b"grpc-status: 0\r\n"), media_type=media)
