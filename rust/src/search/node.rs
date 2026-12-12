//! `search()`: the entry of a node and steps 1 to 13.

use super::*;

impl Worker {
    /// `search<nodeType>()`, the main search function for both PV and non-PV
    /// nodes. With `TRACE`, the entry and the result of each node are
    /// recorded around `search_node()`, as in the C++ tracing binary;
    /// without it this is `search_node()` itself.
    #[inline(always)]
    pub(super) fn search<const NT: NodeType, const TRACE: bool>(
        &mut self,
        pos: &mut Position,
        ss: usize,
        alpha: Value,
        beta: Value,
        depth: Depth,
        cut_node: bool,
    ) -> Value {
        if TRACE {
            if let Some(t) = self.tracer.as_deref_mut() {
                t.enter_search(pos, &self.stack[ss], alpha, beta, depth, NT, cut_node, self.counters.nodes.get_own());
            }
            let value = self.search_node::<NT, TRACE>(pos, ss, alpha, beta, depth, cut_node);
            trace!(self, TRACE, leave(value));
            value
        } else {
            self.search_node::<NT, TRACE>(pos, ss, alpha, beta, depth, cut_node)
        }
    }

    /// Main search function for both PV and non-PV nodes. (Its conditions
    /// are written as in C++, hence the allowed lint.)
    #[allow(clippy::cognitive_complexity, clippy::nonminimal_bool)]
    fn search_node<const NT: NodeType, const TRACE: bool>(
        &mut self,
        pos: &mut Position,
        ss: usize,
        mut alpha: Value,
        mut beta: Value,
        mut depth: Depth,
        cut_node: bool,
    ) -> Value {
        let pv_node = NT != NON_PV;
        let root_node = NT == ROOT;
        let all_node = !(pv_node || cut_node);

        // Dive into quiescence search when the depth reaches zero
        if depth <= 0 {
            return if pv_node {
                self.qsearch::<PV, TRACE>(pos, ss, alpha, beta)
            } else {
                self.qsearch::<NON_PV, TRACE>(pos, ss, alpha, beta)
            };
        }

        // Limit the depth if extensions made it too large
        depth = depth.min(MAX_PLY as Depth - 1);

        // Check if we have an upcoming move that draws by repetition
        if !root_node && alpha < VALUE_DRAW && pos.upcoming_repetition(self.stack[ss].ply) {
            alpha = value_draw(self.nodes());
            trace!(self, TRACE, repetition_draw(alpha));
            if alpha >= beta {
                return alpha;
            }
        }

        debug_assert!(-VALUE_INFINITE <= alpha && alpha < beta && beta <= VALUE_INFINITE);
        debug_assert!(pv_node || (alpha == beta - 1));
        debug_assert!(0 < depth && depth < MAX_PLY as Depth);
        debug_assert!(!(pv_node && cut_node));

        // The local PV line of the node (`PVMoves pv`), empty
        let ply = self.stack[ss].ply;
        if pv_node {
            self.pv_lines[ply as usize + 1].clear();
        }

        // Step 1. Initialize node
        let in_check = pos.checkers() != 0;
        self.stack[ss].in_check = in_check;
        let prior_capture = pos.captured_piece() != NO_PIECE;
        let us = pos.side_to_move();
        self.stack[ss].move_count = 0;
        // (`bestValue` and `maxValue` are those of the move loop, see moves.rs)

        self.stack[ss].follow_pv = root_node
            || (self.stack[ss - 1].follow_pv
                && ((ply - 1) as usize) < self.last_iteration_idx_pv.len()
                && self.stack[ss - 1].current_move == self.last_iteration_idx_pv.as_slice()[(ply - 1) as usize]);

        // Check for the available remaining time
        if self.is_mainthread() {
            self.check_time();
        }

        // Used to send selDepth info to GUI (selDepth counts from 1, ply from 0)
        if pv_node && self.sel_depth < ply + 1 {
            self.sel_depth = ply + 1;
        }

        if !root_node {
            // Step 2. Check for aborted search or immediate draw
            let stop = self.flags.stop.load(Relaxed);
            if stop || pos.is_draw(ply) || ply >= MAX_PLY as i32 {
                if TRACE {
                    let reason = if stop {
                        "stop"
                    } else if pos.is_draw(ply) {
                        "draw"
                    } else {
                        "max_ply"
                    };
                    trace!(self, TRACE, immediate(reason));
                }
                return if ply >= MAX_PLY as i32 && !in_check { self.evaluate(pos) } else { value_draw(self.nodes()) };
            }

            // Step 3. Mate distance pruning. Even if we mate at the next move
            // our score would be at best mate_in(ss->ply + 1), but if alpha is
            // already bigger because a shorter mate was found upward in the
            // tree then there is no need to search because we will never beat
            // the current alpha. Equal and opposite logic applies when being
            // mated. In either case, return a fail-high score.
            alpha = mated_in(ply).max(alpha);
            beta = mate_in(ply + 1).min(beta);
            if alpha >= beta {
                trace!(self, TRACE, event("mate_distance_cutoff"));
                return alpha;
            }
        }

        debug_assert!(0 <= ply && ply < MAX_PLY as i32);

        let prev_move = self.stack[ss - 1].current_move;
        let prev_sq = if prev_move.is_ok() { prev_move.to_sq() } else { SQ_NONE };
        // (`bestMove` is that of the move loop)
        let prior_reduction = self.stack[ss - 1].reduction;
        self.stack[ss - 1].reduction = 0;
        self.stack[ss].stat_score = 0;
        self.stack[ss + 2].cutoff_cnt = 0;
        self.stack[ss + 1].prior_nmp_fail_high = 0;

        let correction_value = self.correction_value(pos, ss);

        // Step 4. Transposition table lookup
        let excluded_move = self.stack[ss].excluded_move;
        let pos_key = pos.key();
        let (tt_hit, mut tt_data, tt_writer) = self.tt.probe(pos_key);

        self.stack[ss].tt_hit = tt_hit;
        tt_data.mv = if root_node {
            self.root_moves[self.pv_idx].pv[0]
        } else if tt_hit {
            tt_data.mv
        } else {
            Move::none()
        };
        tt_data.value = if tt_hit { value_from_tt(tt_data.value, ply, pos.rule50_count()) } else { VALUE_NONE };
        if excluded_move == Move::none() {
            self.stack[ss].tt_pv = pv_node || (tt_hit && tt_data.is_pv);
        }
        let tt_capture = tt_data.mv != Move::none() && pos.capture_stage(tt_data.mv);
        if TRACE {
            let tt_pv = self.stack[ss].tt_pv;
            if let Some(t) = self.tracer.as_deref_mut() {
                t.tt(&self.tt, tt_writer, tt_hit, &tt_data, tt_pv, Some(tt_capture));
            }
        }

        // Step 5. Static evaluation of the position
        let mut unadjusted_static_eval = VALUE_NONE;
        let mut eval: Value;

        // Skip early pruning when in check
        if in_check {
            eval = self.stack[ss - 2].static_eval;
            self.stack[ss].static_eval = eval;
        } else if excluded_move != Move::none() {
            eval = self.stack[ss].static_eval;
            unadjusted_static_eval = eval;
        } else if tt_hit {
            // Never assume anything about values stored in TT
            unadjusted_static_eval = tt_data.eval;
            if !is_valid(unadjusted_static_eval) {
                unadjusted_static_eval = self.evaluate(pos);
            }

            eval = to_corrected_static_eval(unadjusted_static_eval, correction_value);
            self.stack[ss].static_eval = eval;

            // ttValue can be used as a better position evaluation
            if is_valid(tt_data.value)
                && (tt_data.bound & (if tt_data.value > eval { BOUND_LOWER } else { BOUND_UPPER })) != 0
            {
                eval = tt_data.value;
            }
        } else {
            unadjusted_static_eval = self.evaluate(pos);
            eval = to_corrected_static_eval(unadjusted_static_eval, correction_value);
            self.stack[ss].static_eval = eval;

            // Static evaluation is saved as it was before adjustment by
            // correction history
            let tt_pv = self.stack[ss].tt_pv;
            self.tt.write(
                tt_writer,
                pos_key,
                VALUE_NONE,
                tt_pv,
                BOUND_NONE,
                DEPTH_UNSEARCHED,
                Move::none(),
                unadjusted_static_eval,
                self.tt.generation(),
            );
            self.trace_store::<TRACE>("store", tt_writer);
        }

        // Set up the improving flag, which is true if current static
        // evaluation is bigger than the previous static evaluation at our turn
        // (if we were in check at our previous move we go back until we
        // weren't in check) and is false otherwise. The improving flag is used
        // in various pruning heuristics. Similarly, opponentWorsening is true
        // if our static evaluation is better for us than at the last ply.
        // Read here for the next lines only: from step 10 on, C++ reads
        // ss->staticEval again at each use, and so does the port, since the
        // null move verification search runs at this ply, on this entry of
        // the stack, and leaves there its own corrected evaluation (the
        // correction history may have changed in the meantime).
        let static_eval = self.stack[ss].static_eval;
        let mut improving = static_eval > self.stack[ss - 2].static_eval;
        let opponent_worsening = static_eval > -self.stack[ss - 1].static_eval;
        trace!(
            self,
            TRACE,
            static_eval(unadjusted_static_eval, static_eval, eval, correction_value, improving, opponent_worsening)
        );

        // Hindsight adjustment of reductions based on static evaluation
        // difference
        if prior_reduction >= 3 && !opponent_worsening {
            depth += 1;
            trace!(self, TRACE, event1("hindsight_extension", "depth", depth as i64));
        }
        if prior_reduction >= 2 && depth >= 2 && self.stack[ss].static_eval + self.stack[ss - 1].static_eval > 166 {
            depth -= 1;
            trace!(self, TRACE, event1("hindsight_reduction", "depth", depth as i64));
        }

        // Step 6. At non-PV nodes we check for an early TT cutoff. Note that
        // we always check the validity of the TT value because of access
        // races.
        if !pv_node
            && excluded_move == Move::none()
            && is_valid(tt_data.value)
            && tt_data.depth > depth - (tt_data.value <= beta) as i32
        {
            // Case A: TT entry can produce a cutoff
            if (tt_data.bound & (if tt_data.value >= beta { BOUND_LOWER } else { BOUND_UPPER })) != 0
                && (cut_node == (tt_data.value >= beta) || depth > 4)
            {
                // If the ttMove is quiet, update move sorting heuristics on TT
                // hit
                if tt_data.mv != Move::none() && tt_data.value >= beta {
                    // Bonus for a quiet ttMove that fails high
                    if !tt_capture {
                        self.update_quiet_histories::<TRACE>(pos, ss, tt_data.mv, 131 * depth);
                    }

                    // Extra penalty for early quiet moves of the previous ply
                    if prev_sq != SQ_NONE && self.stack[ss - 1].move_count < 5 && !prior_capture {
                        let pc = pos.piece_on(prev_sq);
                        self.update_continuation_histories(ss - 1, pc, prev_sq, -2210);
                        self.trace_continuation_update::<TRACE>(ss - 1, pc, prev_sq, -2210);
                    }
                }

                // Partial workaround for the graph history interaction
                // problem. For high rule50 counts don't produce transposition
                // table cutoffs.
                if pos.rule50_count() < 96 {
                    if depth >= 7 && tt_data.mv != Move::none() && pos.legal(tt_data.mv) && !is_decisive(tt_data.value)
                    {
                        pos.do_move(tt_data.mv);
                        let next_pos_key = pos.key();
                        let (_, tt_data_next, _) = self.tt.probe(next_pos_key);
                        pos.undo_move(tt_data.mv);

                        // Check that the ttValue after the tt move would also
                        // trigger a cutoff
                        if !is_valid(tt_data_next.value) {
                            trace!(self, TRACE, tt_cutoff(true));
                            return tt_data.value;
                        }

                        if (tt_data.value >= beta) == (-tt_data_next.value >= beta) {
                            trace!(self, TRACE, tt_cutoff(true));
                            return tt_data.value;
                        }

                        trace!(self, TRACE, event1("tt_cutoff_refused", "next_value", tt_data_next.value as i64));
                    } else {
                        trace!(self, TRACE, tt_cutoff(false));
                        return tt_data.value;
                    }
                } else {
                    trace!(self, TRACE, event("tt_cutoff_rule50"));
                }
            }
            // Case B: No cutoff, but depth was sufficient, so the bound points
            // the wrong way.
            else if depth > 5 {
                // If such a mismatch is the only reason cutoff failed, the TT
                // entry is now useless
                self.tt.penalize(tt_writer, 1);
                self.trace_store::<TRACE>("tt_penalize", tt_writer);
            }
        }

        // Step 7. Tablebases probe: not ported (no tablebases), and the
        // cardinality is 0 without them, so C++ never probes either.
        debug_assert!(self.tb_config.cardinality == 0);

        'moves_loop: {
            if in_check {
                break 'moves_loop;
            }

            // Use static evaluation difference to improve quiet move ordering
            if prev_move.is_ok() && !self.stack[ss - 1].in_check && !prior_capture {
                let eval_diff = (-(self.stack[ss - 1].static_eval + self.stack[ss].static_eval)).clamp(-189, 194) + 60;
                self.main_history[not_color(us) as usize][prev_move.raw() as usize].update(eval_diff * 11);
                let pawn = !tt_hit && type_of(pos.piece_on(prev_sq)) != PAWN && prev_move.type_of() != PROMOTION;
                if pawn {
                    self.shared_history.pawn_entry(pos)[pos.piece_on(prev_sq) as usize][prev_sq as usize]
                        .update(eval_diff * 13);
                }
                if TRACE {
                    if let Some(t) = self.tracer.as_deref_mut() {
                        t.eval_diff_update(&self.main_history, &self.shared_history, pos, prev_move, eval_diff, pawn);
                    }
                }
            }

            // Step 8. Razoring
            // If eval is really low, skip search entirely and return the
            // qsearch value
            if all_node && eval < alpha - 342 * depth && !self.seek_mate {
                trace!(self, TRACE, event("razoring"));
                return self.qsearch::<NON_PV, TRACE>(pos, ss, alpha, beta);
            }

            // Step 9. Futility pruning: child node
            // The depth condition is important for mate finding. It should NOT
            // be tuned.
            if !self.stack[ss].tt_pv
                && depth < (if self.seek_mate { 6 } else { 19 })
                && eval >= beta
                && (tt_data.mv == Move::none() || tt_capture)
                && !is_loss(beta)
                && !is_win(eval)
            {
                let mut futility_mult: Value = (45 + depth * 4).min(85);
                futility_mult -= 20 * (!self.stack[ss].tt_hit) as i32;

                let futility_margin = futility_mult * depth
                    - (2789 * improving as i32 + 335 * opponent_worsening as i32) * futility_mult / 1024
                    + correction_value.abs() / 198435;

                if eval - futility_margin >= beta {
                    trace!(self, TRACE, event1("futility_pruning", "margin", futility_margin as i64));
                    return (661 * beta + 363 * eval) / 1024;
                }
            }

            // Step 10. Null move search with verification search
            if cut_node
                && self.stack[ss].static_eval + 50 * self.stack[ss].prior_nmp_fail_high
                    >= beta - 13 * depth - 47 * improving as i32 + 365
                && excluded_move == Move::none()
                && pos.non_pawn_material(us) != 0
                && ply >= self.nmp_min_ply
                && beta >= -2000
            {
                debug_assert!(self.stack[ss - 1].current_move != Move::null());

                // Null move dynamic reduction based on depth
                // Odd threads reduce one ply less
                let mut r: Depth =
                    7 + depth / 3 + ((self.stack[ss].static_eval - beta) / 256).max(0) - (self.search_idx() & 1) as i32;
                r -= self.seek_mate as i32 * r / 2;
                self.do_null_move(pos, ss);
                trace!(self, TRACE, null_move(r));

                let null_value = -self.search::<NON_PV, TRACE>(pos, ss + 1, -beta, -beta + 1, depth - r, false);

                self.undo_null_move(pos);
                trace!(self, TRACE, event1("null_move_result", "value", null_value as i64));

                // Do not return unproven mate or TB scores
                if null_value >= beta && !is_win(null_value) {
                    if self.nmp_min_ply != 0 || depth < 16 {
                        self.stack[ss].prior_nmp_fail_high += 1;
                        return null_value;
                    }

                    // Recursive verification is not allowed
                    debug_assert!(self.nmp_min_ply == 0);

                    // Do verification search at high depths, with null move
                    // pruning disabled until ply exceeds nmpMinPly.
                    self.nmp_min_ply = ply + 3 * (depth - r) / 4;
                    let min_ply = self.nmp_min_ply;
                    trace!(self, TRACE, event1("null_move_verification", "min_ply", min_ply as i64));

                    let v = self.search::<NON_PV, TRACE>(pos, ss, beta - 1, beta, depth - r, false);

                    self.nmp_min_ply = 0;
                    trace!(self, TRACE, event1("null_move_verification_result", "value", v as i64));

                    if v >= beta {
                        self.stack[ss].prior_nmp_fail_high += 1;
                        return null_value;
                    }
                }
            }

            improving |= self.stack[ss].static_eval >= beta;

            // Step 11. Internal iterative reductions
            // At sufficient depth, reduce depth for PV/Cut nodes without a
            // TTMove. (*Scaler) Making IIR more aggressive scales poorly.
            if !self.stack[ss].follow_pv && !all_node && depth >= 6 && tt_data.mv == Move::none() {
                depth -= 1;
                trace!(self, TRACE, event1("iir", "depth", depth as i64));
            }

            // Step 12. ProbCut
            // If we have a good enough capture (or queen promotion) and a
            // reduced search returns a value much above beta, we can (almost)
            // safely prune the previous move.
            let prob_cut_beta = beta + 241 - 64 * improving as i32;
            if depth >= 3 && !is_decisive(beta) && !(is_valid(tt_data.value) && tt_data.value < prob_cut_beta) {
                debug_assert!(prob_cut_beta < VALUE_INFINITE && prob_cut_beta > beta);

                let slot = picker_slot(ply, excluded_move != Move::none());
                self.pickers[slot].renew_probcut(pos, tt_data.mv, prob_cut_beta - self.stack[ss].static_eval);
                let prob_cut_depth = depth - if improving { 5 } else { 3 };
                trace!(self, TRACE, event2("probcut", "beta", prob_cut_beta as i64, "depth", prob_cut_depth as i64));

                loop {
                    let mv = {
                        let h = histories!(self, ss);
                        self.pickers[slot].next_move(pos, &h)
                    };
                    if mv == Move::none() {
                        break;
                    }
                    self.trace_pick::<TRACE>(slot, mv);
                    debug_assert!(mv.is_ok());

                    if mv == excluded_move {
                        trace!(self, TRACE, skip(mv, "excluded"));
                        continue;
                    }

                    let capture = pos.capture_stage(mv);
                    debug_assert!(capture);

                    let gives_check = pos.gives_check(mv);
                    self.do_move(pos, mv, gives_check, capture, ss);
                    trace!(self, TRACE, probcut_move(mv));
                    // Perform a preliminary qsearch to verify that the move
                    // holds
                    let mut value = -self.qsearch::<NON_PV, TRACE>(pos, ss + 1, -prob_cut_beta, -prob_cut_beta + 1);

                    // If the qsearch held, perform the regular search
                    if value >= prob_cut_beta && prob_cut_depth > 0 {
                        value = -self.search::<NON_PV, TRACE>(
                            pos,
                            ss + 1,
                            -prob_cut_beta,
                            -prob_cut_beta + 1,
                            prob_cut_depth,
                            !cut_node,
                        );
                    }

                    self.undo_move(pos, mv);
                    trace!(self, TRACE, move_value(mv, value));

                    if value >= prob_cut_beta {
                        // Save ProbCut data into transposition table
                        let tt_pv = self.stack[ss].tt_pv;
                        self.tt.write(
                            tt_writer,
                            pos_key,
                            value_to_tt(value, ply),
                            tt_pv,
                            BOUND_LOWER,
                            prob_cut_depth + 1,
                            mv,
                            unadjusted_static_eval,
                            self.tt.generation(),
                        );
                        self.trace_store::<TRACE>("store", tt_writer);

                        if !is_decisive(value) {
                            trace!(self, TRACE, event("probcut_cutoff"));
                            return value - (prob_cut_beta - beta);
                        }
                    }
                }
            }
        }

        // moves_loop: When in check, search starts here

        // Step 13. A small ProbCut idea
        let prob_cut_beta = beta + 428;
        if (tt_data.bound & BOUND_LOWER) != 0
            && tt_data.depth >= depth - 4
            && tt_data.value >= prob_cut_beta
            && !is_decisive(beta)
            && is_valid(tt_data.value)
            && !is_decisive(tt_data.value)
            && !self.seek_mate
        {
            trace!(self, TRACE, event("small_probcut"));
            return prob_cut_beta;
        }

        // Steps 14 to 24, a tail call inlined here: the function is still
        // that of C++, cut in two files.
        let node = Node {
            alpha,
            beta,
            depth,
            cut_node,
            in_check,
            prior_capture,
            us,
            ply,
            prev_move,
            prev_sq,
            correction_value,
            excluded_move,
            pos_key,
            tt_data,
            tt_writer,
            tt_capture,
            unadjusted_static_eval,
            eval,
            improving,
        };
        self.moves_loop::<NT, TRACE>(pos, ss, node)
    }
}

/// What steps 1 to 13 of `search()` hand to the move loop, steps 14 to 24
/// (moves.rs): the locals of C++'s `search()` that the move loop reads, as
/// they are at the label `moves_loop`.
#[derive(Clone, Copy)]
pub(super) struct Node {
    pub alpha: Value,
    pub beta: Value,
    pub depth: Depth,
    pub cut_node: bool,
    pub in_check: bool,
    pub prior_capture: bool,
    pub us: Color,
    pub ply: i32,
    pub prev_move: Move,
    pub prev_sq: Square,
    pub correction_value: i32,
    pub excluded_move: Move,
    pub pos_key: Key,
    pub tt_data: TTData,
    pub tt_writer: TTWriter,
    pub tt_capture: bool,
    pub unadjusted_static_eval: Value,
    pub eval: Value,
    pub improving: bool,
}
