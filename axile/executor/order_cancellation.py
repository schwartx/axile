"""撤单操作结果与订单终态分别记录；规则限制不属于通道故障。"""

CANCEL_FAILED = ("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认")


class CancelNotAllowedError(RuntimeError):
    """当前禁止撤单且请求未发送；原委托仍须跟踪到真实终态。"""

    def __init__(self, message: str) -> None:
        super().__init__(message)
        self.execution_error = message
