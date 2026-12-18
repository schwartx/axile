"""中国期货品种的静态交易时段表与本地判定。

数据基线：OpenCTP ``http://dict.openctp.cn/times?types=futures``，抓取于 2026-08-25。
仅覆盖 ``ProductClass=1`` 期货；期权与未知品种查表失败即拒绝。交易所调整时段或新品种
上市时，必须更新本文件、测试并随版本发布；执行路径不进行运行时刷新或外部联网。
"""

from __future__ import annotations

from collections.abc import Callable, Sequence
from dataclasses import dataclass
from datetime import date, datetime, time, timedelta
from enum import StrEnum

from axile.channels.schedule_clock import CN_FUTURES_WINDOWS, is_within_schedule_windows


@dataclass(frozen=True)
class ProductSession:
    """一条已校验的期货品种时段记录。"""

    exchange_id: str
    product_id: str
    segment_no: int
    time_begin: time
    time_end: time


class SessionStatus(StrEnum):
    """期货品种的时段状态，不含渠道错误码。"""

    OPEN = "OPEN"
    CLOSED = "CLOSED"
    NO_SESSION_TABLE = "NO_SESSION_TABLE"
    CALENDAR_UNAVAILABLE = "CALENDAR_UNAVAILABLE"


def _sessions(
    exchange_id: str,
    product_id: str,
    *windows: tuple[str, str],
) -> tuple[ProductSession, ...]:
    return tuple(
        ProductSession(
            exchange_id=exchange_id,
            product_id=product_id,
            segment_no=index,
            time_begin=time.fromisoformat(time_begin),
            time_end=time.fromisoformat(time_end),
        )
        for index, (time_begin, time_end) in enumerate(windows, start=1)
    )


_DAY = (("09:00", "10:15"), ("10:30", "11:30"), ("13:30", "15:00"))
_INDEX_DAY = (("09:30", "11:30"), ("13:00", "15:00"))
_BOND_DAY = (("09:30", "11:30"), ("13:00", "15:15"))
_NIGHT_23 = (("21:00", "23:00"), *_DAY)
_NIGHT_01 = (("21:00", "01:00"), *_DAY)
_NIGHT_0230 = (("21:00", "02:30"), *_DAY)

# 静态快照，最后核对：2026-08-25。
# 官方交易时间来源：
# - SHFE: https://www.shfe.com.cn/services/standard/
# - INE: https://www.ine.cn/rule/
# - DCE: https://www.dce.com.cn/dalianshangpin/ywfw/jygl/jysj/index.html
# - CZCE: https://www.czce.com.cn/cn/jysj/
# - GFEX: https://www.gfex.com.cn/gfex/jysj/index.html
# - CFFEX: https://www.cffex.com.cn/jygl/
_GROUPS = (
    ("CFFEX", _INDEX_DAY, "IC IF IH IM"),
    ("CFFEX", _BOND_DAY, "T TF TL TS"),
    ("CZCE", _DAY, "AP CJ JR LR PK PM RI RS SF SM UR WH"),
    ("CZCE", _NIGHT_23, "CF CY FG MA OI PF PL PR PX RM SA SH SR TA ZC"),
    ("DCE", _NIGHT_23, "a b bz c cs eb eg i j jm l l_f m p pg pp pp_f rr v y"),
    ("DCE", _DAY, "bb fb jd lg lh v_f"),
    ("GFEX", _DAY, "lc pd ps pt si"),
    ("INE", _NIGHT_01, "bc"),
    ("INE", _DAY, "ec"),
    ("INE", _NIGHT_23, "lu nr"),
    ("INE", _NIGHT_0230, "sc"),
    ("SHFE", _NIGHT_01, "ad al ao cu ni pb sn ss zn"),
    ("SHFE", _NIGHT_0230, "ag au"),
    ("SHFE", _NIGHT_23, "br bu fu hc op rb ru sp"),
    ("SHFE", _DAY, "wr"),
)
PRODUCT_SESSIONS = {
    (exchange, product): _sessions(exchange, product, *windows)
    for exchange, windows, products in _GROUPS
    for product in products.split()
}

FUTURES_PRODUCTS = tuple(PRODUCT_SESSIONS)

# 未限定交易所的同名品种不能按插入顺序任选一个。
_PRODUCT_KEYS: dict[tuple[str, str], tuple[str, str] | None] = {}
for _venue, _code in FUTURES_PRODUCTS:
    _name = _code.upper()
    _PRODUCT_KEYS[_venue, _name] = (_venue, _code)
    _PRODUCT_KEYS["", _name] = None if ("", _name) in _PRODUCT_KEYS else (_venue, _code)


def contract_product(symbol: str, exchange: str = "") -> tuple[str, str] | None:
    """从本地月份合约取唯一品种；不将期权、组合或未知代码猜成期货。"""
    from axile.server._native import _trading

    if "." in symbol:
        return None
    code = _trading.contract_prefix(symbol)
    return _PRODUCT_KEYS.get((exchange, code.upper())) if code else None


def native_contract(symbol: str, exchange: str = "") -> str:
    """CTP 行情与费率查询共用交易所原生品种大小写。"""
    key = _PRODUCT_KEYS.get((exchange, symbol.upper())) or contract_product(symbol, exchange)
    if key is None:
        return symbol
    return key[1] + symbol[len(key[1]) :]


def get_product_sessions(
    exchange_id: str,
    product_id: str,
) -> tuple[ProductSession, ...]:
    """返回静态表中给定期货品种的交易时段。"""
    return PRODUCT_SESSIONS.get((exchange_id, product_id), ())


def decide_product_session(
    sessions: Sequence[ProductSession],
    *,
    now: datetime,
    calendar_is_open: Callable[[date], bool | None],
) -> SessionStatus:
    """按品种静态时段和交易日历判断当前时刻是否允许报单。"""
    if not sessions:
        return SessionStatus.NO_SESSION_TABLE

    current_time = now.timetz().replace(tzinfo=None)
    session = next((item for item in sessions if _contains(item, current_time)), None)
    if session is None:
        return SessionStatus.CLOSED
    try:
        if _is_night_session(session):
            return _decide_night_session(now, calendar_is_open)
        return _decision_from_calendar(calendar_is_open(now.date()))
    except Exception:  # noqa: BLE001 - 期货报单层对日历故障必须 fail-closed
        return SessionStatus.CALENDAR_UNAVAILABLE


def _contains(session: ProductSession, current_time: time) -> bool:
    if session.time_end > session.time_begin:
        return session.time_begin <= current_time < session.time_end
    return current_time >= session.time_begin or current_time < session.time_end


def _is_night_session(session: ProductSession) -> bool:
    return session.time_begin >= time(17) or session.time_end < session.time_begin


def _decide_night_session(
    now: datetime,
    calendar_is_open: Callable[[date], bool | None],
) -> SessionStatus:
    session_start_day = night_start(now)
    if session_start_day is None:
        return SessionStatus.CLOSED
    start = _decision_from_calendar(calendar_is_open(session_start_day))
    if start is not SessionStatus.OPEN:
        return start
    trading_day = next_trading_day(session_start_day, calendar_is_open)
    if trading_day is None:
        return SessionStatus.CALENDAR_UNAVAILABLE
    if not is_regular_night_session_transition(session_start_day, trading_day):
        return SessionStatus.CLOSED
    return SessionStatus.OPEN


def next_trading_day(session_start_day: date, calendar_is_open: Callable[[date], bool | None]) -> date | None:
    """向后查找两周，缺失日期不可跳过。"""
    for offset in range(1, 15):
        candidate = session_start_day + timedelta(days=offset)
        state = calendar_is_open(candidate)
        if state is None:
            return None
        if state:
            return candidate
    return None


def valuation_session(
    sessions: Sequence[ProductSession],
    now: datetime,
    trading_day: date,
    calendar_is_open: Callable[[date], bool | None],
) -> str:
    """只供展示。夜盘开始即切换交易日，周末和长假不按自然日清零。"""
    decision = decide_product_session(sessions, now=now, calendar_is_open=calendar_is_open)
    if now.date() >= trading_day:
        night = next((item for item in sessions if _is_night_session(item)), None)
        if now.date() > trading_day or (night and now.time() >= night.time_begin):
            following = next_trading_day(trading_day, calendar_is_open)
            if following is None:
                return "unknown"
            if now.date() >= following or (night and is_regular_night_session_transition(trading_day, following)):
                return "expired"
    if decision is SessionStatus.CLOSED:
        return "closed"
    return "open" if decision is SessionStatus.OPEN else "unknown"


def _decision_from_calendar(is_open: bool | None) -> SessionStatus:
    if is_open is None:
        return SessionStatus.CALENDAR_UNAVAILABLE
    if not is_open:
        return SessionStatus.CLOSED
    return SessionStatus.OPEN


def is_regular_night_session_transition(session_start_day: date, trading_day: date) -> bool:
    """判断自然日晚盘能否归入给定的下一个交易日。"""
    if trading_day == session_start_day + timedelta(days=1):
        return True
    return session_start_day.weekday() == 4 and trading_day == session_start_day + timedelta(days=3)


def is_within_possible_china_futures_session(now: datetime) -> bool:
    """判断此刻是否可能存在可交易的中国期货品种.

    日盘 ``09:00–11:30`` / ``13:00–15:15``（含国债多出的 15 分钟），夜盘
    ``21:00–02:30``。午休 ``11:30–13:00`` 与日夜盘缝全市场都不可下单。

    这是渠道级保守预检，不是完整交易日历：交易日由服务端日历判断，窗口内具体
    品种是否开盘仍由 品种时段表判断。09:00–09:30 商品已开、股指未开；
    15:00–15:15 仅国债；10:15–10:30 茶歇仅商品停、股指仍开。无时区的
    ``datetime`` 按上海时间理解。
    """
    return is_within_schedule_windows(now, CN_FUTURES_WINDOWS)


def night_start(current: datetime) -> date | None:
    """返回期货夜盘所属的起始自然日，日盘时段返回 ``None``。"""
    local_time = current.timetz().replace(tzinfo=None)
    if local_time >= time(21):
        return current.date()
    if local_time < time(2, 30):
        return current.date() - timedelta(days=1)
    return None
