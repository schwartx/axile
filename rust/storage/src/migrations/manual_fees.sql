CREATE TABLE account_manual_fee (
    record_id INTEGER NOT NULL REFERENCES executerecord(id) ON DELETE CASCADE,
    fee_key TEXT NOT NULL,
    amount REAL NOT NULL,
    PRIMARY KEY(record_id, fee_key)
);
