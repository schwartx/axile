"""Python SDK 和用户函数共享的账户连接异常。"""

from __future__ import annotations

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
