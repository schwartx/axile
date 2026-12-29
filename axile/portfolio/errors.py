"""组合函数对外错误类别和编辑器提示。只翻译已知异常，保留未知类别为空。"""

from __future__ import annotations

# API 在禁用 Trace 时也要提供编辑器提示。禁止从异常内容或用户自定义类名拼接。
_MESSAGES: dict[type[BaseException], str] = {
    SyntaxError: "组合函数存在语法错误",
    IndentationError: "请检查组合函数的缩进",
    NameError: "组合函数引用了未定义的名称",
    KeyError: "组合函数读取的键不存在",
    LookupError: "组合函数未找到请求的数据",
    AttributeError: "组合函数读取的属性不存在",
    IndexError: "组合函数访问的索引超出范围",
    ZeroDivisionError: "组合函数的除数为零",
    OverflowError: "组合函数数值超出范围",
    TimeoutError: "组合函数执行超时",
    TypeError: "组合函数参数或返回类型不正确",
    ValueError: "组合函数使用了无效的值",
    ConnectionError: "账户连接不可用",
    ImportError: "组合函数依赖不可用",
    FileNotFoundError: "组合函数读取的文件不存在",
    ModuleNotFoundError: "组合函数依赖不可用",
    RuntimeError: "组合函数未完成",
}

_CATALOG_MESSAGES = {
    "CATALOG.NOT_FOUND": "合约资料不存在",
    "CATALOG.AMBIGUOUS": "合约代码存在交易所歧义",
    "CATALOG.TIMEOUT": "合约资料查询超时",
    "CATALOG.UNAVAILABLE": "合约资料不可用",
}


def editor_error(exc: BaseException) -> tuple[str | None, str]:
    """只接受 Python 内建类型本身，用户声明的同名类型也按未知处理。"""
    kind = type(exc)
    if type(kind) is type and kind in _MESSAGES:
        reason = getattr(exc, "reason_code", None)
        if type(reason) is str and reason in _CATALOG_MESSAGES:
            return kind.__name__, _CATALOG_MESSAGES[reason]
        return kind.__name__, _MESSAGES[kind]
    return None, "组合函数未完成"
