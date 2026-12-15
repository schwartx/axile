CREATE TABLE account_income_statement (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    config_key TEXT NOT NULL,
    day TEXT NOT NULL,
    entries TEXT NOT NULL CHECK(json_valid(entries)),
    downloaded_at_us INTEGER NOT NULL,
    PRIMARY KEY(account_id, config_key, day)
);

-- Adopted entries survive archive refresh. Capital transfers use account_cash_flow.
CREATE TABLE account_income_adjustment (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    external_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('fee','funding','rebate')),
    occurred_at_us INTEGER NOT NULL,
    symbol TEXT NOT NULL,
    amount REAL NOT NULL,
    currency TEXT NOT NULL,
    rate REAL NOT NULL CHECK(rate > 0),
    value_currency TEXT NOT NULL,
    record_id INTEGER REFERENCES executerecord(id) ON DELETE CASCADE,
    trade_path TEXT,
    rate_at_us INTEGER,
    PRIMARY KEY(account_id, external_id),
    UNIQUE(record_id, trade_path),
    CHECK((kind='fee') = (record_id IS NOT NULL AND trade_path IS NOT NULL))
);
