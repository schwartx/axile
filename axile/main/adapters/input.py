"""主服务与账户插件共用的输入错误格式。"""

import json
import re
from typing import Any

from axile.shared.error_details import json_error_value
from axile.shared.serialization import parse_input


class AccountControlConfigError(Exception):
    """保留原生校验返回的错误码、字段路径与消息。"""

    def __init__(self, code: str, path: list[str], message: str) -> None:
        super().__init__(message)
        self.code = code
        self.path = path
        self.message = message

    @property
    def details(self) -> dict[str, object]:
        """返回 HTTP 配置错误载荷。"""
        return {"code": self.code, "path": self.path, "message": self.message}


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
