"""天勤原始快照的回放旁路；不订阅、不查询、不补造 SDK 未交付的变化。"""

from __future__ import annotations

import math
from collections.abc import Callable, Mapping
from datetime import datetime
from zoneinfo import ZoneInfo

from axile.executor import replay as recording
from axile.executor.instrument_catalog_records import EXCHANGES, normalize_catalog_symbol
from axile.executor.quote_quality import quote_observation

_IDENTITIES = ("order_id", "exchange_order_id", "trade_id", "exchange_trade_id", "exchange_id", "instrument_id")
_ORDER_ATTRIBUTES = (
    "status",
    "last_msg",
    "price_type",
    "time_condition",
    "volume_condition",
    "is_online",
    "is_dead",
    "is_error",
)


def number(row: Mapping[str, object], name: str) -> float | None:
    """仅接受有限原生数值，未知值不补零。"""
    value = row.get(name)
    return (
        float(value)
        if isinstance(value, int | float) and not isinstance(value, bool) and math.isfinite(value)
        else None
    )


def text(row: Mapping[str, object], name: str) -> str | None:
    """只保留有界文本，不记录 SDK 对象或配置。"""
    value = row.get(name)
    return value if isinstance(value, str) and 0 < len(value) <= 512 else None


def symbol(row: Mapping[str, object]) -> str | None:
    """复用统一期货代码语义，不触发按需目录查询。"""
    value = text(row, "instrument_id") or text(row, "symbol")
    if value and "." in value and value.split(".", 1)[0] in EXCHANGES:
        value = value.split(".", 1)[-1]
    return normalize_catalog_symbol(value) if value and "." not in value else value


def _time(value: object) -> int | None:
    if type(value) is int and value > 0:
        return value // 1000 if value // 1000 <= 9_007_199_254_740_991 else None
    if isinstance(value, str):
        try:
            moment = datetime.fromisoformat(value)
            if moment.tzinfo is None:
                moment = moment.replace(tzinfo=ZoneInfo("Asia/Shanghai"))
            return int(moment.timestamp() * 1_000_000)
        except (ValueError, OverflowError, OSError):
            pass
    return None


def _base(owner: object, row: Mapping[str, object], source: str) -> dict[str, object]:
    config = getattr(owner, "account_config", None)
    mode = getattr(config, "account_mode", None)
    return {
        "source": source,
        "symbol": symbol(row),
        "attributes": {"account_mode": mode} if mode in {"live", "kq", "sim"} else {},
        "native_identity": {key: value for key in _IDENTITIES if (value := text(row, key)) is not None},
        "field_quality": {},
    }


def begin_query(owner: object, receipt: recording.ReplayReceipt | None, scope: list[str]) -> dict[str, object] | None:
    """排队前的观察者已更换时，不向新录制借覆盖凭据。"""
    if receipt is None or recording.capture_receipt(owner) != receipt:
        return None
    token = recording.begin_query(owner, scope)
    if recording.capture_receipt(owner) != receipt:
        recording.finish_query(owner, token)
        return None
    return token


def event(
    owner: object,
    kind: str,
    row: dict[str, object],
    *,
    receipt: object = recording.TRANSPORT_DEFAULT,
    token: dict[str, object] | None = None,
    synchronized: bool = False,
) -> None:
    """在 owner 交付业务监听器之前记录实际观察。"""
    if kind == "quote":
        name = symbol(row)
        if name:
            recording.capture_transport(
                owner, f"/quote/{name}", lambda: quote(owner, row), receipt=receipt, source="tq.replay"
            )
    elif kind == "orders.reset":
        recording.capture_transport(
            owner,
            "/order_set",
            lambda: order_set(owner, row["rows"], synchronized=synchronized, token=token),
            receipt=receipt,
            source="tq.replay",
        )
    elif kind == "connection":
        ready = row.get("ready") is True
        recording.capture_transport(
            owner,
            "/connection",
            lambda: {
                "source": "tq.connection",
                "connected": ready,
                "available": ready,
                "synchronized": ready,
                "reason": "synchronized" if ready else "disconnected",
            },
            receipt=receipt,
            source="tq.replay",
        )
    elif kind == "market_connection":
        ready = row.get("ready") is True
        recording.capture_transport(
            owner,
            "/connection",
            lambda: {
                "source": "tq.market_data",
                "scope": "market_data",
                "available": ready,
                "reason": "market_transport_connected" if ready else "market_transport_disconnected",
            },
            receipt=receipt,
            source="tq.replay",
        )


def order(owner: object, row: Mapping[str, object], *, source: str = "tq.order_snapshot") -> dict[str, object]:
    """保留实际在线、结束与错误事实，缺失状态不推断为卖出或撤单。"""
    data = _base(owner, row, source)
    quantity, left = number(row, "volume_orign"), number(row, "volume_left")
    status = "unknown"
    if row.get("is_error") is True:
        status = "rejected"
    elif row.get("status") == "ALIVE":
        status = "partially_filled" if quantity is not None and left is not None and 0 < left < quantity else "working"
    elif row.get("status") == "FINISHED":
        if quantity is not None and quantity > 0 and left == 0:
            status = "filled"
        elif row.get("is_error") is False and left is not None and left > 0:
            status = "canceled"
    for name in _ORDER_ATTRIBUTES:
        value = row.get(name)
        if isinstance(value, str | bool) and (not isinstance(value, str) or len(value) <= 512):
            data["attributes"]["native_status" if name == "status" else name] = value
    confirmed = None
    if status in {"working", "partially_filled"} and type(row.get("is_online")) is bool:
        confirmed = row["is_online"]
    elif status in {"filled", "canceled", "rejected"}:
        confirmed = False
    data.update(
        order_id=text(row, "order_id"),
        direction=row.get("direction") if row.get("direction") in {"BUY", "SELL"} else None,
        offset=row.get("offset") if row.get("offset") in {"OPEN", "CLOSE", "CLOSETODAY"} else None,
        order_type={"LIMIT": "LIMIT", "ANY": "MARKET"}.get(row.get("price_type")),
        status=status,
        confirmed_book=confirmed,
        price=number(row, "limit_price"),
        quantity=quantity,
        remaining_quantity=left,
        filled_quantity=max(0.0, quantity - left) if quantity is not None and left is not None else None,
        source_time_us=_time(row.get("insert_date_time")),
        source_precision="nanosecond",
    )
    data["field_quality"] = {
        key: "known" if value is not None else "missing"
        for key, value in data.items()
        if key in {"direction", "offset", "price", "quantity", "remaining_quantity", "source_time_us"}
    }
    return data


def quote(owner: object, row: Mapping[str, object]) -> dict[str, object]:
    """仅记录实际有效档位，不把补零或累计量转成市场成交。"""
    data = _base(owner, row, "tq.quote_snapshot")
    sides = {}
    for side in ("bid", "ask"):
        levels = []
        for level in range(1, 6):
            price, volume = number(row, f"{side}_price{level}"), number(row, f"{side}_volume{level}")
            if price is None or price <= 0 or volume is None or volume < 0:
                break
            levels.append({"price": price, "quantity": volume})
        sides[side] = levels
    data.update(
        bids=sides["bid"],
        asks=sides["ask"],
        available_depth={"bid": len(sides["bid"]), "ask": len(sides["ask"])},
        depth_coverage={"kind": "top_n", "bid": len(sides["bid"]), "ask": len(sides["ask"]), "unlisted": "unknown"},
        **quote_observation(sides["bid"], sides["ask"]),
        last_price=number(row, "last_price"),
        last_price_kind="trade",
        volume=number(row, "volume"),
        volume_kind="cumulative",
        turnover=number(row, "amount"),
        source_time_us=_time(row.get("datetime")),
        source_precision="nanosecond" if type(row.get("datetime")) is int else "microsecond",
        delivery_method="snapshot_diff",
        intermediate_states="observed_only",
    )
    return data


def order_set(
    owner: object, rows: list[dict[str, object]], *, synchronized: bool, token: dict[str, object] | None
) -> dict[str, object]:
    """完整集合必须携带 owner 冻结前取得的覆盖凭据。"""
    return {
        "source": "tq.order_set",
        "scope": {"kind": "account", "symbols": []},
        "scope_complete": token is not None and synchronized,
        "synchronized": synchronized,
        "sync_generation": token.get("sync_generation") if token else None,
        "query_basis": token.get("query_basis") if token else None,
        "orders": [order(owner, row, source="tq.order_set") for row in rows],
    }


def command(
    receipt: recording.ReplayReceipt | None,
    command_id: str | None,
    operation: str,
    arguments: dict[str, object],
    invoke: Callable[[], object],
) -> object:
    """原生动作复用排队前的命令身份，返回不冒充交易所确认。"""
    if receipt is None:
        return invoke()
    base = {
        "source": "tq.native_request",
        "command_id": command_id,
        "operation": operation,
        "actual_parameters": arguments,
        "order_id": arguments.get("order_id"),
        "symbol": symbol(arguments),
    }
    recording.observe_receipt(receipt, "/command", {**base, "phase": "native_request"})
    try:
        result = invoke()
    except BaseException as error:
        recording.observe_receipt(
            receipt, "/command", {**base, "phase": "native_error", "error_type": type(error).__name__}
        )
        raise
    recording.observe_receipt(receipt, "/command", {**base, "phase": "native_returned"})
    return result
