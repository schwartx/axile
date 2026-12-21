"""临时验证和常驻会话共用的账本同步。"""

from functools import partial


def sync_orders(ledger, send, read, *, drop_missing=False, force=False, symbol=None):
    """首次校准补齐委托，显式查询始终刷新。在取得许可后记录版本。"""
    if not force and ledger.complete:
        return

    def refresh():
        watermark = ledger.order_version
        ledger.accept_orders(read(), watermark, drop_missing=drop_missing, symbol=symbol)

    send("query_order", refresh, symbol=symbol, metadata={"query_scope": "snapshot" if symbol is None else "symbol"})


def repair_missing_trades(broker, ledger, send):
    """只有按单补查的交易接口需要逐笔取回账本缺少的成交。"""
    for symbol, order_id in ledger.missing_orders():
        rows = send(
            "query_trades",
            partial(broker.query_trades, symbol, order_id),
            symbol=symbol,
            metadata={"order_id": str(order_id)},
        )
        deliver_trades(broker, rows, symbol, order_id)


def deliver_trades(broker, rows, symbol, order_id):
    """按原委托身份校验补查结果并走实时回报入口。"""
    for trade in rows:
        if (trade.symbol, trade.order_id) != (symbol, order_id):
            raise ValueError("补查成交与查询委托身份不一致")
        broker.on_trade(trade)
