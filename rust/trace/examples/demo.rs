use axile_trace::{trace_map, trace_module, Context, Writer};
use std::{env, fs, io, path::PathBuf, thread};

#[trace_module(0)]
mod orders {
    #[capture(link(order_id), value(qty), result)]
    pub fn submit(order_id: &str, qty: u32) -> bool {
        if order_id.is_empty() {
            return false;
        }
        super::checks::valid(qty)
    }
}
#[trace_module(1)]
mod checks {
    pub fn valid(qty: u32) -> bool {
        matches!(qty, 1..)
    }
    #[capture(link(fill_id), value(qty), result)]
    pub fn receive(fill_id: &str, qty: u32) -> u32 {
        if fill_id.is_empty() {
            return 0;
        }
        match qty {
            0 => 0,
            _ => qty,
        }
    }
}
fn main() -> io::Result<()> {
    let dir = PathBuf::from(env::args_os().nth(1).unwrap_or_default());
    fs::create_dir(&dir)?;
    fs::write(dir.join("map.tsv"), trace_map!(orders, checks))?;
    let mut writer = Writer::create(dir.join("submit.ring"), 8192)?;
    let context = writer.record(|| {
        assert!(orders::submit("委托-42", 3));
        Context::current().unwrap()
    });
    thread::spawn(move || {
        let mut late = Writer::create(dir.join("receive.ring"), 8192)?;
        let filled = late.record_with(context, || checks::receive("F-81", 3));
        assert_eq!(filled, 3);
        Ok(())
    })
    .join()
    .unwrap()
}
