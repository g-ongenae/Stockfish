//! `go perft`, `bench` and `speedtest` (`UCIEngine::bench()`,
//! `UCIEngine::benchmark()`): the commands that run the search over a list
//! of positions and report its speed.

use std::io::{self, Write};

use super::{format_g6, on_bestmove, on_iter, on_update_full, on_update_no_moves, Tokens, UciEngine};
use crate::perft::perft_fen;
use crate::search::{InfoFull, UpdateContext};
use crate::timeman::now;
use crate::types::*;

impl UciEngine {
    pub(super) fn perft(&mut self, depth: Depth) -> u64 {
        // (C++ does not wait for a search that runs: both would print)
        self.engine.wait_for_search_finished();
        self.engine.verify_network();
        let mut out = io::BufWriter::new(crate::io::Out);
        let fen = self.engine.pos.fen();
        match perft_fen(fen.as_bytes(), depth, self.engine.chess960(), &mut out) {
            Ok(nodes) => {
                let _ = writeln!(out, "\nNodes searched: {nodes}\n");
                nodes
            }
            Err(e) => {
                drop(out);
                self.terminate_on_critical_error(e.what());
            }
        }
    }

    /// `bench`: searches the positions of the benchmark (or of a file) and
    /// prints the total of the nodes searched, the bench signature.
    pub(super) fn bench<'a>(&mut self, tokens: impl Iterator<Item = &'a [u8]>) {
        use std::sync::{Arc, Mutex};

        // (a Mutex, not an AtomicU64: 32-bit PowerPC has no 64-bit atomics)
        let nodes_searched = Arc::new(Mutex::new(0u64));
        let saved = self.engine.update_context();
        let ns = nodes_searched.clone();
        self.engine.set_update_context(UpdateContext {
            on_update_no_moves: Box::new(on_update_no_moves),
            on_update_full: Box::new(move |i: &InfoFull| {
                *ns.lock().unwrap() = i.nodes;
                on_update_full(i);
            }),
            on_iter: Box::new(on_iter),
            on_bestmove: Box::new(on_bestmove),
            on_start: Box::new(|| {}),
        });

        let args: Vec<&[u8]> = tokens.collect();
        let list = crate::benchmark::setup_bench(&self.engine.pos.fen(), &args);

        let num = list.iter().filter(|s| s.starts_with(b"go ") || s.starts_with(b"eval")).count();

        let mut elapsed = now();
        let mut nodes: u64 = 0;
        let mut cnt = 1;

        for cmd in &list {
            let mut toks = Tokens { rest: cmd };
            let token = toks.next().unwrap_or(b"");

            if token == b"go" || token == b"eval" {
                eprintln!("\nPosition: {cnt}/{num} ({})", self.engine.pos.fen());
                cnt += 1;
                if token == b"go" {
                    let limits = self.parse_limits(toks);

                    if limits.perft != 0 {
                        let n = self.perft(limits.perft);
                        *nodes_searched.lock().unwrap() = n;
                    } else {
                        self.engine.go(limits);
                        self.engine.wait_for_search_finished();
                    }

                    nodes += std::mem::take(&mut *nodes_searched.lock().unwrap());
                } else {
                    self.engine.trace_eval();
                }
            } else if token == b"setoption" {
                self.setoption(toks);
            } else if token == b"position" {
                self.position(toks);
            } else if token == b"ucinewgame" {
                self.engine.search_clear(); // search_clear may take a while
                elapsed = now();
            }
        }

        let elapsed = (now() - elapsed + 1) as u64; // Ensure positivity to avoid a 'divide by zero'

        eprintln!(
            "\n===========================\nTotal time (ms) : {elapsed}\nNodes searched  : {nodes}\nNodes/second    : {}",
            1000 * nodes / elapsed
        );

        self.engine.restore_update_context(saved);
    }

    /// `speedtest [threads] [hash] [seconds]`: a timed run over the
    /// positions of real games, with the clock of each move scaled so that
    /// the whole takes about the time asked for; prints a report on stderr.
    /// Nothing of a search is printed, nor the network verification.
    pub(super) fn benchmark<'a>(&mut self, tokens: impl Iterator<Item = &'a [u8]>) {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        // Probably not very important for a test this long, but include for
        // completeness and sanity.
        const NUM_WARMUP_POSITIONS: usize = 3;

        let saved = self.engine.update_context();
        self.engine.set_update_context(UpdateContext {
            on_update_no_moves: Box::new(|_| {}),
            on_update_full: Box::new(|_| {}),
            on_iter: Box::new(|_| {}),
            on_bestmove: Box::new(|_, _| {}),
            on_start: Box::new(|| {}),
        });
        self.engine.verify_output = false;

        let args: Vec<&[u8]> = tokens.collect();
        let setup = crate::benchmark::setup_benchmark(
            &args,
            crate::numa::system_threads_nb() as i64,
            crate::engine::max_threads(),
            crate::engine::MAX_HASH_MB,
        );

        let num_go_commands = setup.commands.iter().filter(|c| c.starts_with("go ")).count();

        // Set options once at the start.
        for o in [
            format!("name Threads value {}", setup.threads),
            format!("name Hash value {}", setup.tt_size),
            "name UCI_Chess960 value false".to_string(),
        ] {
            self.setoption(Tokens { rest: o.as_bytes() });
        }

        // Warmup
        let mut cnt = 1;
        for cmd in &setup.commands {
            let mut toks = Tokens { rest: cmd.as_bytes() };
            let token = toks.next().unwrap_or(b"");
            if token == b"go" {
                // One new line is produced by the search, so omit it here
                eprint!("\rWarmup position {cnt}/{NUM_WARMUP_POSITIONS}");
                cnt += 1;
                let limits = self.parse_limits(toks);
                self.engine.go(limits);
                self.engine.wait_for_search_finished();
            } else if token == b"position" {
                self.position(toks);
            } else if token == b"ucinewgame" {
                self.engine.search_clear(); // search_clear may take a while
            }
            if cnt > NUM_WARMUP_POSITIONS {
                break;
            }
        }

        eprintln!();

        let mut cnt = 1;
        let mut num_hashfull_readings = 0;
        const HASHFULL_AGES: [i32; 2] = [0, 999]; // Only normal hashfull and touched hash.
        let mut total_hashfull = [0i32; 2];
        let mut max_hashfull = [0i32; 2];

        self.engine.search_clear(); // search_clear may take a while

        #[derive(Default)]
        struct Timing {
            start: Option<Instant>,
            total: Duration,
            nodes: u64,
            nodes_searched: u64,
        }
        let timing = Arc::new(Mutex::new(Timing::default()));
        let (t1, t2, t3) = (timing.clone(), timing.clone(), timing.clone());
        self.engine.set_update_context(UpdateContext {
            on_update_no_moves: Box::new(|_| {}),
            on_update_full: Box::new(move |i: &InfoFull| t1.lock().unwrap().nodes_searched = i.nodes),
            on_iter: Box::new(|_| {}),
            on_bestmove: Box::new(move |_, _| {
                let mut t = t2.lock().unwrap();
                if let Some(start) = t.start {
                    t.total += start.elapsed();
                }
                t.nodes += t.nodes_searched;
            }),
            on_start: Box::new(move || {
                let mut t = t3.lock().unwrap();
                t.start = Some(Instant::now());
                t.nodes_searched = 0;
            }),
        });

        for cmd in &setup.commands {
            let mut toks = Tokens { rest: cmd.as_bytes() };
            let token = toks.next().unwrap_or(b"");
            if token == b"go" {
                // One new line is produced by the search, so omit it here
                eprint!("\rPosition {cnt}/{num_go_commands}");
                cnt += 1;
                let limits = self.parse_limits(toks);
                self.engine.go(limits);
                self.engine.wait_for_search_finished();

                num_hashfull_readings += 1;
                for i in 0..2 {
                    let hashfull = self.engine.tt().hashfull(HASHFULL_AGES[i]);
                    max_hashfull[i] = max_hashfull[i].max(hashfull);
                    total_hashfull[i] += hashfull;
                }
            } else if token == b"position" {
                self.position(toks);
            } else if token == b"ucinewgame" {
                self.engine.search_clear(); // search_clear may take a while
            }
        }

        let (total_time, nodes) = {
            let t = timing.lock().unwrap();
            (t.total, t.nodes)
        };
        // Ensure positivity to avoid a 'divide by zero'
        let total_time_ms = (total_time.as_millis() as i64).max(1);

        eprintln!();

        let mut thread_binding = self.engine.thread_binding_information_as_string();
        if thread_binding.is_empty() {
            thread_binding = "none".to_string();
        }

        eprintln!(
            "===========================\
             \nVersion                    : {}{}\
             Large pages                : no\
             \nUser invocation            : speedtest {}\
             \nFilled invocation          : speedtest {}\
             \nAvailable processors       : {}\
             \nThread count               : {}\
             \nThread binding             : {thread_binding}\
             \nTT size [MiB]              : {}\
             \nHash max, avg [per mille]  : \
             \n    single search          : {}, {}\
             \n    single game            : {}, {}\
             \nTotal nodes searched       : {nodes}\
             \nTotal search time [s]      : {}\
             \nNodes/second               : {}",
            crate::misc::engine_version_info(),
            crate::misc::compiler_info(),
            setup.original_invocation,
            setup.filled_invocation,
            self.engine.numa.config,
            setup.threads,
            setup.tt_size,
            max_hashfull[0],
            total_hashfull[0] / num_hashfull_readings.max(1),
            max_hashfull[1],
            total_hashfull[1] / num_hashfull_readings.max(1),
            format_g6(total_time_ms as f64 / 1000.0),
            1000 * nodes / total_time_ms as u64
        );

        self.engine.verify_output = true;
        self.engine.restore_update_context(saved);
    }
}
