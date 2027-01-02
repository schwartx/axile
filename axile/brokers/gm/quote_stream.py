"""掘金独立实时行情进程，只订阅 tick。"""

import sys
from pathlib import Path
from uuid import uuid4

from axile.algorithms.utils.clock import clock_monotonic
from axile.brokers.gm.market_data import GMMarketDataConfig
from axile.shared._native._core import to_gm


def subscribe(source: dict, symbols: list[str], emit) -> None:
    from gm.api import MODE_LIVE, run

    config = GMMarketDataConfig.from_account_config(source).prepared(clock_monotonic() + 5)
    # GM 按文件名导入回调模块，进程内只运行一个行情会话。
    module = Path(__file__).stem
    sys.modules[module] = sys.modules[__name__]
    sys.argv = [module + ".py"]
    global _symbols, _emit
    _symbols, _emit = [to_gm(s) for s in symbols], emit
    options = {"serv_addr": config.address} if config.address else {}
    run(strategy_id=str(uuid4()), filename=sys.argv[0], mode=MODE_LIVE, token=config.token, **options)


def init(context) -> None:
    from gm.api import subscribe

    subscribe(symbols=",".join(_symbols), frequency="tick")


def on_tick(context, tick) -> None:
    from axile.brokers.gm.core.gm_strategy import _convert_tick

    _emit(_convert_tick(tick))
