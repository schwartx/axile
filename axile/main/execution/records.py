"""为账户飞书通知组装执行输入。"""

from axile.shared.request import execution_timeout
from axile.shared.serialization import to_payload


def input_facts(account, evidence, target, previous, *, clear=False):
    """仅在审计与通知边界展开交易事实，绝不读取交易接口凭据。"""
    from axile.main.execution.inputs import public_account

    facts = {
        "broker_type": str(account.broker_type),
        "trade_rules": account.trade_rules or {},
        "futures_close_policy": to_payload(account.futures_close_policy, mode="json"),
        "execution_timeout": execution_timeout(account, clear),
        "product_algorithms": {},
        **evidence,
    }
    if clear:
        facts["close_all_positions"] = True
    if target is None:
        return facts
    facts.update(
        forbidden_symbols=[] if clear else account.forbidden_symbols or [],
        risk_symbols=[] if clear else account.risk_symbols or [],
        curr_target=target.targets,
        target_mode=target.mode,
        last_target=evidence.get("last_target", previous),
        feishu_account=public_account(account),
    )
    if target.closed_symbols:
        facts["portfolio_closed_symbols"] = target.closed_symbols
    return facts
