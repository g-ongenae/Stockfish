//! The events of the updates of the history tables, with the values the
//! entries hold after the update.

use super::{SearchTracer, PIECE_TO_CHAR};
use crate::history::*;
use crate::position::{square_to_string, Position};
use crate::search::Stack;
use crate::types::*;

impl SearchTracer {
    /// The continuation history entries updated by
    /// update_continuation_histories().
    fn continuation_values(shared: &SharedHistories, stack: &[Stack], ss: usize, pc: Piece, to: Square) -> String {
        let mut s = String::new();
        for i in [1, 2, 3, 4, 6] {
            if stack[ss].in_check && i > 2 {
                break;
            }
            if !s.is_empty() {
                s.push(',');
            }
            if stack[ss - i].current_move.is_ok() {
                let h = shared.continuation_history_block.at(stack[ss - i].continuation_history);
                s += &h[pc as usize][to as usize].get().to_string();
            } else {
                s.push('-');
            }
        }
        s
    }

    #[allow(clippy::too_many_arguments)]
    pub fn quiet_update(
        &mut self,
        main_history: &ButterflyHistory,
        low_ply_history: &LowPlyHistory,
        shared: &SharedHistories,
        stack: &[Stack],
        pos: &Position,
        ss: usize,
        m: Move,
        bonus: i32,
    ) {
        let us = pos.side_to_move() as usize;
        let pc = pos.moved_piece(m);
        let to = m.to_sq();

        self.begin("quiet_update")
            .put_move("move", m)
            .put("bonus", bonus as i64)
            .put("main", main_history[us][m.raw() as usize].get() as i64);
        let ply = stack[ss].ply as usize;
        if ply < LOW_PLY_HISTORY_SIZE {
            self.put("low_ply", low_ply_history[ply][m.raw() as usize].get() as i64);
        }
        let values = Self::continuation_values(shared, stack, ss, pc, to);
        self.put_str("continuation", &values)
            .put("pawn", shared.pawn_entry(pos)[pc as usize][to as usize].get() as i64)
            .commit(false);
    }

    pub fn continuation_update(
        &mut self,
        shared: &SharedHistories,
        stack: &[Stack],
        ss: usize,
        pc: Piece,
        to: Square,
        bonus: i32,
    ) {
        let piece = (PIECE_TO_CHAR[pc as usize] as char).to_string();
        let values = Self::continuation_values(shared, stack, ss, pc, to);
        self.begin("continuation_update")
            .put_str("piece", &piece)
            .put_str("to", &square_to_string(to))
            .put("bonus", bonus as i64)
            .put_str("values", &values)
            .commit(false);
    }

    pub fn capture_update(&mut self, capture_history: &CapturePieceToHistory, pos: &Position, m: Move, bonus: i32) {
        let pc = pos.moved_piece(m);
        let captured = type_of(pos.piece_on(m.to_sq()));
        self.begin("capture_update")
            .put_move("move", m)
            .put("bonus", bonus as i64)
            .put("value", capture_history[pc as usize][m.to_sq() as usize][captured as usize].get() as i64)
            .commit(false);
    }

    pub fn correction_update(
        &mut self,
        shared: &SharedHistories,
        cch: &ContinuationCorrectionHistory,
        stack: &[Stack],
        pos: &Position,
        ss: usize,
        bonus: i32,
    ) {
        let us = pos.side_to_move() as usize;
        let m = stack[ss - 1].current_move;

        self.begin("correction_update")
            .put("bonus", bonus as i64)
            .put("pawn", shared.pawn_correction_entry(pos)[us].pawn.get() as i64)
            .put("minor", shared.minor_piece_correction_entry(pos)[us].minor.get() as i64)
            .put("white", shared.nonpawn_correction_entry::<WHITE>(pos)[us].non_pawn_white.get() as i64)
            .put("black", shared.nonpawn_correction_entry::<BLACK>(pos)[us].non_pawn_black.get() as i64);
        if m.is_ok() {
            let to = m.to_sq() as usize;
            let pc = pos.piece_on(m.to_sq()) as usize;
            let v = |i: usize| cch.at(stack[ss - i].continuation_correction_history)[pc][to].get();
            let s = format!("{},{},{}", v(2), v(4), v(6));
            self.put_str("continuation", &s);
        }
        self.commit(false);
    }

    pub fn eval_diff_update(
        &mut self,
        main_history: &ButterflyHistory,
        shared: &SharedHistories,
        pos: &Position,
        m: Move,
        bonus: i32,
        pawn: bool,
    ) {
        self.prior_update("eval_diff_update", main_history, shared, pos, m, bonus, pawn);
    }

    pub fn prior_quiet_update(
        &mut self,
        main_history: &ButterflyHistory,
        shared: &SharedHistories,
        pos: &Position,
        m: Move,
        bonus: i32,
        pawn: bool,
    ) {
        self.prior_update("prior_quiet_update", main_history, shared, pos, m, bonus, pawn);
    }

    #[allow(clippy::too_many_arguments)]
    fn prior_update(
        &mut self,
        name: &str,
        main_history: &ButterflyHistory,
        shared: &SharedHistories,
        pos: &Position,
        m: Move,
        bonus: i32,
        pawn: bool,
    ) {
        let prev_sq = m.to_sq();
        self.begin(name)
            .put_move("move", m)
            .put("bonus", bonus as i64)
            .put("main", main_history[not_color(pos.side_to_move()) as usize][m.raw() as usize].get() as i64);
        if pawn {
            self.put("pawn", shared.pawn_entry(pos)[pos.piece_on(prev_sq) as usize][prev_sq as usize].get() as i64);
        }
        self.commit(false);
    }

    pub fn prior_capture_update(&mut self, capture_history: &CapturePieceToHistory, pos: &Position, prev_sq: Square) {
        let v = capture_history[pos.piece_on(prev_sq) as usize][prev_sq as usize]
            [type_of(pos.captured_piece()) as usize]
            .get();
        self.begin("prior_capture_update")
            .put_str("to", &square_to_string(prev_sq))
            .put("value", v as i64)
            .commit(false);
    }

    pub fn ttmove_update(&mut self, bonus: i32, value: i16) {
        self.begin("ttmove_update").put("bonus", bonus as i64).put("value", value as i64).commit(false);
    }
}
