"""Python 交易接口的账户配置基类和连接字段校验。"""

from __future__ import annotations

import re
from dataclasses import dataclass
from typing import Annotated, override

from msgspec import Meta

_CONTROL_CHARACTERS = re.compile(r"[\x00-\x1f\x7f]")


def validate_single_line(value: str, label: str) -> str:
    """校验必填连接值为非空单行文本。"""
    if not value.strip():
        raise ValueError(f"{label}不能为空")
    if _CONTROL_CHARACTERS.search(value):
        raise ValueError(f"{label}只能填写一项内容")
    return value


@dataclass(kw_only=True)
class BaseAccountConfig:
    """
    基础账户配置抽象模型.

    Attributes
    ----------
    broker_type : str
        账户所属的交易接口类型。
    """

    broker_type: Annotated[str, Meta(description="交易接口类型")]

    @staticmethod
    def prepare(value: dict) -> dict:
        """规范化输入中的交易接口标识，保留未提交的字段。"""
        if "broker_type" not in value:
            return value
        broker_type = value["broker_type"]
        if not isinstance(broker_type, str) or not broker_type.strip():
            raise ValueError("交易接口标识必须是非空字符串")
        return {**value, "broker_type": broker_type.strip().lower()}

    @override
    def __str__(self) -> str:
        """返回便于记录日志的简要字符串表示."""
        return f"{self.broker_type}AccountConfig"

    __forbid_unknown__ = True
