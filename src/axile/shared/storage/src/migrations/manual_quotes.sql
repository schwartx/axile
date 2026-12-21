CREATE TABLE account_manual_quote (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    observed_at_us INTEGER NOT NULL,
    symbol TEXT NOT NULL,
    price REAL NOT NULL CHECK(price > 0),
    PRIMARY KEY(account_id, observed_at_us, symbol)
);
