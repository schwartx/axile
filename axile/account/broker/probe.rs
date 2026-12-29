//! Temporary read-only session for the account setup screen.
use super::*;
use crate::runtime::quota::session::Guard;

impl Broker {
    pub(super) fn standalone(
        plugin: &Plugin,
        config: &Value,
        market_only: bool,
    ) -> Result<(Self, Session)> {
        let broker_type = plugin.id();
        let preset = plugin.descriptor()["defaults"]["account_control_preset"]
            .as_str()
            .unwrap_or("default");
        let policy = axile_storage::account::resolve(preset.into(), None)
            .map_err(|e| Error::invalid(e.to_string()))?;
        // 独立行情与所在账户共用虚拟时间。开户验证和无账户查询仍使用实时时钟。
        let clock = crate::runtime::clock::installed()
            .filter(|clock| market_only && clock.virtual_time())
            .unwrap_or_else(|| Clock::new(None));
        let session = Guard::standalone(
            None,
            broker_type.to_owned(),
            None,
            policy.engine_policy(),
            clock.clone(),
            tokio::runtime::Handle::current(),
        )?;
        let broker = Self::open(
            plugin.installation,
            &json!({"broker_type":broker_type,"account_config":config,"market_only":market_only}),
            Weak::new(),
            clock,
        )?;
        if market_only {
            broker.request("market_connect", &Value::Null, Some(&session), None)?;
        }
        Ok((broker, session))
    }

    pub(in crate::runtime) fn validate(
        id: &str,
        config: Value,
        progress: std::sync::mpsc::Sender<Value>,
    ) -> Result<Value> {
        let plugin = crate::broker_registry::resolve(id)?;
        let (broker, session) = Self::standalone(&plugin, &config, false)?;
        broker.check(&plugin, session, progress)
    }

    pub(super) fn check(
        &self,
        plugin: &Plugin,
        session: Session,
        progress: std::sync::mpsc::Sender<Value>,
    ) -> Result<Value> {
        *self.host.progress.lock().unwrap() = Some(progress);
        let query =
            |name: &'static str, args: Value| self.request(name, &args, Some(&session), None);
        query("connect", json!({"validation":true,"login":true}))?;
        let probe = |step: &str, name: &'static str| -> Result<()> {
            self.host.step(step, "running", &Value::Null);
            let args = match name {
                "assets" => json!({}),
                "positions" | "metered_recent_trades" => Value::Null,
                _ => json!({"symbol":null,"order_id":null}),
            };
            let response = query(name, args);
            if name == "assets" {
                crate::runtime::trace::assets(&response);
            }
            let response = response?;
            let rows = match name {
                "recent_orders" | "open_orders" => response.orders.len(),
                "recent_trades" | "metered_recent_trades" => {
                    response.trades.as_ref().map_or(0, Vec::len)
                }
                _ => response.value.as_array().map_or(1, Vec::len),
            };
            self.host.step(
                step,
                "passed",
                &json!({"title":"账户核对","rows":[{"key":"记录数","value":rows}]}),
            );
            Ok(())
        };
        if plugin.manifest["settlement_queries"] == true {
            let trades = if plugin.manifest["metered_recent_trades"] == true {
                "metered_recent_trades"
            } else {
                "recent_trades"
            };
            for (step, op) in [
                ("query_orders", "recent_orders"),
                ("query_trades", trades),
                ("query_positions", "positions"),
                ("query_account", "assets"),
            ] {
                probe(step, op)?;
            }
        } else {
            probe("account_assets", "assets")?;
            probe("pending_orders", "open_orders")?;
        }
        let state = self.state()?;
        if !state.connected || state.recovering {
            return Err(Error::unavailable("核对期间账户已断开"));
        }
        self.host.step("ready", "passed", &Value::Null);
        Ok(json!(state))
    }
}
