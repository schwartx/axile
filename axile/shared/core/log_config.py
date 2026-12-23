"""为 Axile 服务端配置 Loguru sink 与日志拦截.

参考:
- https://github.com/MatthewScholefield/loguru-logging-intercept/blob/main/loguru_logging_intercept.py
"""

import atexit
import logging
from types import FrameType
from typing import Any, cast

from loguru import logger

from axile.shared.config import settings
from axile.shared.core.logging_sink import NativeLogSink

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


def setup_loguru_logging_intercept(level: int = logging.DEBUG) -> None:
    """标准库日志统一交给 Loguru。"""
    root = logging.getLogger()
    root.setLevel(level)
    root.handlers = [InterceptHandler(level=level)]
    for name in ("asyncio", "threading", "urllib3", "httpx", "httpcore"):
        logging.getLogger(name).setLevel(logging.WARNING)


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
