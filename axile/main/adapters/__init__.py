"""原生主服务按需调用的 Python 插件和脚本适配入口。"""

import asyncio
import inspect
import json
import re
from importlib import import_module
from typing import Any

from axile.shared.db.models.account import AccountControlConfigError
from axile.shared.error_details import json_error_value
from axile.shared.serialization import parse_input, to_payload


class AdapterError(Exception):
    """把插件输入错误保留为前端使用的结构化 detail。"""

    def __init__(self, status_code: int, detail: Any) -> None:
        super().__init__(detail)
        self.status_code = status_code
        self.detail = detail
        self.detail_json = json.dumps(json_error_value(detail), ensure_ascii=False).encode()


def parse_body(cls: type, value: Any):
    """校验需要 Python 模型的请求体。"""
    try:
        return parse_input(cls, value, strict=True)
    except (ValueError, TypeError) as error:
        match = re.search(r"at `\$\.([^`]+)`", str(error))
        missing = re.search(r"missing required field `([^`]+)`", str(error))
        path = match.group(1) if match else missing.group(1) if missing else ""
        location = ("body", *(int(part) if part.isdecimal() else part for part in re.findall(r"[^.\[\]]+", path)))
        error_type = (
            "missing" if missing else "extra_forbidden" if str(error).startswith("extra_forbidden:") else "value_error"
        )
        raise AdapterError(422, [{"type": error_type, "loc": location, "msg": str(error), "input": None}]) from error


async def invoke(action: str, data: bytes) -> bytes:
    """调用由 Rust 路由固定指定的函数，客户端不能传入函数名。"""
    module, name = action.rsplit(".", 1)
    function = getattr(import_module(f"axile.main.adapters.{module}"), name)
    args = json.loads(data)
    if module == "algorithms":
        from axile.main.adapters.algorithms import ensure_algorithms

        await ensure_algorithms()
    try:
        if inspect.iscoroutinefunction(function):
            result = await function(**args)
        else:
            result = await asyncio.to_thread(function, **args)
    except AccountControlConfigError as exc:
        raise AdapterError(500, exc.details) from exc
    if isinstance(result, bytes):
        return result
    return json.dumps(to_payload(result, mode="json"), ensure_ascii=False, allow_nan=False).encode()
