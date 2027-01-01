//! Local trading and its market-only connection share the account's quote sink.
use super::*;
use crate::runtime::execution::driver::{QuoteCallback, Unsubscribe};

pub(super) struct Subscription {
    symbols: Vec<String>,
    revision: u64,
    close: Option<Unsubscribe>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(close) = self.close.take() {
            close();
        }
    }
}

impl Broker {
    pub(in crate::runtime) fn subscribe_market(
        self: &Arc<Self>,
        symbols: &[String],
        revision: u64,
    ) -> Result<()> {
        let mut current = self.market.lock().unwrap();
        if current
            .as_ref()
            .is_some_and(|s| s.symbols == symbols && s.revision == revision)
        {
            return Ok(());
        }
        current.take();
        if symbols.is_empty() {
            return Ok(());
        }
        let a = self.account()?;
        let source = a.config.lock().unwrap()["account_config"]["quote_source"].clone();
        let close: Unsubscribe = match source["kind"].as_str() {
            Some("ctp") => {
                let (plugin, config) = crate::runtime::signal::signal_market(&source)?;
                let (mut stream, session) = Self::standalone(&plugin, &config, true)?;
                stream.host.forward = Arc::downgrade(self);
                let specs = self.specs(symbols)?;
                let mut contracts = json!({});
                for (key, row) in specs {
                    contracts[key] = json!({"exchange":row.exchange,"tick":row.tick,"multiplier":row.multiplier});
                }
                stream.request(
                    "subscribe",
                    &json!({"symbols":symbols,"contracts":contracts}),
                    Some(&session),
                    None,
                )?;
                Box::new(move || drop((stream, session)))
            }
            Some("tushare") => self.subscribe_tushare(symbols.to_vec()),
            Some("custom" | "tq" | "gm") => {
                let forms = a
                    .strategy
                    .forms
                    .as_ref()
                    .ok_or_else(|| Error::unsupported("行情订阅需要 Python 入口"))?;
                let weak = Arc::downgrade(self);
                let sink: QuoteCallback = Box::new(move |quote| {
                    let Some(b) = weak.upgrade() else { return };
                    let Ok(account) = b.account() else { return };
                    if let Some(mut q) = quote {
                        q.received_at = account.clock.time_us() as f64 / 1e6;
                        let _ = b.host.accept_quote(&account, q, QuoteSource::Push);
                    } else {
                        account.residents.disconnect();
                    }
                });
                (forms.subscribe_quotes)(&source, symbols, sink)?
            }
            _ => return Err(Error::invalid("未知的模拟行情来源")),
        };
        *current = Some(Subscription {
            symbols: symbols.to_vec(),
            revision,
            close: Some(close),
        });
        Ok(())
    }
}
