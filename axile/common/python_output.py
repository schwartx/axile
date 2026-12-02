"""捕获单次 Python 试跑的文本输出。"""

import sys
from collections.abc import Iterator
from contextlib import contextmanager, redirect_stderr, redirect_stdout, suppress
from io import StringIO
from threading import get_ident
from typing import TextIO

from loguru import logger

_OUTPUT_LIMIT = 32_768


class _TrialStream(StringIO):
    def __init__(self, original: TextIO) -> None:
        super().__init__()
        self.original = original
        self.thread: int | None = get_ident()
        self.truncated = False

    def write(self, text: str) -> int:
        # 常驻 worker 的行情和控制线程继续写到原有输出流。
        if get_ident() != self.thread:
            return self.original.write(text)
        remaining = _OUTPUT_LIMIT - self.tell()
        super().write(text[:remaining])
        self.truncated |= len(text) > remaining
        return len(text)

    def captured(self) -> str:
        # 已注册的 logging handler 可能仍引用这一流。
        self.thread = None
        return self.getvalue() + ("\n[输出已截断]" if self.truncated else "")


@contextmanager
def capture_python_output(output: dict[str, str] | None) -> Iterator[None]:
    """收集调用线程的 stdout、stderr，并在脚本失败时保留已写入的内容。"""
    if output is None:
        yield
        return
    stdout, stderr = _TrialStream(sys.stdout), _TrialStream(sys.stderr)
    with redirect_stdout(stdout), redirect_stderr(stderr):
        sink = logger.add(
            stderr,
            filter=lambda record: record["thread"].id == stderr.thread,
            format="{level} | {message}",
            colorize=False,
            diagnose=False,
        )
        try:
            yield
        finally:
            # 脚本可调用 logger.remove() 清除自己的日志配置。
            with suppress(ValueError):
                logger.remove(sink)
            output.update(stdout=stdout.captured(), stderr=stderr.captured())
