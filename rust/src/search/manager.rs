//! What the caller gives the search and what the main thread keeps for
//! itself: the limits and options, the UCI output, the skill level, the
//! `SearchManager`, the time check, and the PV extension.

use super::*;

/// `LimitsType`: what the caller asks of the search.
#[derive(Clone, Default)]
pub struct LimitsType {
    pub searchmoves: Vec<String>,
    pub time: [TimePoint; COLOR_NB],
    pub inc: [TimePoint; COLOR_NB],
    pub npmsec: TimePoint,
    pub movetime: TimePoint,
    pub start_time: TimePoint,
    pub movestogo: i32,
    pub depth: i32,
    pub mate: i32,
    pub perft: i32,
    pub infinite: i32,
    pub nodes: u64,
    pub ponder_mode: bool,
}

impl LimitsType {
    pub fn use_time_management(&self) -> bool {
        self.time[WHITE as usize] != 0 || self.time[BLACK as usize] != 0
    }
}

/// The options the search reads (`options[...]` in C++), as they are when
/// the search starts.
#[derive(Clone)]
pub struct SearchOptions {
    pub multi_pv: usize,
    pub skill_level: i32,
    pub limit_strength: bool,
    pub uci_elo: i32,
    pub show_wdl: bool,
    pub move_overhead: i32,
    pub nodestime: i32,
    pub ponder: bool,
    pub syzygy_50_move_rule: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        SearchOptions {
            multi_pv: 1,
            skill_level: 20,
            limit_strength: false,
            uci_elo: Skill::LOWEST_ELO,
            show_wdl: false,
            move_overhead: 10,
            nodestime: 0,
            ponder: false,
            syzygy_50_move_rule: true,
        }
    }
}

/// `Tablebases::Config` as `rank_root_moves()` returns it without
/// tablebases (they are not ported): no probing anywhere.
#[derive(Clone, Copy, Default)]
pub struct TbConfig {
    pub cardinality: i32,
    pub root_in_tb: bool,
    pub use_rule50: bool,
    pub probe_depth: i32,
}

/// `InfoShort`.
pub struct InfoShort {
    pub depth: i32,
    pub score: Score,
}

/// `InfoFull`.
pub struct InfoFull<'a> {
    pub depth: i32,
    pub score: Score,
    pub sel_depth: i32,
    pub multi_pv: usize,
    pub wdl: &'a str,
    pub bound: &'a str,
    pub time_ms: u64,
    pub nodes: u64,
    pub nps: u64,
    pub tb_hits: u64,
    pub pv: &'a str,
    pub hashfull: i32,
}

/// `InfoIteration`.
pub struct InfoIteration<'a> {
    pub depth: i32,
    pub currmove: &'a str,
    pub currmovenumber: usize,
}

/// The callback of the `bestmove` line, given the best move and the ponder
/// move (empty when there is none).
pub type BestmoveFn = Box<dyn Fn(&str, &str) + Send + Sync>;

/// `SearchManager::UpdateContext`: where the search sends its output.
pub struct UpdateContext {
    pub on_update_no_moves: Box<dyn Fn(&InfoShort) + Send + Sync>,
    pub on_update_full: Box<dyn Fn(&InfoFull) + Send + Sync>,
    pub on_iter: Box<dyn Fn(&InfoIteration) + Send + Sync>,
    pub on_bestmove: BestmoveFn,
    pub on_start: Box<dyn Fn() + Send + Sync>,
}

/// `Skill`: the strength limit. Its doubles are `F64`, those of x86-64 on
/// every target: the level of an Elo is not an integer, and the i586
/// targets would compute the cubic and the push of `pick_best` in extended
/// precision. Checked against C++ by `examples/surface_check.rs` and, with
/// the seed fixed, whole searches (README.md, "Skill levels").
pub struct Skill {
    pub level: F64,
    pub best: Move,
}

impl Skill {
    pub const LOWEST_ELO: i32 = 1320;
    pub const HIGHEST_ELO: i32 = 3190;

    pub fn new(skill_level: i32, uci_elo: i32) -> Skill {
        let level = if uci_elo != 0 {
            let e = F64::from_i32(uci_elo - Self::LOWEST_ELO) / F64::from_i32(Self::HIGHEST_ELO - Self::LOWEST_ELO);
            crate::fp::clamp((((37.2473 * e - 40.8525) * e + 22.2943) * e) - 0.311438, 0.0, 19.0)
        } else {
            F64::from_i32(skill_level)
        };
        Skill { level, best: Move::none() }
    }

    pub fn enabled(&self) -> bool {
        self.level.0 < 20.0
    }

    pub fn time_to_pick(&self, depth: Depth) -> bool {
        depth == 1 + self.level.to_i32()
    }

    /// When playing with strength handicap, choose the best move among a set
    /// of RootMoves using a statistical rule dependent on 'level'.
    pub fn pick_best(&mut self, root_moves: &RootMoves, multi_pv: usize, rng: &mut Prng) -> Move {
        let mut top_score = root_moves[0].score;
        let mut min_score = root_moves[0].score;
        for rm in &root_moves[1..multi_pv] {
            top_score = top_score.max(rm.score);
            min_score = min_score.min(rm.score);
        }
        let delta = (top_score - min_score).min(PAWN_VALUE);
        let mut max_score = -VALUE_INFINITE;
        let weakness = F64(120.0) - 2.0 * self.level;
        let weakness_int = weakness.to_i32() as u32;

        // Choose best move. For each move score we add two terms dependent on
        // weakness. One is deterministic and bigger for weaker levels, and one
        // is random. Then we choose the move with the resulting highest score.
        for rm in &root_moves[..multi_pv] {
            let r = rng.rand() as u32;
            // This is our magic formula
            // (delta * the remainder: unsigned arithmetic, as in C++)
            let push = (weakness * F64::from_i32(top_score - rm.score)
                + F64::from_u64((delta as u32).wrapping_mul(r % weakness_int) as u64))
            .to_i32()
                / 128;

            if rm.score + push >= max_score {
                max_score = rm.score + push;
                self.best = rm.pv[0];
            }
        }
        self.best
    }
}

/// The generator of `Skill::pick_best`: C++ seeds a static `PRNG` with
/// `now()` when it is first used, a time that differs from one run to the
/// next. `now()` of the port counts from its first call, so the seed is taken
/// from the system clock instead (milliseconds, as C++). With the feature
/// `skill_seed`, the value of the environment variable SF_SKILL_SEED if set,
/// as the C++ engine patched with `bench/skill_seed.patch`.
pub fn skill_rng(rng: &mut Option<Prng>) -> &mut Prng {
    rng.get_or_insert_with(|| Prng::new(skill_seed()))
}

fn skill_seed() -> u64 {
    #[cfg(feature = "skill_seed")]
    if let Some(seed) = std::env::var("SF_SKILL_SEED").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
        if seed != 0 {
            return seed;
        }
    }
    let ms =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(1);
    ms | 1
}

/// `SearchManager`: what the main thread keeps for itself.
pub struct SearchManager {
    pub tm: TimeManagement,
    pub original_time_adjust: f64,
    pub calls_cnt: i32,
    pub ponder: bool,
    pub iter_value: [Value; 4],
    pub previous_time_reduction: f64,
    pub best_previous_score: Value,
    pub best_previous_average_score: Value,
    pub stop_on_ponderhit: bool,
    pub updates: Arc<UpdateContext>,
    /// The generator of `Skill::pick_best` (`static PRNG rng(now())`),
    /// seeded on first use as the C++ static is.
    pub skill_rng: Option<Prng>,
}

impl SearchManager {
    pub fn new(updates: Arc<UpdateContext>) -> SearchManager {
        SearchManager {
            tm: TimeManagement::default(),
            original_time_adjust: 0.0,
            calls_cnt: 0,
            ponder: false,
            iter_value: [0; 4],
            previous_time_reduction: 0.0,
            best_previous_score: 0,
            best_previous_average_score: 0,
            stop_on_ponderhit: false,
            updates,
            skill_rng: None,
        }
    }
}

impl Worker {
    /// `SearchManager::check_time()`: stops the search when out of time or
    /// nodes, on the nodes of every thread (`threads.nodes_searched()`).
    #[inline(always)]
    pub(super) fn check_time(&mut self) {
        let limits_nodes = self.limits.nodes;
        let mm = self.manager.as_deref_mut().unwrap();
        mm.calls_cnt -= 1;
        if mm.calls_cnt > 0 {
            return;
        }

        // When using nodes, ensure checking rate is not lower than 0.1% of
        // nodes
        mm.calls_cnt = if limits_nodes != 0 { 512.min((limits_nodes / 1024) as i32) } else { 512 };

        // The elapsed time is read before the ponder flag, as in C++: a
        // ponderhit in between is seen with the time read before it.
        let flags = &self.flags;
        let elapsed = mm.tm.elapsed(|| flags.nodes_searched());

        // (C++ prints the debug statistics of dbg_hit_on() and friends here
        // once a second; the engine records none.)

        // We should not stop pondering until told so by the GUI
        if self.flags.ponder.load(Relaxed) {
            return;
        }

        let limits = &self.limits;
        if (limits.use_time_management() && (elapsed > mm.tm.maximum() || mm.stop_on_ponderhit))
            || (limits.movetime != 0 && elapsed >= limits.movetime)
            || (limits.nodes != 0 && self.flags.nodes_searched() >= limits.nodes)
        {
            self.flags.stop.store(true, Relaxed);
        }
    }

    /// `main_manager()->output_pv(*this, threads, tt, depth)`: sends the
    /// `info` lines of the PV lines of this worker, the main one.
    pub fn output_pv(&mut self, depth: Depth) {
        let mm = self.manager.take().unwrap();
        let (nodes, tb_hits) = (self.flags.nodes_searched(), self.flags.tb_hits());
        self.output_pv_of(&mm, nodes, tb_hits, depth);
        self.manager = Some(mm);
    }

    /// `SearchManager::output_pv()`: the main manager `mm` sends the `info`
    /// lines of the PV lines of this worker (the main one, or the best
    /// thread at the end of the search), with `nodes` and `tb_hits` those of
    /// every thread (`threads.nodes_searched()`, `threads.tb_hits()`).
    pub fn output_pv_of(&mut self, mm: &SearchManager, nodes: u64, tb_hits: u64, depth: Depth) {
        let multi_pv = self.search_options.multi_pv.min(self.root_moves.len());
        let tb_hits = tb_hits + if self.tb_config.root_in_tb { self.root_moves.len() as u64 } else { 0 };
        let chess960 = self.root_pos.is_chess960();

        for i in 0..multi_pv {
            let use_previous_score = self.root_moves[i].score == -VALUE_INFINITE;

            if depth == 1 && use_previous_score && i > 0 {
                continue;
            }

            let d = if use_previous_score { 1.max(depth - 1) } else { depth };
            let mut v =
                if use_previous_score { self.root_moves[i].previous_score } else { self.root_moves[i].uci_score };

            if v == -VALUE_INFINITE {
                v = VALUE_ZERO;
            }

            let is_tb_score = self.tb_config.root_in_tb && !is_mate_or_mated(v);
            if is_tb_score {
                v = self.root_moves[i].tb_score;
            }

            // Potentially correct and extend the PV, and in exceptional cases
            // v. Previous PVs have already been extended. Inexact flags
            // indicate an unreliable PV.
            if is_decisive(v)
                && !is_mate_or_mated(v)
                && !use_previous_score
                && (!self.root_moves[i].is_inexact() || is_tb_score)
            {
                v = syzygy_extend_pv(&mut self.root_pos, &self.root_moves[i], v);
            }

            let rm = &self.root_moves[i];
            let mut pv = String::new();
            for &m in if use_previous_score { &rm.previous_pv } else { &rm.pv } {
                pv += &uci::move_to_string(m, chess960);
                pv.push(' ');
            }

            // Remove last whitespace
            pv.pop();

            let wdl = if self.search_options.show_wdl { uci::wdl(v, &self.root_pos) } else { String::new() };

            // Scores cannot be both exact and inexact
            debug_assert!(!(rm.inexact_lower && rm.inexact_upper));
            let bound = if rm.inexact_lower {
                "lowerbound"
            } else if rm.inexact_upper {
                "upperbound"
            } else {
                ""
            };

            let time = mm.tm.elapsed_time().max(1) as u64;
            let info = InfoFull {
                depth: d,
                sel_depth: rm.sel_depth,
                multi_pv: i + 1,
                score: Score::new(v, &self.root_pos),
                wdl: &wdl,
                // TB and previous scores are exact, even though their flags
                // may say otherwise
                bound: if !(is_tb_score || use_previous_score) { bound } else { "" },
                time_ms: time,
                nodes,
                nps: nodes * 1000 / time,
                tb_hits,
                pv: &pv,
                hashfull: self.tt.hashfull(0),
            };

            (mm.updates.on_update_full)(&info);
        }
    }
}

/// `syzygy_extend_pv()` without tablebases (they are not ported): the PV is
/// walked and kept whole, no move ranks below another, and the extension to
/// mate stops at once as the position is never in the tables; what is left of
/// it is the draw check at the end of the PV. Reached only for a tablebase
/// range score, which nothing gives without tablebases. Checked by nothing.
fn syzygy_extend_pv(pos: &mut Position, root_move: &RootMove, mut v: Value) -> Value {
    for &m in &root_move.pv {
        pos.do_move(m);
    }

    if pos.is_draw(0) {
        v = VALUE_DRAW;
    }

    // Undo the PV moves
    for &m in root_move.pv.iter().rev() {
        pos.undo_move(m);
    }
    v
}
