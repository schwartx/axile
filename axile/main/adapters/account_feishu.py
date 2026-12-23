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
from axile.shared.function_contract import accepts_context
from axile.shared.python_output import TrialStream

# 正式发送按账户串行。运行时取出，超时仍在执行的线程不能再被复用。
_idle: dict[tuple[bool, int], tuple[str, str, Callable, set[asyncio.Task]]] = {}


def _failure(exc: BaseException, key: str = "") -> dict:
    line = next(
        (
            frame.lineno
            for frame in reversed(traceback.extract_tb(exc.__traceback__))
            if frame.filename == "<notification>"
        ),
        getattr(exc, "lineno", None),
    )
    message = f"{type(exc).__name__}: {exc}"
    detail = "".join(traceback.format_exception(exc))
    if key:
        message = message.replace(key, "[已隐藏]")
        detail = detail.replace(key, "[已隐藏]")
    return {"ok": False, "error": message, "error_line": line, "traceback": detail}


def validate_notification(code: str) -> None:
    """用执行通知函数的 Python 运行时校验用户脚本。"""
    try:
        validate_notification_function(code)
    except ValueError as exc:
        raise AdapterError(422, str(exc)) from exc


def requirements(code: str) -> tuple[str, ...] | dict:
    """仅在 Rust 尚未缓存静态声明时解析，不运行用户代码。"""
    try:
        return validate_notification_function(code)
    except ValueError as exc:
        return _failure(exc)


def _local(module: ModuleType, **values: Any) -> ModuleType:
    view = ModuleType(module.__name__)
    vars(view).update(vars(module), **values)
    return view


def _load(
    code: str, system: bool, key: str, stdout: TrialStream, stderr: TrialStream, tasks: set[asyncio.Task]
) -> Callable:
    compiled, _ = compile_notification(code)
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
                function = await asyncio.to_thread(_load, code, system, key, stdout, stderr, tasks)
            if inspect.iscoroutinefunction(function):
                result = await function(context)
            else:
                result = await asyncio.to_thread(function, context)
            if inspect.isawaitable(result):
                result = await result
            if inspect.isgenerator(result) or inspect.isasyncgen(result):
                raise TypeError("notify 不支持返回生成器或异步生成器")
        if not trial and not timer.expired() and not tasks:
            _idle[scope] = (code, key, function, tasks)
        response: dict[str, Any] = {"ok": True}
    except BaseException as exc:
        response = _failure(exc, key)
    finally:
        for task in tasks:
            task.cancel()
    if timer.expired():
        return None
    if trial:
        output = {"stdout": stdout.captured(), "stderr": stderr.captured()}
        response["output"] = {k: v.replace(key, "[已隐藏]") if key else v for k, v in output.items()}
    return response
