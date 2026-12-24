use axile_trace::Reader;
use std::{env, fs::File, io, path::Path, thread, time::Duration};
fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "--decode") {
        let [_, map, files @ ..] = args.as_slice() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        if files.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut map = if map == "-" {
            String::new()
        } else {
            std::fs::read_to_string(map)?
        };
        let mut files = files;
        while let [flag, extra, rest @ ..] = files {
            if flag != "--map" {
                break;
            }
            if !map.is_empty() && !map.ends_with('\n') {
                map.push('\n');
            }
            map.push_str(&std::fs::read_to_string(extra)?);
            files = rest;
        }
        if files.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut bindings = axile_trace::Bindings::default();
        for file in files {
            bindings.scan(&std::fs::read(file)?)?;
        }
        let mut out = io::stdout().lock();
        for file in files {
            bindings.decode(&std::fs::read(file)?, &map, &mut out)?;
        }
        return Ok(());
    }
    let [input, output, rest @ ..] = args.as_slice() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "trace-reader RING OUT [STOP]",
        ));
    };
    let mut reader = Reader::open(input)?;
    let mut file = File::create_new(output)?;
    io::Write::write_all(&mut file, reader.magic())?;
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
