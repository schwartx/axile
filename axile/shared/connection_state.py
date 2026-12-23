"""账户连接实例身份、历史记录与会话收尾。"""

from __future__ import annotations

import hashlib
import json
import math
import traceback
from dataclasses import dataclass
from uuid import uuid4

from loguru import logger

from axile.shared.native_store import native_operation_sync

CONNECTION_ERROR_SCOPE = "account_connection"


def connection_error_scope(error: BaseException) -> str | None:
    """沿显式异常链保留归属，不解释异常文本。"""
    seen: set[int] = set()
    while id(error) not in seen:
        seen.add(id(error))
        if getattr(error, "error_scope", None) == CONNECTION_ERROR_SCOPE:
            return CONNECTION_ERROR_SCOPE
        cause = error.__cause__ or error.__context__
        if cause is None:
            break
        error = cause
    return None


class AccountConnectionUnavailable(ConnectionError):
    """连接暂不可用；只读调用不得据此重新登录或重放交易请求。"""

    error_scope = CONNECTION_ERROR_SCOPE

    def __init__(self, message: str, *, cause: BaseException | None = None, retry_after: float = 0) -> None:
        super().__init__(message)
        self.execution_error = message
        self.retry_after = max(0, math.ceil(retry_after))
        self.technical_detail = str(cause) if cause is not None else message
        self.formatted_traceback = "".join(traceback.format_exception(cause)) if cause is not None else None


def connection_config_key(broker_type: object, config: object) -> str:
    """比较规范化连接配置；签名不公开，也不写日志。"""
    value = json.dumps([str(broker_type), config], sort_keys=True, ensure_ascii=False, default=str)
    return hashlib.sha256(value.encode()).hexdigest()


@dataclass(frozen=True)
class ConnectionBinding:
    """一个配置版本下最新获准上报的运行时实例。"""

    account_id: int
    config_key: str
    instance_id: str


def begin_connection_instance(account: object) -> ConnectionBinding | None:
    """注册最新实例，拒绝使用过期配置的调用方；重连不提前清除旧异常。"""
    account_id = getattr(account, "id", None)
    if account_id is None:
        return None
    key = connection_config_key(getattr(account, "broker_type"), getattr(account, "account_config"))
    try:
        result = native_operation_sync(
            "connection_begin", {"account_id": account_id, "config_key": key, "instance_id": uuid4().hex}
        )
        return ConnectionBinding(**result) if result is not None else None
    except Exception:
        logger.exception("账户连接实例注册失败，不改变原始操作")
        return None
