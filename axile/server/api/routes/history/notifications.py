"""账户通知配置读取。"""

from __future__ import annotations

from fastapi import APIRouter, Response

from axile.common.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.server.api.routes.account_support import _get_account_or_404

router = APIRouter()


@router.get("/{account_id}/feishu/key", response_model=None)
async def get_account_feishu_key(account_id: int, response: Response) -> dict[str, str | None]:
    """供账户机器人设置弹窗按需读取当前 Key。"""
    account = await _get_account_or_404(account_id)
    response.headers["Cache-Control"] = "no-store"
    return {"feishu_key": account.feishu_key}


@router.get("/{account_id}/notification/default", response_model=None)
def get_default_account_notification(account_id: int) -> dict[str, str]:
    """提供可恢复的默认飞书执行通知函数源码。"""
    return {"code": DEFAULT_ACCOUNT_NOTIFICATION_CODE}
