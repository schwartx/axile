"""为 Axile 服务端配置 Loguru sink 与日志拦截.

参考:
- https://github.com/MatthewScholefield/loguru-logging-intercept/blob/main/loguru_logging_intercept.py
"""

import atexit
import logging
import traceback
from types import FrameType
from typing import Any, cast

from loguru import logger

from axile.shared.config import settings
from axile.shared.core.logging_sink import NativeLogSink
from axile.shared.logging import LogComponent

_sink: NativeLogSink | None = None


class InterceptHandler(logging.Handler):
    """将标准库 logging 日志转发到 Loguru."""

    def emit(self, record: logging.LogRecord) -> None:
        """把标准库日志记录转发到 Loguru."""
        try:
            try:
                level = logger.level(record.levelname).name
            except ValueError:
                level = record.levelno
            frame, depth = logging.currentframe(), 1
            while frame is not None and frame.f_code.co_filename in (logging.__file__, __file__):
                frame = cast("FrameType", frame.f_back)
                depth += 1
            logger_with_opts = logger.opt(depth=depth, exception=record.exc_info)
            logger_with_opts.log(level, "{}", record.getMessage())
        except Exception:
            if _sink is not None:
                _sink.invalid()


LOGGING_MODULES = (
    "",
    "sqlalchemy.engine.Engine",
)

MODULE_LOG_LEVELS = {
    "asyncio": logging.WARNING,
    "threading": logging.WARNING,
    "urllib3": logging.WARNING,
    "httpx": logging.WARNING,
    "httpcore": logging.WARNING,
    "sqlalchemy": logging.WARNING,
    "sqlalchemy.engine.Engine": logging.WARNING,
    "sqlalchemy.pool": logging.WARNING,
    "aiosqlite": logging.WARNING,
}


def setup_loguru_logging_intercept(level: int = logging.DEBUG) -> None:
    """让选定的标准库 logger 走统一的 Loguru sink."""
    logging.basicConfig(handlers=[InterceptHandler()], level=level)  # noqa
    for logger_name in LOGGING_MODULES:
        mod_logger = logging.getLogger(logger_name)
        mod_logger.handlers = [InterceptHandler(level=level)]
        mod_logger.propagate = False

    for logger_name, logger_level in MODULE_LOG_LEVELS.items():
        logging.getLogger(logger_name).setLevel(logger_level)


# 规则按具体到宽泛排列。显式 ``component`` 始终优先于这里的源码归类。
_COMPONENT_PREFIXES: tuple[tuple[str, LogComponent], ...] = (
    ("axile.algorithms.utils.order_", LogComponent.ORDER),
    ("axile.algorithms", LogComponent.ALGORITHM),
    ("axile.brokers.ctp", LogComponent.CTP),
    ("axile.brokers.gm", LogComponent.GM),
    ("axile.brokers.tq", LogComponent.TQ),
    ("axile.main.adapters", LogComponent.API),
    ("axile.account.process", LogComponent.WORKER),
    ("axile.account.schedule", LogComponent.SCHEDULER),
    ("axile.main.execution", LogComponent.EXECUTION),
    ("axile.account", LogComponent.EXECUTION),
    ("sqlalchemy", LogComponent.DATABASE),
    ("aiosqlite", LogComponent.DATABASE),
)


def _component_label(name: str | None, extra: dict[str, Any]) -> str:
    """根据显式绑定或源码命名空间解析稳定业务组件."""
    explicit = extra.get("component")
    if explicit:
        return str(explicit)

    logger_name = name or ""
    for prefix, component in _COMPONENT_PREFIXES:
        if logger_name.startswith(prefix):
            return component.value
    if logger_name.startswith("axile."):
        return LogComponent.SYSTEM.value
    return LogComponent.EXTERNAL.value


def _exception_payload(exception: Any) -> dict[str, str] | None:
    """把 Loguru 异常记录转换为 JSON 可序列化结构."""
    if exception is None:
        return None
    return {
        "type": exception.type.__name__,
        "message": str(exception.value),
        "traceback": "".join(traceback.format_exception(exception.type, exception.value, exception.traceback)),
    }


def setup_logging() -> None:
    """安装进程内共享 sink；重复调用不创建重复写线程。"""
    global _sink
    level = "INFO" if settings.environment == "local" else "WARNING"
    config = (settings.app_log_dir, level, settings.axile_log_rotation)
    if (
        _sink is not None
        and not _sink.closed
        and not _sink.error
        and _sink.config == config
        and not _sink.stats()["stopped"]
    ):
        return
    shutdown_logging()
    _sink = NativeLogSink(*config)
    handler: Any = {
        "sink": _sink,
        "format": lambda record: "{message}",
        "level": level,
        "backtrace": False,
        "diagnose": False,
    }
    logger.configure(handlers=[handler], extra={})
    setup_loguru_logging_intercept()


def logging_stats() -> dict[str, Any]:
    """返回本进程日志计数，不依赖队列或磁盘可用。"""
    return _sink.stats() if _sink is not None else {"dropped_total": 0, "stopped": True}


def shutdown_logging() -> None:
    """正常关闭时限时排空日志，失败不覆盖业务的退出原因。"""
    if _sink is not None:
        _sink.stop()


atexit.register(shutdown_logging)
