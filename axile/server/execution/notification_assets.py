"""为飞书通知读取与账户页面一致的最近可信资产快照。"""

from __future__ import annotations

import loguru

from axile.server.business_facts.assets import latest_asset_snapshot
from axile.server.db.models.account import AccountContext


async def load_notification_snapshot(
    account: AccountContext, last_target: dict[str, object] | None = None
) -> dict[str, object] | None:
    """仅为配置了执行通知的账户读取备用快照，查询失败不影响执行。"""
    data: dict[str, object] = {"last_target": last_target} if last_target else {}
    if account.execution_notification_code and account.id is not None:
        try:
            snapshot = await latest_asset_snapshot(account.id, include_unit_values=True)
            if snapshot is not None:
                data.update({key: snapshot[key] for key in ("id", "created_at", "assets", "unit_values")})
        except Exception as exc:
            loguru.logger.opt(exception=exc).warning("飞书通知备用资产快照读取失败: account_id={}", account.id)
    return data or None
