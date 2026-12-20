"""同一个原生扩展提供数据库和交易接口。"""

import sys

from axile.server._native import _core as _core

_trading = _core._trading
sys.modules[f"{__name__}._trading"] = _trading
