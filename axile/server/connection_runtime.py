"""主进程只核对账户进程身份和存活性。"""


def matches_session(binding) -> bool:
    """拒绝已退出或已被替换的实例。"""
    from axile.server.account_runtime.supervisor import get_supervisor

    process = get_supervisor().processes.get(binding.account_id)
    return bool(process and process.binding == binding and process.alive())


def public_session_views():
    """原生查询按配置身份过滤进程，交易就绪性由账户 Watch 报告。"""
    from axile.server.account_runtime.supervisor import get_supervisor

    return {
        str(key): {
            "config_key": process.binding.config_key,
            "instance": process.instance_id,
            "connection": {"worker_alive": True, "status": "unknown"},
        }
        for key, process in get_supervisor().processes.items()
        if process.alive()
    }
