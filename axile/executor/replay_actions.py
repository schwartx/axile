"""记录策略收到的公开行情和报撤操作，保留账户控制拒绝及同步身份。"""

from collections.abc import Callable
from enum import Enum
from functools import wraps
from inspect import signature
from math import isfinite
from typing import Any
from uuid import uuid4

from axile.executor import quota
from axile.executor.algorithms.utils.clock import clock_now_us
from axile.executor.market_data_validation import DEFAULT_QUOTE_MAX_AGE_SECONDS


def replay_observer(owner):
    """固定当前录制段，避免晚到回执写入下一段。"""
    recorder = getattr(owner, "replay_recorder", None)
    callback = recorder.observer if recorder else None
    if callback is None:
        return None
    from axile.server.execution_replay.contracts import freeze_data

    def observe(topic, data):
        try:
            callback(topic, freeze_data(topic, data))
        except ValueError:
            return

    return observe


def record_quote(owner, quote):
    """只记录公共行情入口交付的标准报价。"""
    observe = replay_observer(owner)
    if observe is None:
        return
    try:
        bids, asks = ([{"price": p, "quantity": q} for p, q in side] for side in (quote.bids, quote.asks))
        depth = {"bid": len(bids), "ask": len(asks)}
        received = clock_now_us()
        observe(
            f"/quote/{quote.symbol}",
            {
                "symbol": quote.symbol,
                "source": quote.source or "executor",
                "source_time_us": quote.timestamp * 1000 if quote.timestamp else None,
                "bids": bids,
                "asks": asks,
                "available_depth": depth,
                "depth_coverage": {"kind": "top_n", **depth, "unlisted": "unknown"},
                "book_valid": quote.book_valid,
                "received_time_us": received,
                "valid_until_us": quote.valid_until_us or received + int(DEFAULT_QUOTE_MAX_AGE_SECONDS * 1_000_000),
                "last_price": quote.last_price,
                "last_price_kind": quote.price_basis or "trade",
                "volume": quote.known_volume,
                "volume_kind": "cumulative" if quote.volume_is_cumulative else "delta",
            },
        )
    except Exception:  # 录制失败不能中断策略回调
        return


def record_market_trade(owner, symbol: str, trade) -> None:
    """将市场逐笔的毫秒时间转成录制使用的微秒。"""
    if observe := replay_observer(owner):
        observe(
            f"/market_trade/{symbol}",
            {
                "symbol": symbol,
                "price": trade.price,
                "quantity": trade.quantity,
                "source_time_us": trade.timestamp * 1000,
                "is_maker": trade.buyer_maker,
            },
        )


def _intent_value(value: object) -> object:
    if isinstance(value, Enum):
        value = value.value
    if isinstance(value, bool) or value is None or isinstance(value, str):
        return value
    if isinstance(value, int) or isinstance(value, float) and isfinite(value):
        return value
    return None


def _action_context(owner: Any) -> dict[str, object]:
    try:
        guard = quota.get_control_session(owner)
        if guard is not None and guard.operation_source == "manual_cancel":
            return {"origin": "manual"}
        if guard is not None and guard.context_kind == "execution" and isinstance(guard.execution_id, str):
            return {"execution_id": guard.execution_id, "origin": "execution"}
    except Exception:  # noqa: BLE001 - 读取旁路上下文不能改变报撤结果
        pass
    return {"origin": "unknown"}


def replay_operation[**P, R](operation: str) -> Callable[[Callable[P, R]], Callable[P, R]]:
    """覆盖整个报撤调用；关闭时直接委托，录制错误不改变交易结果。"""

    def decorate(function: Callable[P, R]) -> Callable[P, R]:
        call_signature = signature(function)

        @wraps(function)
        def wrapper(*args: P.args, **kwargs: P.kwargs) -> R:
            owner = args[0] if args else None
            observe = replay_observer(owner)
            if observe is None:
                return function(*args, **kwargs)
            arguments = call_signature.bind_partial(*args, **kwargs).arguments
            fields = {
                key: _intent_value(arguments[key])
                for key in ("symbol", "direction", "order_type", "price", "order_id")
                if key in arguments
            }
            fields.update(_action_context(owner))
            if "volume" in arguments:
                fields["quantity"] = _intent_value(arguments["volume"])
            fields.update(command_id=uuid4().hex, operation=operation)
            observe("/command", {**fields, "phase": "request"})
            try:
                result = function(*args, **kwargs)
            except BaseException as exc:
                observe("/command", {**fields, "phase": "error", "error_type": type(exc).__name__})
                raise
            observe(
                "/command",
                {
                    **fields,
                    "phase": "result",
                    "order_id": getattr(result, "order_id", fields.get("order_id")),
                    "success": result if isinstance(result, bool) else None,
                },
            )
            return result

        return wrapper

    return decorate
