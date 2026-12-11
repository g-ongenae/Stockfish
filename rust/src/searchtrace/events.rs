//! The events of iterative deepening, of the nodes, and of what the search
//! reads, decides and stores.

use super::{Frame, SearchTracer, TraceIteration};
use crate::movepick::MovePicker;
use crate::position::Position;
use crate::search::{NodeType, RootMove, Stack, NON_PV, PV, ROOT};
use crate::tt::*;
use crate::types::*;

impl SearchTracer {
    // -----------------------------------------------------------------------
    // Iterative deepening

    pub fn start(&mut self, generation: u8, root_moves: usize) {
        self.begin("start").put("generation", generation as i64).put("root_moves", root_moves as i64).commit(false);
    }

    pub fn iteration(&mut self, root_depth: Depth) {
        self.begin("iteration").put("depth", root_depth as i64).commit(false);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn aspiration(
        &mut self,
        depth: Depth,
        alpha: Value,
        beta: Value,
        delta: i32,
        avg: Value,
        optimism: Value,
        seek_mate: bool,
    ) {
        self.begin("aspiration")
            .put("depth", depth as i64)
            .put("alpha", alpha as i64)
            .put("beta", beta as i64)
            .put("delta", delta as i64)
            .put("average", avg as i64)
            .put("optimism", optimism as i64)
            .put("seek_mate", seek_mate as i64)
            .commit(false);
    }

    pub fn aspiration_result(&mut self, best_value: Value, alpha: Value, beta: Value, stopped: bool) {
        let fail = if best_value <= alpha {
            "low"
        } else if best_value >= beta {
            "high"
        } else {
            "none"
        };
        self.begin("aspiration_result")
            .put("value", best_value as i64)
            .put_str("fail", fail)
            .put("stopped", stopped as i64)
            .commit(false);
    }

    pub fn iteration_end(&mut self, rm: &RootMove, nodes: u64, root_depth: Depth, stopped: bool) {
        let it = TraceIteration {
            depth: root_depth,
            sel_depth: rm.sel_depth,
            completed: !stopped,
            score: rm.score,
            uci_score: rm.uci_score,
            bound: if rm.inexact_lower {
                "lower"
            } else if rm.inexact_upper {
                "upper"
            } else {
                "exact"
            },
            nodes,
            pv: rm.pv.clone(),
        };

        let pv = it.pv.iter().map(|&m| self.move_str(m)).collect::<Vec<_>>().join(",");

        self.begin("iteration_end")
            .put("depth", root_depth as i64)
            .put("completed", it.completed as i64)
            .put("score", it.score as i64)
            .put("uci_score", it.uci_score as i64)
            .put_str("bound", it.bound)
            .put("seldepth", it.sel_depth as i64)
            .put("nodes", it.nodes as i64)
            .put_str("pv", &pv)
            .commit(false);

        self.iterations.push(it);
    }

    // -----------------------------------------------------------------------
    // Nodes

    #[allow(clippy::too_many_arguments)]
    pub fn enter_search(
        &mut self,
        pos: &Position,
        ss: &Stack,
        alpha: Value,
        beta: Value,
        depth: Depth,
        node_type: NodeType,
        cut_node: bool,
        nodes: u64,
    ) {
        let node = match node_type {
            ROOT => "root",
            PV => "pv",
            NON_PV => "nonpv",
            _ => unreachable!(),
        };
        self.begin("search")
            .put("ply", ss.ply as i64)
            .put_key("key", pos.key())
            .put("depth", depth as i64)
            .put("alpha", alpha as i64)
            .put("beta", beta as i64)
            .put_str("node", node)
            .put("cut", cut_node as i64)
            .put_move("excluded", ss.excluded_move)
            .put("nodes", nodes as i64);
        self.enter();
    }

    pub fn enter_qsearch(&mut self, pos: &Position, ss: &Stack, alpha: Value, beta: Value, pv_node: bool, nodes: u64) {
        self.begin("qsearch")
            .put("ply", ss.ply as i64)
            .put_key("key", pos.key())
            .put("alpha", alpha as i64)
            .put("beta", beta as i64)
            .put_str("node", if pv_node { "pv" } else { "nonpv" })
            .put("nodes", nodes as i64);
        self.enter();
    }

    fn enter(&mut self) {
        if self.out && self.count < self.window_to {
            if let Some(f) = self.frames.last_mut() {
                if f.entry != self.last {
                    f.call = self.last.clone();
                }
            }
        }
        self.commit(false);
        if self.out && self.count <= self.window_to {
            self.frames.push(Frame { entry: self.last.clone(), mv: String::new(), call: String::new() });
        }
    }

    pub fn leave(&mut self, value: Value) {
        self.begin("return").put("value", value as i64).commit(false);
        if self.out {
            self.frames.pop();
        }
    }

    // -----------------------------------------------------------------------
    // Reads

    pub fn repetition_draw(&mut self, alpha: Value) {
        self.begin("repetition_draw").put("alpha", alpha as i64).commit(false);
    }

    pub fn immediate(&mut self, reason: &str) {
        self.begin("immediate").put_str("reason", reason).commit(false);
    }

    /// The `tt` event, of search (with `tt_capture`) or of qsearch.
    pub fn tt(
        &mut self,
        table: &TranspositionTable,
        writer: TTWriter,
        hit: bool,
        adjusted: &TTData,
        tt_pv: bool,
        tt_capture: Option<bool>,
    ) {
        self.begin("tt").put("hit", hit as i64);
        self.slot(table, writer);
        self.put_move("tt_move", adjusted.mv).put("tt_value", adjusted.value as i64).put("tt_pv", tt_pv as i64);
        if let Some(c) = tt_capture {
            self.put("tt_capture", c as i64);
        }
        self.commit(false);
    }

    pub fn static_eval(
        &mut self,
        raw: Value,
        corrected: Value,
        eval: Value,
        correction: i32,
        improving: bool,
        worsening: bool,
    ) {
        self.begin("static_eval")
            .put("raw", raw as i64)
            .put("static", corrected as i64)
            .put("eval", eval as i64)
            .put("correction", correction as i64)
            .put("improving", improving as i64)
            .put("worsening", worsening as i64)
            .commit(false);
    }

    pub fn qsearch_eval(&mut self, raw: Value, corrected: Value, stand_pat: Value, correction: i32) {
        self.begin("static_eval")
            .put("raw", raw as i64)
            .put("static", corrected as i64)
            .put("stand_pat", stand_pat as i64)
            .put("correction", correction as i64)
            .commit(false);
    }

    pub fn qsearch_eval_in_check(&mut self) {
        self.begin("static_eval").put("in_check", 1).commit(false);
    }

    // -----------------------------------------------------------------------
    // Decisions

    pub fn event(&mut self, name: &str) {
        self.begin(name).commit(false);
    }

    pub fn event1(&mut self, name: &str, key: &str, value: i64) {
        self.begin(name).put(key, value).commit(false);
    }

    pub fn event2(&mut self, name: &str, key1: &str, value1: i64, key2: &str, value2: i64) {
        self.begin(name).put(key1, value1).put(key2, value2).commit(false);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn event3(&mut self, name: &str, key1: &str, value1: i64, key2: &str, value2: i64, key3: &str, value3: i64) {
        self.begin(name).put(key1, value1).put(key2, value2).put(key3, value3).commit(false);
    }

    pub fn tt_cutoff(&mut self, checked: bool) {
        self.begin("tt_cutoff").put("checked", checked as i64).commit(false);
    }

    pub fn null_move(&mut self, reduction: Depth) {
        self.begin("null_move").put("reduction", reduction as i64).commit(true);
    }

    pub fn probcut_move(&mut self, m: Move) {
        self.begin("probcut_move").put_move("move", m).commit(true);
    }

    pub fn pick(&mut self, mp: &MovePicker, m: Move) {
        self.begin("pick").put_move("move", m).put_str("stage", mp.trace_stage());
        if !mp.trace_is_tt_move() {
            self.put("score", mp.trace_score() as i64);
        }
        self.commit(false);
    }

    pub fn skip(&mut self, m: Move, reason: &str) {
        self.begin("skip").put_move("move", m).put_str("reason", reason).commit(false);
    }

    pub fn try_move(&mut self, m: Move, move_count: i32, capture: bool, gives_check: bool, reduction: i32) {
        self.begin("move")
            .put_move("move", m)
            .put("count", move_count as i64)
            .put("capture", capture as i64)
            .put("check", gives_check as i64)
            .put("reduction", reduction as i64)
            .commit(true);
    }

    pub fn try_qmove(&mut self, m: Move, move_count: i32, capture: bool, gives_check: bool) {
        self.begin("move")
            .put_move("move", m)
            .put("count", move_count as i64)
            .put("capture", capture as i64)
            .put("check", gives_check as i64)
            .commit(true);
    }

    pub fn prune0(&mut self, reason: &str) {
        self.begin("prune").put_str("reason", reason).commit(false);
    }

    pub fn prune1(&mut self, reason: &str, key: &str, value: i64) {
        self.begin("prune").put_str("reason", reason).put(key, value).commit(false);
    }

    pub fn prune2(&mut self, reason: &str, key1: &str, value1: i64, key2: &str, value2: i64) {
        self.begin("prune").put_str("reason", reason).put(key1, value1).put(key2, value2).commit(false);
    }

    pub fn move_value(&mut self, m: Move, value: Value) {
        self.begin("value").put_move("move", m).put("value", value as i64).commit(false);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn root_move(
        &mut self,
        m: Move,
        score: Value,
        uci_score: Value,
        average: Value,
        mean_squared: i64,
        sel_depth: i32,
        lower: bool,
        upper: bool,
    ) {
        let bound = if lower {
            "lower"
        } else if upper {
            "upper"
        } else {
            "exact"
        };
        self.begin("root_move")
            .put_move("move", m)
            .put("score", score as i64)
            .put("uci_score", uci_score as i64)
            .put("average", average as i64)
            .put("mean_squared", mean_squared)
            .put("seldepth", sel_depth as i64)
            .put_str("bound", bound)
            .commit(false);
    }

    // -----------------------------------------------------------------------
    // Writes

    pub fn store(&mut self, name: &str, table: &TranspositionTable, writer: TTWriter) {
        self.begin(name);
        self.slot(table, writer);
        self.commit(false);
    }
}
