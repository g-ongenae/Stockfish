//! Port of `src/uci.{h,cpp}`: the command loop, the parsing of `go`, the
//! output of a search (`info` lines with their score formatting, `bestmove`),
//! `bench`, `speedtest`, the commands for debugging (`d`, `eval`, `flip`,
//! `compiler`, `export_net`), and those of the fork (`dump`, `dumpline`,
//! `searchtrace`). Everything is printed through `io.rs` (the log of `Debug
//! Log File`).
//!
//! This file keeps the command loop and the parsing of the protocol;
//! `bench` (with `go perft` and `speedtest`) is in `uci/bench.rs`, the
//! commands of the fork in `uci/diagnostics.rs`, and the output of a search
//! in `uci/output.rs`.

use std::io::{self, BufRead};

use crate::engine::Engine;
use crate::movegen::MoveList;
use crate::position::{square_to_string, Position};
use crate::search::LimitsType;
use crate::sync_println;
use crate::timeman::now;
use crate::types::*;

mod bench;
mod diagnostics;
mod output;

pub use output::{
    format_score, on_bestmove, on_iter, on_update_full, on_update_no_moves, print_info_string, to_cp, wdl,
};

pub const START_FEN: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";

/// `UCIEngine::move()`: castling is `e1g1` in standard chess and king takes
/// rook in Chess960.
pub fn move_to_string(m: Move, chess960: bool) -> String {
    if m == Move::none() {
        return "(none)".to_string();
    }
    if m == Move::null() {
        return "0000".to_string();
    }

    let from = m.from_sq();
    let mut to = m.to_sq();

    if m.type_of() == CASTLING && !chess960 {
        to = make_square(if to > from { FILE_G } else { FILE_C }, rank_of(from));
    }

    let mut s = square_to_string(from);
    s += &square_to_string(to);

    if m.type_of() == PROMOTION {
        s.push(b" pnbrqk"[m.promotion_type() as usize] as char);
    }
    s
}

/// `UCIEngine::to_move()`: the legal move with this UCI notation, or none.
pub fn to_move(pos: &Position, s: &[u8]) -> Move {
    let s = s.to_ascii_lowercase();
    for &m in &MoveList::legal(pos) {
        if s == move_to_string(m, pos.is_chess960()).as_bytes() {
            return m;
        }
    }
    Move::none()
}

pub fn is_c_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r')
}

/// `is >> n` for an int, applied to the start of a token: an optional sign
/// and the longest run of digits. Returns the value and the rest of the token,
/// which the stream would read as the next token, or None if C++ would fail
/// (no digits, or out of the range of int).
fn parse_int_prefix(t: &[u8]) -> Option<(i32, &[u8])> {
    let (v, rest) = parse_i64_prefix(t)?;
    Some((i32::try_from(v).ok()?, rest))
}

/// The same for a 64-bit integer (`TimePoint`).
fn parse_i64_prefix(t: &[u8]) -> Option<(i64, &[u8])> {
    let sign_len = (t.first() == Some(&b'+') || t.first() == Some(&b'-')) as usize;
    let digits = t[sign_len..].iter().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let end = sign_len + digits;
    let v: i64 = std::str::from_utf8(&t[..end]).ok()?.parse().ok()?;
    Some((v, &t[end..]))
}

/// The same for an unsigned 64-bit integer: `strtoull` accepts a sign, and
/// negates in unsigned arithmetic.
fn parse_u64_prefix(t: &[u8]) -> Option<(u64, &[u8])> {
    let neg = t.first() == Some(&b'-');
    let sign_len = (neg || t.first() == Some(&b'+')) as usize;
    let digits = t[sign_len..].iter().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let end = sign_len + digits;
    let v: u64 = std::str::from_utf8(&t[sign_len..end]).ok()?.parse().ok()?;
    Some((if neg { v.wrapping_neg() } else { v }, &t[end..]))
}

/// Successive `is >> n` of `i64` on the arguments of a command: the
/// numeric prefix of a token, the rest of the token read next; a failure
/// (no digits, out of range) fails every later read too, as the stream's
/// failbit does.
pub struct IntReader<'a> {
    args: std::slice::Iter<'a, &'a [u8]>,
    pending: Option<&'a [u8]>,
    failed: bool,
}

impl<'a> IntReader<'a> {
    pub fn new(args: &'a [&'a [u8]]) -> IntReader<'a> {
        IntReader { args: args.iter(), pending: None, failed: false }
    }

    pub fn next_i64(&mut self) -> Option<i64> {
        if self.failed {
            return None;
        }
        let t = match self.pending.take() {
            Some(t) => t,
            None => match self.args.next() {
                Some(t) => *t,
                None => {
                    self.failed = true;
                    return None;
                }
            },
        };
        match parse_i64_prefix(t) {
            Some((v, rest)) => {
                if !rest.is_empty() {
                    self.pending = Some(rest);
                }
                Some(v)
            }
            None => {
                self.failed = true;
                None
            }
        }
    }
}

/// A double as `std::ostream` prints it by default (`%g`, 6 significant
/// digits, trailing zeros removed).
pub fn format_g6(v: f64) -> String {
    if v == 0.0 {
        return "0".to_string();
    }
    // the exponent of the value rounded to 6 significant digits
    let e = format!("{v:.5e}");
    let (mantissa, exp) = e.split_once('e').unwrap();
    let x: i32 = exp.parse().unwrap();
    let strip = |s: String| -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s
        }
    };
    if (-4..6).contains(&x) {
        strip(format!("{v:.prec$}", prec = (5 - x) as usize))
    } else {
        let m = strip(mantissa.to_string());
        format!("{m}e{}{:02}", if x < 0 { '-' } else { '+' }, x.abs())
    }
}

/// The whitespace separated tokens of a command, as `is >> token` reads them.
/// Commands are kept as bytes, as in C++, so that a byte which is not UTF-8
/// reaches the FEN parser and the file system unchanged.
struct Tokens<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Tokens<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let start = self.rest.iter().position(|&c| !is_c_space(c))?;
        let rest = &self.rest[start..];
        let len = rest.iter().position(|&c| is_c_space(c)).unwrap_or(rest.len());
        self.rest = &rest[len..];
        Some(&rest[..len])
    }
}

pub struct UciEngine {
    engine: Engine,
    current_cmd: Vec<u8>,
}

impl Default for UciEngine {
    fn default() -> Self {
        UciEngine::new()
    }
}

impl UciEngine {
    pub fn new() -> UciEngine {
        UciEngine { engine: Engine::new(), current_cmd: Vec::new() }
    }

    fn terminate_on_critical_error(&self, message: &[u8]) -> ! {
        let mut out = b"info string CRITICAL ERROR: Command `".to_vec();
        out.extend_from_slice(&self.current_cmd);
        out.extend_from_slice(b"` failed. Reason: ");
        out.extend_from_slice(message);
        out.extend_from_slice(b"\n\n");
        crate::io::write_out(&out);
        std::process::exit(1);
    }

    /// Reads commands from the command line (one shot) or from stdin.
    pub fn run(&mut self, args: &[std::ffi::OsString]) {
        if !args.is_empty() {
            let mut cmd = Vec::new();
            for a in args {
                cmd.extend_from_slice(os_bytes(a).as_ref());
                cmd.push(b' ');
            }
            self.execute(&cmd);
            self.engine.wait_for_search_finished();
            return;
        }

        let stdin = io::stdin();
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = read_line_logged(&mut stdin.lock(), &mut line);
            if n == 0 {
                line.extend_from_slice(b"quit");
            } else if line.last() == Some(&b'\n') {
                line.pop();
                // a C++ build on Windows reads stdin in text mode: CRLF is LF
                if cfg!(windows) && line.last() == Some(&b'\r') {
                    line.pop();
                }
            }
            if !self.execute(&line) {
                break;
            }
        }
        self.engine.wait_for_search_finished();
    }

    /// Executes one command, returns false on `quit`.
    pub fn execute(&mut self, cmd: &[u8]) -> bool {
        self.current_cmd = cmd.to_vec();
        let mut tokens = Tokens { rest: cmd };
        let token = tokens.next().unwrap_or(b"");

        match token {
            b"quit" | b"stop" => {
                self.engine.stop();
                return token != b"quit";
            }
            // The GUI sends 'ponderhit' to tell that the user has played the
            // expected move. So, 'ponderhit' is sent if pondering was done on
            // the same move that the user has played. The search should
            // continue, but should also switch from pondering to the normal
            // search.
            b"ponderhit" => self.engine.set_ponderhit(false),
            b"uci" => {
                sync_println!("id name {}\n{}", crate::misc::engine_info(true), self.engine.options.uci_list());
                sync_println!("uciok");
            }
            b"isready" => {
                // the network, if none is loaded yet (see preload_network())
                self.engine.preload_network();
                sync_println!("readyok");
            }
            b"ucinewgame" => self.engine.search_clear(),
            b"setoption" => self.setoption(tokens),
            b"position" => self.position(tokens),
            b"go" => {
                // send info strings after the go command is sent for old
                // GUIs and python-chess
                print_info_string(&self.engine.numa_config_information_as_string());
                print_info_string(&self.engine.thread_allocation_information_as_string());
                self.go(tokens)
            }
            b"bench" => self.bench(tokens),
            b"speedtest" => self.benchmark(tokens),
            b"dump" => self.dump(tokens.next()),
            b"dumpline" => {
                // std::getline(args >> std::ws, rest)
                let start = tokens.rest.iter().position(|&c| !is_c_space(c)).unwrap_or(tokens.rest.len());
                self.dump_line(&tokens.rest[start..]);
            }
            b"searchtrace" => self.search_trace(tokens),
            // Add custom non-UCI commands, mainly for debugging purposes.
            b"flip" => {
                if let Err(e) = self.engine.pos.flip() {
                    self.terminate_on_critical_error(e.what());
                }
            }
            b"d" => sync_println!("{}", self.engine.visualize()),
            b"eval" => self.engine.trace_eval(),
            b"compiler" => sync_println!("{}", crate::misc::compiler_info()),
            b"export_net" => self.engine.save_network(tokens.next()),
            b"--help" | b"help" | b"--license" | b"license" => sync_println!(
                "\nStockfish is a powerful chess engine for playing and analyzing.\
                 \nIt is released as free software licensed under the GNU GPLv3 License.\
                 \nStockfish is normally used with a graphical user interface (GUI) and implements\
                 \nthe Universal Chess Interface (UCI) protocol to communicate with a GUI, an API, etc.\
                 \nFor any further information, visit https://github.com/official-stockfish/Stockfish#readme\
                 \nor read the corresponding README.md and Copying.txt files distributed along with this program.\n"
            ),
            b"" => {}
            t if t[0] == b'#' => {}
            _ => {
                let mut out = b"Unknown command: '".to_vec();
                out.extend_from_slice(cmd);
                out.extend_from_slice(b"'. Type help for more information.\n");
                crate::io::write_out(&out);
            }
        }
        true
    }

    fn setoption<'a>(&mut self, mut tokens: impl Iterator<Item = &'a [u8]>) {
        self.engine.wait_for_search_finished();
        tokens.next(); // Consume the "name" token
        let mut name = Vec::new();
        let mut value = Vec::new();
        for t in tokens.by_ref() {
            if t == b"value" {
                break;
            }
            if !name.is_empty() {
                name.push(b' ');
            }
            name.extend_from_slice(t);
        }
        for t in tokens {
            if !value.is_empty() {
                value.push(b' ');
            }
            value.extend_from_slice(t);
        }
        let name = String::from_utf8_lossy(&name).into_owned();
        let value = String::from_utf8_lossy(&value).into_owned();
        if let Some(info) = self.engine.setoption(&name, &value) {
            print_info_string(&info);
        }
    }

    fn position<'a>(&mut self, mut tokens: impl Iterator<Item = &'a [u8]>) {
        let mut fen = Vec::new();
        match tokens.next() {
            Some(b"startpos") => {
                fen.extend_from_slice(START_FEN.as_bytes());
                tokens.next(); // Consume the "moves" token, if any
            }
            Some(b"fen") => {
                for t in tokens.by_ref() {
                    if t == b"moves" {
                        break;
                    }
                    fen.extend_from_slice(t);
                    fen.push(b' ');
                }
            }
            _ => return,
        }

        let moves: Vec<&[u8]> = tokens.collect();
        if let Err(e) = self.engine.set_position(&fen, &moves) {
            self.terminate_on_critical_error(e.what());
        }
    }

    /// `parse_limits()`: the arguments of `go`. A numeric argument is read
    /// as `is >> n` reads it: its numeric prefix, the rest of the token being
    /// read as the next token; a failure ends the program.
    fn parse_limits<'a>(&self, mut tokens: impl Iterator<Item = &'a [u8]>) -> LimitsType {
        let mut limits = LimitsType { start_time: now(), ..LimitsType::default() }; // The search starts as early as possible

        let mut pending: Option<&[u8]> = None;
        while let Some(t) = pending.take().or_else(|| tokens.next()) {
            if t == b"searchmoves" {
                // Needs to be the last command on the line
                for m in tokens.by_ref() {
                    limits.searchmoves.push(String::from_utf8_lossy(&m.to_ascii_lowercase()).into_owned());
                }
                break;
            }

            macro_rules! read {
                ($parse:ident, $field:expr) => {{
                    match tokens.next().and_then($parse) {
                        Some((v, rest)) => {
                            $field = v;
                            if !rest.is_empty() {
                                pending = Some(rest);
                            }
                        }
                        None => {
                            let mut msg = b"Invalid argument for '".to_vec();
                            msg.extend_from_slice(t);
                            msg.push(b'\'');
                            self.terminate_on_critical_error(&msg);
                        }
                    }
                }};
            }

            match t {
                b"wtime" => read!(parse_i64_prefix, limits.time[WHITE as usize]),
                b"btime" => read!(parse_i64_prefix, limits.time[BLACK as usize]),
                b"winc" => read!(parse_i64_prefix, limits.inc[WHITE as usize]),
                b"binc" => read!(parse_i64_prefix, limits.inc[BLACK as usize]),
                b"movestogo" => read!(parse_int_prefix, limits.movestogo),
                b"depth" => read!(parse_int_prefix, limits.depth),
                b"nodes" => read!(parse_u64_prefix, limits.nodes),
                b"movetime" => read!(parse_i64_prefix, limits.movetime),
                b"mate" => read!(parse_int_prefix, limits.mate),
                b"perft" => read!(parse_int_prefix, limits.perft),
                b"infinite" => limits.infinite = 1,
                b"ponder" => limits.ponder_mode = true,
                _ => {}
            }
        }

        // Sanitize negative time values, zero for stm means no TM
        for t in limits.time.iter_mut().chain(std::iter::once(&mut limits.movetime)) {
            if *t < 0 {
                *t = 1;
            }
        }

        limits
    }

    fn go<'a>(&mut self, tokens: impl Iterator<Item = &'a [u8]>) {
        let limits = self.parse_limits(tokens);

        if limits.perft != 0 {
            self.perft(limits.perft);
        } else {
            self.engine.go(limits);
        }
    }
}

/// `getline()` through C++'s logging `Tie`: the bytes of a line are logged
/// as they are consumed, those already available before the rest arrives
/// (a partial line is in the log before what the engine prints while it
/// waits for the rest), the new line included. Returns the bytes read, 0 at
/// the end of the input.
fn read_line_logged(input: &mut impl BufRead, line: &mut Vec<u8>) -> usize {
    let mut n = 0;
    loop {
        let (done, used) = match input.fill_buf() {
            Ok([]) | Err(_) => return n,
            Ok(buf) => {
                let (done, used) = match buf.iter().position(|&c| c == b'\n') {
                    Some(i) => (true, i + 1),
                    None => (false, buf.len()),
                };
                crate::io::log_input(&buf[..used]);
                line.extend_from_slice(&buf[..used]);
                (done, used)
            }
        };
        input.consume(used);
        n += used;
        if done {
            return n;
        }
    }
}

/// A command line argument as bytes, unchanged on Unix.
fn os_bytes(s: &std::ffi::OsStr) -> std::borrow::Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::borrow::Cow::Borrowed(s.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::borrow::Cow::Owned(s.to_string_lossy().into_owned().into_bytes())
    }
}

/// A file name given as bytes, unchanged on Unix.
pub fn path_from_bytes(b: &[u8]) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b))
    }
    #[cfg(not(unix))]
    {
        std::path::PathBuf::from(String::from_utf8_lossy(b).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_prefix_like_istream() {
        assert_eq!(parse_int_prefix(b"5"), Some((5, &b""[..])));
        assert_eq!(parse_int_prefix(b"1x"), Some((1, &b"x"[..])));
        assert_eq!(parse_int_prefix(b"+3"), Some((3, &b""[..])));
        assert_eq!(parse_int_prefix(b"-2"), Some((-2, &b""[..])));
        assert_eq!(parse_int_prefix(b"x1"), None);
        assert_eq!(parse_int_prefix(b"99999999999"), None);
    }

    #[test]
    fn tokens_keep_bytes() {
        let t: Vec<&[u8]> = Tokens { rest: b"  position fen 4k3/8/8/8/8/8/8/4K2\xFF\tw\x0b- " }.collect();
        assert_eq!(t.len(), 5);
        let raw: &[u8] = b"a \xff\xfe b";
        let t: Vec<&[u8]> = Tokens { rest: raw }.collect();
        assert_eq!(t, vec![&b"a"[..], &b"\xff\xfe"[..], &b"b"[..]]);
    }
}
