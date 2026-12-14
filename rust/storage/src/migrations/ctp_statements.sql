-- 原文属于柜台账户，删除本地账户或修改连接配置不删除历史结算单。
CREATE TABLE ctp_settlement_statement (
    broker_id TEXT NOT NULL,
    investor_id TEXT NOT NULL,
    trading_day TEXT NOT NULL,
    settlement_id INTEGER NOT NULL,
    content BLOB NOT NULL,
    downloaded_at_us INTEGER NOT NULL,
    PRIMARY KEY (broker_id, investor_id, trading_day, settlement_id)
) WITHOUT ROWID;
