//! The principal variations and the root moves of `search.h`.

use super::*;

/// `PVMoves`: a principal variation of at most `MAX_PLY + 1` moves.
#[derive(Clone)]
pub struct PVMoves {
    pub(super) moves: [Move; MAX_PLY + 1],
    pub(super) length: usize,
}

impl Default for PVMoves {
    fn default() -> Self {
        PVMoves { moves: [Move::none(); MAX_PLY + 1], length: 0 }
    }
}

impl PVMoves {
    #[inline(always)]
    pub fn as_slice(&self) -> &[Move] {
        &self.moves[..self.length]
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.length
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    #[inline(always)]
    pub fn clear(&mut self) {
        self.length = 0;
    }

    /// `operator=(const RootPVMoves&)`: at most `MAX_PLY` moves.
    pub(super) fn assign(&mut self, rhs: &[Move]) {
        self.length = rhs.len().min(MAX_PLY);
        self.moves[..self.length].copy_from_slice(&rhs[..self.length]);
    }
}

/// `RootMove`: a move at the root, with its score and its PV (a refutation
/// for the moves that fail low).
#[derive(Clone)]
pub struct RootMove {
    pub effort: u64,
    pub score: Value,
    pub previous_score: Value,
    pub average_score: Value,
    pub mean_squared_score: Value,
    pub uci_score: Value,
    pub inexact_lower: bool,
    pub inexact_upper: bool,
    pub previous_score_exact: bool,
    pub sel_depth: i32,
    pub tb_rank: i32,
    pub tb_score: Value,
    pub pv: Vec<Move>,
    pub previous_pv: Vec<Move>,
}

impl RootMove {
    pub fn new(m: Move) -> RootMove {
        let mut pv = Vec::with_capacity(MAX_PLY);
        pv.push(m);
        RootMove {
            effort: 0,
            score: -VALUE_INFINITE,
            previous_score: -VALUE_INFINITE,
            average_score: -VALUE_INFINITE,
            mean_squared_score: -VALUE_INFINITE * VALUE_INFINITE,
            uci_score: -VALUE_INFINITE,
            inexact_lower: false,
            inexact_upper: false,
            previous_score_exact: false,
            sel_depth: 0,
            tb_rank: 0,
            tb_score: 0,
            pv,
            previous_pv: Vec::with_capacity(MAX_PLY),
        }
    }

    pub fn is_inexact(&self) -> bool {
        self.inexact_lower || self.inexact_upper
    }

    pub fn is_exact_loss(&self) -> bool {
        self.score != -VALUE_INFINITE && is_loss(self.score) && !self.is_inexact()
    }

    pub fn unset_inexact(&mut self) {
        self.inexact_lower = false;
        self.inexact_upper = false;
    }

    /// `operator<`: sorts in descending order of score, then of previous
    /// score.
    #[inline]
    pub(super) fn before(&self, m: &RootMove) -> bool {
        if m.score != self.score {
            m.score < self.score
        } else {
            m.previous_score < self.previous_score
        }
    }

    /// Called in case we have no ponder move before exiting the search, for
    /// instance, in case we stop the search during a fail high at root. We
    /// try hard to have a ponder move to return to the GUI.
    pub fn extract_ponder_from_tt(&mut self, tt: &TranspositionTable, pos: &mut Position) -> bool {
        debug_assert!(self.pv.len() == 1 && self.pv[0] != Move::none());

        pos.do_move(self.pv[0]);

        if !pos.is_draw(1) {
            let (tt_hit, tt_data, _) = tt.probe(pos.key());
            if tt_hit && tt_data.mv != Move::none() && pos.legal(tt_data.mv) {
                self.pv.push(tt_data.mv);
            }
        }

        pos.undo_move(self.pv[0]);
        self.pv.len() > 1
    }
}

/// `std::stable_sort` of root moves by `operator<`: an insertion sort,
/// which is stable and does not allocate (C++'s may use a buffer; any stable
/// sort gives the same order).
pub(super) fn stable_sort(moves: &mut [RootMove]) {
    for i in 1..moves.len() {
        let mut j = i;
        while j > 0 && moves[j].before(&moves[j - 1]) {
            moves.swap(j, j - 1);
            j -= 1;
        }
    }
}

pub type RootMoves = Vec<RootMove>;

impl Worker {
    /// The update of a root move after its search, in step 22 of `search()`.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    pub(super) fn update_root_move<const TRACE: bool>(
        &mut self,
        mv: Move,
        value: Value,
        node_count: u64,
        move_count: i32,
        alpha: Value,
        beta: Value,
        _ply: i32,
    ) {
        let nodes = self.nodes();
        let sel_depth = self.sel_depth;
        let pv_idx = self.pv_idx;
        let i = self.root_moves.iter().position(|rm| rm.pv[0] == mv).unwrap();

        // The PV of the child, before borrowing the root move
        let child_pv = self.stack[STACK_OFFSET + 1].pv;
        debug_assert!(child_pv || !(move_count == 1 || value > alpha));

        let rm = &mut self.root_moves[i];
        rm.effort += nodes - node_count;

        let n = nodes - node_count;
        let e_prev = 1u64.max(rm.effort - n);

        // Exponential moving average parameters for root move
        const SCALE: u64 = 32;
        const CHI_NUMERATOR: u64 = 3;
        const CHI_DENOMINATOR: u64 = 2; // Chi = 3/2 = 1.5
        const MIN_WEIGHT: u64 = 12; // 37.5% minimum weight
        const MAX_WEIGHT: u64 = 24; // 75% maximum weight

        let w = ((SCALE * n * CHI_DENOMINATOR) / (n * CHI_DENOMINATOR + CHI_NUMERATOR * e_prev))
            .clamp(MIN_WEIGHT, MAX_WEIGHT);
        let w_mss = w.min(16);
        let v2: i64 = value as i64 * value.abs() as i64;

        // C++ mixes int and u64 here: the signed values are converted to u64
        // (wrapping when negative), summed, divided unsigned and truncated
        // back to int, which floors rather than truncates; done the same way.
        if rm.average_score == -VALUE_INFINITE {
            rm.average_score = value;
        } else {
            rm.average_score = ((value as i64 as u64)
                .wrapping_mul(w)
                .wrapping_add((rm.average_score as i64 as u64).wrapping_mul(SCALE - w))
                / SCALE) as Value;
        }

        if rm.mean_squared_score == -VALUE_INFINITE * VALUE_INFINITE {
            rm.mean_squared_score = value * value.abs();
        } else {
            rm.mean_squared_score = ((v2 as u64)
                .wrapping_mul(w_mss)
                .wrapping_add((rm.mean_squared_score as i64 as u64).wrapping_mul(SCALE - w_mss))
                / SCALE) as Value;
        }

        // PV move or new best move?
        if move_count == 1 || value > alpha {
            rm.score = value;
            rm.uci_score = value;
            rm.sel_depth = sel_depth;
            rm.unset_inexact();

            if value >= beta {
                rm.inexact_lower = true;
                rm.uci_score = beta;
            } else if value <= alpha {
                rm.inexact_upper = true;
                rm.uci_score = alpha;
            }

            rm.pv.truncate(1);

            if child_pv {
                rm.pv.extend_from_slice(self.pv_lines[1].as_slice());
            }

            // We record how often the best move has been changed in each
            // iteration. This information is used for time management. In
            // MultiPV mode, we must take care to only do this for the first PV
            // line.
            if move_count > 1 && pv_idx == 0 {
                let c = &self.counters.best_move_changes;
                c.store(c.load(Relaxed) + 1, Relaxed);
            }
        } else {
            // All other moves but the PV are set to the lowest value: this is
            // not a problem when sorting because the sort is stable and the
            // move position in the list is preserved -- just the PV is pushed
            // up.
            rm.score = -VALUE_INFINITE;
        }

        if TRACE {
            let rm = &self.root_moves[i];
            let (s, u, a, m, d, l, up) = (
                rm.score,
                rm.uci_score,
                rm.average_score,
                rm.mean_squared_score,
                rm.sel_depth,
                rm.inexact_lower,
                rm.inexact_upper,
            );
            trace!(self, TRACE, root_move(mv, s, u, a, m as i64, d, l, up));
        }
    }
}
