"""编译、执行并校验用户提供的组合目标函数."""

from __future__ import annotations

import sys
import traceback
from collections.abc import Callable

from axile.portfolio.context import Context
from axile.portfolio.errors import editor_error, trial_error
from axile.portfolio.target import PortfolioTarget
from axile.shared.connection_state import connection_error_scope
from axile.shared.function_contract import accepts_context
from axile.shared.python_exception import record_exception
from axile.shared.termination import ExecutionTerminated
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)


class PortfolioFunctionError(ValueError):
    """携带源码定位信息的组合函数错误."""

    def __init__(
        self,
        message: str,
        *,
        error_line: int | None = None,
        error_offset: int | None = None,
        error_type: str | None = None,
        error_scope: str | None = None,
        error_code: str | None = None,
    ) -> None:
        super().__init__(message)
        self.error_line: int | None = error_line
        self.error_offset: int | None = error_offset
        self.error_type: str | None = error_type
        self.error_scope = error_scope
        self.error_code = error_code

    def result(self) -> dict[str, object]:
        """编辑器使用出错位置和类别，不读取额外异常属性。"""
        return {
            "message": str(self),
            "error_code": self.error_code,
            "error_line": self.error_line,
            "error_offset": self.error_offset,
            "error_type": self.error_type,
            "error_scope": self.error_scope,
        }


def _error_from_exception(
    exc: BaseException, filename: str = "<portfolio>", *, trial: bool = False
) -> PortfolioFunctionError:
    """把编译或运行异常转换为可展示的结构化错误."""
    line = exc.lineno if isinstance(exc, SyntaxError) else None
    offset = exc.offset if isinstance(exc, SyntaxError) else None
    if line is None:
        for frame, location in traceback.walk_tb(exc.__traceback__):
            if frame.f_code.co_filename == filename:
                line = location
    error_type, message = editor_error(exc)
    scope = connection_error_scope(exc)
    if scope:
        message = "请先检查账户连接"
    # @trace $用户函数中止
    trace(line, offset, error_type, scope is not None)
    code = None
    if trial and line is not None and not scope:
        code, message = trial_error(exc, message)
        error_type = type(exc).__name__
    return PortfolioFunctionError(
        message,
        error_code=code,
        error_line=line,
        error_offset=offset,
        error_type=error_type,
        error_scope=scope,
    )


def calculate_portfolio_target(
    code: str,
    context: Context,
    *,
    checkpoint: Callable[[], None] | None = None,
    cache_prefix: str | None = None,
    output: dict[str, str] | None = None,
    trial: bool = False,
) -> PortfolioTarget:
    """在当前 Python 运行环境执行 ``calculate_portfolio(context)``."""
    try:
        namespace: dict[str, object] = {}
        if cache_prefix and output is not None:
            from axile.portfolio.trial_http import trial_namespace

            namespace = trial_namespace(cache_prefix, output)
        if checkpoint is None:
            return _evaluate(code, context, namespace)

        def check_line(frame, event, _arg):
            if frame.f_code.co_filename != "<portfolio>":
                return None
            if event == "line":
                checkpoint()
            return check_line

        checkpoint()
        previous = sys.gettrace()
        try:
            sys.settrace(check_line)
            return _evaluate(code, context, namespace)
        finally:
            sys.settrace(previous)
            # 脚本可能吞掉中断，或在最后一次原生调用中超时。
            checkpoint()
    except ExecutionTerminated:
        raise
    except BaseException as exc:  # noqa: BLE001 - 用户函数错误需结构化返回
        if bool(getattr(exc, "requires_session_recovery", False)):
            raise
        record_exception(exc, code, "<portfolio>")
        raise _error_from_exception(exc, trial=trial) from exc


def _evaluate(code: str, context: Context, namespace: dict[str, object]) -> PortfolioTarget:
    # @trace 计算目标持仓
    trace()
    exec(compile(code, "<portfolio>", "exec"), namespace)  # noqa: S102 - 用户明确提供 Python 函数
    function = namespace.get("calculate_portfolio")
    if not callable(function):
        raise ValueError("脚本必须定义 calculate_portfolio(context) 函数")
    if not accepts_context(function):
        raise TypeError("calculate_portfolio 必须是同步函数，且只能接收一个位置参数 context")
    target = PortfolioTarget.from_result(function(context))
    target.reference_quotes = context.reference_quotes
    # @trace 组合已返回目标
    trace()
    return target


__all__ = [
    "PortfolioFunctionError",
    "calculate_portfolio_target",
]
