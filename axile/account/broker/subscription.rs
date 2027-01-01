//! Local trading and its market-only connection share the account's quote sink.
use super::*;
use crate::runtime::execution::driver::{QuoteCallback, Unsubscribe};

pub(super) struct Subscription {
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
    pub(in crate::runtime) fn subscribe_market(self: &Arc<Self>, symbols: &[String]) -> Result<()> {
        let mut current = self.market.lock().unwrap();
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
        *current = Some(Subscription { close: Some(close) });
        Ok(())
    }
}

#[derive(Default)]
pub(in crate::runtime) struct Subscriptions {
    execution: Vec<String>,
    applied: Vec<String>,
    revision: u64,
    broker: Weak<Broker>,
}
impl Account {
    pub(in crate::runtime) fn set_execution_symbols(&self, symbols: &[String]) -> Result<()> {
        let mut leases = self.subscriptions.lock().unwrap();
        leases.execution = symbols.to_vec();
        let refresh = !symbols.is_empty() || leases.applied.is_empty();
        self.apply_depth(&mut leases, refresh).map(drop)
    }

    pub(in crate::runtime) fn extend_execution_symbols(&self, symbols: &[&str]) -> Result<()> {
        let mut leases = self.subscriptions.lock().unwrap();
        for &symbol in symbols {
            if !leases.execution.iter().any(|s| s == symbol) {
                leases.execution.push(symbol.into());
            }
        }
        self.apply_depth(&mut leases, true).map(drop)
    }

    pub(in crate::runtime) fn apply_depth(
        &self,
        leases: &mut Subscriptions,
        force: bool,
    ) -> Result<u64> {
        let revision = self
            .residents
            .revision
            .load(std::sync::atomic::Ordering::Acquire);
        let stream = self.simulation_stream();
        let mut symbols = self.residents.symbols();
        symbols.extend(self.conditional.symbols());
        if stream.is_some() {
            // 推送式本地柜台靠后续盘口撮合。下单者退出后，挂单仍是盘口的消费者。
            self.ledger.read(|book| {
                symbols.extend(book.session.active_keys().map(|key| key.0.clone()));
            });
        }
        symbols.extend(leases.execution.iter().cloned());
        symbols.sort();
        symbols.dedup();
        if !force && symbols.is_empty() && leases.applied.is_empty() {
            self.residents.subscription_result(&Ok(()));
            return Ok(revision);
        }
        let broker = self.broker()?;
        let local = self.plugin.manifest["signal"] == true && stream.is_none();
        if (!force || local)
            && symbols == leases.applied
            && revision == leases.revision
            && leases.broker.ptr_eq(&Arc::downgrade(&broker))
        {
            return Ok(revision);
        }
        let result = if let Some(stream) = stream {
            let result =
                stream.request("signal_subscribe", &json!({"symbols":symbols}), None, None);
            if symbols.is_empty() {
                broker.host.quotes.clear_books();
            }
            result.map(drop)
        } else if local {
            broker.subscribe_market(&symbols)
        } else if symbols.is_empty() {
            broker
                .request(
                    "subscribe",
                    &json!({"symbols":[],"contracts":{}}),
                    None,
                    None,
                )
                .map(drop)
        } else {
            broker
                .quotes(
                    &symbols.iter().map(String::as_str).collect::<Vec<_>>(),
                    QuoteUse::Execution,
                )
                .map(drop)
        };
        self.residents.subscription_result(&result);
        if let Err(e) = result {
            leases.broker = Weak::new();
            if local {
                broker.host.quotes.clear_books();
                self.residents.market_lost();
            }
            return Err(e);
        }
        leases.broker = Arc::downgrade(&broker);
        leases.applied = symbols;
        leases.revision = revision;
        Ok(revision)
    }
}
