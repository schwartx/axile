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
        let bid = ctx.quote().await?.bid;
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
        let second = ctx.branch(1);
        let (a, b) = try_join!(
            ctx.submit(Some(100.), Some(1.), 5.),
            second.submit(Some(99.), Some(1.), 5.)
        )?;
        let quote = select_biased! {
            q = ctx.next_quote(8.).fuse() => q?,
            _ = ctx.wait(a, 8., false).fuse() => None,
            _ = ctx.until(8.).fuse() => None,
        };
        if !quote.is_some_and(|q| q.bid == 101.) {
            return Err(Error::blocked("TEST", "expected quote"));
        }
        let (x, y, t, u) = try_join!(
            ctx.wait(a, 5., false),
            ctx.wait(b, 5., false),
            ctx.next_trade(5.),
            ctx.next_trade(5.)
        )?;
        if text(&x.status) != "filled"
            || text(&y.status) != "filled"
            || t.map(|e| e.price) != Some(if x.now == y.now { 99. } else { 100. })
            || u.map(|e| e.price) != Some(99.)
        {
            return Err(Error::blocked("TEST", "fill mismatch"));
        }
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
