"""算法模块共享的异常处理辅助工具."""


def execution_error_message(exc: BaseException, operation: str = "执行") -> str:
    """只回放交易接口在错误发生处给出的说明，未知异常使用操作级中文。"""
    message = getattr(exc, "execution_error", None)
    if isinstance(message, str) and message:
        return message
    if isinstance(exc, TimeoutError):
        return "报单请求超时，是否受理尚未确认" if operation == "报单" else f"{operation}超时，结果尚未确认"
    return f"{operation}失败，具体原因未确认"


class AlgorithmParamsError(Exception):
    """算法配置错误在规划前拦截，底层解析细节留在异常链。"""

    def __init__(self, message: str):
        super().__init__(message)
        self.execution_error = message


class OrderInputValidationError(ValueError):
    """报单意图无效，尚未进入交易接口发送。"""

    @property
    def execution_error(self) -> str:
        """提供可用于执行记录及操作失败记录的明确拦截说明。"""
        return f"报单参数无效，已在发送前拦截：{self}"
