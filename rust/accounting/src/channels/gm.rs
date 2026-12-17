use crate::resident::Resident;

impl Resident {
    pub fn stock_tick(&mut self, symbol: String, price: f64, timestamp: f64, stamp: String) {
        if price.is_finite()
            && price > 0.
            && self
                .account
                .live
                .as_ref()
                .is_some_and(|live| !live.indices(&symbol).is_empty())
            && self
                .channels
                .stock_ticks
                .get(&symbol)
                .is_none_or(|t| timestamp >= t.1)
        {
            self.channels
                .stock_ticks
                .insert(symbol, (price, timestamp, stamp));
        }
    }
}

const EXCHANGES: [(&str, &str); 3] = [("SH", "SHSE"), ("SZ", "SZSE"), ("BJ", "BJSE")];

pub struct Symbol<'a> {
    code: &'a str,
    exchange: &'static str,
    native: &'static str,
}

impl<'a> Symbol<'a> {
    pub fn parse(raw: &'a str) -> Option<Self> {
        let (left, right) = raw.split_once('.')?;
        for (exchange, native) in EXCHANGES {
            let code = if left == native {
                right
            } else if right == exchange {
                left
            } else {
                continue;
            };
            if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) {
                return Some(Self {
                    code,
                    exchange,
                    native,
                });
            }
        }
        None
    }
    pub fn gm(&self) -> String {
        format!("{}.{}", self.native, self.code)
    }
    pub fn axile(&self) -> String {
        format!("{}.{}", self.code, self.exchange)
    }
}
