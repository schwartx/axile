CREATE TABLE account_external_trade (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    trade_key TEXT NOT NULL,
    traded_at_us INTEGER NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY(account_id, trade_key)
);
CREATE INDEX external_trade_time ON account_external_trade(account_id, traded_at_us);
