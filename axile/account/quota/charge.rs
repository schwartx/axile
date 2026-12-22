//! 原生交易接口与 Python 交易接口使用同一套账户额度、预留凭据和审计计数器。
use super::{counters::Counters, dispatch::current_command, session::Session};
use crate::runtime::{Account, Error, Result};
use serde_json::{json, Value};

pub(crate) struct Charge {
    session: Session,
    index: usize,
    operation: String,
}

impl Charge {
    pub fn acquire(
        session: &Session,
        op: &str,
        symbol: Option<&str>,
        order: Option<&str>,
        ticket: Option<u64>,
        fields: &Value,
    ) -> Result<Self> {
        let identity = &session.identity;
        let id = &identity.instance_id;
        let scope = current_command(id);
        let validate = || match &scope {
            Some((engine, cmd)) => {
                Ok(engine.authorize_request(cmd, id, op, symbol, ticket, order)?)
            }
            None if ticket.is_some() => Err(Error::invalid("缺少预留额度凭据")),
            None => Ok((None, false, None)),
        };
        let index = Counters::acquire(
            &session.risk,
            id,
            &session.operation_source(),
            op,
            symbol,
            order,
            validate()?,
            |checkpoint, check| -> Result<()> {
                if let Some(a) = session.account.as_ref().filter(|_| checkpoint) {
                    if let Some(control) = &a.control {
                        a.book
                            .read(|book| control.checkpoint(book.interruption()))?;
                    }
                }
                if check {
                    validate()?;
                }
                Ok(())
            },
            &session.clock,
            |event, until| {
                tokio::runtime::Handle::current().block_on(Counters::wait(
                    event,
                    &session.clock,
                    until,
                ))
            },
        )?;
        let input = fields
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.clone().into()))
            .collect();
        let mut risk = session.risk.lock().unwrap();
        if let Some(message) = risk.control_fields(identity, index, input)? {
            let mut error = Error::unavailable(message);
            error.details["code"] = json!("COMMON.ACCOUNT_CONTROL.BLOCKED");
            return Err(error);
        }
        if let Some(account) = &session.account {
            account
                .stream
                .publish(risk.control_mirror(identity, index)?);
        }
        Ok(Self {
            session: session.clone(),
            index,
            operation: op.into(),
        })
    }

    pub fn confirm(&self) -> Result<()> {
        let s = &self.session;
        s.risk.lock().unwrap().confirm(
            &s.identity.instance_id,
            self.index,
            s.clock.ms(),
            s.clock.monotonic(),
        )
    }

    pub fn finish(self, error: Option<&Error>, order_id: Option<String>) -> Result<()> {
        let s = &self.session;
        let limit = error
            .and_then(|e| e.details["limited_until"].as_i64())
            .map(|t| ("*", t));
        let outcome = if error.is_some() {
            "downstream_error"
        } else {
            match self.operation.as_str() {
                "place_order" | "cancel_order" => "submitted",
                "query_order" | "query_trades" | "query_positions" | "query_account" => "fetched",
                _ => "accepted",
            }
        };
        let result = s.risk.lock().unwrap().finish(
            &s.identity.instance_id,
            self.index,
            outcome.into(),
            order_id,
            limit,
        );
        result
    }
}

pub fn with_session<T>(
    account: &Account,
    catalog: bool,
    f: impl FnOnce(&Session) -> Result<T>,
) -> Result<T> {
    if !catalog {
        if let Some(s) = account.risk.primary() {
            return f(&s);
        }
    }
    let session = account.risk.lease(account, catalog)?;
    let result = f(&session);
    account.risk.release_lease(account, session, catalog)?;
    result
}
