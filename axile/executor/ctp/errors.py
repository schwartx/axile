"""柜台请求与连接恢复错误。"""


class CtpRequestError(RuntimeError):
    """CTP 原生请求失败。"""

    def __init__(
        self,
        message: str,
        *,
        return_code: int | None = None,
        execution_error: str | None = None,
        error_id: int | None = None,
        broker_message: str | None = None,
        reason_code: str | None = None,
    ) -> None:
        super().__init__(message)
        self.return_code = return_code
        self.execution_error = execution_error
        self.error_id = error_id
        self.broker_message = broker_message
        self.reason_code = reason_code


class _TradeAssociationPending(CtpRequestError):
    """同交易日成交暂缺订单映射，可由后到订单补关联。"""


class CtpSessionRecoveryRequired(CtpRequestError):
    """当前 CTP 会话失效，必须由宿主重建并重新核对。"""

    requires_session_recovery = True


class CtpTraderFrontDisconnected(CtpSessionRecoveryRequired):
    """交易前置报告链路断开，保留 SDK 原因码。"""
