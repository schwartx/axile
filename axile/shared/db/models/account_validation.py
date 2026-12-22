"""账户配置在 API 和持久化模型之间共享的校验。"""

import math
from typing import Any, Optional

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
    from axile.shared._native._trading import validate_account_cron

    if value.strip():
        validate_account_cron(value)


def _validate_algorithm_config(config: dict[str, Any] | None, field_label: str) -> None:
    """已注册算法沿用执行时的参数模型，未加载的插件留到执行时确认。"""
    if config is None:
        return
    if not isinstance(config, dict):
        raise ValueError(f"{field_label}必须是对象")
    method = config.get("method")
    if not isinstance(method, str) or not method.strip():
        raise ValueError(f"{field_label}的 method 必须是非空字符串")

    from axile.algorithms.core.base import get_algorithm_metadata

    try:
        meta = get_algorithm_metadata(method)
    except ValueError:
        return
    try:
        meta.parse_params(config.get("params"))
    except (ValueError, TypeError) as exc:
        raise ValueError(f"{field_label}参数不合法：{exc}") from exc


def _check_algorithm_broker_compat(
    config: dict[str, Any] | None, broker_type: str, market: str, field_label: str
) -> None:
    """本进程未加载的插件由执行时校验。"""
    if not config or not (method := config.get("method")):
        return

    from axile.algorithms.core.base import get_algorithm_metadata
    from axile.brokers import get_broker_plugin
    from axile.brokers.rebalance_signal import SIGNAL_BROKER, signal_market_descriptor, signal_order_model
    from axile.shared.order_param_model import OrderParamModel

    try:
        meta = get_algorithm_metadata(method)
    except ValueError:
        return
    try:
        model = (
            signal_order_model(signal_market_descriptor(market))
            if broker_type == SIGNAL_BROKER
            else get_broker_plugin(broker_type).order_param_model
        )
    except KeyError:
        return
    meta.check_broker(broker_type, None if model is OrderParamModel.UNKNOWN else model, field_label)
