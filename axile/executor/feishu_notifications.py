"""执行器飞书通知辅助函数."""

from __future__ import annotations

from axile.common.serialization import from_payload, to_payload
from axile.executor.algorithms.utils import clock_now
from axile.executor.asset_observations import is_degraded_snapshot_source
from axile.server._native._trading import AccountAssets


def _select_notification_assets(
    logger,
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
        logger.error(f"飞书通知备用资产快照无效: {exc}")
        return None
    if is_degraded_snapshot_source(assets.source):
        return None
    logger.info(
        f"飞书通知使用备用资产快照: id={notification_snapshot.get('id')}, "
        f"created_at={notification_snapshot.get('created_at')}"
    )
    return assets


def notification_fields(facts, snapshot, assets, *, logger, account_mark, execution):
    """向原生通知构造器提供脱敏输入和备用资产。"""
    try:
        current = _select_notification_assets(logger, assets, snapshot) or assets
        inputs = {
            key: facts[key]
            for key in (
                "channel_type",
                "curr_target",
                "target_mode",
                "last_target",
                "algorithm",
                "symbol_algorithms",
                "product_algorithms",
                "trade_rules",
                "futures_close_policy",
                "forbidden_symbols",
                "risk_symbols",
                "execution_timeout",
                "feishu_account",
            )
            if key in facts
        }
        if snapshot and "last_target" in snapshot:
            inputs["last_target"] = snapshot["last_target"]
        return {
            "inputs": inputs,
            "assets": to_payload(current, mode="json", exclude={"raw": True, "positions": {"__all__": {"raw"}}}),
            "execution": execution
            | {"execution_kind": "clear_positions" if facts.get("close_all_positions") else "rebalance"},
            "now": clock_now().isoformat(),
            "account_mark": account_mark(),
        }
    except Exception as exc:
        logger.error(f"保存服务端通知快照失败: {exc}")
        return {}
