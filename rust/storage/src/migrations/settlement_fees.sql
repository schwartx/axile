CREATE TABLE account_settlement_fee (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    trade_key TEXT NOT NULL,
    amount REAL NOT NULL CHECK(amount >= 0),
    PRIMARY KEY(account_id, trade_key)
);
