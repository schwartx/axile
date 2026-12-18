"""只向浏览器开放已有账户进程的二进制 gRPC-Web Watch。"""

from collections.abc import AsyncIterator

import grpc
from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import StreamingResponse
from google.protobuf.message import DecodeError

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.connection_runtime import matches_session
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.repositories import get_account_snapshot

router = APIRouter()


def _frame(flag: int, payload: bytes) -> bytes:
    return bytes([flag]) + len(payload).to_bytes(4, "big") + payload


async def _request(request: Request) -> pb.WatchRequest:
    body = bytearray()
    async for chunk in request.stream():
        if len(body) + len(chunk) > 1024:
            raise HTTPException(413)
        body.extend(chunk)
    if len(body) < 5 or body[0] or int.from_bytes(body[1:5], "big") != len(body) - 5:
        raise HTTPException(400)
    try:
        parsed = pb.WatchRequest.FromString(bytes(body[5:]))
    except DecodeError:
        raise HTTPException(400) from None
    return pb.WatchRequest(equity=parsed.equity)


def _public_update(update: pb.AccountUpdate) -> bytes:
    # 只公开连接摘要和估值，不公开账户内部诊断、原始委托和额度数据。
    public = pb.AccountUpdate(instance_id=update.instance_id, revision=update.revision, reset=update.reset)
    if update.HasField("connection"):
        source = update.connection
        public.connection.CopyFrom(
            pb.Connection(
                trading=pb.TradingConnection(status=source.trading.status),
                ready=source.ready,
                manually_disconnected=source.manually_disconnected,
                needs_reconciliation=source.needs_reconciliation,
                sequence=source.sequence,
                sampled_at_ms=source.sampled_at_ms,
            )
        )
        if source.HasField("market"):
            public.connection.market.CopyFrom(
                pb.MarketConnection(status=source.market.status, sampled_at_ms=source.market.sampled_at_ms)
            )
    if update.HasField("equity"):
        public.equity.CopyFrom(update.equity)
        public.DiscardUnknownFields()
    return public.SerializeToString()


async def _watch(account_id: int, query: pb.WatchRequest) -> AsyncIterator[bytes]:
    code = grpc.StatusCode.OK
    try:
        account = await get_account_snapshot(account_id)
        if account is None or account.archived_at is not None:
            code = grpc.StatusCode.NOT_FOUND
        else:
            process = existing(account)
            call = process.stub.Watch(query)
            try:
                async for update in call:
                    if update.instance_id != process.instance_id or not matches_session(process.binding):
                        code = grpc.StatusCode.UNAVAILABLE
                        break
                    yield _frame(0, _public_update(update))
            finally:
                call.cancel()
    except AccountConnectionUnavailable:
        code = grpc.StatusCode.UNAVAILABLE
    except grpc.aio.AioRpcError as exc:
        code = exc.code()
    except Exception:
        code = grpc.StatusCode.INTERNAL
    yield _frame(0x80, f"grpc-status: {code.value[0]}\r\n".encode("ascii"))


@router.post("/runtime/{account_id}/axile.account.v1.AccountService/Watch", response_class=StreamingResponse)
async def watch(account_id: int, request: Request) -> StreamingResponse:
    """仅接受一帧未压缩的 WatchRequest，不转发浏览器元数据。"""
    media = request.headers.get("content-type", "").partition(";")[0].strip().lower()
    if media not in {"application/grpc-web", "application/grpc-web+proto"}:
        raise HTTPException(415)
    return StreamingResponse(
        _watch(account_id, await _request(request)),
        media_type=media,
        headers={"Cache-Control": "no-store, no-transform", "X-Accel-Buffering": "no"},
    )
