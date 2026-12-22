"""传递账户终止原因和已确认的撤单回执。"""

from __future__ import annotations

TERMINATION_TRIGGER_OPERATOR = "operator"
TERMINATION_TRIGGER_DISCONNECT = "disconnect"
TERMINATION_TRIGGER_EXTERNAL_ORDER = "external_order"
TERMINATION_TRIGGER_TIMEOUT = "timeout"


class ExecutionTerminated(RuntimeError):
    """
    执行线程在检查点响应 terminate 请求或总超时时抛出的异常.

    Attributes
    ----------
    reason : str | None
        终止原因描述。
    mode : str | None
        终止模式；``cancel_pending`` 表示需要先撤挂单再退出。
    cancel_failed_order_ids : list[str]
        上游明确返回撤单失败的订单号列表，与订单终态分别记录。
    cancel_details : dict[str, str]
        以品种和订单号为键，保留不可撤单或终态未确认的原因。
    cancel_outcomes : dict[str, dict[str, object]]
        逐单记录撤单操作分类、终态是否确认及查询异常。
    raw_result : dict[str, object] | None
        终止前已取得的执行结果证据，供终止记录保存。
    acked_at : str | None
        执行线程首次确认终止的时间。
    trigger : str
        终止来源包括人工、总超时、交易断线和外部委托。

    Notes
    -----
    ``trigger`` 记录终止来源，``mode`` 决定是否请求撤单。人工终止时由调用方指定模式。
    断线、外部委托和总超时使用 ``graceful``，本轮停止发新单，未决委托仍由账本跟踪。
    """

    def __init__(
        self,
        *,
        reason: str | None,
        mode: str | None,
        cancel_failed_order_ids: list[str] | None = None,
        acked_at: str | None = None,
        trigger: str = TERMINATION_TRIGGER_OPERATOR,
        forced: bool = False,
        cancel_attempted: bool = False,
        cancel_unconfirmed: bool = False,
        cancel_details: dict[str, str] | None = None,
        cancel_outcomes: dict[str, dict[str, object]] | None = None,
        raw_result: dict[str, object] | None = None,
    ) -> None:
        self.reason = reason
        self.mode = mode
        self.cancel_failed_order_ids = list(cancel_failed_order_ids or [])
        self.acked_at = acked_at
        self.trigger = trigger
        self.forced = forced
        self.cancel_attempted = cancel_attempted
        self.cancel_unconfirmed = cancel_unconfirmed
        self.cancel_details = dict(cancel_details or {})
        self.cancel_outcomes = dict(cancel_outcomes or {})
        self.raw_result: dict[str, object] | None = raw_result
        message_parts = ["execution terminated"]
        if trigger and trigger != TERMINATION_TRIGGER_OPERATOR:
            message_parts.append(f"trigger={trigger}")
        if mode:
            message_parts.append(f"mode={mode}")
        if reason:
            message_parts.append(f"reason={reason}")
        super().__init__(", ".join(message_parts))
