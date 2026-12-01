"""CTP 飞书通知的历史参考价校验，不依赖柜台 SDK。"""

import math
from typing import TypedDict

from pydantic import ValidationError

from axile.executor.market_data_validation import quote_time_error
from axile.executor.models.unified_account_assets import UnifiedAccountAssets, is_degraded_snapshot_source

NOTIFICATION_QUOTE_MAX_AGE_SECONDS = 24 * 60 * 60
SNAPSHOT_VALUATION_SOURCE = "ctp_previous_asset_snapshot"


class NotificationReferenceQuote(TypedDict):
    """通知估值所需的最小行情数据。"""

    last_price: int | float
    quote_timestamp: int
    quote_update_time: str | None


def notification_reference_quote(value: object, *, now: float) -> NotificationReferenceQuote | None:
    """保留正的有限价格、未过期且不超前的行情时间及其展示时间。"""
    if not isinstance(value, dict):
        return None
    price = value.get("last_price")
    timestamp = value.get("quote_timestamp")
    if not isinstance(price, (int, float)) or isinstance(price, bool) or not 0 < price < math.inf:
        return None
    if type(timestamp) is not int:
        return None
    if quote_time_error(timestamp, now=now, max_age=NOTIFICATION_QUOTE_MAX_AGE_SECONDS, future_tolerance=0):
        return None
    update_time = value.get("quote_update_time")
    return {
        "last_price": price,
        "quote_timestamp": timestamp,
        "quote_update_time": update_time if isinstance(update_time, str) else None,
    }


def snapshot_reference_quotes(assets: object, *, now: float) -> dict[str, NotificationReferenceQuote]:
    """从可信资产快照提取每个合约最新的有效估值行情。"""
    try:
        snapshot = UnifiedAccountAssets.model_validate(assets)
    except ValidationError:
        return {}
    if is_degraded_snapshot_source(snapshot.source):
        return {}
    references: dict[str, NotificationReferenceQuote] = {}
    for position in snapshot.positions:
        if not position.market_value or not 0 < position.market_value < math.inf:
            continue
        reference = notification_reference_quote(position.extra, now=now)
        previous = references.get(position.symbol)
        if reference is not None and (previous is None or reference["quote_timestamp"] > previous["quote_timestamp"]):
            references[position.symbol] = reference
    return references
