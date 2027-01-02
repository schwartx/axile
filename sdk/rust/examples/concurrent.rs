//! Replay fixture. Race independent waits without cancelling the resting orders,
//! consume each execution once and submit the remainder only after both fills.
use axile_plugin_sdk::{
    abi::text, export_plugin, select_biased, try_join, Algorithm, Context, Error, FutureExt, Result,
};

struct Concurrent;
impl Algorithm for Concurrent {
    const ID: &'static str = "example.concurrent";
    const VERSION: &'static str = "1.0.0";
    fn parse(_: &[u8]) -> Option<Self> {
        Some(Self)
    }
    async fn run(self, ctx: Context) -> Result<()> {
        let initial = ctx.snapshot().await?;
        let bid = initial.bid;
        if ctx.identity()["id"] != Self::ID
            || ctx.market_volume().await? != 0.
            || initial.data()["bids"][0][0] != bid
            || initial.timestamp <= 0
            || ctx.submit(Some(bid), Some(0.), 5.).await.is_ok()
        {
            return Err(Error::blocked("TEST", "snapshot or quantity"));
        }
        if bid == 104. {
            // One owner is cancelled, another holds the same decision across
            // more reads than the old history limit and a later market frame.
            let held = initial.clone();
            let first = async {
                ctx.until(1.).await?;
                ctx.submit_at(Some(held), Some(105.), Some(1.), false, 5.)
                    .await
            };
            let other = async {
                let parked = async {
                    ctx.until(4.).await?;
                    Ok::<_, Error>(initial)
                };
                let fresh = select_biased! {
                    q = ctx.next_quote(3.).fuse() => q?.ok_or_else(|| Error::blocked("TEST", "missing frame"))?,
                    _ = parked.fuse() => return Err(Error::blocked("TEST", "lost quote race")),
                };
                for _ in 0..512 {
                    drop(ctx.quote().await?);
                }
                ctx.until(2.).await?;
                ctx.submit_at(Some(fresh), Some(104.), Some(2.), false, 5.)
                    .await
            };
            try_join!(first, other)?;
            return Ok(());
        }
        if bid >= 102. {
            let timeout = if bid == 102. { 1. } else { 2. };
            ctx.submit(Some(bid + 1.), Some(1.), 5.).await?;
            select_biased! {
                _ = ctx.until(timeout).fuse() => (),
                _ = ctx.submit(Some(bid), Some(1.), 5.).fuse() => return Err(Error::blocked("TEST", "quota")),
            }
            ctx.until(timeout + 2.).await?;
            ctx.submit(Some(bid + 1.), Some(2.), 5.).await?;
            return Ok(());
        }

        let stream = ctx.open_stream().await?;
        let (a, b) = try_join!(
            ctx.submit_at(Some(initial.clone()), Some(100.), Some(1.), false, 5.),
            ctx.submit(Some(99.), Some(1.), 5.)
        )?;
        let quote = select_biased! {
            q = ctx.next_quote(None).fuse() => q?,
            _ = ctx.wait(a, 8., false).fuse() => None,
            _ = ctx.until(8.).fuse() => None,
        };
        if !quote.is_some_and(|q| q.bid == 101.) {
            return Err(Error::blocked("TEST", "expected quote"));
        }
        let frame = ctx
            .next_frame(stream, 5.)
            .await?
            .ok_or_else(|| Error::blocked("TEST", "missing frame"))?;
        ctx.close_stream(stream).await?;
        if ctx.market_volume().await? != 2.
            || frame.volume != 2.
            || frame.bid != 101.
            || frame.quote_id == initial.quote_id
        {
            return Err(Error::blocked("TEST", "stream mismatch"));
        }
        let (x, y, t, u) = try_join!(
            ctx.wait(a, 5., false),
            ctx.wait(b, 5., false),
            ctx.next_fill(5.),
            ctx.next_trade(5.)
        )?;
        if text(&x.status) != "filled"
            || text(&y.status) != "filled"
            || t.as_ref().map(|e| e.event.price) != Some(if x.now == y.now { 99. } else { 100. })
            || u.map(|e| e.price) != Some(99.)
        {
            return Err(Error::blocked("TEST", "fill mismatch"));
        }
        let ids = ctx.order_snapshot(a).await?.data;
        let fills = ctx.trades(Some(a)).await?;
        let all = ctx.trades(None).await?;
        if ctx.orders().await?.len() != 2
            || !ids[0].is_string()
            || ids[0] != fills[0]["order_id"]
            || !all.as_array().is_some_and(|rows| rows.len() == 2)
            || t.map(|v| v.data) != Some(all[0].clone())
        {
            return Err(Error::blocked("TEST", "trade identity"));
        }
        let state = serde_json::json!({"fills":2});
        ctx.set_memory(&state).await?;
        if ctx.memory().await? != state {
            return Err(Error::blocked("TEST", "memory"));
        }
        ctx.trace_fields("fills", &state).await?;
        select_biased! {
            _ = ctx.until(3.).fuse() => (),
            _ = ctx.until(3.).fuse() => return Err(Error::blocked("TEST", "timer order")),
        }
        let c = ctx.submit(Some(99.), Some(1.), 5.).await?;
        ctx.wait(c, 5., false).await?;
        Ok(())
    }
}
export_plugin!(Concurrent);
