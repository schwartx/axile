"""异步执行策略注册表。"""

from collections.abc import Awaitable, Callable
from copy import copy
from dataclasses import dataclass, fields, is_dataclass
from enum import Enum
from functools import wraps
from inspect import Parameter, iscoroutinefunction, signature
from types import MappingProxyType
from typing import Literal, get_args, get_origin, get_type_hints

import msgspec

from axile.algorithms.core.context import AlgorithmContext
from axile.shared.order_param_model import OrderParamModel
from axile.shared.serialization import parse_input, to_payload

AlgorithmFunc = Callable[[AlgorithmContext], Awaitable[None]]

AlgorithmSlot = Literal["trade", "empty"]
"""算法可用槽位：``trade`` 为主交易（调仓到目标），``empty`` 为清仓（目标清空时平仓）."""


def _parameter_schema(cls: type) -> dict:
    """从参数类型生成现有表单使用的 JSON Schema。"""
    schema = msgspec.json.schema(cls)
    if "$ref" in schema:
        root = dict(schema["$defs"][schema["$ref"].rsplit("/", 1)[-1]])
        root["$defs"] = schema["$defs"]
        schema = root
    hints = get_type_hints(cls)
    for name, item in schema.get("properties", {}).items():
        annotation = hints.get(name)
        if get_origin(annotation) is Literal:
            values = [to_payload(value, mode="json") for value in get_args(annotation)]
            item["enum"] = values
            kind = type(values[0])
            if all(type(value) is kind for value in values):
                if wire_type := {str: "string", int: "integer", float: "number", bool: "boolean"}.get(kind):
                    item["type"] = wire_type
    return schema


def _readonly(value: object) -> object:
    """配置由同一轮执行的多个标的共享，冻结嵌套容器时保留参数模型及其方法。"""
    if isinstance(value, (str, int, float, bool, Enum, type(None))):
        return value
    if isinstance(value, dict | MappingProxyType):
        return MappingProxyType({k: _readonly(v) for k, v in value.items()})
    if isinstance(value, list | tuple):
        return tuple(map(_readonly, value))
    if isinstance(value, set | frozenset):
        return frozenset(map(_readonly, value))
    if is_dataclass(value) and getattr(value, "__dataclass_params__").frozen:
        result = value
        for field in fields(value):
            item = getattr(value, field.name)
            frozen = _readonly(item)
            if frozen is not item:
                if result is value:
                    result = copy(value)
                object.__setattr__(result, field.name, frozen)
        return result
    raise TypeError(f"算法参数必须只读，{type(value).__name__} 请使用 @dataclass(frozen=True)")


@dataclass(slots=True, frozen=True)
class AlgorithmMetadata:
    """
    描述已注册算法的静态元数据。

    Attributes
    ----------
    name : str
        算法名称。
    func : AlgorithmFunc
        算法实现函数。
    label : str
        面向用户的算法名称。
    description : str
        面向用户的算法说明。
    default_params : dict[str, object]
        新建算法配置时使用的默认参数。
    params_schema : dict[str, object]
        参数模型对应的 JSON Schema。
    brokers : frozenset[str] | None
        支持的交易接口集合；为 ``None`` 时表示全交易接口通用。
    order_param_models : frozenset[str] | None
        算法适配的订单参数模型集合；为 ``None`` 时表示全模型通用。
        与 ``brokers`` 正交:brokers 约束"能不能跑",本字段约束"跑的时候
        下单参数语义能不能被交易接口满足",供配置期配对校验。
    params_class : type | None
        参数模型类型；为 ``None`` 时表示算法自行处理原始参数对象。
    slots : frozenset[AlgorithmSlot] | None
        算法可用的槽位集合；为 ``None`` 时表示主交易与清仓两槽通用，
        为空集合时表示两槽都不适用（如期权行权等特种任务）。
    """

    name: str
    func: AlgorithmFunc
    label: str
    description: str
    default_params: dict[str, object]
    params_schema: dict[str, object]
    brokers: frozenset[str] | None
    order_param_models: frozenset[str] | None = None
    params_class: type | None = None
    slots: frozenset[AlgorithmSlot] | None = None
    option_exercise: bool = False

    def check_broker(self, broker_type: str, model: OrderParamModel | None, label: str = "算法") -> None:
        """保存和执行共用交易接口限制，尚未声明的委托模型留到执行时核对。"""
        if self.brokers is not None and broker_type not in self.brokers:
            raise ValueError(f"{label} {self.name} 不支持交易接口 {broker_type}，仅支持 {sorted(self.brokers)}")
        if model is not None and self.order_param_models is not None and model.value not in self.order_param_models:
            raise ValueError(f"{label} {self.name} 不支持委托模型 {model.value}")

    def parse_params(self, params: object) -> object:
        """解析本轮共享的只读参数，未声明模型时按原有键名读取。"""
        if self.params_class is not None and not isinstance(params, self.params_class):
            params = parse_input(self.params_class, {} if params is None else params)
        return _readonly(params)

    def __str__(self) -> str:
        """返回紧凑的算法元数据字符串表示."""
        brokers_str = "all" if self.brokers is None else sorted(self.brokers)
        slots_str = "all" if self.slots is None else sorted(self.slots)
        return (
            f"AlgorithmMetadata(name={self.name}, "
            f"brokers={brokers_str}, "
            f"slots={slots_str}, "
            f"params_class={self.params_class.__name__ if self.params_class else None})"
        )


_algorithm_registry: dict[str, AlgorithmMetadata] = {}
_algorithms_loaded: bool = False

ALL_ORDER_PARAM_MODELS: list[OrderParamModel] = [
    OrderParamModel.POSITION_SIDE,
    OrderParamModel.DIRECTIONAL,
    OrderParamModel.OFFSET,
]
"""通用算法声明全模型适配的便捷常量;新模型出现时需重新评估算法兼容性."""


def _bind_params(func: Callable[..., Awaitable[None]], model: type | None) -> tuple[AlgorithmFunc, type | None]:
    """注册时确定参数类型，执行层始终只调用一次 func(ctx)。"""
    args = list(signature(func).parameters.values())
    if (
        not iscoroutinefunction(func)
        or len(args) not in (1, 2)
        or any(arg.kind not in (Parameter.POSITIONAL_ONLY, Parameter.POSITIONAL_OR_KEYWORD) for arg in args)
    ):
        raise TypeError(f"{func.__name__} 需要 async def main(ctx) 或 async def main(ctx, params: Params)")
    if len(args) == 1:
        return func, model

    declared = get_type_hints(func).get(args[1].name)
    if (
        not isinstance(declared, type)
        or not is_dataclass(declared)
        or not getattr(declared, "__dataclass_params__").frozen
    ):
        raise TypeError(f"{func.__name__} 的第二个参数需要标注 @parameters 或 frozen dataclass 类型")
    if model is not None and model is not declared:
        raise TypeError(f"{func.__name__} 的参数注解与 params_class 不一致")

    @wraps(func)
    async def invoke(ctx: AlgorithmContext) -> None:
        await func(ctx, ctx.params)

    return invoke, declared


def register_algorithm(
    name: str,
    *,
    brokers: list[str] | None = None,
    order_param_models: list[OrderParamModel] | None = None,
    params_class: type | None = None,
    slots: list[AlgorithmSlot] | None = None,
    option_exercise: bool = False,
    label: str | None = None,
    description: str | None = None,
    default_params: dict[str, object] | None = None,
) -> Callable[[Callable[..., Awaitable[None]]], AlgorithmFunc]:
    """
    注册算法函数并写入全局注册表。

    Parameters
    ----------
    name : str
        算法名称。
    brokers : list[str] | None, default=None
        支持的交易接口列表；为空时表示所有交易接口都可使用。
    order_param_models : list[OrderParamModel] | None, default=None
        算法适配的订单参数模型列表；为空时表示全模型通用。
        供账户配置期与``broker.json`` 中的 ``order_param_model`` 配对校验。
    params_class : type | None, default=None
        单参数入口可显式指定只读参数模型。双参数入口从第二个参数的类型注解取得模型。
    slots : list[AlgorithmSlot] | None, default=None
        算法适用的槽位列表；``None`` 表示主交易与清仓两槽通用，
        空列表 ``[]`` 表示两槽都不适用。与 ``brokers`` 不同，此处空列表
        不等价于 ``None``，用于把特种任务（如期权行权）排除在两槽之外。
    option_exercise : bool, default=False
        行权类算法按期权指令核对执行结果。
    label : str | None, default=None
        面向用户的算法名称；为空时使用注册名称。
    description : str | None, default=None
        面向用户的算法说明；为空时取函数 docstring 首行。
    default_params : dict[str, object] | None, default=None
        默认参数；为空且参数模型可无参构造时从参数模型生成。

    Returns
    -------
    Callable[[AlgorithmFunc], AlgorithmFunc]
        用于包裹算法函数的装饰器。

    Notes
    -----
    装饰器执行时只登记元数据，不做兼容性校验；真正的交易接口校验延后到
    ``resolve_algorithm``，这样模块导入阶段不会因为当前上下文缺失而失败。
    槽位不参与执行期校验，仅供上层（如 UI）过滤候选算法。
    """

    def decorator(func: Callable[..., Awaitable[None]]) -> AlgorithmFunc:
        entry, model = _bind_params(func, params_class)
        resolved_description = description
        if resolved_description is None:
            docstring = (func.__doc__ or "").strip()
            resolved_description = docstring.splitlines()[0].strip() if docstring else ""

        resolved_defaults = dict(default_params or {})
        params_schema: dict[str, object] = {}
        if model is not None:
            params_schema = _parameter_schema(model)
            if default_params is None:
                try:
                    resolved_defaults = dict(to_payload(model(), mode="json"))
                except Exception:
                    resolved_defaults = {}

        metadata = AlgorithmMetadata(
            name=name,
            func=entry,
            label=label or name,
            description=resolved_description,
            default_params=resolved_defaults,
            params_schema=params_schema,
            brokers=frozenset(str(broker_type) for broker_type in brokers) if brokers else None,
            order_param_models=frozenset(str(model) for model in order_param_models) if order_param_models else None,
            params_class=model,
            slots=frozenset(slots) if slots is not None else None,
            option_exercise=option_exercise,
        )
        _algorithm_registry[name] = metadata
        return entry

    return decorator


def _ensure_algorithms_loaded() -> None:
    """
    确保默认算法与插件算法都已完成注册。

    Notes
    -----
    这里采用惰性加载，是为了避免单纯导入算法注册表模块就触发整棵默认算法包和
    entry point 插件的副作用。
    """
    global _algorithms_loaded
    if _algorithms_loaded:
        return

    from axile.algorithms.core.loader import load_default_algorithms, load_entrypoint_algorithms

    load_default_algorithms()
    load_entrypoint_algorithms()
    _algorithms_loaded = True


def get_algorithm(name: str) -> AlgorithmFunc:
    """
    读取已注册的算法函数，不做交易接口兼容性验证。

    Parameters
    ----------
    name : str
        算法名称。

    Returns
    -------
    AlgorithmFunc
        对应的算法函数。

    Raises
    ------
    ValueError
        指定算法不存在时抛出。
    """
    return get_algorithm_metadata(name).func


def get_algorithm_metadata(name: str) -> AlgorithmMetadata:
    """
    读取已注册算法的元数据。

    Parameters
    ----------
    name : str
        算法名称。

    Returns
    -------
    AlgorithmMetadata
        对应的算法元数据。

    Raises
    ------
    ValueError
        指定算法不存在时抛出。
    """
    _ensure_algorithms_loaded()
    if name not in _algorithm_registry:
        raise ValueError(f"未找到算法: {name}")
    return _algorithm_registry[name]


def resolve_algorithm_metadata(name: str, broker_type: str, model: OrderParamModel) -> AlgorithmMetadata:
    """按交易接口与委托模型检查算法，执行函数和参数取自同一份注册信息。"""
    meta = get_algorithm_metadata(name)
    meta.check_broker(broker_type, model)
    return meta


def resolve_algorithm(name: str, broker_type: str, model: OrderParamModel) -> AlgorithmFunc:
    """返回适用于当前交易接口和委托参数模型的算法函数。"""
    return resolve_algorithm_metadata(name, broker_type, model).func


def list_algorithms() -> list[str]:
    """
    列出所有已注册算法名称。

    Returns
    -------
    list[str]
        当前注册表中的算法名称列表。
    """
    _ensure_algorithms_loaded()
    return list(_algorithm_registry.keys())


def list_algorithms_metadata() -> list[AlgorithmMetadata]:
    """
    列出所有已注册算法的元数据。

    Returns
    -------
    list[AlgorithmMetadata]
        当前注册表中的算法元数据列表。
    """
    _ensure_algorithms_loaded()
    return list(_algorithm_registry.values())
