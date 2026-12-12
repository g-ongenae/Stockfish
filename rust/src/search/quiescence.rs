//! `qsearch()`: the quiescence search.

use super::*;

impl Worker {
    /// `qsearch<nodeType>()`, with the same wrapping as `search()`.
    #[inline(always)]
    pub(super) fn qsearch<const NT: NodeType, const TRACE: bool>(
        &mut self,
        pos: &mut Position,
        ss: usize,
        alpha: Value,
        beta: Value,
    ) -> Value {
        if TRACE {
            if let Some(t) = self.tracer.as_deref_mut() {
                t.enter_qsearch(pos, &self.stack[ss], alpha, beta, NT == PV, self.counters.nodes.get_own());
            }
            let value = self.qsearch_node::<NT, TRACE>(pos, ss, alpha, beta);
            trace!(self, TRACE, leave(value));
            value
        } else {
            self.qsearch_node::<NT, TRACE>(pos, ss, alpha, beta)
        }
    }

    /// Quiescence search function, which is called by the main search
    /// function with depth zero, or recursively with further decreasing
    /// depth. With depth <= 0, we "should" be using static eval only, but
    /// tactical moves may confuse the static eval. To fight this horizon
    /// effect, we implement this qsearch of tactical moves.
    fn qsearch_node<const NT: NodeType, const TRACE: bool>(
        &mut self,
        pos: &mut Position,
        ss: usize,
        mut alpha: Value,
        beta: Value,
    ) -> Value {
        const { assert!(NT != ROOT) };
        let pv_node = NT == PV;

        debug_assert!(alpha >= -VALUE_INFINITE && alpha < beta && beta <= VALUE_INFINITE);
        debug_assert!(pv_node || (alpha == beta - 1));

        let ply = self.stack[ss].ply;

        // Check if we have an upcoming move that draws by repetition
        if alpha < VALUE_DRAW && pos.upcoming_repetition(ply) {
            alpha = value_draw(self.nodes());
            trace!(self, TRACE, repetition_draw(alpha));
            if alpha >= beta {
                return alpha;
            }
        }

        let mut best_value: Value;
        let mut value: Value;
        let futility_base: Value;

        // Step 1. Initialize node
        if pv_node {
            // (ss + 1)->pv = &pv, the local line (row ply + 1), empty as C++
            // constructs it; then the line of the parent, ss->pv, cleared
            self.pv_lines[ply as usize + 1].clear();
            self.stack[ss + 1].pv = true;
            debug_assert!(self.stack[ss].pv);
            self.pv_lines[ply as usize].clear();
        }

        let mut best_move = Move::none();
        let in_check = pos.checkers() != 0;
        self.stack[ss].in_check = in_check;
        let mut move_count = 0;

        // Used to send selDepth info to GUI (selDepth counts from 1, ply from 0)
        if pv_node && self.sel_depth < ply + 1 {
            self.sel_depth = ply + 1;
        }

        // Step 2. Check for an immediate draw or maximum ply reached
        if pos.is_draw(ply) || ply >= MAX_PLY as i32 {
            if TRACE {
                let reason = if pos.is_draw(ply) { "draw" } else { "max_ply" };
                trace!(self, TRACE, immediate(reason));
            }
            return if ply >= MAX_PLY as i32 && !in_check { self.evaluate(pos) } else { VALUE_DRAW };
        }

        debug_assert!(0 <= ply && ply < MAX_PLY as i32);

        // Step 3. Transposition table lookup
        let pos_key = pos.key();
        let (tt_hit, mut tt_data, tt_writer) = self.tt.probe(pos_key);

        self.stack[ss].tt_hit = tt_hit;
        tt_data.mv = if tt_hit { tt_data.mv } else { Move::none() };
        tt_data.value = if tt_hit { value_from_tt(tt_data.value, ply, pos.rule50_count()) } else { VALUE_NONE };
        let pv_hit = tt_hit && tt_data.is_pv;
        if TRACE {
            if let Some(t) = self.tracer.as_deref_mut() {
                t.tt(&self.tt, tt_writer, tt_hit, &tt_data, pv_hit, None);
            }
        }

        // At non-PV nodes we check for an early TT cutoff
        if !pv_node
            && tt_data.depth >= DEPTH_QS
            && is_valid(tt_data.value)
            && (tt_data.bound & (if tt_data.value >= beta { BOUND_LOWER } else { BOUND_UPPER })) != 0
        {
            trace!(self, TRACE, tt_cutoff(false));
            return tt_data.value;
        }

        // Step 4. Static evaluation of the position
        let mut unadjusted_static_eval = VALUE_NONE;
        if in_check {
            best_value = -VALUE_INFINITE;
            futility_base = -VALUE_INFINITE;
            trace!(self, TRACE, qsearch_eval_in_check());
        } else {
            let correction_value = self.correction_value(pos, ss);

            if tt_hit {
                // Never assume anything about values stored in TT
                unadjusted_static_eval = tt_data.eval;

                if !is_valid(unadjusted_static_eval) {
                    unadjusted_static_eval = self.evaluate(pos);
                }

                best_value = to_corrected_static_eval(unadjusted_static_eval, correction_value);
                self.stack[ss].static_eval = best_value;

                // ttValue can be used as a better position evaluation
                if is_valid(tt_data.value)
                    && !is_decisive(tt_data.value)
                    && (tt_data.bound & (if tt_data.value > best_value { BOUND_LOWER } else { BOUND_UPPER })) != 0
                {
                    best_value = tt_data.value;
                }
            } else {
                unadjusted_static_eval = self.evaluate(pos);
                best_value = to_corrected_static_eval(unadjusted_static_eval, correction_value);
                self.stack[ss].static_eval = best_value;
            }

            let static_eval = self.stack[ss].static_eval;
            trace!(self, TRACE, qsearch_eval(unadjusted_static_eval, static_eval, best_value, correction_value));

            // Stand pat. Return immediately if static value is at least beta
            if best_value >= beta {
                debug_assert!(!is_decisive(best_value));
                best_value = (441 * best_value + 583 * beta) / 1024;

                if !tt_hit {
                    self.tt.write(
                        tt_writer,
                        pos_key,
                        VALUE_NONE,
                        false,
                        BOUND_LOWER,
                        DEPTH_UNSEARCHED,
                        Move::none(),
                        unadjusted_static_eval,
                        self.tt.generation(),
                    );
                    self.trace_store::<TRACE>("store", tt_writer);
                }
                trace!(self, TRACE, event("stand_pat"));
                return best_value;
            }

            if best_value > alpha {
                alpha = best_value;
            }

            futility_base = static_eval + 306;
        }

        let prev_move = self.stack[ss - 1].current_move;
        let prev_sq = if prev_move.is_ok() { prev_move.to_sq() } else { SQ_NONE };

        // Initialize a MovePicker object for the current position, and
        // prepare to search the moves. We presently use two stages of move
        // generator in quiescence search: captures, or evasions only when in
        // check.
        let slot = picker_slot(ply, self.stack[ss].excluded_move != Move::none());
        self.pickers[slot].renew(pos, tt_data.mv, DEPTH_QS, ply);

        // Step 5. Loop through all legal moves until no moves remain or a
        // beta cutoff occurs.
        loop {
            let mv = {
                let block = &self.shared_history.continuation_history_block;
                let c1 = block.at(self.stack[ss - 1].continuation_history);
                // contHist[] = {(ss - 1)->continuationHistory}: the picker
                // reads no other in quiescence search
                let h = Histories {
                    main_history: &self.main_history,
                    low_ply_history: &self.low_ply_history,
                    capture_history: &self.capture_history,
                    continuation_history: [c1; 6],
                    shared_history: &self.shared_history,
                };
                self.pickers[slot].next_move(pos, &h)
            };
            if mv == Move::none() {
                break;
            }
            self.trace_pick::<TRACE>(slot, mv);
            debug_assert!(mv.is_ok());

            let gives_check = pos.gives_check(mv);
            let capture = pos.capture_stage(mv);

            move_count += 1;
            trace!(self, TRACE, try_qmove(mv, move_count, capture, gives_check));

            // Step 6. Pruning
            if !is_loss(best_value) {
                // Futility pruning and moveCount pruning
                if !gives_check && mv.to_sq() != prev_sq && !is_loss(futility_base) && mv.type_of() != PROMOTION {
                    if move_count > 2 {
                        trace!(self, TRACE, prune0("move_count"));
                        continue;
                    }

                    let futility_value = futility_base + PIECE_VALUE[pos.piece_on(mv.to_sq()) as usize];

                    // If static eval + value of piece we are going to capture
                    // is much lower than alpha, we can prune this move.
                    if futility_value <= alpha {
                        best_value = best_value.max(futility_value);
                        trace!(self, TRACE, prune1("futility", "value", futility_value as i64));
                        continue;
                    }

                    // If static exchange evaluation is low enough, we can
                    // prune
                    if !pos.see_ge(mv, alpha - futility_base) {
                        best_value = best_value.max(alpha.min(futility_base));
                        trace!(self, TRACE, prune1("futility_see", "threshold", (alpha - futility_base) as i64));
                        continue;
                    }
                }

                // Skip non-captures
                if !capture {
                    trace!(self, TRACE, prune0("not_capture"));
                    continue;
                }

                // Do not search moves with bad enough SEE values
                if !pos.see_ge(mv, -74) {
                    trace!(self, TRACE, prune0("see"));
                    continue;
                }
            }

            // Step 7. Make and search the move
            self.do_move(pos, mv, gives_check, capture, ss);

            value = -self.qsearch::<NT, TRACE>(pos, ss + 1, -beta, -alpha);
            self.undo_move(pos, mv);
            trace!(self, TRACE, move_value(mv, value));

            debug_assert!(value > -VALUE_INFINITE && value < VALUE_INFINITE);

            // Step 8. Check for a new best move
            if value > best_value {
                best_value = value;
                trace!(self, TRACE, event1("new_best", "value", value as i64));

                if value > alpha {
                    best_move = mv;

                    // Update pv even in fail-high case
                    if pv_node {
                        let child = self.stack[ss + 1].pv;
                        self.pv_update(ply as usize, mv, child);
                    }

                    if value < beta {
                        // Update alpha here!
                        alpha = value;
                        trace!(self, TRACE, event1("new_alpha", "alpha", alpha as i64));
                    } else {
                        trace!(self, TRACE, event("cutoff"));
                        break; // Fail high
                    }
                }
            }
        }

        // Step 9. Check for mate and stalemate
        // All legal moves have been searched. A special case: if we are in
        // check and no legal moves were found, it is checkmate.
        if move_count == 0 {
            if in_check {
                // Checkmate!
                debug_assert!(MoveList::legal(pos).is_empty());
                trace!(self, TRACE, event("checkmate"));
                return mated_in(ply); // Plies to mate from the root
            }

            // Only check for stalemate under specific conditions
            let us = pos.side_to_move();
            if crate::bitboard::shift(pos.pieces_cp(us, PAWN), crate::types::pawn_push(us)) & !pos.pieces() == 0
                && pos.non_pawn_material(us) == 0
                && type_of(pos.captured_piece()) >= KNIGHT
                && MoveList::legal(pos).is_empty()
            {
                best_value = VALUE_DRAW;
                trace!(self, TRACE, event("stalemate"));
            }
        }

        if !is_decisive(best_value) && best_value > beta {
            best_value = (462 * best_value + 562 * beta) / 1024;
            trace!(self, TRACE, event1("fail_high_adjust", "value", best_value as i64));
        }

        // Step 10. Save gathered info in transposition table. The static
        // evaluation is saved as it was before adjustment by correction
        // history.
        self.tt.write(
            tt_writer,
            pos_key,
            value_to_tt(best_value, ply),
            pv_hit,
            if best_value >= beta { BOUND_LOWER } else { BOUND_UPPER },
            DEPTH_QS,
            best_move,
            unadjusted_static_eval,
            self.tt.generation(),
        );
        self.trace_store::<TRACE>("store", tt_writer);

        // The search is now complete
        debug_assert!(-VALUE_INFINITE < best_value && best_value < VALUE_INFINITE);
        best_value
    }
}
