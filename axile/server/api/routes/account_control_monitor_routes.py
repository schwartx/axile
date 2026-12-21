"""账户流控实时监控读接口。"""

from fastapi import APIRouter, Response

from axile.server.api.routes.account_support import _get_account_or_404
from axile.server.quota_stream import monitor

router = APIRouter()


@router.get("/{account_id}/control/monitor", response_model=None)
async def control_monitor(account_id: int) -> Response:
    """单次读取与 SSE 相同的缓存模型，不创建交易实例。"""
    await _get_account_or_404(account_id)
    return Response(await monitor.refresh(account_id=account_id), media_type="application/json")
