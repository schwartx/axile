"""在公共报撤接口外侧观察调用，保留账户控制拒绝及同步身份。"""

from collections.abc import Callable
from enum import Enum
from functools import wraps
from inspect import signature
from math import isfinite
from typing import Any
from uuid import uuid4

from axile.executor import quota
from axile.executor.market_data_validation import DEFAULT_QUOTE_MAX_AGE_SECONDS
from axile.executor.order_submission_context import get_order_submission_context
from axile.executor.quote_quality import quote_observation


def replay_observer(owner):
    """固定当前录制段，避免晚到回执写入下一段。"""
    recorder = getattr(owner, "replay_recorder", None)
    return recorder.observer if recorder else None


def record_quote(owner, quote):
    """只记录公共行情入口交付的标准报价。"""
    observe = replay_observer(owner)
    if observe is None:
        return
    try:
        bids, asks = ([{"price": p, "quantity": q} for p, q in side] for side in (quote.bids, quote.asks))
        depth = {"bid": len(bids), "ask": len(asks)}
        quality = quote_observation(bids, asks, validity_us=int(DEFAULT_QUOTE_MAX_AGE_SECONDS * 1_000_000))
        if quote.valid_until_us:
            quality["valid_until_us"] = quote.valid_until_us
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
                **quality,
                "last_price": quote.last_price,
                "last_price_kind": quote.price_basis or "trade",
                "volume": quote.volume if quote.volume_known else None,
                "volume_kind": "cumulative" if quote.volume_is_cumulative else "delta",
            },
        )
    except Exception:  # 录制失败不能中断策略回调
        return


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
        context = get_order_submission_context()
        if context and isinstance(context.get("execution_id"), str):
            return {"execution_id": context["execution_id"], "origin": "execution"}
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
