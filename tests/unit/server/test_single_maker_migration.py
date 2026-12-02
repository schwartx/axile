"""已有期货账户在升级时切换到 SINGLE-MAKER。"""

import json
from contextlib import closing

from tests.conftest import native_store_call
from tests.sqlite_oracle import connect


def test_upgrade_migrates_account_algorithm_references(native_database):
    legacy = {"method": "TARGET-POS-TASK", "params": {}}
    explicit = {"method": "TARGET-POS-TASK", "params": {"price_strategy": "ACTIVE", "close_order_type": "MARKET"}}
    current = {"method": "SINGLE-MAKER", "params": {}}
    profile = {
        "algorithm": legacy,
        "empty_positions_algorithm": explicit,
        "algorithm_schedule": [{"start": "21:00", "end": "02:30", "algorithm": legacy}],
        "product_algorithms": {
            "SHFE.rb": {
                "algorithm": current,
                "algorithm_schedule": [{"start": "09:00", "end": "11:30", "algorithm": explicit}],
            },
            "SHFE.ag": {"algorithm": legacy},
        },
    }
    with closing(connect(native_database)) as connection, connection:
        connection.execute(
            "INSERT INTO account_settings(account_id,connection,execution,schedule,notification,backtest)"
            " VALUES (2,'{}',?,'{}','{}','{}')",
            (json.dumps(profile),),
        )
        connection.execute(
            "INSERT INTO account_settings(account_id,connection,execution,schedule,notification,backtest)"
            " VALUES (3,'{}',?,'{}','{}','{}')",
            (json.dumps({"algorithm": legacy, "empty_positions_algorithm": None}),),
        )

    for _ in range(2):
        native_store_call(native_database, "migration_upgrade", {})
        with closing(connect(native_database)) as connection:
            actual, inherited = (
                json.loads(row[0])
                for row in connection.execute("SELECT execution FROM account_settings ORDER BY account_id")
            )
        passive = {"method": "SINGLE-MAKER", "params": {"price_strategy": "PASSIVE", "on_missing_book": "last"}}
        active = {
            "method": "SINGLE-MAKER",
            "params": {"price_strategy": "ACTIVE", "close_order_type": "MARKET", "on_missing_book": "last"},
        }
        assert actual["algorithm"] == passive
        assert actual["empty_positions_algorithm"] == active
        assert actual["algorithm_schedule"] == [{"start": "21:00", "end": "02:30", "algorithm": passive}]
        assert actual["product_algorithms"]["SHFE.rb"]["algorithm"] == current
        assert actual["product_algorithms"]["SHFE.rb"]["algorithm_schedule"][0]["algorithm"] == active
        assert actual["product_algorithms"]["SHFE.ag"]["algorithm"] == passive
        assert inherited == {"algorithm": passive, "empty_positions_algorithm": passive}
