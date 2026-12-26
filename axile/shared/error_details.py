"""跨语言边界只传处置依据和面向调用者的结果。"""

from __future__ import annotations

import json
import math
from dataclasses import is_dataclass
from typing import Any

from axile.shared.connection_state import connection_error_scope
from axile.shared.serialization import to_payload


def _finite_error_values(value: Any) -> Any:
    """非有限浮点数也不属于 JSON 值，保留其原始字符串。"""
    if isinstance(value, float) and not math.isfinite(value):
        return str(value)
    if isinstance(value, dict):
        return {key: _finite_error_values(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_finite_error_values(item) for item in value]
    return value


def json_error_value(value: Any) -> Any:
    """将已选定的校验结果转换成 JSON 标量。"""
    return json.loads(
        json.dumps(
            _finite_error_values(value),
            default=lambda item: to_payload(item, mode="json") if is_dataclass(item) else None,
            ensure_ascii=False,
            allow_nan=False,
        )
    )


def exception_details(exc: BaseException, message: str | None = None) -> dict[str, object]:
    """保留账户故障归属、重试和柜台分类，不展开异常对象。"""
    if isinstance(exc, TimeoutError):
        reason = "交易接口请求超时"
    elif isinstance(exc, ImportError):
        reason = "交易接口依赖不可用"
    elif isinstance(exc, OSError):
        reason = "交易接口连接失败"
    elif isinstance(exc, (ValueError, TypeError)):
        reason = "交易接口输入无效"
    else:
        reason = "交易接口操作失败"
    result: dict[str, object] = {"message": message or reason}
    if scope := connection_error_scope(exc):
        result["error_scope"] = scope
    if code := getattr(exc, "reason_code", None):
        result["code"] = code
    for key in ("error_id", "retryable"):
        value = getattr(exc, key, None)
        if isinstance(value, (bool, int, str)):
            result[key] = value
    return result
