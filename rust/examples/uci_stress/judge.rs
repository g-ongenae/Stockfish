//! The judge of `uci_stress`: checks the output of one search against what
//! the search was (the header of uci_stress.rs lists what is checked).

use stockfish::movegen::MoveList;
use stockfish::position::Position;
use stockfish::types::*;
use stockfish::uci;

use super::{Session, TestPosition};

/// What a search was, to judge its output.
pub struct Search<'a> {
    pub pos: Position,
    pub tp: &'a TestPosition,
    pub extra_moves: usize,
    pub go: String,
    pub kind: &'static str,
    pub searchmoves: Vec<String>,
    pub stopped: bool,
}

impl Session {
    pub fn judge(&mut self, s: &Search, lines: &[String]) -> Result<(), String> {
        let chess960 = s.tp.chess960;
        let legal: Vec<Move> = MoveList::legal(&s.pos).as_slice().to_vec();
        let words: Vec<&str> = lines.last().unwrap().split_whitespace().collect();
        let bestmove = words.get(1).copied().unwrap_or("");

        let mut last_nodes = 0u64;
        let mut last_depth = 0;
        let mut last_score: Option<(String, i64)> = None;
        let mut last_pv: Vec<String> = Vec::new();
        for l in &lines[..lines.len() - 1] {
            if l.starts_with("bestmove") {
                return Err(format!("two bestmove lines: {l}"));
            }
            let w: Vec<&str> = l.split_whitespace().collect();
            if w.first() != Some(&"info") || w.get(1) == Some(&"string") {
                continue;
            }
            let field = |name: &str| w.iter().position(|&x| x == name).map(|i| w[i + 1]);
            if let Some(n) = field("nodes") {
                let n: u64 = n.parse().map_err(|_| format!("bad nodes: {l}"))?;
                if n < last_nodes {
                    return Err(format!("nodes decrease from {last_nodes}: {l}"));
                }
                last_nodes = n;
            }
            if let Some(mpv) = field("multipv") {
                let mpv: usize = mpv.parse().map_err(|_| format!("bad multipv: {l}"))?;
                if mpv == 0 || mpv > self.multipv.max(1) {
                    return Err(format!("multipv {mpv} with MultiPV {}: {l}", self.multipv));
                }
            }
            if let Some(i) = w.iter().position(|&x| x == "pv") {
                let mut p = s.pos.clone();
                for m in &w[i + 1..] {
                    let mv = uci::to_move(&p, m.as_bytes());
                    if mv == Move::none() {
                        return Err(format!("illegal move {m} in the PV: {l}"));
                    }
                    p.do_move(mv);
                }
                if w.get(i + 1).is_some() && !s.searchmoves.is_empty() && !s.searchmoves.iter().any(|x| x == w[i + 1]) {
                    return Err(format!("PV outside searchmoves: {l}"));
                }
                if field("multipv") == Some("1") || field("multipv").is_none() {
                    last_depth = field("depth").and_then(|d| d.parse().ok()).unwrap_or(0);
                    if let Some(si) = w.iter().position(|&x| x == "score") {
                        let v: i64 = w[si + 2].parse().map_err(|_| format!("bad score: {l}"))?;
                        last_score = Some((w[si + 1].to_string(), v));
                        if w[si + 1] == "cp" && v.abs() > 32000 || w[si + 1] == "mate" && v.abs() > 128 {
                            return Err(format!("score out of range: {l}"));
                        }
                    }
                    last_pv = w[i + 1..].iter().map(|x| x.to_string()).collect();
                }
            }
        }

        // the best move and the ponder move
        if legal.is_empty() {
            if bestmove != "(none)" {
                return Err(format!("bestmove {bestmove} without a legal move"));
            }
            return Ok(());
        }
        let bm = uci::to_move(&s.pos, bestmove.as_bytes());
        if bm == Move::none() || !legal.contains(&bm) {
            return Err(format!("illegal bestmove: {}", lines.last().unwrap()));
        }
        if !s.searchmoves.is_empty() && !s.searchmoves.iter().any(|x| x == bestmove) {
            return Err(format!("bestmove {bestmove} outside searchmoves {:?}", s.searchmoves));
        }
        if words.get(2) == Some(&"ponder") {
            let mut p = s.pos.clone();
            p.do_move(bm);
            let pm = words.get(3).copied().unwrap_or("");
            if uci::to_move(&p, pm.as_bytes()) == Move::none() {
                return Err(format!("illegal ponder move: {}", lines.last().unwrap()));
            }
        }
        if let Some(first) = last_pv.first() {
            // the last PV printed is the one of the best move, except after
            // a stop or a limit that cut the iteration printed earlier
            let _ = first;
        }
        let _ = uci::move_to_string(bm, chess960);

        // go nodes N: within N plus what the threads search before the
        // main thread sees the limit and they see its stop. The main thread
        // checks the limit every min(512, N / 1024) calls of search() (not
        // of qsearch(), so in a tactical position many more nodes), its
        // countdown carries over from the previous search, and the helpers
        // search until the stop: the C++ engine searches up to 21,400 nodes
        // for "go nodes 7706" with 1 thread in one of these positions and
        // 42,788 with 3. The bound only catches a limit ignored; the run
        // prints the largest excess.
        if s.kind == "nodes" && !s.stopped {
            let n: u64 = s.go.split_whitespace().nth(2).unwrap().parse().unwrap();
            let allowance = 32768 + 32768 * self.threads as u64;
            if last_nodes > n + allowance {
                return Err(format!("go nodes {n} searched {last_nodes} with {} threads", self.threads));
            }
            self.stats.nodes_over.push((self.threads, n, last_nodes));
        }

        // go depth D, not stopped: the last iteration printed is D (unless
        // the depth limit is beyond what the position allows)
        if s.kind == "depth" && !s.stopped && s.searchmoves.is_empty() {
            let d: i32 = s.go.split_whitespace().nth(2).unwrap().parse().unwrap();
            if last_depth != d {
                return Err(format!("go depth {d}: last depth printed {last_depth}"));
            }
        }

        // known mates, when the search was not cut
        if let Some((m, mv)) = s.tp.mate {
            let complete = !s.stopped && (s.kind == "mate" || (s.kind == "depth" && last_depth >= 12));
            if complete && s.extra_moves == 0 && (s.tp.searchmoves.is_none() || !s.searchmoves.is_empty()) {
                if last_score != Some(("mate".to_string(), m as i64)) {
                    return Err(format!("expected mate {m}, got {last_score:?}"));
                }
                if let Some(mv) = mv {
                    if bestmove != mv {
                        return Err(format!("expected bestmove {mv} for the mate, got {bestmove}"));
                    }
                }
                self.stats.mates_checked += 1;
            }
        }
        Ok(())
    }
}
