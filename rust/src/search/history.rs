//! The correction history and the updates of the move ordering statistics.

use super::*;

impl Worker {
    // -----------------------------------------------------------------------
    // The correction history

    pub(super) fn correction_value(&self, pos: &Position, ss: usize) -> i32 {
        let us = pos.side_to_move() as usize;
        let m = self.stack[ss - 1].current_move;
        let shared = &*self.shared_history;
        let pcv = shared.pawn_correction_entry(pos)[us].pawn.get() as i32;
        let micv = shared.minor_piece_correction_entry(pos)[us].minor.get() as i32;
        let wnpcv = shared.nonpawn_correction_entry::<WHITE>(pos)[us].non_pawn_white.get() as i32;
        let bnpcv = shared.nonpawn_correction_entry::<BLACK>(pos)[us].non_pawn_black.get() as i32;
        let cntcv = if m.is_ok() {
            let to = m.to_sq();
            let pc = pos.piece_on(to);
            let cch = |i: usize| {
                self.continuation_correction_history.at(self.stack[ss - i].continuation_correction_history)[pc as usize]
                    [to as usize]
                    .get() as i32
            };
            7885 * (cch(2) + cch(4)) + 6307 * cch(6)
        } else {
            80695
        };

        13806 * pcv + 9512 * micv + 11615 * (wnpcv + bnpcv) + cntcv
    }

    pub(super) fn update_correction_history<const TRACE: bool>(&mut self, pos: &Position, ss: usize, bonus: i32) {
        let m = self.stack[ss - 1].current_move;
        let us = pos.side_to_move() as usize;

        const NON_PAWN_WEIGHT: i32 = 186;
        let shared = &*self.shared_history;

        shared.pawn_correction_entry(pos)[us].pawn.update(bonus);
        shared.minor_piece_correction_entry(pos)[us].minor.update(bonus * 150 / 128);
        shared.nonpawn_correction_entry::<WHITE>(pos)[us].non_pawn_white.update(bonus * NON_PAWN_WEIGHT / 128);
        shared.nonpawn_correction_entry::<BLACK>(pos)[us].non_pawn_black.update(bonus * NON_PAWN_WEIGHT / 128);

        if m.is_ok() {
            let to = m.to_sq();
            let pc = pos.piece_on(to);
            for (i, w) in [(2, 130), (4, 70), (6, 35)] {
                let idx = self.stack[ss - i].continuation_correction_history;
                self.continuation_correction_history.at_mut(idx)[pc as usize][to as usize].update(bonus * w / 128);
            }
        }

        if TRACE {
            if let Some(t) = self.tracer.as_deref_mut() {
                t.correction_update(
                    &self.shared_history,
                    &self.continuation_correction_history,
                    &self.stack,
                    pos,
                    ss,
                    bonus,
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // The history updates

    /// Updates the continuation histories for the move pairs formed by the
    /// current move and the moves played in previous plies.
    pub(super) fn update_continuation_histories(&self, ss: usize, pc: Piece, to: Square, bonus: i32) {
        const CONTHIST_BONUSES: [(usize, i32); 5] = [(1, 520), (2, 390), (3, 145), (4, 251), (6, 209)];

        // Multipliers for positive history consistency
        const CMHC_MULTIPLIERS: [i32; 6] = [94, 103, 110, 106, 119, 126];
        let mut positive_count = 0;

        for (i, weight) in CONTHIST_BONUSES {
            // Only update the first 2 continuation histories if we are in
            // check
            if self.stack[ss].in_check && i > 2 {
                break;
            }

            if self.stack[ss - i].current_move.is_ok() {
                let history_entry = &self.cont_hist(self.stack[ss - i].continuation_history)[pc as usize][to as usize];
                if history_entry.get() > 0 {
                    positive_count += 1;
                }

                let multiplier = CMHC_MULTIPLIERS[positive_count];
                history_entry.update(bonus * weight * multiplier / 65536 + 73 * (i < 2) as i32);
            }
        }
    }

    /// Updates move sorting heuristics.
    pub(super) fn update_quiet_histories<const TRACE: bool>(&mut self, pos: &Position, ss: usize, m: Move, bonus: i32) {
        let us = pos.side_to_move() as usize;
        self.main_history[us][m.raw() as usize].update(bonus); // Untuned to prevent duplicate effort

        let ply = self.stack[ss].ply as usize;
        if ply < LOW_PLY_HISTORY_SIZE {
            self.low_ply_history[ply][m.raw() as usize].update(bonus * 712 / 1024);
        }

        self.update_continuation_histories(ss, pos.moved_piece(m), m.to_sq(), bonus * 750 / 1024);

        self.shared_history.pawn_entry(pos)[pos.moved_piece(m) as usize][m.to_sq() as usize]
            .update(bonus * (if bonus > -4 { 1104 } else { 459 }) / 1024);

        if TRACE {
            if let Some(t) = self.tracer.as_deref_mut() {
                t.quiet_update(
                    &self.main_history,
                    &self.low_ply_history,
                    &self.shared_history,
                    &self.stack,
                    pos,
                    ss,
                    m,
                    bonus,
                );
            }
        }
    }

    /// The trace of a direct call of `update_continuation_histories()`.
    #[inline(always)]
    pub(super) fn trace_continuation_update<const TRACE: bool>(
        &mut self,
        ss: usize,
        pc: Piece,
        to: Square,
        bonus: i32,
    ) {
        if TRACE {
            if let Some(t) = self.tracer.as_deref_mut() {
                t.continuation_update(&self.shared_history, &self.stack, ss, pc, to, bonus);
            }
        }
    }

    /// Updates stats at the end of search() when a bestMove is found.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn update_all_stats<const TRACE: bool>(
        &mut self,
        pos: &Position,
        ss: usize,
        best_move: Move,
        prev_sq: Square,
        quiets_searched: &SearchedList,
        captures_searched: &SearchedList,
        depth: Depth,
        tt_move: Move,
        pv_node: bool,
    ) {
        let mut moved_piece = pos.moved_piece(best_move);
        let mut captured_piece: PieceType;

        let mut bonus =
            (133 * depth - 81).min(1487) + 364 * (best_move == tt_move) as i32 + self.stack[ss - 1].stat_score / 28;
        let malus = (968 * depth - 235).min(2244);

        if !pv_node {
            // Important: don't remove the cast to a 64-bit number else the
            // multiplication can overflow on 32-bit platforms which would
            // change the bench signature. C++ converts the int to u64 (a
            // negative bonus wraps), divides unsigned, and truncates back.
            let n = (quiets_searched.len() + captures_searched.len()) as u64;
            bonus += ((bonus as i64 as u64).wrapping_mul(n) / 256) as i32;
        }

        trace!(self, TRACE, event2("all_stats", "bonus", bonus as i64, "malus", malus as i64));

        if !pos.capture_stage(best_move) {
            self.update_quiet_histories::<TRACE>(pos, ss, best_move, bonus * 899 / 1024);

            // Decrease stats for all non-best quiet moves
            let mut actual_malus = malus * 1159 / 1024;
            for &m in quiets_searched.as_slice() {
                actual_malus = actual_malus * 921 / 1024;
                self.update_quiet_histories::<TRACE>(pos, ss, m, -actual_malus);
            }
        } else {
            // Increase stats for the best move in case it was a capture move
            captured_piece = type_of(pos.piece_on(best_move.to_sq()));
            self.capture_history[moved_piece as usize][best_move.to_sq() as usize][captured_piece as usize]
                .update(bonus * 1427 / 1024);
            self.trace_capture_update::<TRACE>(pos, best_move, bonus * 1427 / 1024);
        }

        // Extra penalty for a quiet early move that was not a TT move in
        // previous ply when it gets refuted.
        if prev_sq != SQ_NONE
            && self.stack[ss - 1].move_count == 1 + self.stack[ss - 1].tt_hit as i32
            && pos.captured_piece() == NO_PIECE
        {
            let pc = pos.piece_on(prev_sq);
            self.update_continuation_histories(ss - 1, pc, prev_sq, -malus * 713 / 1024);
            self.trace_continuation_update::<TRACE>(ss - 1, pc, prev_sq, -malus * 713 / 1024);
        }

        // Decrease stats for all non-best capture moves
        for &m in captures_searched.as_slice() {
            moved_piece = pos.moved_piece(m);
            captured_piece = type_of(pos.piece_on(m.to_sq()));
            self.capture_history[moved_piece as usize][m.to_sq() as usize][captured_piece as usize]
                .update(-malus * 1489 / 1024);
            self.trace_capture_update::<TRACE>(pos, m, -malus * 1489 / 1024);
        }
    }

    #[inline(always)]
    fn trace_capture_update<const TRACE: bool>(&mut self, pos: &Position, m: Move, bonus: i32) {
        if TRACE {
            if let Some(t) = self.tracer.as_deref_mut() {
                t.capture_update(&self.capture_history, pos, m, bonus);
            }
        }
    }

    #[inline(always)]
    pub(super) fn trace_ttmove_update<const TRACE: bool>(&mut self, bonus: i32) {
        if TRACE {
            let v = self.tt_move_history.get();
            if let Some(t) = self.tracer.as_deref_mut() {
                t.ttmove_update(bonus, v);
            }
        }
    }
}
