"""校验 Rust 按账户、品种和时段选出的算法参数及委托模型。"""

from axile.shared.function_contract import FunctionInputError
from axile.shared.order_param_model import OrderParamModel
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)


def validate_algorithms(request: dict) -> None:
    """未加载的用户算法留到执行时确认。"""
    from axile.algorithms.algorithm_loading import resolve_native_params
    from axile.algorithms.core.base import get_algorithm_metadata

    model = OrderParamModel(request["order_param_model"]) if request["order_param_model"] else None
    if model is OrderParamModel.UNKNOWN:
        model = None
    for label, config in request["algorithms"]:
        method = config.get("method")
        if not isinstance(method, str) or not method.strip():
            # @trace 未指定有效的算法名称
            trace()
            raise FunctionInputError(f"{label}的 method 必须是非空字符串")
        try:
            if resolve_native_params(config, request["broker_type"], model or "") is not None:
                continue
        except (ValueError, TypeError) as exc:
            raise FunctionInputError(f"{label}原生算法校验失败，{exc}") from exc
        try:
            meta = get_algorithm_metadata(method)
        except ValueError:
            continue
        try:
            meta.parse_params(config.get("params"))
        except (ValueError, TypeError):
            # @trace 算法参数未通过校验
            trace(method)
            raise FunctionInputError(f"{label}参数不合法，请检查参数类型和取值范围") from None
        try:
            meta.check_broker(request["broker_type"], model, label)
        except ValueError:
            # @trace 算法与交易接口或委托模型不兼容
            trace(method, request["broker_type"], request["order_param_model"])
            raise FunctionInputError(f"{label}与交易接口或委托模型不兼容") from None
