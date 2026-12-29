use axile_trace::Reader;
use std::{env, fs::File, io, path::Path, thread, time::Duration};
fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args
        .first()
        .is_some_and(|arg| arg == "--decode" || arg == "--share")
    {
        return interpret(&args);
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
    loop {
        let stopping = rest.first().is_none_or(|path| Path::new(path).exists());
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

fn interpret(args: &[std::ffi::OsString]) -> io::Result<()> {
    use axile_trace::decoder::{Decoder, Module, Report};
    let [mode, map, files @ ..] = args else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let mut maps = Vec::<Module>::new();
    if map != "-" {
        let path = Path::new(map);
        if path.is_dir() {
            for entry in std::fs::read_dir(path)? {
                let path = entry?.path();
                if path.extension().is_some_and(|e| e == "json") {
                    maps.push(serde_json::from_slice(&std::fs::read(path)?)?);
                }
            }
        } else {
            maps.push(serde_json::from_slice(&std::fs::read(path)?)?);
        }
    }
    let mut report = if mode == "--share" {
        let [file] = files else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let mut report = Report::parse(&std::fs::read_to_string(file)?)?;
        report.explain(&maps);
        report
    } else {
        if files.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut decoder = Decoder::default();
        for file in files {
            if decoder.push(&std::fs::read(file)?, "").is_err() {
                // Only fully validated pages remain, followed by an explicit gap.
                break;
            }
        }
        decoder.finish("", &maps)
    };
    let tracebacks = report.python_tracebacks();
    print!("{}", report.text());
    for traceback in tracebacks {
        eprint!("{traceback}");
    }
    if mode == "--share" {
        for (i, row) in report.records.iter().enumerate() {
            let source = if row.source.is_empty() {
                "无法定位，缺少匹配版本或字段不符"
            } else {
                &row.source
            };
            println!("#{} {}/{} {}", i + 1, row.build, row.site, source);
        }
    }
    Ok(())
}
