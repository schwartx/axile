//! 与 Python TWAP 共用累计进度、整片截止和撤余单约定。所有时间和交易事实来自宿主。
use axile_plugin_sdk::{abi::text, Algorithm, Context, Error, Result};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Twap {
    total_duration: u32,
    slices: u32,
    price_strategy: String,
    max_wait_seconds: u32,
}

axile_plugin_sdk::export_plugin!(Twap);

impl Algorithm for Twap {
    const ID: &'static str = "axile.twap.native";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    fn parse(params: &[u8]) -> Option<Self> {
        serde_json::from_slice(params).ok()
    }

    fn validate(params: &[u8]) -> std::result::Result<(), String> {
        let p: Self = serde_json::from_slice(params).map_err(|e| e.to_string())?;
        if !(1..=86400).contains(&p.total_duration)
            || !(1..=1000).contains(&p.slices)
            || !(1..=3600).contains(&p.max_wait_seconds)
            || !matches!(p.price_strategy.as_str(), "ACTIVE" | "PASSIVE")
        {
            return Err("TWAP 参数超出允许范围".into());
        }
        if p.total_duration * 10 < p.slices {
            return Err("每片执行间隔不得小于 0.1 秒".into());
        }
        Ok(())
    }

    async fn run(self, ctx: Context) -> Result<()> {
        let setup = ctx.event();
        let total = setup.remaining;
        let boundary = |i: u32| {
            setup.start + f64::from(i) * f64::from(self.total_duration) / f64::from(self.slices)
        };
        let mut memory = ctx.memory().await?;
        memory["slice_details"] = json!([]);
        for i in 1..=self.slices {
            let (start, stop) = (boundary(i - 1), boundary(i));
            if ctx.now() < start {
                ctx.until(start).await?;
            }
            if ctx.now() >= stop {
                continue;
            }
            let state = ctx.progress().await?;
            if state.finished != 0 {
                break;
            }
            let goal = if i == self.slices {
                total
            } else {
                total * f64::from(i) / f64::from(self.slices)
            };
            let quantity = (goal - (state.filled + state.pending)).min(state.available);
            if quantity <= 0. {
                continue;
            }
            ctx.trace_fields(
                "TWAP",
                &json!({"slice_index":i, "goal":goal, "quantity":quantity,"stop":stop}),
            )
            .await?;
            let mut detail = self.slice(&ctx, quantity, stop).await?;
            detail["slice_index"] = json!(i);
            memory["slice_details"].as_array_mut().unwrap().push(detail);
            ctx.set_memory(&memory).await?;
        }
        Ok(())
    }
}

impl Twap {
    async fn slice(&self, ctx: &Context, quantity: f64, stop: f64) -> Result<Value> {
        let q = ctx.quote().await?;
        if q.book_valid == 0 {
            return Err(Error::blocked(
                "COMMON.MARKET_DATA.UNAVAILABLE",
                "缺少有效双边盘口",
            ));
        }
        let price = if (q.buy != 0) == (self.price_strategy == "PASSIVE") {
            q.bid
        } else {
            q.ask
        };
        let deadline = stop.min(ctx.now() + f64::from(self.max_wait_seconds));
        if ctx.now() >= deadline {
            return Ok(json!({"skipped":true}));
        }
        let handle = match ctx
            .submit_at(Some(q), Some(price), Some(quantity), false, deadline)
            .await
        {
            Ok(h) => h,
            Err(e)
                if matches!(
                    e.code.as_str(),
                    "COMMON.SIZING.BELOW_MIN_QUANTITY" | "COMMON.SIZING.BELOW_MIN_NOTIONAL"
                ) =>
            {
                return Ok(json!({"skipped":true,"reason":e.message}))
            }
            Err(e) => return Err(e),
        };
        if text(&ctx.wait(handle, deadline, false).await?.status) == "timeout" {
            ctx.cancel(handle, None, false).await?;
        }
        let order = ctx.order_snapshot(handle).await?;
        Ok(
            json!({"price":price,"volume":order.event.quantity,"order_ids":order.data, "order_id":order.data[0]}),
        )
    }
}
