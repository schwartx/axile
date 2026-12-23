"""为内置 PyO3 适配器提供请求的单个 Python 插件描述。"""


def manifest(broker_type: str) -> dict | None:
    """只在 Rust 解析到 Python 交易接口时加载其元数据。"""
    from axile.brokers import market_schedules
    from axile.brokers.local.signal import SIGNAL_BROKER
    from axile.brokers.python.registry import find_broker_plugin
    from axile.shared.serialization import to_payload

    plugin = find_broker_plugin(broker_type)
    if plugin is None or plugin.create_broker is None:
        return None
    return {
        "descriptor": to_payload(plugin.descriptor, mode="json"),
        "select_equity": plugin.descriptor.valuation == "stock",
        "instrument_kind": plugin.instrument_kind,
        "signal": broker_type == SIGNAL_BROKER,
        "markets": market_schedules() if broker_type == SIGNAL_BROKER else {},
        "trading_day_source": plugin.trading_day_source,
        "settlement_queries": plugin.settlement_queries,
        "check_orders": plugin.check_orders,
        "max_parallel_symbols": plugin.max_parallel_symbols,
        "manual_quantities": plugin.manual_quantities,
        "history_trades": plugin.history_trades,
        "market_fields": plugin.market_fields,
    }
