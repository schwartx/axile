"""GM 账户登录状态、授权事实和外部故障契约。"""

from axile.brokers.gm.common import AccConnectionState
from axile.brokers.python.connection_state import ConnectionMonitor
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)

# GM SDK 返回码，启动和运行中的鉴权故障共用同一判断。
AUTHENTICATION_FAILED = 1000
TOKEN_REFRESH_FAILED = 1026
AUTHENTICATION_ERRORS = frozenset((AUTHENTICATION_FAILED, TOKEN_REFRESH_FAILED))
INVALID_TOKEN = "GM token 无效或已失效"
REFRESH_FAILURE = "GM 令牌更新失败"


class GMAccountNotFoundError(RuntimeError):
    """已查到完整账户列表，配置的账户不在其中。"""

    execution_error = "账户不存在"

    def __init__(self, account_id: str) -> None:
        self.account_id = account_id
        super().__init__(self.execution_error)


class GMAccountStartupError(RuntimeError):
    """SDK 的交易账户状态不允许登录。"""

    def __init__(self, account_id: str, status: dict) -> None:
        self.account_id = account_id
        state = status.get("state")
        self.status = int(state) if isinstance(state, int) else None
        self.execution_error = "GM 交易账户登录未完成"
        super().__init__(self.execution_error)


def report_account_status(
    monitor: ConnectionMonitor, error: BaseException, account_id: str, status: dict, *, can_connect: bool = False
) -> None:
    """只有目标账户确实断开且接口允许时才开放主动登录。"""
    raw = status.get("state")
    state = raw if isinstance(raw, int) else None
    allowed = can_connect and state == AccConnectionState.DISCONNECTED
    # @trace $账户登录
    trace(account_id, state, allowed)
    monitor.failed(error, can_connect_account=allowed)


def report_runtime_failure(monitor: ConnectionMonitor, error: BaseException, *, authentication: bool = False) -> None:
    """保持 SDK 已确认的鉴权语义，更新失败不等于凭证无效。"""
    if isinstance(error, GMAccountNotFoundError):
        # @summary 账户列表中没有配置的 GM 账户，请核对账户编号
        trace(error.account_id)
    elif authentication or getattr(error, "status", None) == AUTHENTICATION_FAILED:
        error.execution_error = INVALID_TOKEN  # type: ignore[attr-defined]
        # @summary GM 鉴权失败，请检查登录凭证
        trace()
    elif getattr(error, "status", None) == TOKEN_REFRESH_FAILED:
        error.execution_error = REFRESH_FAILURE  # type: ignore[attr-defined]
        # @summary GM 令牌更新失败，请检查网络和连接设置
        trace()
    else:
        # @summary GM 运行线程异常，请检查交易服务
        trace()
    monitor.failed(error)
