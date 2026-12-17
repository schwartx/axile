"""服务端执行子系统包."""

from contextvars import ContextVar
from typing import Any

# 仅在独立账户进程的业务调用栈绑定，普通 Server 继续使用默认后端。
local_account: ContextVar[Any | None] = ContextVar("local_account", default=None)
