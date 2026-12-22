use axile_trace::Reader;
use std::{env, fs::File, io, path::Path, thread, time::Duration};
fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [op, map, file] = args.as_slice() {
        if op == "--decode" {
            return axile_trace::decode(
                &std::fs::read(file)?,
                &std::fs::read_to_string(map)?,
                io::stdout().lock(),
            );
        }
    }
    let [input, output, rest @ ..] = args.as_slice() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "trace-reader RING OUT [STOP]",
        ));
    };
    let mut reader = Reader::open(input)?;
    let mut file = File::create_new(output)?;
    io::Write::write_all(&mut file, axile_trace::MAGIC)?;
    let mut last = 0;
    loop {
        let stopping = rest.first().is_none_or(|path| Path::new(path).exists());
        let location = reader.location();
        if location != last {
            eprintln!("location={location}");
            last = location;
        }
        let n = reader.drain(&mut file)?;
        if stopping {
            break;
        }
        if n == 0 {
            thread::sleep(Duration::from_millis(1))
        }
    }
    file.sync_data()
}
