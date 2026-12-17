"""CTP 渠道使用的公共账户控制操作声明。"""

from axile.executor.account_control.registry import get_default_account_control_registry

CTP_TRADER_API_THROTTLE_GROUP = "ctp_td_global"
CTP_TRADER_API_OPERATIONS = frozenset(
    {
        "authenticate",
        "trader_login",
        "query_settlement_status",
        "confirm_settlement",
        "cancel_order_ctp",
        "query_instruments",
        "query_commission_rates",
        "query_margin_rates",
        "query_account",
        "query_positions",
        "query_depth_market_data",
        "query_orders",
        "ctp_query_trades",
        "query_settlement_info",
        "option_exercise",
        "option_abandon",
        "option_self_close",
        "cancel_option_exercise",
        "cancel_option_abandon",
        "cancel_option_self_close",
    }
)


def register_ctp_account_control_operations() -> None:
    """登记 CTP 操作与共享柜台节流组。"""
    registry = get_default_account_control_registry()
    if not registry.is_frozen:
        registry.register_group(CTP_TRADER_API_THROTTLE_GROUP)
    for key in CTP_TRADER_API_OPERATIONS:
        registry.declare_operation(key)


register_ctp_account_control_operations()
