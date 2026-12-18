"""交易渠道的账户配置与输入校验。"""

from __future__ import annotations

import ipaddress
import re
from dataclasses import dataclass, field
from typing import Annotated, ClassVar, Literal, override
from urllib.parse import urlsplit

from msgspec import Meta

from axile.common.serialization import provided_fields
from axile.common.trade_channel import TradeChannel
from axile.executor.ctp_input_validation import validate_credential

_CONTROL_CHARACTERS = re.compile(r"[\x00-\x1f\x7f]")
_DOMAIN_LABEL = re.compile(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?$")
_WINDOWS_DRIVE_PATH = re.compile(r"^[A-Za-z]:[\\/]")
_WINDOWS_INVALID_PATH = re.compile(r'[<>:"|?*]')


def _validate_single_line(value: str, label: str) -> str:
    """校验必填连接值为非空单行文本。"""
    if not value.strip():
        raise ValueError(f"{label}不能为空")
    if _CONTROL_CHARACTERS.search(value):
        raise ValueError(f"{label}只能填写一项内容")
    return value


def _valid_endpoint_host(host: str) -> bool:
    """判断地址主机部分是否为合法 IP 或域名。"""
    if any(character.isspace() for character in host):
        return False
    try:
        ipaddress.ip_address(host)
        return True
    except ValueError:
        pass
    if re.fullmatch(r"[\d.]+", host) or len(host) > 253:
        return False
    return all(_DOMAIN_LABEL.fullmatch(label) for label in host.split("."))


def validate_connection_endpoint(
    value: str,
    *,
    scheme: Literal["required", "optional", "forbidden"],
    allowed_schemes: frozenset[str],
    port: Literal["required", "optional"],
    allow_path: bool = False,
) -> str:
    """校验连接地址结构，不执行任何网络访问。"""
    value = _validate_single_line(value, "地址").strip()
    scheme_match = re.match(r"^([A-Za-z][A-Za-z0-9+.-]*)://", value)
    has_scheme = scheme_match is not None
    if scheme == "required" and not has_scheme:
        raise ValueError("地址必须包含协议")

    try:
        parsed = urlsplit(value if has_scheme else f"//{value}")
        parsed_port = parsed.port
    except ValueError as exc:
        if "port" in str(exc).lower():
            raise ValueError("端口必须是 1–65535 的整数") from None
        raise ValueError("主机地址格式不正确") from None

    if not parsed.hostname:
        raise ValueError("地址必须包含主机")
    raw_authority = parsed.netloc.rsplit("@", 1)[-1]
    has_port_marker = (
        raw_authority.startswith("[")
        and "]:" in raw_authority
        or (not raw_authority.startswith("[") and ":" in raw_authority)
    )
    if parsed_port == 0 or (has_port_marker and parsed_port is None):
        raise ValueError("端口必须是 1–65535 的整数")
    if (port == "required" or not has_scheme) and parsed_port is None:
        raise ValueError("地址必须包含端口")

    parsed_scheme = parsed.scheme.lower()
    if scheme == "forbidden" and has_scheme:
        raise ValueError("地址不能包含协议")
    if has_scheme and parsed_scheme not in allowed_schemes:
        raise ValueError(f"不支持 {parsed_scheme}:// 协议")
    if not _valid_endpoint_host(parsed.hostname):
        raise ValueError("主机地址格式不正确")
    if not allow_path and (parsed.path or parsed.query or parsed.fragment):
        raise ValueError("地址不能包含路径、查询参数或片段")
    return value


def validate_windows_directory(value: str) -> str:
    """校验并整理 GM 支持的 Windows 绝对目录。"""
    value = _validate_single_line(value, "终端目录").strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in {'"', "'"}:
        value = value[1:-1]
    if _WINDOWS_DRIVE_PATH.match(value):
        rest = value[3:]
        if not _WINDOWS_INVALID_PATH.search(rest):
            return value
    unc = re.match(r"^\\\\([^\\/]+)[\\/]([^\\/]+)(.*)$", value)
    if unc and not _WINDOWS_INVALID_PATH.search("".join(unc.groups())):
        return value
    raise ValueError("请输入 Windows 绝对路径")


@dataclass(kw_only=True)
class BaseAccountConfig:
    """
    基础账户配置抽象模型.

    Attributes
    ----------
    channel_type : TradeChannel
        账户所属的交易渠道类型。
    """

    channel_type: Annotated[TradeChannel, Meta(description="交易渠道类型")]

    @override
    def __str__(self) -> str:
        """返回便于记录日志的简要字符串表示."""
        return f"{self.channel_type}AccountConfig"

    __forbid_unknown__ = True


class _ChannelConfig(BaseAccountConfig):
    _channel: ClassVar[str]

    @classmethod
    def prepare(cls, value):
        """在输入入口归一化当前渠道的配置。"""
        return cls.set_channel_type(value)

    @classmethod
    def set_channel_type(cls, data: dict[str, object] | BaseAccountConfig) -> dict[str, object] | BaseAccountConfig:
        """复制原始字典并强制使用当前渠道。"""
        if not isinstance(data, dict):
            return data
        normalized = dict(data)
        normalized["channel_type"] = TradeChannel(cls._channel)
        return normalized


@dataclass(kw_only=True)
class CTPAccountConfig(_ChannelConfig):
    """
    CTP 期货账户配置.

    Attributes
    ----------
    broker_id : str
        经纪公司代码。
    investor_id : str
        投资者代码。
    password : str
        登录密码。
    """

    _channel = "ctp"
    channel_type: TradeChannel = TradeChannel(_channel)

    broker_id: Annotated[str, Meta(description="经纪公司代码")]
    investor_id: Annotated[str, Meta(description="投资者代码")]
    password: Annotated[str, Meta(description="密码")]

    td_front: Annotated[str, Meta(description="交易服务器地址")]
    md_front: Annotated[str, Meta(description="行情服务器地址")]
    product_info: Annotated[str | None, Meta(description="产品信息")] = field(default=None)
    auth_code: Annotated[str, Meta(description="认证码")]
    app_id: Annotated[str, Meta(description="应用ID")]

    @classmethod
    def validate_required_field(cls, value: str, info: str) -> str:
        """校验 CTP 凭据字段非空且为单行。"""
        value = _validate_single_line(value, info)
        if info != "password":
            return validate_credential(info, value)
        return value

    @classmethod
    def validate_front(cls, value: str) -> str:
        """校验 CTP 前置地址为带端口的 TCP 地址。"""
        return validate_connection_endpoint(
            value,
            scheme="required",
            allowed_schemes=frozenset({"tcp"}),
            port="required",
        )

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        provided = provided_fields(self)
        for name in ("broker_id", "investor_id", "password", "auth_code", "app_id"):
            if name in provided:
                object.__setattr__(self, name, self.validate_required_field(getattr(self, name), name))
        if "td_front" in provided:
            object.__setattr__(self, "td_front", self.validate_front(self.td_front))
        if "md_front" in provided:
            object.__setattr__(self, "md_front", self.validate_front(self.md_front))


@dataclass(kw_only=True)
class GMAccountConfig(_ChannelConfig):
    """
    掘金账户配置.

    Attributes
    ----------
    account_id : str
        掘金账户标识。
    token : str
        掘金终端令牌。
    terminal_path : str | None
        本地终端路径。
    serv_addr : str | None
        远程服务地址。
    """

    _channel = "gm"
    channel_type: TradeChannel = TradeChannel(_channel)

    connection_mode: Literal["terminal", "service"]
    account_id: Annotated[str, Meta(description="掘金账户ID")]
    token: Annotated[str, Meta(description="掘金终端令牌")]
    terminal_path: Annotated[str | None, Meta(description="掘金终端目录")] = field(default=None)
    serv_addr: Annotated[str | None, Meta(description="掘金服务地址")] = field(default=None)

    @classmethod
    def validate_required_field(cls, value: str, info: str) -> str:
        """校验 GM 账号与 Token 非空且为单行。"""
        return _validate_single_line(value, info)

    @classmethod
    def validate_terminal_path(cls, value: str | None) -> str | None:
        """校验本机终端路径为 Windows 绝对目录。"""
        return None if value is None else validate_windows_directory(value)

    @classmethod
    def validate_service_address(cls, value: str | None) -> str | None:
        """校验远程终端地址为裸主机端口。"""
        if value is None:
            return None
        return validate_connection_endpoint(
            value,
            scheme="forbidden",
            allowed_schemes=frozenset(),
            port="required",
        )

    @classmethod
    def set_channel_type(cls, data: dict[str, object] | BaseAccountConfig) -> dict[str, object] | BaseAccountConfig:
        """补齐渠道并移除非当前模式字段。"""
        normalized = super().set_channel_type(data)
        if not isinstance(normalized, dict):
            return normalized
        mode = normalized.get("connection_mode")
        if mode == "terminal":
            normalized.pop("serv_addr", None)
        elif mode == "service":
            normalized.pop("terminal_path", None)
        return normalized

    def validate_connection_target(self) -> "GMAccountConfig":
        """
        校验连接目标配置是否合法.

        Returns
        -------
        GMAccountConfig
            校验通过后的当前账户配置对象。

        Raises
        ------
        ValueError
            当 ``terminal_path`` 与 ``serv_addr`` 同时为空或同时存在时抛出。
        """
        target = self.terminal_path if self.connection_mode == "terminal" else self.serv_addr
        if target is None:
            raise ValueError(f"{self.connection_mode} 模式缺少连接目标")
        return self

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        provided = provided_fields(self)
        for name in ("account_id", "token"):
            if name in provided:
                object.__setattr__(self, name, self.validate_required_field(getattr(self, name), name))
        if "terminal_path" in provided:
            object.__setattr__(self, "terminal_path", self.validate_terminal_path(self.terminal_path))
        if "serv_addr" in provided:
            object.__setattr__(self, "serv_addr", self.validate_service_address(self.serv_addr))
        self.validate_connection_target()


@dataclass(kw_only=True)
class TQAccountConfig(_ChannelConfig):
    """天勤 TqSdk 账户配置."""

    _channel = "tq"
    channel_type: TradeChannel = TradeChannel(_channel)
    account_mode: Literal["live", "kq", "sim"]
    tq_username: Annotated[str, Meta(min_length=1, description="天勤账号")]
    tq_password: Annotated[str, Meta(min_length=1, description="天勤密码")]
    broker_name: Annotated[str | None, Meta(description="期货公司名称")] = field(default=None)
    account_id: Annotated[str | None, Meta(description="交易账户")] = field(default=None)
    account_password: Annotated[str | None, Meta(description="交易密码")] = field(default=None)
    initial_balance: Annotated[float, Meta(gt=0, description="本地模拟初始资金")] = field(default=10000000.0)

    @classmethod
    def validate_tq_credential(cls, value: str, info: str) -> str:
        """校验天勤公共凭据非空且为单行。"""
        return _validate_single_line(value, info)

    @classmethod
    def validate_live_credential(cls, value: str | None, info: str) -> str | None:
        """校验已填写的实盘凭据非空且为单行。"""
        if value is None:
            return None
        return _validate_single_line(value, info)

    @classmethod
    def set_channel_type(cls, data: dict[str, object] | BaseAccountConfig) -> dict[str, object] | BaseAccountConfig:
        """补齐渠道并移除非当前模式字段。"""
        normalized = super().set_channel_type(data)
        if not isinstance(normalized, dict):
            return normalized
        mode = normalized.get("account_mode")
        if mode != "live":
            for key in ("broker_name", "account_id", "account_password"):
                normalized.pop(key, None)
        if mode != "sim":
            normalized.pop("initial_balance", None)
        return normalized

    def validate_mode_fields(self) -> "TQAccountConfig":
        """校验实盘模式的交易账户凭据."""
        if self.account_mode == "live":
            missing = [name for name in ("broker_name", "account_id", "account_password") if not getattr(self, name)]
            if missing:
                raise ValueError(f"TqAccount 模式缺少必填字段: {', '.join(missing)}")
        return self

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        provided = provided_fields(self)
        for name in ("tq_username", "tq_password"):
            if name in provided:
                object.__setattr__(self, name, self.validate_tq_credential(getattr(self, name), name))
        for name in ("broker_name", "account_id", "account_password"):
            if name in provided:
                object.__setattr__(self, name, self.validate_live_credential(getattr(self, name), name))
        self.validate_mode_fields()


AccountConfig = BaseAccountConfig
