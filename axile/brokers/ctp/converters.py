"""OpenCTP 原生对象到统一模型的纯转换函数。"""

from __future__ import annotations

import math
from collections.abc import Mapping
from datetime import datetime
from typing import Any
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.algorithms.utils.clock import clock_now
from axile.brokers.broker_fields import field_float as _float
from axile.brokers.broker_fields import field_value as _value
from axile.brokers.ctp.order_identity import native_identity, stable_order_id
from axile.brokers.ctp.position_attributes import ctp_position_fields, ctp_position_totals
from axile.brokers.ctp.quote_time import normalize_quote_time
from axile.brokers.ctp.requests import OFFSETS
from axile.brokers.position_attributes import closeable_volume, native_number, native_position_attributes
from axile.shared._native._trading import AccountAssets, Order, Position, PositionFee, PriceData, Trade
from axile.shared.china_futures import contract_product, fill_offset
from axile.shared.constants.order_status import OrderStatus
from axile.shared.constants.trading import OrderDirection, OrderType, PositionDirection
from axile.shared.serialization import encode_fields


def price_field(row: object, name: str) -> float:
    """CTP 价格缺失使用 DBL_MAX；与数量等数值字段分开清洗。"""
    value = _float(row, name)
    return value if 0 < value < 1.7976931348623157e308 else 0.0


_SHANGHAI = ZoneInfo("Asia/Shanghai")


def _time(day: str, clock: str, millisec: int = 0) -> str:
    """解释 CTP 自然日期与本地时刻；未知时间返回空串，禁止回退当前时间。"""
    if len(day) != 8 or not day.isdigit() or len(clock) != 8 or not 0 <= millisec <= 999:
        return ""
    try:
        parsed = datetime.strptime(f"{day} {clock}", "%Y%m%d %H:%M:%S")
    except ValueError:
        return ""
    return parsed.replace(tzinfo=_SHANGHAI, microsecond=millisec * 1000).isoformat()


_ORDER_STATUS = {
    td.THOST_FTDC_OST_AllTraded: OrderStatus.FILLED,
    td.THOST_FTDC_OST_PartTradedQueueing: OrderStatus.PARTIALLY_FILLED,
    td.THOST_FTDC_OST_PartTradedNotQueueing: OrderStatus.CANCELED,
    td.THOST_FTDC_OST_NoTradeQueueing: OrderStatus.PENDING,
    td.THOST_FTDC_OST_NoTradeNotQueueing: OrderStatus.CANCELED,
    td.THOST_FTDC_OST_Canceled: OrderStatus.CANCELED,
    td.THOST_FTDC_OST_Unknown: OrderStatus.SUBMITTED,
    td.THOST_FTDC_OST_NotTouched: OrderStatus.SUBMITTED,
    td.THOST_FTDC_OST_Touched: OrderStatus.SUBMITTED,
}


def to_order(row: object, *, trading_day: str, front_id: int, session_id: int) -> Order:
    """转换原生报单回报或查询帧。"""
    # 显式的零值要保留，撤单时据此改用交易所委托键。
    front = _value(row, "FrontID", None)
    session = _value(row, "SessionID", None)
    row_front = int(front_id if front in (None, "") else front)
    row_session = int(session_id if session in (None, "") else session)
    order_ref = str(_value(row, "OrderRef", "") or "")
    day = str(_value(row, "TradingDay", trading_day) or trading_day)
    volume = _float(row, "VolumeTotalOriginal")
    traded = _float(row, "VolumeTraded")
    direction = OrderDirection.BUY if _value(row, "Direction") == td.THOST_FTDC_D_Buy else OrderDirection.SELL
    price_type = OrderType.LIMIT if _value(row, "OrderPriceType") == td.THOST_FTDC_OPT_LimitPrice else OrderType.MARKET
    insert_time = str(_value(row, "InsertTime", "") or "")
    insert_day = str(_value(row, "InsertDate", "") or "")
    create_time = _time(insert_day, insert_time)
    flag = str(_value(row, "CombOffsetFlag", "") or "")[:1]
    exchange_order_id = str(_value(row, "OrderSysID", "") or "").strip()
    return Order(
        exchange_order_id=exchange_order_id,
        native_identity=native_identity(row_front, row_session, order_ref, exchange_order_id),
        offset=OFFSETS.get(flag, ""),
        order_id=stable_order_id(day, row_front, row_session, order_ref),
        symbol=str(_value(row, "InstrumentID", "") or ""),
        direction=direction.value,
        order_type=price_type.value,
        volume=volume,
        price=price_field(row, "LimitPrice"),
        status=_ORDER_STATUS.get(_value(row, "OrderStatus"), OrderStatus.UNKNOWN),
        filled_volume=traded,
        avg_price=0.0,
        create_time=create_time,
        update_time=clock_now().astimezone(_SHANGHAI).isoformat(),
        raw=encode_fields(
            {
                key: _value(row, native, None)
                for key, native in {
                    "hedge_flag": "CombHedgeFlag",
                    "native_order_type": "OrderPriceType",
                    "time_condition": "TimeCondition",
                    "gtd_date": "GTDDate",
                    "volume_condition": "VolumeCondition",
                    "min_volume": "MinVolume",
                    "contingent_condition": "ContingentCondition",
                    "stop_price": "StopPrice",
                    "submit_status": "OrderSubmitStatus",
                    "active_time": "ActiveTime",
                    "suspend_time": "SuspendTime",
                    "native_update_time": "UpdateTime",
                    "cancel_time": "CancelTime",
                    "order_local_id": "OrderLocalID",
                    "force_close_reason": "ForceCloseReason",
                    "status_msg": "StatusMsg",
                }.items()
            }
        ),
        trading_day=day,
        exchange_id=str(_value(row, "ExchangeID", "") or ""),
    )


def to_rejected_order(row: object, *, key, trading_day: str, previous, identity, error, source: str) -> Order:
    """拒单帧缺少普通回报的状态与系统号，优先沿用已登记的委托键。"""
    symbol, order_id = key
    fields = previous.native_identity if previous else None
    exchange = previous.exchange_id if fields else str(_value(row, "ExchangeID", "") or "")
    flag = _value(row, "CombOffsetFlag", None)
    offset = previous.offset if flag is None and fields else OFFSETS.get(str(flag or ""), "")
    direction = OrderDirection.SELL if _value(row, "Direction") == td.THOST_FTDC_D_Sell else OrderDirection.BUY
    price_type = OrderType.LIMIT if _value(row, "OrderPriceType") == td.THOST_FTDC_OPT_LimitPrice else OrderType.MARKET
    error_id, error_msg = error
    return Order(
        order_id=order_id,
        symbol=symbol,
        direction=direction.value,
        order_type=price_type.value,
        volume=_float(row, "VolumeTotalOriginal"),
        price=price_field(row, "LimitPrice"),
        status=OrderStatus.REJECTED,
        trading_day=trading_day,
        offset=offset,
        exchange_id=exchange,
        native_identity=fields or native_identity(*identity),
        raw=encode_fields({"error_id": error_id, "error_msg": error_msg, "reject_source": source}),
    )


def to_trade(row: object, *, trading_day: str) -> Trade:
    """保留柜台成交标识，不推断本地委托编号。"""
    day = str(_value(row, "TradingDay", trading_day) or trading_day)
    order_ref = str(_value(row, "OrderRef", "") or "")
    price = price_field(row, "Price")
    volume = _float(row, "Volume")
    trade_day = str(_value(row, "TradeDate", "") or "")
    trade_clock = str(_value(row, "TradeTime", "") or "")
    trade_time = _time(trade_day, trade_clock)
    flag = str(_value(row, "OffsetFlag", "") or "")
    exchange_order_id = str(_value(row, "OrderSysID", "") or "").strip()
    exchange = str(_value(row, "ExchangeID", "") or "")
    return Trade(
        trade_id=str(_value(row, "TradeID", "") or ""),
        symbol=str(_value(row, "InstrumentID", "") or ""),
        trade_time=trade_time,
        trading_day=day,
        raw=encode_fields({"order_ref": order_ref, "event_date": trade_day, "event_clock": trade_clock}),
        trade_volume=volume,
        trade_price=price,
        exchange_id=exchange,
        order_sys_id=exchange_order_id,
        exchange_order_id=exchange_order_id,
        direction={"0": "BUY", "1": "SELL"}.get(str(_value(row, "Direction", "")), ""),
        offset=fill_offset(exchange, OFFSETS.get(flag, "")),
        offset_flag=flag,
        hedge_flag=str(_value(row, "HedgeFlag", "") or ""),
    )


def quote_symbol(row: object) -> str:
    return str(_value(row, "InstrumentID", "") or "")


def to_price_data(row: object, symbol: str, received_at: float, instrument=None, *, valuation_source=None) -> PriceData:
    """转换原生深度行情帧。"""
    day = str(_value(row, "ActionDay", "") or "")
    clock = str(_value(row, "UpdateTime", "") or "")
    try:
        millisec = int(_value(row, "UpdateMillisec", 0) or 0)
    except (TypeError, ValueError, OverflowError):
        millisec = -1
    update_time = _time(day, clock, millisec)
    exchange = str(_value(row, "ExchangeID", "") or "")
    native = str(_value(row, "TradingDay", "") or "")
    if instrument is None:
        product = contract_product(symbol, exchange)
        if product:
            exchange = product[0]
    else:
        product = (instrument.exchange, instrument.product) if instrument.product else None
        exchange = exchange or instrument.exchange
    timing = normalize_quote_time(update_time, native, product)
    volume = native_number(_value(row, "Volume", None))
    return PriceData(
        symbol=symbol,
        last_price=price_field(row, "LastPrice"),
        bids=[
            (price, _float(row, f"BidVolume{level}"))
            for level in range(1, 6)
            if (price := price_field(row, f"BidPrice{level}")) > 0
        ],
        asks=[
            (price, _float(row, f"AskVolume{level}"))
            for level in range(1, 6)
            if (price := price_field(row, f"AskPrice{level}")) > 0
        ],
        volume=volume if volume is not None else 0.0,
        turnover=_float(row, "Turnover"),
        **timing,
        received_at=received_at,
        price_tick=instrument.tick if instrument is not None else None,
        volume_multiple=instrument.multiplier if instrument is not None else None,
        source="ctp.market_data" if instrument is None else "",
        pre_settlement_price=(price_field(row, "PreSettlementPrice") or None) if instrument is None else None,
        valuation_source=valuation_source,
        volume_is_cumulative=True,
        volume_known=volume is not None,
        lower_limit_price=price_field(row, "LowerLimitPrice"),
        upper_limit_price=price_field(row, "UpperLimitPrice"),
        exchange_id=exchange,
        raw_trading_day=native if instrument is None or native != timing["trading_day"] else "",
        event_millisec=millisec,
        event_date=day,
        event_clock=clock,
        event_time_source="ActionDay",
    )


def _fee_row(symbol: str, direction: PositionDirection, unit: float | None, fields: dict) -> PositionFee:
    return PositionFee(
        symbol=symbol,
        direction=direction.value,
        volume_multiple=unit,
        trading_day=fields.get("trading_day"),
        exchange_id=fields.get("exchange_id"),
        hedge_flag=fields.get("hedge_flag"),
        volume=fields.get("volume"),
        position_cost=fields.get("position_cost"),
        position_profit=fields.get("position_profit"),
        commission=fields.get("commission"),
        open_volume=fields.get("open_volume"),
        open_amount=fields.get("open_amount"),
        close_volume=fields.get("close_volume"),
        close_amount=fields.get("close_amount"),
    )


def to_account_assets(
    account: object,
    position_rows: list[object],
    instruments: Mapping[str, object],
    *,
    quotes: Mapping[str, PriceData] | None = None,
    quote_errors: Mapping[str, str] | None = None,
) -> AccountAssets:
    """聚合资金与原生持仓帧为统一账户快照。"""
    groups: dict[tuple[str, PositionDirection], dict[str, Any]] = {}
    closed_fees = []
    for row in position_rows:
        symbol = str(_value(row, "InstrumentID", "") or "")
        native_direction = str(_value(row, "PosiDirection", "") or "")
        direction = PositionDirection.LONG if native_direction == td.THOST_FTDC_PD_Long else PositionDirection.SHORT
        key = (symbol, direction)
        volume = _position_quantity(row, "Position")
        if volume == 0:
            # 清仓分项仍可能带有当日累计手续费，不加入可交易持仓。
            if (
                native_number(_value(row, "Commission")) is not None
                or _value(row, "OpenVolume")
                or _value(row, "CloseVolume")
            ):
                fields = ctp_position_fields(row)
                closed_fees.append(
                    _fee_row(symbol, direction, _float(instruments.get(symbol), "multiplier") or None, fields)
                )
            continue
        group = groups.setdefault(
            key,
            {"volume": 0.0, "today": 0.0, "frozen": 0.0, "native": []},
        )
        group["native"].append(ctp_position_fields(row))
        today = _position_quantity(row, "TodayPosition")
        if today > volume:
            raise ValueError(f"{symbol}: 今仓与总持仓不一致")
        # YdPosition 是昨结持仓，平昨后不会代表当前剩余昨仓。
        group["today"] += today
        group["volume"] += volume
        # CTP 的冻结字段按平仓报单方向命名：卖出平多，买入平空。
        frozen_field = "ShortFrozen" if direction is PositionDirection.LONG else "LongFrozen"
        group["frozen"] += _float(row, frozen_field)
    positions: list[Position] = []
    for (symbol, direction), group in groups.items():
        volume = group["volume"]
        attrs = ctp_position_totals(group["native"])
        unit = _float(instruments.get(symbol), "multiplier") or None
        fees = [_fee_row(symbol, direction, unit, row) for row in group["native"]]
        positions.append(
            Position(
                symbol=symbol,
                volume=volume,
                available_volume=closeable_volume(volume, group["frozen"]),
                market_value=None,
                direction=direction,
                today_volume=group["today"],
                frozen=group["frozen"],
                position_cost=native_number(attrs.get("position_cost")),
                previous_settlement_price=native_number(attrs.get("previous_settlement_price")),
                position_profit=native_number(attrs.get("position_profit")),
                trading_day=str(attrs.get("trading_day") or ""),
                exchange_id=str(attrs.get("exchange_id") or ""),
                volume_multiple=unit,
                fee_rows=fees,
                raw=encode_fields({"position_attributes": attrs, "native_positions": group["native"]}),
            )
        )
    assets = AccountAssets(
        available_cash=_float(account, "Available"),
        total_asset=_float(account, "Balance"),
        market_value=None,
        positions=positions,
        broker_type="ctp",
        closed_position_fees=closed_fees,
        **account_fields(account),
    )
    return value_positions(assets, quotes, quote_errors)


def account_fields(account: object) -> dict[str, Any]:
    """提取本次资金查询的柜台字段。"""
    return {
        "trading_day": str(_value(account, "TradingDay", "") or ""),
        **native_position_attributes(account, {"commission": "Commission"}, {"commission_currency": "CurrencyID"}),
    }


def value_positions(
    assets: AccountAssets,
    quotes: Mapping[str, PriceData] | None,
    quote_errors: Mapping[str, str] | None,
    *,
    local: tuple[str, str | None] | None = None,
) -> AccountAssets:
    """同一合约共用行情观测，Rust 在新快照中核算持仓市值和均价。"""
    observations = {}
    for position in assets.positions:
        symbol = position.symbol
        multiplier = position.volume_multiple or 0
        quote = quotes.get(symbol) if quotes else None
        reason = (quote_errors or {}).get(symbol)
        if multiplier <= 0:
            reason = "missing_multiplier"
        elif quote is None and reason is None:
            reason = "missing_quote"
        elif quote is not None and price_field(quote, "last_price") <= 0:
            reason = "invalid_last_price"
        observations[symbol] = (
            multiplier,
            quote.last_price if quote and not reason else None,
            reason,
            (quote.valuation_source or "ctp_last_price") if quote and not reason else None,
            bool(quote and quote.valuation_reference),
            (quote.trading_day or (quote.update_time or "")[:10].replace("-", "")) if quote else None,
            quote.timestamp if quote else None,
            quote.update_time if quote else None,
        )
    return assets.valued_futures(observations, ("ctp_local_positions", *local) if local else None)


def _position_quantity(row: object, name: str) -> float:
    """拒绝损坏的持仓数量，避免通用数值转换把异常静默变成零仓。"""
    raw = _value(row, name, 0)
    if isinstance(raw, bool) or not isinstance(raw, (int, float)):
        raise ValueError(f"{name}: 持仓数量必须是非负整数")
    value = float(raw)
    if not math.isfinite(value) or value < 0 or not value.is_integer():
        raise ValueError(f"{name}: 持仓数量必须是非负整数")
    return value


__all__ = ["to_account_assets", "to_order", "to_price_data", "stable_order_id", "to_trade"]
