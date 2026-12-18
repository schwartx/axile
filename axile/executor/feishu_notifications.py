"""执行器飞书通知辅助函数."""

from __future__ import annotations

from typing import Protocol

from axile.common.serialization import from_payload, to_payload
from axile.executor.algorithms.utils import clock_now
from axile.executor.asset_observations import is_degraded_snapshot_source
from axile.server._native._trading import AccountAssets, Order


class LoggerLike(Protocol):
    """通知辅助函数使用的最小日志接口."""

    def info(self, message: object, *args: object, **kwargs: object) -> None:
        """记录普通通知日志."""

    def error(self, message: object, *args: object, **kwargs: object) -> None:
        """记录错误通知日志."""


class FeishuNotificationSource(Protocol):
    """飞书通知需要的最小执行器视图."""

    logger: LoggerLike

    def _get_account_mark(self) -> str: ...

    def _get_operation_display(self, order: Order) -> str: ...


def _select_notification_assets(
    source: FeishuNotificationSource,
    current: AccountAssets,
    notification_snapshot: dict[str, object] | None,
) -> AccountAssets | None:
    """优先使用本次可信资产，否则使用与账户页面同源的备用快照。"""
    if not is_degraded_snapshot_source(current.source):
        unit_values = (notification_snapshot or {}).get("unit_values")
        if current.market_value is None and isinstance(unit_values, dict) and unit_values:
            return current.with_unit_values(unit_values)
        return current
    if notification_snapshot is None or "assets" not in notification_snapshot:
        return None
    try:
        assets = from_payload(AccountAssets, notification_snapshot["assets"])
    except Exception as exc:
        source.logger.error(f"飞书通知备用资产快照无效: {exc}")
        return None
    if is_degraded_snapshot_source(assets.source):
        return None
    source.logger.info(
        f"飞书通知使用备用资产快照: id={notification_snapshot.get('id')}, "
        f"created_at={notification_snapshot.get('created_at')}"
    )
    return assets


def notification_fields(source: FeishuNotificationSource, standard, snapshot, assets, symbols):
    """向原生通知构造器提供脱敏输入和渠道特有的成交描述。"""
    try:
        current = _select_notification_assets(source, assets, snapshot) or assets
        inputs = to_payload(
            standard,
            mode="json",
            exclude={
                "account_config",
                "feishu_key",
                "execution_notification_code",
                "gm_session",
                "pending_positions",
                "pending_order_terminals",
                "server_notification",
                "portfolio_closed_symbols",
                "close_all_positions",
                "require_portfolio_positions",
            },
        )
        if snapshot and "last_target" in snapshot:
            inputs["last_target"] = snapshot["last_target"]
        lookup = {(o.symbol, o.order_id): o for row in symbols.values() for o in row["orders"]}
        operations = [
            source._get_operation_display(order) if (order := lookup.get((t.symbol, t.order_id))) is not None else "-"
            for row in symbols.values()
            for t in row["trades"]
        ]
        return {
            "inputs": inputs,
            "assets": to_payload(current, mode="json", exclude={"raw": True, "positions": {"__all__": {"raw"}}}),
            "execution": getattr(source, "execution_context", {})
            | {"execution_kind": "clear_positions" if standard.close_all_positions else "rebalance"},
            "now": clock_now().isoformat(),
            "account_mark": source._get_account_mark(),
            "trade_operations": operations,
        }
    except Exception as exc:
        source.logger.error(f"保存服务端通知快照失败: {exc}")
        return {}
