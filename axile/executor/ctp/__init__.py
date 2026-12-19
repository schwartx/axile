"""CTP 执行器公开接口。"""

from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from axile.executor.ctp.ctp_execute import CTPExecutor

from axile.executor.ctp.options import OptionActionRecord, OptionActionStatus, OptionActionType

__all__ = ["CTPExecutor", "OptionActionRecord", "OptionActionStatus", "OptionActionType"]


def __getattr__(name: str):
    if name == "CTPExecutor":
        from axile.executor.ctp.ctp_execute import CTPExecutor

        return CTPExecutor
    raise AttributeError(name)
