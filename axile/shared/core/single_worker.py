"""主进程独占交易调度和账户管理，CLI 与程序化入口都拒绝多 worker。"""

import os

_MULTI_WORKER_HINT = (
    "axile 暂不支持多 worker 部署：账户执行互斥锁、定时调度器与实盘进度镜像均为进程内内存态，"
    "多进程下互斥失效，可能重复调度与重复下单，同一 cron 触发点也会被触发多次。"
    "请以单 worker 启动（省略 --workers，或显式 --workers 1）。"
)


class MultiWorkerNotSupportedError(RuntimeError):
    """检测到多 worker 部署时抛出的异常."""


def validate_workers_option(workers: int | None) -> None:
    """
    校验 CLI ``--workers`` 取值，拒绝多 worker.

    Parameters
    ----------
    workers : int | None
        CLI 传入的 worker 数；``None`` 表示未显式指定。

    Raises
    ------
    MultiWorkerNotSupportedError
        当 ``workers`` 大于 1 时抛出。

    Notes
    -----
    ``workers <= 0`` 视为非法输入，同样拒绝——静默当成 1 会让运维以为参数生效了。
    """
    if workers is None:
        return

    if workers < 1:
        raise MultiWorkerNotSupportedError(f"--workers 必须为正整数，收到 {workers}。")

    if workers > 1:
        raise MultiWorkerNotSupportedError(f"--workers={workers} 不被支持。{_MULTI_WORKER_HINT}")


def ensure_single_worker() -> None:
    """同时检查部署环境声明的 worker 数。"""
    raw = os.environ.get("WEB_CONCURRENCY")
    if raw and raw.strip().isdigit():
        validate_workers_option(int(raw))
