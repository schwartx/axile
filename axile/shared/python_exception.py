"""只在用户脚本失败时，将 Python 原生回溯写入本次操作。"""

import os
import sys
import traceback
from itertools import count

from axile.trace import bind as bind_trace
from axile.trace import inherit_gap

trace = bind_trace(__file__)
_ids = count(1)
# 单条记录上限为 4096 字节。按字符切分，为四字节 UTF-8 和行头留空间。
_CHUNK = 960


def _format(exc: BaseException, code: str, filename: str) -> str:
    summary = traceback.TracebackException.from_exception(
        exc, lookup_lines=False, max_group_width=sys.maxsize, max_group_depth=sys.maxsize
    )
    # 虚拟文件名会被并发脚本复用。只补本次栈帧，绝不向全局 linecache 注册源码。
    lines = code.replace("\r\n", "\n").replace("\r", "\n").split("\n")
    # compile 的语义错误（例如函数外 return）只有行号，没有 SyntaxError.text。
    if isinstance(exc, SyntaxError) and exc.filename == filename and exc.lineno and not exc.text:
        if 0 < exc.lineno <= len(lines):
            summary.text = lines[exc.lineno - 1]
    pending = [summary]
    while pending:
        current = pending.pop()
        pending.extend(current.exceptions or ())
        if current.__cause__:
            pending.append(current.__cause__)
        elif current.__context__ and not current.__suppress_context__:
            pending.append(current.__context__)
        for i, frame in enumerate(current.stack):
            if frame.filename == filename and frame.lineno and 0 < frame.lineno <= len(lines):
                current.stack[i] = traceback.FrameSummary(
                    filename,
                    frame.lineno,
                    frame.name,
                    line=lines[frame.lineno - 1],
                    end_lineno=frame.end_lineno,
                    colno=frame.colno,
                    end_colno=frame.end_colno,
                )
    return "".join(summary.format())


def record_exception(exc: BaseException, code: str, filename: str, *, secret: str = "") -> None:
    """仅记录脚本编译或执行异常，排除宿主的入口、返回值和通信校验错误。"""
    if os.environ.get("AXILE_TRACE_DIR") == "":
        return
    try:
        if not isinstance(exc, SyntaxError) and not any(
            frame.f_code.co_filename == filename for frame, _ in traceback.walk_tb(exc.__traceback__)
        ):
            return
        text = _format(exc, code, filename)
        if secret:
            text = text.replace(secret, "[已隐藏]")
        exception_id = next(_ids)
        total = (len(text) + _CHUNK - 1) // _CHUNK
        for index in range(total):
            fragment = text[index * _CHUNK : (index + 1) * _CHUNK]
            # @traceback
            trace(exception_id, index, total, fragment)
    except BaseException:  # noqa: BLE001 - 自定义异常的格式化失败不能覆盖原错误
        inherit_gap()
