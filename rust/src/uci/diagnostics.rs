//! The commands of the fork: `searchtrace`, `dump` and `dumpline` (see the
//! README of `tests/differential`).

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};

use super::{is_c_space, path_from_bytes, Tokens, UciEngine};
use crate::dump::{LineDumper, PositionDumper};
use crate::searchtrace::SearchTraceWindow;

impl UciEngine {
    /// `searchtrace <file> [events <search>|all <from> <to>] [counts]`.
    pub(super) fn search_trace<'a>(&mut self, mut tokens: impl Iterator<Item = &'a [u8]>) {
        let filename = tokens.next().unwrap_or(b"").to_vec();
        let mut window = SearchTraceWindow::default();
        let mut valid = true;

        while valid {
            let Some(token) = tokens.next() else { break };
            if token == b"counts" {
                window.counts = true;
            } else if token == b"events" {
                let which = tokens.next();
                let from = tokens.next().and_then(|t| std::str::from_utf8(t).ok()?.parse::<u64>().ok());
                let to = tokens.next().and_then(|t| std::str::from_utf8(t).ok()?.parse::<u64>().ok());
                match (which, from, to) {
                    (Some(w), Some(f), Some(t)) if f < t => {
                        window.from = f;
                        window.to = t;
                        if w == b"all" {
                            window.search = -1;
                        } else if w.is_empty() || !w.iter().all(|c| c.is_ascii_digit()) {
                            valid = false;
                        } else {
                            window.search = std::str::from_utf8(w).ok().and_then(|s| s.parse().ok()).unwrap_or(0);
                            if window.search < 1 {
                                valid = false;
                            }
                        }
                    }
                    _ => valid = false,
                }
            } else {
                valid = false;
            }
        }

        if !valid {
            self.terminate_on_critical_error(b"Usage: searchtrace <file> [events <search>|all <from> <to>] [counts]");
        }

        if filename.is_empty() || !self.engine.search_trace(&filename, window) {
            let mut msg = b"Unable to read file ".to_vec();
            msg.extend_from_slice(&filename);
            self.terminate_on_critical_error(&msg);
        }
    }

    /// `dump`: the current position. `dump <file>`: each position of a file
    /// of FENs, one per line, blank lines skipped, streamed.
    pub(super) fn dump(&mut self, filename: Option<&[u8]>) {
        // C++ opens the file before it verifies the network
        let file = filename.map(|f| (f, File::open(path_from_bytes(f))));
        if let Some((filename, Err(_))) = &file {
            let mut msg = b"Unable to open file ".to_vec();
            msg.extend_from_slice(filename);
            self.terminate_on_critical_error(&msg);
        }

        let network = self.engine.verify_network();
        let chess960 = self.engine.chess960();
        let mut dumper = PositionDumper::new(&network);
        let mut buf = Vec::with_capacity(8192);

        let Some((_, Ok(file))) = file else {
            dumper.dump(self.engine.pos.fen().as_bytes(), chess960, &mut buf);
            buf.push(b'\n');
            crate::io::write_out(&buf);
            return;
        };

        let mut out = io::BufWriter::with_capacity(1 << 16, crate::io::Out);
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            // getline() drops the newline only
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if line.iter().all(|&c| matches!(c, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r')) {
                continue;
            }
            buf.clear();
            dumper.dump(&line, chess960, &mut buf);
            buf.push(b'\n');
            if out.write_all(&buf).is_err() {
                break;
            }
        }
        let _ = out.flush();
    }

    /// `dumpline startpos|fen ... moves ...`: the given line of play.
    /// `dumpline <file>`: each line of a file, one per line, blank lines
    /// skipped, streamed.
    pub(super) fn dump_line(&mut self, rest: &[u8]) {
        let first = Tokens { rest }.next().unwrap_or(b"");
        let mut buf = Vec::with_capacity(1 << 16);
        let chess960 = self.engine.chess960();

        if first.is_empty() || first == b"startpos" || first == b"fen" {
            let network = self.engine.verify_network();
            let mut dumper = LineDumper::new(&network);
            dumper.dump(rest, chess960, &mut buf);
            crate::io::write_out(&buf);
            return;
        }

        let Ok(file) = File::open(path_from_bytes(first)) else {
            let mut msg = b"Unable to read file ".to_vec();
            msg.extend_from_slice(first);
            self.terminate_on_critical_error(&msg);
        };

        let network = self.engine.verify_network();
        let mut dumper = LineDumper::new(&network);
        let mut out = io::BufWriter::with_capacity(1 << 16, crate::io::Out);
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut read_error = false;
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Err(_) => {
                    read_error = true;
                    break;
                }
                Ok(_) => {}
            }
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if line.iter().all(|&c| is_c_space(c)) {
                continue;
            }
            buf.clear();
            dumper.dump(&line, chess960, &mut buf);
            if out.write_all(&buf).is_err() {
                break;
            }
        }
        let _ = out.flush();
        drop(out);
        // A read error must not pass for the end of the file
        if read_error {
            let mut msg = b"Unable to read file ".to_vec();
            msg.extend_from_slice(first);
            self.terminate_on_critical_error(&msg);
        }
    }
}
