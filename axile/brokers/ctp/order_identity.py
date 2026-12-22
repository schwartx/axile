"""CTP 普通委托和异步拒单共用的订单身份。"""

from __future__ import annotations

import re
from typing import Mapping


def stable_order_id(trading_day: str, front_id: int, session_id: int, order_ref: str) -> str:
    """构造不随交易所系统编号变化的订单标识。"""
    return f"{trading_day}:{front_id}:{session_id}:{order_ref}"


def native_identity(front: int, session: int, ref: str, sys_id: str = "") -> dict[str, str]:
    """保留柜台撤单和拒单关联所需的原始身份，包括显式零值。"""
    return {"front_id": str(front), "session_id": str(session), "order_ref": ref, "order_sys_id": sys_id}


def insert_error_detail(info: object | None) -> tuple[int, str] | None:
    """解析 ErrorID/ErrorMsg；ErrorID==0 或缺失时返回 None（非错误）。"""
    if info is None:
        return None
    try:
        code = int(getattr(info, "ErrorID", 0) or 0)
    except (TypeError, ValueError):
        return None
    if code == 0:
        return None
    message = str(getattr(info, "ErrorMsg", "") or "")
    return code, message


def _row_value(row: object | None, name: str, default: object = "") -> object:
    if row is None:
        return default
    if isinstance(row, Mapping):
        return row.get(name, default)
    return getattr(row, name, default)


def insert_reject_identity(
    *,
    row: object | None,
    trading_day: str,
    front_id: int,
    session_id: int,
) -> tuple[int, int, str] | None:
    """解析报单错误帧上的前置、会话和委托引用。

    显式会话字段优先；缺失时使用当前发单会话。尚未登记时由跟踪器缓冲早到拒单，绝不跨会话搜索 OrderRef。
    """
    order_ref = str(_row_value(row, "OrderRef", "") or "").strip()
    if not order_ref:
        return None
    day = str(_row_value(row, "TradingDay", trading_day) or trading_day).strip()
    if not day or day != trading_day or len(day) != 8 or not day.isdigit():
        return None
    # CTP SessionID 是有符号 32 位整数；负数和零同样构成稳定会话身份。
    identities = [(_row_value(row, "FrontID", front_id), 1), (_row_value(row, "SessionID", session_id), -(2**31))]
    resolved = []
    for value, minimum in identities:
        if isinstance(value, bool) or re.fullmatch(r"[+-]?[0-9]+", str(value)) is None:
            return None
        number = int(str(value))
        if not minimum <= number <= 2**31 - 1:
            return None
        resolved.append(number)
    return resolved[0], resolved[1], order_ref


__all__ = [
    "insert_error_detail",
    "insert_reject_identity",
    "stable_order_id",
]
