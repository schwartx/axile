"""读取执行时的备用资产快照和通知脚本声明的数据。"""

from math import isfinite
from typing import Any

import loguru

from axile.channels.rebalance_signal import SIGNAL_EVENT
from axile.common.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE, SIGNAL_NOTIFICATION_CODE
from axile.common.notification_function import (
    NotificationFunctionResult,
    run_notification_function,
)
from axile.server._native import _core
from axile.server.business_facts.assets import latest_asset_snapshot
from axile.server.db.models.account import AccountContext
from axile.server.native_store import native_operation_sync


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


def run_account_notification(
    code: str, context: dict[str, Any], *, account_id: int, feishu_key: str | None
) -> NotificationFunctionResult:
    """正式通知与试跑共享的入口。"""

    def load_context(requirements: tuple[str, ...]) -> dict[str, object]:
        if context.get("event_type") != "execution.finished":
            return {}
        execution = context.get("execution") or {}
        additions: dict[str, object] = {}
        assets = None
        if "daily_return" in requirements:
            additions["performance"] = {"daily_return": None}
            observation = context.get("assets") or {}
            total, when = observation.get("total_assets"), observation.get("update_time")
            if (
                isinstance(total, (float, int))
                and not isinstance(total, bool)
                and isfinite(total)
                and isinstance(when, str)
            ):
                assets = {"total_assets": total, "update_time": when}
        history = []
        if "supplement_history" in requirements:
            additions["supplement_history"] = []
            history = [item for item in execution.get("supplements") or [] if item.get("is_last") is True]
        if not execution.get("id") or (not assets and not history):
            return additions
        try:
            data = native_operation_sync(
                "notifications_context_data",
                {"account_id": account_id, "execution_id": execution["id"], "assets": assets, "groups": history},
            )
        except _core.NativeError as exc:
            raise ValueError(f"加载通知附加数据失败：{exc.args[1]}") from exc
        return additions | data

    if context.get("event_type") == SIGNAL_EVENT and code.strip() == DEFAULT_ACCOUNT_NOTIFICATION_CODE.strip():
        code = SIGNAL_NOTIFICATION_CODE
    return run_notification_function(code, context, feishu_key=feishu_key, load_context=load_context)
