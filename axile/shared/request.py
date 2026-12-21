"""下单算法参数解析与执行时限。"""

from __future__ import annotations


def execution_timeout(account, clear):
    """清仓沿用独立超时，不套用调仓限制。"""
    return account.clear_timeout if clear else account.execution_timeout


class AlgorithmParamsError(Exception):
    """算法配置错误在规划前拦截，底层解析细节留在异常链。"""

    def __init__(self, message: str):
        super().__init__(message)
        self.execution_error = message
