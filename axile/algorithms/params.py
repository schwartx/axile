"""算法参数声明。用同一份字段定义生成只读配置、输入约束和编辑表单。"""

from dataclasses import Field, dataclass, field
from typing import Annotated, Any, Literal, dataclass_transform, get_type_hints

from msgspec import Meta, convert


def _field[T](
    title: str,
    default: T,
    description: str | None,
    *,
    ge=None,
    gt=None,
    le=None,
    options: dict[str, str] | None = None,
    **display,
) -> T:
    annotation = None
    if options is not None:
        if not options:
            raise ValueError(f"{title}需要至少一个选项")
        option = Literal[*options]
        annotation = tuple[option, ...] if isinstance(default, tuple) else option
        display["enum_labels"] = options
    extra = {f"x-{key.replace('_', '-')}": value for key, value in display.items() if value is not None}
    bounds: dict[str, Any] = {"ge": ge, "gt": gt, "le": le}
    meta = Meta(title=title, description=description, extra_json_schema=extra, **bounds)
    return field(default=default, metadata={"param": meta, "annotation": annotation})


def Number[T: (int, float)](
    title: str,
    *,
    default: T,
    min: float | None = None,
    max: float | None = None,
    gt: float | None = None,
    unit: str | None = None,
    presets: list[int] | None = None,
    scale: float | None = None,
    step: float | None = None,
    description: str | None = None,
    order: int | None = None,
) -> T:
    """数值范围按实际值校验，scale 和 step 仅影响显示与步进。"""
    control = "stepper" if unit else None
    if presets:
        control = "presets"
    elif scale is not None:
        control = "numberflow"
    return _field(
        title,
        default,
        description,
        ge=min,
        le=max,
        gt=gt,
        unit=unit,
        order=order,
        control=control,
        presets=presets,
        display_scale=scale,
        display_step=step,
    )


def Switch(
    title: str,
    *,
    default: bool = False,
    controls: list[str] | None = None,
    description: str | None = None,
    order: int | None = None,
) -> bool:
    """开关可控制同一表单中的一组字段，关闭时保留各字段取值。"""
    return _field(title, default, description, controls=controls, order=order)


def Choice(
    title: str,
    *,
    default: str,
    options: dict[str, str],
    descriptions: dict[str, str] | None = None,
    description: str | None = None,
    order: int | None = None,
) -> str:
    """单选。选项键是配置值，提供分项说明时用卡片展示。"""
    return _field(
        title,
        default,
        description,
        options=options,
        control="cards" if descriptions else "choice",
        option_descriptions=descriptions,
        order=order,
    )


def MultiChoice(
    title: str,
    *,
    default: tuple[str, ...],
    options: dict[str, str],
    description: str | None = None,
    order: int | None = None,
) -> tuple[str, ...]:
    """多选。配置保存为数组，策略读取只读元组。"""
    return _field(title, default, description, options=options, order=order)


@dataclass_transform(kw_only_default=True, frozen_default=True, field_specifiers=(field,))
def parameters[T](cls: type[T]) -> type[T]:
    """将参数声明转换为带 msgspec 约束的只读 dataclass。"""
    hints = get_type_hints(cls, include_extras=True)
    for name, item in vars(cls).items():
        if not isinstance(item, Field) or "param" not in item.metadata:
            continue
        base = item.metadata["annotation"] or hints[name]
        annotation = Annotated[base, item.metadata["param"]]
        item.default = convert(item.default, type=annotation)
        cls.__annotations__[name] = annotation
    return dataclass(kw_only=True, frozen=True)(cls)
