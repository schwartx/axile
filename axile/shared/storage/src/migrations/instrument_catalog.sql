CREATE TABLE IF NOT EXISTS instrument_catalog (
    exchange TEXT NOT NULL,
    symbol TEXT NOT NULL,
    kind TEXT NOT NULL,
    expiry TEXT NOT NULL,
    multiplier REAL NOT NULL CHECK (multiplier > 0),
    tick REAL NOT NULL CHECK (tick > 0),
    underlying_instr_id TEXT,
    product_id TEXT,
    source TEXT NOT NULL,
    updated_at_us INTEGER NOT NULL,
    PRIMARY KEY (exchange, symbol)
);
