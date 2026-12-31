//! Official implementation. All account access goes through the public SDK.
use axile_plugin_sdk::{abi::text, Algorithm, Context, Error, Quote, Result};
use rust_decimal::Decimal;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Maker {
    price_strategy: String,
    open_order_type: String,
    close_order_type: String,
    on_missing_book: String,
    max_wait_seconds: u32,
    deadline_reprice_enabled: bool,
    order_scope: Vec<String>,
    lead_seconds: u32,
    max_slippage_ticks: u64,
    chase_enabled: bool,
    chase_ticks: u64,
    max_chase_count: u64,
    chase_interval: f64,
    market_fallback_enabled: bool,
}
axile_plugin_sdk::export_plugin!(Maker);
fn unavailable(message: &str) -> Error {
    Error::blocked("COMMON.MARKET_DATA.UNAVAILABLE", message)
}
fn decimal(value: f64) -> Result<Decimal> {
    value
        .to_string()
        .parse()
        .map_err(|_| unavailable("价格超出十进制范围"))
}
fn side(q: &Quote, passive: bool) -> f64 {
    if (q.buy != 0) == passive {
        q.bid
    } else {
        q.ask
    }
}

impl Algorithm for Maker {
    const ID: &'static str = "axile.single-maker.native";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    fn parse(params: &[u8]) -> Option<Self> {
        serde_json::from_slice(params).ok()
    }
    fn validate(params: &[u8]) -> std::result::Result<(), String> {
        let p: Self = serde_json::from_slice(params).map_err(|e| e.to_string())?;
        if p.chase_enabled {
            if !(1..=100).contains(&p.chase_ticks) {
                return Err("启用追单时，偏离跳数需为 1–100".into());
            }
            if !(1..=50).contains(&p.max_chase_count) {
                return Err("启用追单时，追单次数需为 1–50".into());
            }
            if !(0.1..=300.).contains(&p.chase_interval) {
                return Err("启用追单时，追单间隔需为 0.1–300 秒".into());
            }
            if p.chase_interval * p.max_chase_count as f64 > 600. {
                return Err("追单总时间不能超过 600 秒".into());
            }
            if p.chase_interval < 1. && p.max_chase_count > 10 {
                return Err("追单间隔小于 1 秒时，追单次数不能超过 10 次".into());
            }
        }
        if p.deadline_reprice_enabled {
            if p.order_scope.is_empty() {
                return Err("到期前改报对手价至少需要选择一种适用订单".into());
            }
            if p.lead_seconds >= p.max_wait_seconds {
                return Err("提前改报时间必须小于最大等待".into());
            }
            if p.chase_enabled && p.market_fallback_enabled {
                return Err("到期前改报对手价与追单市价兜底不能同时启用".into());
            }
        }
        Ok(())
    }
    async fn run(self, mut ctx: Context) -> Result<()> {
        let setup = ctx.event();
        let end = setup.start + f64::from(self.max_wait_seconds);
        let closing = setup.closing != 0;
        let kind = if closing {
            &self.close_order_type
        } else {
            &self.open_order_type
        };
        let q = ctx.quote().await?;
        if kind == "MARKET" || q.book_valid == 0 && self.on_missing_book == "market" {
            let h = ctx.submit_at(Some(q), None, None, false, end).await?;
            ctx.wait(h, end, false).await?;
            return Ok(());
        }
        let rules = serde_json::from_slice::<serde_json::Value>(&ctx.rules).unwrap_or_default();
        let passive = rules["price"]
            .as_str()
            .unwrap_or(&self.price_strategy)
            .eq_ignore_ascii_case("PASSIVE");
        let mut price = side(&q, passive);
        if q.book_valid == 0 {
            if self.on_missing_book != "last" {
                return Err(unavailable("缺少可用报价"));
            }
            if !(price > 0.) {
                price = q.last;
            }
            if !price.is_finite() || price <= 0. {
                return Err(unavailable("缺少可用报价"));
            }
        }
        let h = ctx
            .submit_at(Some(q), Some(price), None, false, end)
            .await?;
        let final_pass = passive
            && self.deadline_reprice_enabled
            && self
                .order_scope
                .iter()
                .any(|s| s == if closing { "close" } else { "open" });
        let cut = if final_pass {
            end - f64::from(self.lead_seconds)
        } else {
            end
        };
        let mut order = Order {
            ctx: &mut ctx,
            h,
            passive,
        };
        order.follow(&self, cut).await?;
        if final_pass {
            let state = order.ctx.order(h).await?;
            if state.pending > 0. {
                if setup.tick.is_finite() && setup.tick > 0. {
                    order
                        .reprice(
                            Mode::Final(state.initial_price, self.max_slippage_ticks),
                            end,
                        )
                        .await?;
                }
                order.ctx.wait(h, end, false).await?;
            }
        }
        Ok(())
    }
}
#[derive(Clone, Copy)]
enum Mode {
    Chase(f64, u64),
    Final(f64, u64),
    Market(f64),
}
struct Order<'a> {
    ctx: &'a mut Context,
    h: u64,
    passive: bool,
}
impl Order<'_> {
    fn eligible(&self, q: &Quote, mode: Mode) -> Result<bool> {
        if q.book_valid == 0 {
            return Ok(false);
        }
        let delta = |a: f64, b: f64| -> Result<Decimal> {
            let d = decimal(a)?
                .checked_sub(decimal(b)?)
                .ok_or_else(|| unavailable("无效价差"))?;
            Ok(if q.buy != 0 { d } else { -d })
        };
        let ticks = |n: u64| -> Result<Decimal> {
            if !q.tick.is_finite() || q.tick <= 0. {
                return Err(unavailable("追单需要合约最小价位"));
            }
            decimal(q.tick)?
                .checked_mul(n.into())
                .ok_or_else(|| unavailable("无效价差"))
        };
        match mode {
            Mode::Chase(current, n) => Ok(delta(side(q, self.passive), current)? >= ticks(n)?),
            Mode::Final(initial, n) => Ok(decimal(q.ask)?.checked_sub(decimal(q.bid)?)
                == Some(decimal(q.tick)?)
                && delta(side(q, false), initial)? <= ticks(n)?),
            Mode::Market(initial) => Ok(initial.is_finite()
                && initial > 0.
                && side(q, false) > 0.
                && delta(side(q, false), initial)? <= decimal(initial)? * Decimal::new(5, 3)),
        }
    }
    async fn reprice(&mut self, mode: Mode, end: f64) -> Result<bool> {
        let market = matches!(mode, Mode::Market(_));
        while self.ctx.now() < end && self.ctx.order(self.h).await?.pending > 0. {
            let q = self.ctx.quote().await?;
            if !self.eligible(&q, mode)? {
                if market || text(&self.ctx.wait(self.h, end, true).await?.status) != "quote" {
                    return Ok(false);
                }
                continue;
            }
            let deadline = end.min(self.ctx.now() + 3.);
            let cancel = match self.ctx.cancel(self.h, deadline, true).await {
                Err(e)
                    if e.code == "COMMON.ACCOUNT_CONTROL.REPLACE_DEFERRED"
                        && e.retry_after.is_some() =>
                {
                    self.ctx
                        .wait(
                            self.h,
                            end.min(self.ctx.now() + e.retry_after.unwrap()),
                            false,
                        )
                        .await?;
                    continue;
                }
                other => other?,
            };
            if text(&cancel.status) != "cancelled" {
                return Ok(true);
            }
            if self.ctx.now() >= deadline {
                return Err(Error::blocked(
                    "COMMON.EXECUTION.TIMEOUT",
                    "撤单核清时已到改价截止时间",
                ));
            }
            // Recompute from a fresh snapshot only after cancellation and fills are reconciled.
            let q = self.ctx.quote().await?;
            if !matches!(mode, Mode::Chase(..)) && !self.eligible(&q, mode)? {
                return Ok(true);
            }
            if q.book_valid == 0 {
                return Err(unavailable("缺少有效双边盘口"));
            }
            let price =
                (!market).then(|| side(&q, self.passive && matches!(mode, Mode::Chase(..))));
            self.ctx
                .replace_at(self.h, Some(q), price, None, deadline)
                .await?;
            return Ok(true);
        }
        Ok(false)
    }
    async fn follow(&mut self, p: &Maker, end: f64) -> Result<()> {
        if p.chase_enabled {
            for _ in 0..p.max_chase_count {
                let wake = end.min(self.ctx.now() + p.chase_interval);
                if text(&self.ctx.wait(self.h, wake, false).await?.status) != "timeout" {
                    return Ok(());
                }
                let state = self.ctx.order(self.h).await?;
                if !self
                    .reprice(Mode::Chase(state.price, p.chase_ticks), end)
                    .await?
                {
                    return Ok(());
                }
            }
            if p.market_fallback_enabled {
                if self.ctx.now() < end - 30.
                    && text(&self.ctx.wait(self.h, end - 30., false).await?.status) != "timeout"
                {
                    return Ok(());
                }
                let initial = self.ctx.order(self.h).await?.initial_price;
                self.reprice(Mode::Market(initial), end).await?;
            }
        }
        if self.ctx.now() < end {
            self.ctx.wait(self.h, end, false).await?;
        }
        Ok(())
    }
}
