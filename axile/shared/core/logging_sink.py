"""Loguru 到进程内 Rust 日志队列的薄入口及后台显示、归档。"""

from __future__ import annotations

import json
import math
import re
import threading
import traceback
from pathlib import Path
from typing import Any

from loguru import _string_parsers

from axile.shared.logging import LOG_CONTEXT_FIELDS, LogComponent, current_log_context


def _rotation_limits(value: str) -> dict[str, Any]:
    """沿用 Loguru 的配置语法，只向原生写线程传递归一化规则。"""
    size = _string_parsers.parse_size(re.sub(r"bytes?\s*$", "B", value, flags=re.IGNORECASE))
    if size is not None:
        if not math.isfinite(size):
            raise ValueError("日志轮转大小必须有限")
        return {"max_bytes": max(1, int(size))}
    interval = _string_parsers.parse_duration(value)
    if interval is not None:
        microseconds = (interval.days * 86400 + interval.seconds) * 1_000_000 + interval.microseconds
        if microseconds <= 0:
            raise ValueError("日志轮转时长必须大于零")
        rule: dict[str, Any] = {"kind": "interval", "microseconds": microseconds}
    elif _string_parsers.parse_frequency(value) is not None:
        rule = {"kind": "frequency", "name": value.strip().lower()}
    else:
        daytime = _string_parsers.parse_daytime(value)
        if daytime is None:
            raise ValueError("无法解析日志轮转规则")
        weekday, clock = daytime
        time_us = ((clock.hour * 60 + clock.minute) * 60 + clock.second) * 1_000_000 + clock.microsecond if clock else 0
        rule = {"kind": "daytime", "weekday": weekday, "time_us": time_us}
    return {"rotation_json": json.dumps(rule, separators=(",", ":"))}


# 规则按具体到宽泛排列。显式 ``component`` 始终优先于这里的源码归类。
_COMPONENT_PREFIXES: tuple[tuple[str, LogComponent], ...] = (
    ("axile.algorithms", LogComponent.ALGORITHM),
    ("axile.brokers.gm", LogComponent.GM),
    ("axile.brokers.tq", LogComponent.TQ),
    ("axile.main.adapters", LogComponent.API),
    ("axile.account.process", LogComponent.WORKER),
    ("axile.account", LogComponent.EXECUTION),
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


def event_payload(record: dict[str, Any]) -> dict[str, Any]:
    """将 Python 对象在调用线程中快照为纯 JSON 值，后台不保留 Python 引用。"""
    extra = record["extra"]
    context, spans = current_log_context()
    context.update({field: extra[field] for field in LOG_CONTEXT_FIELDS if extra.get(field) is not None})
    args = dict(extra.get("_log_args", {"message": record["message"]}))
    exception = _exception_payload(record["exception"])
    if exception is not None:
        args["exception"] = exception
    template = extra.get("_log_template", "{message}")
    fields = list(args)
    return {
        "level": record["level"].name,
        "template": template,
        "fields": fields,
        "args": list(args.values()),
        "metadata": {
            "component": _component_label(record.get("name") or record.get("module"), extra),
            "kind": extra.get("_log_kind", "event"),
            "source": {
                "name": record.get("name"),
                "file": record["file"].path,
                "function": record["function"],
                "line": record["line"],
            },
            "process": {"id": record["process"].id, "name": record["process"].name},
            "thread": {"id": record["thread"].id, "name": record["thread"].name},
        },
        "context": context,
        "spans": spans,
    }


class NativeLogSink:
    """只提交内存事件；控制台和压缩分别在后台执行。"""

    def __init__(self, directory: Path, level: str, rotation: str) -> None:
        self.core: Any = None
        self.config = (directory, level, rotation)
        self.closed = False
        self.local_dropped = 0
        self.counter_lock = threading.Lock()
        self.error: str | None = None
        try:
            from axile.shared._native import _core

            self.core = _core
            self.core.logging_start(str(directory), minimum=level, managed=True, **_rotation_limits(rotation))
        except Exception as error:
            self.error = str(error)

    def __call__(self, message: Any) -> None:
        """日志失败只更新计数，不改变调用方的结果。"""
        try:
            payload = json.dumps(
                event_payload(message.record), ensure_ascii=False, allow_nan=False, separators=(",", ":"), default=str
            )
            self.core.logging_emit(payload)
        except Exception:
            self.invalid()

    def invalid(self) -> None:
        """记录无法编码或转发的单个事件，避免递归调用 Loguru。"""
        try:
            self.core.logging_invalid()
        except Exception:
            with self.counter_lock:
                self.local_dropped += 1

    def stats(self) -> dict[str, Any]:
        """读取当前进程的累计计数，不经日志队列。"""
        result = (
            json.loads(self.core.logging_stats()) if self.core is not None else {"dropped_total": 0, "stopped": True}
        )
        with self.counter_lock:
            result["dropped_total"] += self.local_dropped
        if self.error:
            result["initialization_error"] = self.error
        return result

    def stop(self) -> None:
        """正常退出限时排空；慢终端或压缩不延长业务清理。"""
        if self.closed:
            return
        self.closed = True
        try:
            if self.core is not None:
                self.core.logging_close(400)
        except Exception as error:
            self.error = str(error)
