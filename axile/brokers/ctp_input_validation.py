"""CTP 字段格式校验；只拒绝非法输入，不改写交易标识。"""

import re


class CTPInputValidationError(ValueError):
    """可展示的发送前校验错误。"""

    @property
    def execution_error(self) -> str:
        """返回不含凭据原值的拦截提示。"""
        return f"CTP 参数无效，已在发送前拦截：{self}"


def validate_credential(field: str, value: object) -> str:
    """按字段校验凭据；AppID 连字符沿用允许规则，待报告歧义确认。"""
    limits = {"broker_id": 10, "investor_id": 12, "app_id": 32, "auth_code": 16}
    pattern = r"[A-Za-z0-9_.-]+" if field == "app_id" else r"[A-Za-z0-9]+"
    if not isinstance(value, str) or len(value) > limits[field] or re.fullmatch(pattern, value) is None:
        raise CTPInputValidationError(f"{field}格式不正确或超过允许长度")
    return value
