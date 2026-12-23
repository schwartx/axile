"""掘金账户凭据及终端连接配置。"""

from __future__ import annotations

import ipaddress
import re
from dataclasses import dataclass, field
from typing import Annotated, Literal
from urllib.parse import urlsplit

from msgspec import Meta

from axile.brokers.python.config import BaseAccountConfig, validate_single_line

_DOMAIN_LABEL = re.compile(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?$")
_WINDOWS_DRIVE_PATH = re.compile(r"^[A-Za-z]:[\\/]")
_WINDOWS_INVALID_PATH = re.compile(r'[<>:"|?*]')


def _valid_endpoint_host(host: str) -> bool:
    """判断地址主机部分是否为合法 IP 或域名。"""
    if not host or any(character.isspace() for character in host):
        return False
    try:
        ipaddress.ip_address(host)
        return True
    except ValueError:
        pass
    if re.fullmatch(r"[\d.]+", host) or len(host) > 253:
        return False
    return all(_DOMAIN_LABEL.fullmatch(label) for label in host.split("."))


def validate_service_address(value: str) -> str:
    """远程掘金终端只接受主机和端口。"""
    value = validate_single_line(value, "地址").strip()
    if re.match(r"^[A-Za-z][A-Za-z0-9+.-]*://", value):
        raise ValueError("地址不能包含协议")
    try:
        parsed = urlsplit(f"//{value}")
        port = parsed.port
    except ValueError as exc:
        if "port" in str(exc).lower():
            raise ValueError("端口必须是 1–65535 的整数") from None
        raise ValueError("主机地址格式不正确") from None
    if not parsed.hostname:
        raise ValueError("地址必须包含主机")
    if parsed.netloc.endswith(":") or port == 0:
        raise ValueError("端口必须是 1–65535 的整数")
    if port is None:
        raise ValueError("地址必须包含端口")
    if not _valid_endpoint_host(parsed.hostname):
        raise ValueError("主机地址格式不正确")
    if parsed.path or parsed.query or parsed.fragment:
        raise ValueError("地址不能包含路径、查询参数或片段")
    return value


def validate_windows_directory(value: str) -> str:
    """校验并整理 GM 支持的 Windows 绝对目录。"""
    value = validate_single_line(value, "终端目录").strip()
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
class GMAccountConfig(BaseAccountConfig):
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

    broker_type: str = "gm"

    connection_mode: Literal["terminal", "service"]
    account_id: Annotated[str, Meta(description="掘金账户ID")]
    token: Annotated[str, Meta(description="掘金终端令牌")]
    terminal_path: Annotated[str | None, Meta(description="掘金终端目录")] = field(default=None)
    serv_addr: Annotated[str | None, Meta(description="掘金服务地址")] = field(default=None)

    @staticmethod
    def prepare(value: dict) -> dict:
        """按连接模式清除另一种模式的地址。"""
        normalized = dict(value, broker_type="gm")
        mode = normalized.get("connection_mode")
        if mode == "terminal":
            normalized.pop("serv_addr", None)
        elif mode == "service":
            normalized.pop("terminal_path", None)
        return normalized

    def validate(self) -> None:
        """检查账户凭据与当前连接模式匹配的目标。"""
        validate_single_line(self.account_id, "account_id")
        validate_single_line(self.token, "token")
        if self.terminal_path is not None:
            self.terminal_path = validate_windows_directory(self.terminal_path)
        if self.serv_addr is not None:
            self.serv_addr = validate_service_address(self.serv_addr)
        target = self.terminal_path if self.connection_mode == "terminal" else self.serv_addr
        if target is None:
            raise ValueError(f"{self.connection_mode} 模式缺少连接目标")
