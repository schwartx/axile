"""主进程只核对账户进程身份和存活性。"""


def public_session_views():
    """原生查询按配置身份过滤进程，交易就绪性由账户 Watch 报告。"""
    from axile.server.account_runtime.supervisor import get_supervisor

    return {
        str(key): {
            "config_key": process.binding.config_key,
            "connection": {"worker_alive": True, "status": "unknown"},
        }
        for key, process in get_supervisor().processes.items()
        if process.alive()
    }
