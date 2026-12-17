"""算法模块共享的异常处理辅助工具."""


class SubMinQuantityError(ValueError):
    """下单数量按交易所步长取整后 ``<= 0``（或不足最小下单量）时抛出.

    渠道在提交前用此异常拦截不足最小下单量的碎量单。
    """


def execution_error_message(exc: BaseException, operation: str = "执行") -> str:
    """只回放渠道在错误发生处给出的说明，未知异常使用操作级中文。"""
    message = getattr(exc, "execution_error", None)
    if isinstance(message, str) and message:
        return message
    if isinstance(exc, TimeoutError):
        return "报单请求超时，是否受理尚未确认" if operation == "报单" else f"{operation}超时，结果尚未确认"
    return f"{operation}失败，具体原因未确认"
