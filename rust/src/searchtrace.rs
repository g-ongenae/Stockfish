//! Port of `src/searchtrace.{h,cpp}`: the search trace, which records what a
//! single-threaded search does, node by node, as a stream of events, so that
//! the port can be compared with the C++ search decision by decision. See
//! "The search trace" in `tests/differential/README.md` for the format.
//!
//! # How the port carries the trace
//!
//! C++ builds a second binary, `stockfish-trace`, with `SEARCH_TRACE`
//! defined; in the default binary the hooks are empty statements. The port
//! has one binary and two instances of the search: the search functions take
//! a `const TRACE: bool`, every hook is `if TRACE { ... }` (the `trace!`
//! macro), and the default search is the instance with `TRACE = false`, in
//! which the compiler removes the hooks entirely. `searchtrace` runs the
//! instance with `TRACE = true`, whose hooks test that a tracer is set (as
//! the C++ ones test a pointer). So the default search pays nothing for the
//! trace but code size, and both instances run the same code otherwise:
//! `bench` gives the same signature with either (see README.md for the
//! measurements).
//!
//! The events are formatted exactly as in C++ (the digest is over their
//! bytes), and emitted at the same points of the search, in the same order.

use std::collections::BTreeMap;
use std::io::Write;

use crate::tt::*;
use crate::types::*;
use crate::uci;

/// `TRACE(call)` of C++: emits an event when tracing. `$T` is the
/// `const TRACE: bool` of the search function; with `false` the whole
/// statement is removed at compile time. The arguments must not borrow the
/// worker as a whole (they may read its fields).
#[macro_export]
macro_rules! trace {
    ($w:expr, $T:ident, $method:ident ( $($arg:expr),* $(,)? )) => {
        if $T {
            if let Some(t) = $w.tracer.as_deref_mut() {
                t.$method($($arg),*);
            }
        }
    };
}

/// The digest of the event stream and of the state left behind by a search:
/// 64-bit FNV-1a, over bytes for the events and over 64-bit words for the
/// tables.
#[derive(Clone, Copy)]
pub struct TraceDigest {
    pub value: u64,
}

impl Default for TraceDigest {
    fn default() -> Self {
        Self::new()
    }
}

impl TraceDigest {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;

    pub const fn new() -> TraceDigest {
        TraceDigest { value: Self::OFFSET }
    }

    #[inline]
    pub fn bytes(&mut self, data: &[u8]) {
        for &b in data {
            self.value = (self.value ^ b as u64).wrapping_mul(Self::PRIME);
        }
    }

    #[inline]
    pub fn word(&mut self, w: u64) {
        self.value = (self.value ^ w).wrapping_mul(Self::PRIME);
    }
}

/// The events of one search of each session to print, from the 'events'
/// argument of the 'searchtrace' command: those of index [from, to) of search
/// number 'search' of each session (counted from 1, 0 for none, -1 for all).
#[derive(Clone, Copy, Default)]
pub struct SearchTraceWindow {
    pub search: i32,
    pub from: u64,
    pub to: u64,
    /// print the number of events of each kind at the end
    pub counts: bool,
}

/// One iteration of iterative deepening, as recorded at its end.
pub struct TraceIteration {
    pub depth: i32,
    pub sel_depth: i32,
    pub completed: bool,
    pub score: Value,
    pub uci_score: Value,
    pub bound: &'static str,
    pub nodes: u64,
    pub pv: Vec<Move>,
}

struct Frame {
    entry: String,
    mv: String,
    call: String,
}

fn hex64(v: u64) -> String {
    format!("{v:016X}")
}

fn bound_name(b: Bound) -> &'static str {
    match b {
        BOUND_EXACT => "exact",
        BOUND_LOWER => "lower",
        BOUND_UPPER => "upper",
        _ => "none",
    }
}

const PIECE_TO_CHAR: &[u8] = b" PNBRQK  pnbrqk";

/// `SearchTracer`: receives the events of a search. Each event is formatted
/// as one line of text, a name followed by key=value fields, and fed to a
/// running digest; a checkpoint of the digest is kept every 'interval'
/// events. The events whose index lies in a given window are also printed,
/// preceded by the nodes open at the start of the window.
pub struct SearchTracer {
    chess960: bool,
    interval: u64,
    count: u64,
    running: TraceDigest,
    saved: Vec<u64>,
    line: String,

    // Printing of a window of events, with the stack of open nodes as context
    out: bool,
    window_from: u64,
    window_to: u64,
    frames: Vec<Frame>,
    last: String,

    counting: bool,
    kind_counts: BTreeMap<String, u64>,

    pub iterations: Vec<TraceIteration>,
}

impl SearchTracer {
    pub fn new(chess960: bool, interval: u64) -> SearchTracer {
        SearchTracer {
            chess960,
            interval,
            count: 0,
            running: TraceDigest::new(),
            saved: Vec::new(),
            line: String::with_capacity(256),
            out: false,
            window_from: 0,
            window_to: 0,
            frames: Vec::new(),
            last: String::new(),
            counting: false,
            kind_counts: BTreeMap::new(),
            iterations: Vec::new(),
        }
    }

    /// Prints the events of index [from, to) of the next searches on stdout
    /// (`out` false for none).
    pub fn set_window(&mut self, from: u64, to: u64, out: bool) {
        self.window_from = from;
        self.window_to = to;
        self.out = out;
    }

    /// Counts the events by kind, for statistics on what a corpus covers.
    pub fn count_kinds(&mut self) {
        self.counting = true;
    }

    pub fn kinds(&self) -> &BTreeMap<String, u64> {
        &self.kind_counts
    }

    pub fn begin_search(&mut self) {
        self.count = 0;
        self.running = TraceDigest::new();
        self.saved.clear();
        self.frames.clear();
        self.last.clear();
        self.iterations.clear();
    }

    pub fn events(&self) -> u64 {
        self.count
    }

    pub fn digest(&self) -> u64 {
        self.running.value
    }

    pub fn checkpoints(&self) -> &[u64] {
        &self.saved
    }

    fn move_str(&self, m: Move) -> String {
        if m == Move::none() {
            "-".to_string()
        } else if m == Move::null() {
            "0000".to_string()
        } else {
            uci::move_to_string(m, self.chess960)
        }
    }

    // -----------------------------------------------------------------------
    // Formatting

    #[inline]
    fn begin(&mut self, name: &str) -> &mut Self {
        self.line.clear();
        self.line.push_str(name);
        self
    }

    #[inline]
    fn put(&mut self, key: &str, value: i64) -> &mut Self {
        use std::fmt::Write as _;
        self.line.push(' ');
        self.line.push_str(key);
        self.line.push('=');
        let _ = write!(self.line, "{value}");
        self
    }

    #[inline]
    fn put_move(&mut self, key: &str, m: Move) -> &mut Self {
        let s = self.move_str(m);
        self.put_str(key, &s)
    }

    #[inline]
    fn put_str(&mut self, key: &str, text: &str) -> &mut Self {
        self.line.push(' ');
        self.line.push_str(key);
        self.line.push('=');
        self.line.push_str(text);
        self
    }

    fn put_key(&mut self, key: &str, k: u64) -> &mut Self {
        let s = hex64(k);
        self.put_str(key, &s)
    }

    /// Feeds the line to the digest, keeps a checkpoint every 'interval'
    /// events, and prints the line if it lies in the window, preceded by the
    /// open nodes the first time.
    fn commit(&mut self, is_move: bool) {
        self.running.bytes(self.line.as_bytes());
        self.running.bytes(b"\n");

        // The kind of an event is its name, and for some the value of the
        // first field
        if self.counting {
            let line = &self.line;
            let end = line.find(' ').unwrap_or(line.len());
            let name = &line[..end];
            let kind = if name == "prune" || name == "immediate" || name == "pick" || name == "skip" {
                let field = match name {
                    "pick" => line.find(" stage=").unwrap_or(line.len()),
                    "skip" => line.find(" reason=").unwrap_or(line.len()),
                    _ => end,
                };
                let eq = line[field..].find('=').map(|i| i + field).unwrap_or(line.len());
                let stop = line[eq..].find(' ').map(|i| i + eq).unwrap_or(line.len());
                format!("{}:{}", name, &line[(eq + 1).min(line.len())..stop])
            } else {
                name.to_string()
            };
            *self.kind_counts.entry(kind).or_insert(0) += 1;
        }

        if self.out && self.count < self.window_to {
            let indexed = format!("{} {}", self.count, self.line);
            if self.count >= self.window_from {
                let mut o = Vec::new();
                if self.count == self.window_from {
                    for f in &self.frames {
                        for s in [&f.entry, &f.mv, &f.call] {
                            if !s.is_empty() {
                                let _ = writeln!(o, "context {s}");
                            }
                        }
                    }
                }
                let _ = writeln!(o, "{indexed}");
                crate::io::write_out(&o);
            }
            if is_move {
                if let Some(f) = self.frames.last_mut() {
                    f.mv = indexed.clone();
                }
            }
            self.last = indexed;
        }

        self.count += 1;
        if self.count % self.interval == 0 {
            self.saved.push(self.running.value);
        }
    }

    fn slot(&mut self, table: &TranspositionTable, writer: TTWriter) {
        use std::fmt::Write as _;
        let e = table.trace_entry(writer);
        let _ = write!(self.line, " slot={}:{}", e.cluster, e.slot);
        self.put_str("key21", &format!("{:06X}", e.key21))
            .put_move("move", e.data.mv)
            .put("value", e.data.value as i64)
            .put("eval", e.data.eval as i64)
            .put("depth", e.data.depth as i64)
            .put_str("bound", bound_name(e.data.bound))
            .put("pv", e.data.is_pv as i64)
            .put("generation", e.generation as i64);
    }
}

// ---------------------------------------------------------------------------
// Checkpoints

/// The number of events between two checkpoints of the digest kept by the
/// 'searchtrace' command.
pub const CHECKPOINT_INTERVAL: u64 = 4096;

mod events;
mod history;
mod session;
mod state;

pub use session::{json_string, parse_session, trim, TraceCommand};
pub use state::state_digests;
