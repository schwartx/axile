"""校验 Rust 按账户、品种和时段选出的算法参数及委托模型。"""

from axile.shared.order_param_model import OrderParamModel


def validate_algorithms(request: dict) -> None:
    """未加载的用户算法留到执行时确认。"""
    from axile.algorithms.core.base import get_algorithm_metadata

    model = OrderParamModel(request["order_param_model"]) if request["order_param_model"] else None
    if model is OrderParamModel.UNKNOWN:
        model = None
    for label, config in request["algorithms"]:
        method = config.get("method")
        if not isinstance(method, str) or not method.strip():
            raise ValueError(f"{label}的 method 必须是非空字符串")
        try:
            meta = get_algorithm_metadata(method)
        except ValueError:
            continue
        try:
            meta.parse_params(config.get("params"))
        except (ValueError, TypeError) as exc:
            raise ValueError(f"{label}参数不合法：{exc}") from exc
        meta.check_broker(request["broker_type"], model, label)
