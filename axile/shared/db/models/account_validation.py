"""账户配置在 API 和持久化模型之间共享的校验。"""

import math
from typing import Optional

# 账户级杠杆的通用粗粒度上限；更严格的交易接口限制由交易接口插件和执行器兜底。
_MAX_LEVERAGE = 125.0


def _validate_weight_precision(value: float | None) -> float | None:
    """校验权重精度为正的 10 整数次幂。

    创建、更新及持久化账户模型共用这一条约束，避免 API 输入校验和
    执行期的除法前提发生漂移。
    """
    if value is None:
        return value
    if value <= 0:
        raise ValueError("weight_precision 必须是正数")
    if not math.log10(value).is_integer():
        raise ValueError("weight_precision 必须是10的负整数次幂, 如 1, 0.1, 0.01, 0.001")
    return value


def _validate_leverage(value: Optional[float]) -> Optional[float]:
    """
    校验杠杆倍数取值范围.

    Parameters
    ----------
    value : float | None
        杠杆倍数；``None``（未设置）与 ``0``（该方向不启用，如「做空杠杆 0 = 只做多」）均放行。

    Returns
    -------
    float | None
        原样返回入参，校验通过。

    Raises
    ------
    ValueError
        杠杆为负或超过 ``_MAX_LEVERAGE`` 时抛出，在 HTTP 输入入口返回 422。
    """
    if value is None:
        return value
    if value < 0:
        raise ValueError("杠杆必须是非负数")
    if value > _MAX_LEVERAGE:
        raise ValueError(f"杠杆不得超过 {_MAX_LEVERAGE:.0f} 倍")
    return value


def _validate_cron_expr(value: str) -> None:
    """空白表示仅手动触发，其余规则使用排程的解析器。"""
    from axile.shared._native import _trading

    if value.strip():
        _trading.validate_account_cron(value)
