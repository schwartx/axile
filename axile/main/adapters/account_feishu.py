"""在主循环执行通知。只有编译产物可跨账户共享。"""

import asyncio
import builtins
import inspect
import os
import sys
import time
import traceback
from collections.abc import Callable
from types import ModuleType
from typing import Any

from axile.main.adapters.input import AdapterError
from axile.notifications.function import compile_notification, validate_notification_function
from axile.shared.function_contract import FunctionInputError, accepts_context
from axile.shared.python_exception import record_exception
from axile.shared.python_output import TrialStream
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)

# 正式发送按账户串行。运行时取出，超时仍在执行的线程不能再被复用。
_idle: dict[tuple[bool, int], tuple[str, str, Callable, set[asyncio.Task]]] = {}


def _failure(exc: BaseException) -> dict:
    line = exc.lineno if isinstance(exc, SyntaxError) and type(exc.lineno) is int else None
    for frame, number in traceback.walk_tb(exc.__traceback__):
        if frame.f_code.co_filename == "<notification>":
            line = number
    syntax = isinstance(exc, SyntaxError)
    timeout = isinstance(exc, TimeoutError)
    # @trace 通知函数执行失败
    trace(line, syntax, timeout)
    message = "通知函数存在语法错误" if syntax else "通知函数执行超时" if timeout else "通知函数执行失败"
    return {"ok": False, "error": message, "error_line": line}


def validate_notification(code: str) -> None:
    """用执行通知函数的 Python 运行时校验用户脚本。"""
    try:
        validate_notification_function(code)
    except FunctionInputError as exc:
        raise AdapterError(422, exc.execution_error) from None


def _invalid(error: FunctionInputError) -> dict:
    """只接受静态入口校验的受控提示，用户函数异常走 _failure。"""
    cause = error.__cause__
    line = cause.lineno if isinstance(cause, SyntaxError) else None
    # @trace 通知函数未通过入口校验
    trace(line)
    return {"ok": False, "error": error.execution_error, "error_line": line}


def requirements(code: str) -> tuple[str, ...] | dict:
    """仅在 Rust 尚未缓存静态声明时解析，不运行用户代码。"""
    try:
        return validate_notification_function(code)
    except FunctionInputError as exc:
        return _invalid(exc)


def _local(module: ModuleType, **values: Any) -> ModuleType:
    view = ModuleType(module.__name__)
    vars(view).update(vars(module), **values)
    return view


def _load(
    code: str, system: bool, key: str, stdout: TrialStream, stderr: TrialStream, tasks: set[asyncio.Task]
) -> Callable | dict:
    try:
        compiled, _ = compile_notification(code)
    except FunctionInputError as exc:
        return _invalid(exc)
    env = dict(
        os.environ, AXILE_ACCOUNT_FEISHU_KEY="" if system else key, AXILE_SYSTEM_FEISHU_KEY=key if system else ""
    )

    def create_task(coro, **kwargs):
        task = asyncio.create_task(coro, **kwargs)
        tasks.add(task)
        task.add_done_callback(tasks.discard)
        return task

    def write(*args, file=None, **kwargs):
        print(*args, file=stdout if file is None else file, **kwargs)

    # 只替换本脚本的导入视图，主循环和其他线程仍使用原模块。
    modules = {
        "asyncio": _local(asyncio, create_task=create_task),
        "os": _local(
            os,
            environ=env,
            getenv=lambda key, default=None: env.get(key, default),
            putenv=env.__setitem__,
            unsetenv=lambda name: env.pop(name, None),
        ),
        "sys": _local(sys, stdout=stdout, stderr=stderr),
        "builtins": _local(builtins, print=write),
    }

    def local_import(name, globals=None, locals=None, fromlist=(), level=0):
        if not level and name == "logging" and name not in modules:
            import logging

            root = logging.RootLogger(logging.WARNING)
            root.addHandler(logging.StreamHandler(stderr))
            manager = logging.Manager(root)
            methods = ("debug", "info", "warning", "error", "exception", "critical", "log")
            modules[name] = _local(
                logging,
                root=root,
                getLogger=lambda name=None: manager.getLogger(name) if name else root,
                basicConfig=lambda **options: root.setLevel(options.get("level", root.level)),
                **{method: getattr(root, method) for method in methods},
            )
        if not level and name == "loguru" and name not in modules:
            from copy import copy

            import loguru

            logger: Any = copy(loguru.logger)
            logger._core = type(logger._core)()
            logger.add(stderr, format="{level} | {message}", diagnose=False)
            modules[name] = _local(loguru, logger=logger)
        if not level and name in modules:
            return modules[name]
        return builtins.__import__(name, globals, locals, fromlist, level)

    namespace: dict[str, Any] = {"__builtins__": vars(modules["builtins"]) | {"__import__": local_import}}
    exec(compiled, namespace)  # noqa: S102
    function = namespace["notify"]
    if not accepts_context(function, allow_async=True):
        raise TypeError("notify 必须且只能接收一个位置参数 context")
    if inspect.isgeneratorfunction(function) or inspect.isasyncgenfunction(function):
        raise TypeError("notify 不支持生成器或异步生成器函数")
    return function


async def run(code: str, context: dict, account_id: int | None, key: str | None, deadline_us: int) -> dict | None:
    """Rust 决定截止时间和回执。取消 to_thread 只停止等待，不能终止线程。"""
    key = key or ""
    trial = context.get("is_test", False)
    system = account_id is None
    scope = (system, (context.get("account") or {}).get("id", 0) if account_id is None else account_id)
    stdout, stderr = TrialStream(), TrialStream()
    cached = None if trial else _idle.pop(scope, None)
    remaining = deadline_us / 1_000_000 - time.time()
    if remaining <= 0:
        return None
    tasks: set[asyncio.Task] = set()
    timer = asyncio.timeout(remaining)
    try:
        async with timer:
            if cached and cached[:2] == (code, key):
                function, tasks = cached[2:]
            else:
                loaded = await asyncio.to_thread(_load, code, system, key, stdout, stderr, tasks)
                if isinstance(loaded, dict):
                    return loaded
                function = loaded
            if inspect.iscoroutinefunction(function):
                result = await function(context)
            else:
                result = await asyncio.to_thread(function, context)
            if inspect.isawaitable(result):
                result = await result
            if inspect.isgenerator(result) or inspect.isasyncgen(result):
                # @trace 通知函数不能返回生成器
                trace()
                return {"ok": False, "error": "notify 不支持返回生成器或异步生成器", "error_line": None}
        if not trial and not timer.expired() and not tasks:
            _idle[scope] = (code, key, function, tasks)
        response: dict[str, Any] = {"ok": True}
    except BaseException as exc:
        record_exception(exc, code, "<notification>", secret=key)
        response = _failure(exc)
    finally:
        for task in tasks:
            task.cancel()
    if timer.expired():
        return None
    if trial:
        output = {"stdout": stdout.captured(), "stderr": stderr.captured()}
        response["output"] = {k: v.replace(key, "[已隐藏]") if key else v for k, v in output.items()}
    return response
