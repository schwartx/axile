"""算法参数与委托模型校验。调用者提供能力信息，不访问账户和交易接口注册表。"""

from typing import Any

from axile.shared.order_param_model import OrderParamModel


def validate_algorithm(config: dict[str, Any] | None, field_label: str) -> None:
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


def check_compatibility(config: dict, broker_type: str, model: OrderParamModel | None, label: str) -> None:
    """未注册的用户算法留到执行时确认。"""
    from axile.algorithms.core.base import get_algorithm_metadata

    try:
        meta = get_algorithm_metadata(config["method"])
    except ValueError:
        return
    meta.check_broker(broker_type, None if model is OrderParamModel.UNKNOWN else model, label)


def check_schedules(broker_type: str, model: OrderParamModel | None, schedule, products) -> None:
    """逐个检查默认算法与时段算法的委托模型。"""
    for rule in schedule:
        check_compatibility(rule.algorithm, broker_type, model, "时段算法")
    for product, profile in products.items():
        check_compatibility(profile.algorithm, broker_type, model, f"{product} 默认算法")
        for rule in profile.algorithm_schedule:
            check_compatibility(rule.algorithm, broker_type, model, f"{product} 时段算法")


def validate_algorithms(request: dict) -> dict:
    """只校验本次提交的算法。更换交易接口时 Rust 会提供全部算法。"""
    from axile.shared.db.models.algorithm_schedule import (
        AlgorithmSchedule,
        ProductAlgorithm,
        validate_algorithm_schedule,
    )
    from axile.shared.serialization import parse_input, to_payload

    broker = request["broker_type"]
    model = OrderParamModel(request["order_param_model"]) if request["order_param_model"] else None
    fields = request["algorithms"]
    for key, label in (("algorithm", "下单算法"), ("empty_positions_algorithm", "清仓算法")):
        if (config := fields.get(key)) is not None:
            validate_algorithm(config, label)
            check_compatibility(config, broker, model, label)
    schedule = validate_algorithm_schedule(parse_input(AlgorithmSchedule, fields.get("algorithm_schedule", [])))
    products = parse_input(dict[str, ProductAlgorithm], fields.get("product_algorithms", {}))
    check_schedules(broker, model, schedule, products)
    return to_payload(products, mode="json")
