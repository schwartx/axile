//! 同一账户连接共用行情缓存。盘口、成交和标记价有各自的观测时间。
use super::price::PriceData;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

pub const MARK_MAX_AGE_MS: u64 = 3500;

#[derive(Default)]
pub struct Entry {
    pub book: Option<PriceData>,
    pub last: Option<PriceData>,
    pub mark: Option<(f64, i64)>,
    // 查询可以刷新报单参考价，但不能推进推送水位或伪造订阅健康。
    event: Option<PriceData>,
}

impl Entry {
    fn ahead(q: &PriceData) -> bool {
        q.received_at > 0.
            && q.timestamp as f64 > (q.received_at + super::price::validation::FUTURE) * 1000.
    }

    // CTP 同一交易所时间只接收一次。其他柜台允许在同一毫秒补全盘口。
    fn newer(quote: &PriceData, old: &Option<PriceData>, strict: bool) -> bool {
        old.as_ref().is_none_or(|previous| {
            Self::ahead(previous)
                || quote.timestamp > previous.timestamp
                || (!strict && quote.timestamp == previous.timestamp)
        })
    }

    pub fn update(&mut self, quote: &mut PriceData, strict: bool) -> bool {
        if !Self::newer(quote, &self.book, strict) {
            return false;
        }
        if quote.row.1.is_finite()
            && quote.row.1 > 0.
            && Self::newer(quote, &self.last, strict)
            && quote.timestamp > 0
            && !Self::ahead(quote)
        {
            self.last = Some(quote.clone());
        }
        if let Some((mark, _)) = self.mark {
            quote.mark_price = Some(mark);
        }
        self.book = Some(quote.clone());
        true
    }

    fn merge_mark(&mut self) {
        if let Some(book) = &mut self.book {
            book.mark_price = self.mark.map(|m| m.0);
        }
    }
}

#[derive(Clone, Default)]
pub struct Quotes(Arc<Mutex<Cache>>);

#[derive(Default)]
pub struct Cache {
    pub rows: HashMap<String, Entry>,
    // 按所对应的日盘日期缓存正式收盘价，不进入盘口、成交或下单参考价。
    closes: HashMap<String, (chrono::NaiveDate, f64)>,
    // 与行情写入共用一把锁。仅账户估值消费变化，订阅者独立读取账本行版本。
    pub changes: Option<HashSet<String>>,
}

impl Cache {
    pub fn record_close(&mut self, symbol: &str, day: chrono::NaiveDate, price: f64) -> bool {
        if self
            .closes
            .get(symbol)
            .is_some_and(|&(old, value)| old > day || (old == day && value == price))
        {
            return false;
        }
        self.closes.insert(symbol.into(), (day, price));
        self.changed(symbol);
        true
    }

    pub fn close(&self, symbol: &str, day: chrono::NaiveDate) -> Option<f64> {
        self.closes
            .get(symbol)
            .filter(|(date, _)| *date == day)
            .map(|(_, p)| *p)
    }

    pub fn apply(&mut self, quote: &mut PriceData, strict: bool) -> bool {
        let updated = self
            .rows
            .entry(quote.row.0.clone())
            .or_default()
            .update(quote, strict);
        if updated {
            self.changed(&quote.row.0);
        }
        updated
    }

    fn changed(&mut self, symbol: &str) {
        if let Some(set) = &mut self.changes {
            if !set.contains(symbol) {
                set.insert(symbol.to_owned());
            }
        }
    }
}

impl Quotes {
    pub fn lock(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.0.lock().unwrap()
    }

    pub fn apply(&self, quote: &mut PriceData, strict: bool) -> bool {
        self.lock().apply(quote, strict)
    }
    pub(super) fn observe(&self, quote: &mut PriceData, strict: bool, sample: bool) -> bool {
        let mut cache = self.lock();
        let entry = cache.rows.entry(quote.row.0.clone()).or_default();
        if !Entry::newer(quote, &entry.event, strict)
            || sample
                && entry.event.as_ref().is_some_and(|p| {
                    p.timestamp == quote.timestamp
                        && p.row == quote.row
                        && p.sim_seq == quote.sim_seq
                })
        {
            return false;
        }
        // 同时间的真实推送优先于快照。更早的推送仍可供逐帧决策，但不能回滚最新盘口。
        let updated = entry.update(quote, false);
        entry.event = Some(quote.clone());
        if updated {
            cache.changed(&quote.row.0);
        }
        true
    }
    pub(super) fn last_event(&self, symbol: &str) -> Option<PriceData> {
        self.lock().rows.get(symbol)?.event.clone()
    }
    pub fn get(&self, symbol: &str) -> Option<PriceData> {
        self.lock().rows.get(symbol)?.book.clone()
    }
    pub fn last(&self, symbol: &str) -> Option<PriceData> {
        self.lock().rows.get(symbol)?.last.clone()
    }
    pub fn mark(&self, symbol: &str, price: f64, time: i64, now: i64) -> bool {
        if now.abs_diff(time) > MARK_MAX_AGE_MS {
            return false;
        }
        let mut cache = self.lock();
        let rows = &mut cache.rows;
        let row = match rows.get_mut(symbol) {
            Some(row) => row,
            None => rows.entry(symbol.to_owned()).or_default(),
        };
        if row.mark.is_some_and(|m| time <= m.1) {
            return false;
        }
        row.mark = Some((price, time));
        row.merge_mark();
        cache.changed(symbol);
        true
    }
    pub fn clear_marks(&self, symbol: Option<&str>) {
        let mut cache = self.lock();
        cache.changes = None;
        let rows = &mut cache.rows;
        for (s, r) in rows.iter_mut() {
            if symbol.is_none_or(|k| k == s) && r.mark.take().is_some() {
                r.merge_mark();
            }
        }
        rows.retain(|_, r| r.mark.is_some() || r.book.is_some() || r.last.is_some());
    }
    pub fn clear_books(&self) {
        let mut cache = self.lock();
        cache.changes = None;
        cache.rows.retain(|_, r| {
            r.book = None;
            r.last = None;
            r.event = None;
            r.mark.is_some()
        });
    }
}
