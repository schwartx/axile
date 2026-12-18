//! Fixed-format declaration discovery only: no Python import or evaluation.

mod context;
mod directory;
mod marker;
pub use directory::scan_directory;

pub fn block_backend() -> &'static str {
    marker::backend()
}

const MARKER: &[u8] = b"@register_algorithm";

#[derive(Debug, PartialEq, Eq)]
pub struct Algorithm {
    pub name: String,
    pub function: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Discovery {
    pub algorithms: Vec<Algorithm>,
    pub unsupported: bool,
}

fn identifier(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

// Skip a complete ordinary/raw/bytes quoted region, including triple quotes.
// shortcut: Python 3.12 f-string expression grammar is not implemented; validate
// that grammar separately before promoting this experiment to a production scanner.
#[inline(always)]
fn quoted(b: &[u8], start: usize) -> Option<usize> {
    let quote = b[start];
    let triple = b.get(start..start + 3) == Some(&[quote, quote, quote]);
    let width = if triple { 3 } else { 1 };
    let mut i = start + width;
    let class = match (quote, triple) {
        (b'\'', false) => &context::SINGLE,
        (b'"', false) => &context::DOUBLE,
        (b'\'', true) => &context::TRIPLE_SINGLE,
        _ => &context::TRIPLE_DOUBLE,
    };
    while i < b.len() {
        i = context::next(b, i, b.len(), class);
        if i == b.len() {
            return None;
        }
        match b[i] {
            b'\\' => i = (i + 2).min(b.len()),
            q if q == quote => {
                if !triple || b.get(i..i + 3) == Some(&[quote, quote, quote]) {
                    return Some(i + width);
                }
                i += 1;
            }
            b'\n' | b'\r' if !triple => return None,
            _ => i += 1,
        }
    }
    None
}

fn whitespace(b: &[u8], mut i: usize) -> usize {
    loop {
        while b.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        if b.get(i) != Some(&b'#') {
            return i;
        }
        i = context::next(b, i, b.len(), &context::COMMENT);
    }
}

fn literal_name(b: &[u8], mut i: usize) -> Result<(String, usize), ()> {
    i = whitespace(b, i);
    if !matches!(b.get(i), Some(b'\'' | b'"')) {
        return Err(());
    }
    let start = i + 1;
    let quote = b[i];
    i = start;
    while i < b.len() && b[i] != quote {
        if matches!(b[i], b'\\' | b'\n' | b'\r') {
            return Err(());
        }
        i += 1;
    }
    if i == b.len() || i == start {
        return Err(());
    }
    let name = std::str::from_utf8(&b[start..i])
        .map_err(|_| ())?
        .to_owned();
    i = whitespace(b, i + 1);
    if !matches!(b.get(i), Some(b',' | b')')) {
        return Err(());
    }
    Ok((name, i))
}

fn registration(b: &[u8], offset: usize) -> Result<Option<(String, usize)>, ()> {
    let after = offset + MARKER.len();
    if b.get(after).is_some_and(|v| identifier(*v)) {
        return Ok(None);
    }
    let mut i = after;
    while b.get(i).is_some_and(|v| *v == b' ' || *v == b'\t') {
        i += 1;
    }
    if b.get(i) != Some(&b'(') {
        return Err(());
    }
    let (name, mut i) = literal_name(b, i + 1).unwrap_or_else(|_| (String::new(), i + 1));
    let mut depth = 1usize;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => i = quoted(b, i).ok_or(())?,
            b'#' => i = context::next(b, i, b.len(), &context::COMMENT),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Ok(Some((name, i)));
                }
            }
            _ => i += 1,
        }
    }
    Err(())
}

struct Scanner<'a> {
    bytes: &'a [u8],
    pos: usize,
    bol: bool,
    depth: usize,
    pending: Vec<String>,
    result: Discovery,
}

impl<'a> Scanner<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            bytes: source.as_bytes(),
            pos: 0,
            bol: true,
            depth: 0,
            pending: Vec::new(),
            result: Discovery::default(),
        }
    }

    fn bind_function(&mut self, mut i: usize) {
        let b = self.bytes;
        if !b[i..].starts_with(b"async") || !matches!(b.get(i + 5), Some(b' ' | b'\t')) {
            self.pending.clear();
            return;
        }
        i += 5;
        while matches!(b.get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        if b[i..].starts_with(b"def") && b.get(i + 3).is_some_and(|v| *v == b' ' || *v == b'\t') {
            let mut j = i + 3;
            while b.get(j).is_some_and(|v| *v == b' ' || *v == b'\t') {
                j += 1;
            }
            let start = j;
            if b.get(j)
                .is_some_and(|v| v.is_ascii_alphabetic() || *v == b'_')
            {
                while b.get(j).is_some_and(|v| identifier(*v)) {
                    j += 1;
                }
                let end = j;
                while b.get(j).is_some_and(|v| *v == b' ' || *v == b'\t') {
                    j += 1;
                }
                if b.get(j) == Some(&b'(') {
                    for name in self.pending.drain(..) {
                        self.result.algorithms.push(Algorithm {
                            name,
                            function: std::str::from_utf8(&b[start..end]).unwrap().to_owned(),
                        });
                    }
                }
            }
        }
        self.pending.clear();
    }

    #[inline(always)]
    fn declaration(&mut self, discover: bool) -> bool {
        let i = self.pos;
        let b = self.bytes;
        let c = b[i];
        if !self.bol || self.depth != 0 || matches!(c, b'\n' | b'\r' | b' ' | b'\t' | b'#') {
            return false;
        }
        if c == b'@' {
            if discover && b[i..].starts_with(MARKER) {
                match registration(b, i) {
                    Ok(Some((name, end))) => {
                        self.pending.push(name);
                        self.pos = end;
                        self.bol = false;
                        return true;
                    }
                    Err(()) => self.result.unsupported = true,
                    Ok(None) => (),
                }
            }
        } else if !self.pending.is_empty() {
            self.bind_function(i);
        }
        false
    }

    #[inline(always)]
    fn step(&mut self, discover: bool) {
        if self.declaration(discover) {
            return;
        }
        let i = self.pos;
        let b = self.bytes;
        let c = b[i];
        match c {
            b'\n' => {
                self.pos += 1;
                self.bol = true;
            }
            b'\r' => self.pos += 1,
            b'#' => {
                self.pos = context::next(b, self.pos, b.len(), &context::COMMENT);
            }
            b'\'' | b'"' => {
                self.pos = quoted(b, i).unwrap_or(b.len());
                self.bol = false;
            }
            b'\\' if b.get(i + 1) == Some(&b'\n') => {
                self.pos += 2;
                self.bol = false;
            }
            b'\\' if b.get(i + 1..i + 3) == Some(b"\r\n") => {
                self.pos += 3;
                self.bol = false;
            }
            b'(' | b'[' | b'{' => {
                self.depth += 1;
                self.pos += 1;
                self.bol = false;
            }
            b')' | b']' | b'}' => {
                self.depth = self.depth.saturating_sub(1);
                self.pos += 1;
                self.bol = false;
            }
            _ => {
                self.pos += 1;
                self.bol = false;
            }
        }
    }

    #[inline(always)]
    fn advance(&mut self, target: usize) {
        while self.pos < target && self.pos < self.bytes.len() {
            // Ordinary bytes cannot change lexical context between line starts.
            // Keep this hot loop independent of the larger transition handler.
            if !self.bol {
                self.pos = context::next(self.bytes, self.pos, target, &context::CODE);
                if self.pos == target {
                    break;
                }
            }
            self.step(false);
        }
    }

    fn candidate(&mut self, offset: usize) {
        self.advance(offset);
        if self.pos == offset {
            self.step(true);
        }
    }

    fn finish(mut self) -> Discovery {
        // Once there is no pending declaration, no remaining context is needed:
        // the external locator already established that no markers remain.
        while self.pos < self.bytes.len() && !self.pending.is_empty() {
            self.step(false);
        }
        self.result
    }
}

pub fn discover(source: &str) -> Discovery {
    let mut scanner = Scanner::new(source);
    let mut cursor = 0;
    while let Some(offset) = marker::next(source.as_bytes(), cursor) {
        scanner.candidate(offset);
        cursor = scanner.pos.max(offset + MARKER.len());
    }
    scanner.finish()
}
