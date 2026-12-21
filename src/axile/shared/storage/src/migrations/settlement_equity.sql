CREATE TABLE account_settlement_equity (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    day TEXT NOT NULL,
    cutoff_us INTEGER NOT NULL,
    equity REAL NOT NULL,
    PRIMARY KEY(account_id, day)
);
