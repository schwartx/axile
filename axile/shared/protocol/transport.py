"""账户子进程握手消息。"""

import json


def encode(value) -> bytes:
    """保留现有公开 JSON 的整数、可选字段及原始时间精度。"""
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()
