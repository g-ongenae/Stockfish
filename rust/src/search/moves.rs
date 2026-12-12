//! Steps 14 to 24 of `search()`: the loop through the moves of a node, and
//! what it writes once done.

use super::*;

impl Worker {
    /// Steps 14 to 24 of `search()`, from the label `moves_loop` on, with
    /// the locals of the node as steps 1 to 13 left them (node.rs). Inlined
    /// in `search_node()`, its only caller: the search is one function, as
    /// in C++. (Its conditions are written as in C++, hence the allowed
    /// lint.)
    #[allow(clippy::cognitive_complexity, clippy::nonminimal_bool)]
    #[inline(always)]
    pub(super) fn moves_loop<const NT: NodeType, const TRACE: bool>(
        &mut self,
        pos: &mut Position,
        ss: usize,
        node: Node,
    ) -> Value {
        let Node {
            mut alpha,
            beta,
            mut depth,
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
        } = node;
        let pv_node = NT != NON_PV;
        let root_node = NT == ROOT;
        let all_node = !(pv_node || cut_node);

        let mut mv: Move;
        let mut extension: Depth;
        let mut new_depth: Depth;
        let mut value: Value;
        let mut capture: bool;

        let mut captures_searched = SearchedList::new(Move::none());
        let mut quiets_searched = SearchedList::new(Move::none());

        let mut best_value = -VALUE_INFINITE;
        // (lowered only by the tablebase probe of step 7, not ported)
        let max_value = VALUE_INFINITE;
        let mut best_move = Move::none();

        let slot = picker_slot(ply, excluded_move != Move::none());
        self.pickers[slot].renew(pos, tt_data.mv, depth, ply);

        value = best_value;

        let mut move_count = 0;

        // Step 14. Loop through all legal moves until no moves remain or a
        // beta cutoff occurs.
        loop {
            mv = {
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

            // At root obey the "searchmoves" option and skip moves not listed
            // in Root Move List. In MultiPV mode we also skip PV moves that
            // have been already searched and those of lower "TB rank" if we
            // are in a TB root position.
            if root_node && !self.root_moves[self.pv_idx..self.pv_last].iter().any(|rm| rm.pv[0] == mv) {
                trace!(self, TRACE, skip(mv, "root"));
                continue;
            }

            move_count += 1;
            self.stack[ss].move_count = move_count;

            if root_node && self.is_mainthread() && self.nodes() > NODES_LIMIT_OUTPUT {
                let s = uci::move_to_string(mv, pos.is_chess960());
                let info = InfoIteration { depth, currmove: &s, currmovenumber: move_count as usize + self.pv_idx };
                (self.main_manager().updates.on_iter)(&info);
            }
            if pv_node {
                self.stack[ss + 1].pv = false;
            }

            extension = 0;
            capture = pos.capture_stage(mv);
            let moved_piece = pos.moved_piece(mv);
            let gives_check = pos.gives_check(mv);

            // Calculate new depth for this move
            new_depth = depth - 1;

            let mut r = self.reduction(improving, depth, move_count);

            // Decrease reduction for PvNodes
            if pv_node {
                r -= 512;
            }

            // Increase reduction for ttPv nodes
            // (*Scaler) Larger values scale well.
            if self.stack[ss].tt_pv {
                r += 929;
            }

            trace!(self, TRACE, try_move(mv, move_count, capture, gives_check, r));

            // Step 15. Pruning at shallow depths.
            // Depth conditions are important for mate finding.
            if !root_node && pos.non_pawn_material(us) != 0 && !is_loss(best_value) {
                // Skip quiet moves if movecount exceeds our threshold
                if move_count >= (3 + depth * depth) / (2 - improving as i32) {
                    self.pickers[slot].skip_quiet_moves();
                    trace!(self, TRACE, event("skip_quiets"));
                }

                // Reduced depth of the next LMR search
                let mut lmr_depth = new_depth - r / 1024;

                if capture || gives_check {
                    let captured_piece = pos.piece_on(mv.to_sq());
                    let capt_hist = self.capture_history[moved_piece as usize][mv.to_sq() as usize]
                        [type_of(captured_piece) as usize]
                        .get() as i32;

                    // Futility pruning for captures
                    if !gives_check && lmr_depth < 8 {
                        let futility_value = self.stack[ss].static_eval
                            + 234
                            + 247 * lmr_depth
                            + PIECE_VALUE[captured_piece as usize]
                            + 134 * capt_hist / 1024;

                        if futility_value <= alpha {
                            trace!(self, TRACE, prune1("capture_futility", "value", futility_value as i64));
                            continue;
                        }
                    }

                    // SEE based pruning for captures and checks.
                    // Avoid pruning sacrifices of our last piece for
                    // stalemate.
                    let margin = 177 * depth + capt_hist * 34 / 1024;
                    if (alpha >= VALUE_DRAW || pos.non_pawn_material(us) != PIECE_VALUE[moved_piece as usize])
                        && !pos.see_ge(mv, -margin)
                    {
                        trace!(self, TRACE, prune1("capture_see", "margin", margin as i64));
                        continue;
                    }
                } else if !self.stack[ss].follow_pv || !pv_node {
                    let to = mv.to_sq() as usize;
                    let mut history = self.cont_hist(self.stack[ss - 1].continuation_history)[moved_piece as usize][to]
                        .get() as i32
                        + self.cont_hist(self.stack[ss - 2].continuation_history)[moved_piece as usize][to].get()
                            as i32
                        + self.shared_history.pawn_entry(pos)[moved_piece as usize][to].get() as i32;

                    // Continuation history based pruning
                    if history < -4136 * depth {
                        trace!(self, TRACE, prune1("continuation_history", "history", history as i64));
                        continue;
                    }

                    history += 69 * self.main_history[us as usize][mv.raw() as usize].get() as i32 / 32;

                    // (*Scaler): Generally, lower divisors scale well
                    lmr_depth += history / lmr_divisor(depth);

                    let futility_value = self.stack[ss].static_eval
                        + 119 * lmr_depth
                        + 90 * (self.stack[ss].static_eval > alpha) as i32
                        + 164;

                    // Futility pruning: parent node
                    // (*Scaler): Generally, more frequent futility pruning
                    // scales well
                    if !in_check && lmr_depth < 12 && futility_value <= alpha {
                        if best_value <= futility_value && !is_decisive(best_value) && !is_win(futility_value) {
                            best_value = futility_value;
                        }
                        trace!(
                            self,
                            TRACE,
                            prune2("quiet_futility", "value", futility_value as i64, "lmr_depth", lmr_depth as i64)
                        );
                        continue;
                    }

                    lmr_depth = lmr_depth.max(0);

                    // Prune moves with negative SEE
                    if !pos.see_ge(mv, -23 * lmr_depth * lmr_depth) {
                        trace!(self, TRACE, prune1("quiet_see", "lmr_depth", lmr_depth as i64));
                        continue;
                    }
                }
            }

            // Step 16. Singular Extensions
            //
            // We check for "only moves": if one move fails high on (alpha,
            // beta) but all others fail low on (alpha-s, beta-s), then that
            // move is singular. Singular moves are extended to better estimate
            // the result of the (putatively) forced line. If it's
            // non-singular, we may do some pruning or reduction.
            //
            // Recursive excluded search is avoided. The `excludedMove`
            // mechanism was historically a hack and remains a bit fragile.
            //
            // (*Scaler) Generally, higher singularBeta (i.e closer to ttValue)
            // and lower extension margins scale well.
            if !root_node
                && mv == tt_data.mv
                && excluded_move == Move::none()
                && depth >= 6 + self.stack[ss].tt_pv as i32
                && is_valid(tt_data.value)
                && !is_decisive(tt_data.value)
                && (tt_data.bound & BOUND_LOWER) != 0
                && tt_data.depth >= depth - 3
                && !is_shuffling(mv, &self.stack, ss, pos)
                && !self.seek_mate
            {
                let tt_pv = self.stack[ss].tt_pv;
                let singular_beta = tt_data.value - (59 + 66 * (tt_pv && !pv_node) as i32) * depth / 63;
                let singular_depth = new_depth / 2;

                self.stack[ss].excluded_move = mv;
                trace!(self, TRACE, event2("singular", "beta", singular_beta as i64, "depth", singular_depth as i64));
                value =
                    self.search::<NON_PV, TRACE>(pos, ss, singular_beta - 1, singular_beta, singular_depth, cut_node);
                self.stack[ss].excluded_move = Move::none();

                if value < singular_beta {
                    let corr_val_adj = correction_value.abs() / 198368;
                    let double_margin = -2 + 204 * pv_node as i32
                        - 152 * (!tt_capture) as i32
                        - corr_val_adj
                        - 1175 * self.tt_move_history.get() as i32 / 114178
                        - (ply > self.root_depth) as i32 * 38;
                    let triple_margin = 70 + 279 * pv_node as i32 - 188 * (!tt_capture) as i32
                        + 81 * self.stack[ss].tt_pv as i32
                        - corr_val_adj
                        - (ply > self.root_depth) as i32 * 43;

                    extension = 1
                        + (value < singular_beta - double_margin) as i32
                        + (value < singular_beta - triple_margin) as i32;

                    depth += 1;
                    trace!(
                        self,
                        TRACE,
                        event2("singular_extension", "extension", extension as i64, "depth", depth as i64)
                    );
                }
                // Multi-cut pruning
                // Our ttMove is assumed to fail high based on the bound of the
                // TT entry, and if after excluding the ttMove with a reduced
                // search we fail high over the original beta, we assume this
                // expected cut-node is not singular (multiple moves fail
                // high), and we can prune the whole subtree by returning a
                // softbound.
                else if value >= beta && !is_decisive(value) {
                    self.tt_move_history.update(-421 - 110 * depth);
                    self.trace_ttmove_update::<TRACE>(-421 - 110 * depth);

                    if !in_check && value > self.stack[ss].static_eval {
                        let bonus = ((value - self.stack[ss].static_eval) * 664 / 1024)
                            .clamp(-CORRECTION_HISTORY_LIMIT / 4, CORRECTION_HISTORY_LIMIT / 4);
                        self.update_correction_history::<TRACE>(pos, ss, bonus);
                    }

                    trace!(self, TRACE, event("multi_cut"));
                    return value;
                }
                // Negative extensions
                // If other moves failed high over (ttValue - margin) without
                // the ttMove on a reduced search, but we cannot do multi-cut
                // because (ttValue - margin) is lower than the original beta,
                // we do not know if the ttMove is singular or can do a
                // multi-cut, so we reduce the ttMove in favor of other moves
                // based on some conditions:

                // If the ttMove is assumed to fail high over current beta or
                // if we are on a cutNode
                else if tt_data.value >= beta || cut_node {
                    extension = -3;
                    trace!(self, TRACE, event("negative_extension"));
                }
            }

            let node_count = if root_node { self.nodes() } else { 0 };

            // Step 17. Make the move
            self.do_move(pos, mv, gives_check, capture, ss);

            // Add extension to new depth
            new_depth += extension;

            // Step 18. Compute and apply late moves reductions/extensions (LMR)

            // Decrease reduction for PvNodes (*Scaler)
            if self.stack[ss].tt_pv {
                r -= 3023
                    + pv_node as i32 * 1004
                    + (tt_data.value > alpha) as i32 * 885
                    + (tt_data.depth >= depth) as i32 * (816 + cut_node as i32 * 940);
            }

            // Base reduction offset to compensate for other tweaks
            r += 697;

            r -= move_count * 65;
            r -= correction_value.abs() / 26310;

            // Increase reduction for cut nodes
            if cut_node {
                r += 4026 + 933 * (tt_data.mv == Move::none()) as i32;
            }

            // Increase reduction if ttMove is a capture
            if tt_capture {
                r += 1079;
            }

            // Increase reduction if next ply has a lot of fail high
            if self.stack[ss + 1].cutoff_cnt > 1 {
                r += 264 + 1095 * (self.stack[ss + 1].cutoff_cnt > 2) as i32 + 1138 * all_node as i32;
            }
            // For first picked move (ttMove) reduce reduction
            else if mv == tt_data.mv {
                r -= 2179;
            }

            let stat_score = if capture {
                873 * PIECE_VALUE[pos.captured_piece() as usize] / 128
                    + self.capture_history[moved_piece as usize][mv.to_sq() as usize]
                        [type_of(pos.captured_piece()) as usize]
                        .get() as i32
            } else {
                let to = mv.to_sq() as usize;
                (2252 * self.main_history[us as usize][mv.raw() as usize].get() as i32
                    + 1126
                        * self.cont_hist(self.stack[ss - 1].continuation_history)[moved_piece as usize][to].get()
                            as i32
                    + 1093
                        * self.cont_hist(self.stack[ss - 2].continuation_history)[moved_piece as usize][to].get()
                            as i32)
                    / 1024
            };
            self.stack[ss].stat_score = stat_score;

            // Decrease/increase reduction for moves with a good/bad history
            r -= stat_score * 439 / 4096;

            if !capture && !is_decisive(alpha) {
                r += 3 * (alpha - eval).clamp(-64, 96);
            }

            // Scale up reductions for expected ALL nodes
            if all_node {
                r += r * 276 / (256 * depth + 268);
            }

            // When seeking a mate, reduce non-checking moves more and checking
            // moves less
            if self.seek_mate && r > 0 {
                r += (if gives_check { -r } else { r }) / 4;
            }

            // Apply the computed LMR
            if depth >= 2 && move_count > 1 {
                // In general we want to cap the LMR depth search at newDepth,
                // but when reduction is negative, we allow this move a limited
                // search extension beyond the first move depth. To avoid
                // search explosion, extensions are not allowed deep, relative
                // to rootDepth, in the search tree.
                let d: Depth =
                    1.max(new_depth + (-r / 1024).min(if ply < 2 * self.root_depth { 2 } else { 0 })) + pv_node as i32;

                self.stack[ss].reduction = new_depth - d;
                trace!(self, TRACE, event3("lmr", "reduction", r as i64, "depth", d as i64, "stat", stat_score as i64));
                value = -self.search::<NON_PV, TRACE>(pos, ss + 1, -(alpha + 1), -alpha, d, true);
                self.stack[ss].reduction = 0;

                // Do a full-depth search when reduced LMR search fails high
                // (*Scaler) Shallower searches here don't scale well
                if value > alpha {
                    // Adjust full-depth search based on LMR results - if the
                    // result was good enough search deeper, if it was bad
                    // enough search shallower.
                    let do_deeper_search = d < new_depth && value > best_value + 53;
                    let do_shallower_search = value < best_value + 8;

                    new_depth += do_deeper_search as i32 - do_shallower_search as i32;

                    if new_depth > d {
                        trace!(self, TRACE, event1("lmr_research", "depth", new_depth as i64));
                        value = -self.search::<NON_PV, TRACE>(pos, ss + 1, -(alpha + 1), -alpha, new_depth, !cut_node);
                    }

                    // Post LMR continuation history updates
                    self.update_continuation_histories(ss, moved_piece, mv.to_sq(), 1334);
                    self.trace_continuation_update::<TRACE>(ss, moved_piece, mv.to_sq(), 1334);
                }
            }
            // Step 19. Full-depth search when LMR is skipped
            else if !pv_node || move_count > 1 {
                // Increase reduction if ttMove is not present
                if tt_data.mv == Move::none() {
                    r += 1127;
                }

                // If expected reduction is high, we reduce search depth here
                trace!(self, TRACE, event2("full_depth", "reduction", r as i64, "stat", stat_score as i64));
                value = -self.search::<NON_PV, TRACE>(
                    pos,
                    ss + 1,
                    -(alpha + 1),
                    -alpha,
                    new_depth - (r > 5234) as i32 - (r > 5487 && new_depth > 2) as i32,
                    !cut_node,
                );
            }

            // Step 20. For PV nodes only, do a full PV search on the first
            // move or after a fail high, otherwise let the parent node fail
            // low with value <= alpha and try another move.
            if pv_node && (move_count == 1 || value > alpha) {
                self.stack[ss + 1].pv = true;
                self.pv_lines[ply as usize + 1].clear();

                // Extend move from transposition table if we are about to dive
                // into qsearch. Decisive score handling improves mate finding
                // and retrograde analysis.
                if mv == tt_data.mv
                    && ((is_valid(tt_data.value) && is_decisive(tt_data.value) && tt_data.depth > 0)
                        || tt_data.depth > 1)
                {
                    new_depth = new_depth.max(1);
                }

                trace!(self, TRACE, event1("pv_search", "depth", new_depth as i64));
                value = -self.search::<PV, TRACE>(pos, ss + 1, -beta, -alpha, new_depth, false);
            }

            // Step 21. Undo move
            self.undo_move(pos, mv);
            trace!(self, TRACE, move_value(mv, value));

            debug_assert!(value > -VALUE_INFINITE && value < VALUE_INFINITE);

            // Step 22. Check for a new best move
            // If a stop occurred, the value of the search cannot be trusted,
            // and we return immediately without updating the best move,
            // principal variation or transposition table.
            if self.flags.stop.load(Relaxed) {
                trace!(self, TRACE, event("stopped"));
                return VALUE_ZERO;
            }

            if root_node {
                self.update_root_move::<TRACE>(mv, value, node_count, move_count, alpha, beta, ply);
            }

            // If we have an alternative move equal in value to the current
            // bestmove, we sometimes promote it to bestmove by pretending it
            // just exceeds alpha (but not beta).
            let inc = (value == best_value
                && ply + 2 >= self.root_depth
                && (self.nodes() as i32 & 14) == 0
                && !is_win(value.abs() + 1)) as i32;

            if value + inc > best_value {
                best_value = value;
                trace!(self, TRACE, event2("new_best", "value", value as i64, "inc", inc as i64));

                if value + inc > alpha {
                    best_move = mv;

                    // Update PV even in fail-high case
                    if pv_node && !root_node {
                        let child = self.stack[ss + 1].pv;
                        self.pv_update(ply as usize, mv, child);
                    }

                    if value >= beta {
                        // (*Scaler) Infrequent and small updates scale well
                        self.stack[ss].cutoff_cnt += ((extension < 2) || pv_node) as i32;
                        let cnt = self.stack[ss].cutoff_cnt;
                        trace!(self, TRACE, event1("cutoff", "cutoff_count", cnt as i64));
                        debug_assert!(value >= beta); // Fail high
                        break;
                    }

                    // Reduce other moves if we have found at least one score
                    // improvement
                    if depth > 3 && depth < 12 && !is_decisive(value) {
                        depth -= 3;
                    }

                    debug_assert!(depth > 0);
                    alpha = value; // Update alpha! Always alpha < beta
                    trace!(self, TRACE, event2("new_alpha", "alpha", alpha as i64, "depth", depth as i64));
                }
            }

            // If the move is worse than some previously searched move,
            // remember it, to update its stats later.
            if mv != best_move && move_count as usize <= SEARCHEDLIST_CAPACITY {
                if capture {
                    captures_searched.push(mv);
                } else {
                    quiets_searched.push(mv);
                }
            }
        }

        // Step 23. Check for mate and stalemate, otherwise update
        // bestmove/countermove stats

        debug_assert!(move_count != 0 || !in_check || excluded_move != Move::none() || MoveList::legal(pos).is_empty());

        // Adjust best value for fail high cases
        if best_value >= beta && !is_decisive(best_value) && !is_decisive(alpha) {
            best_value = (best_value * depth + beta) / (depth + 1);
            trace!(self, TRACE, event1("fail_high_adjust", "value", best_value as i64));
        }

        // All legal moves have been searched: if there are no legal moves, it
        // must be a mate or a stalemate (just a fail low score if we are in a
        // singular extension search).
        if move_count == 0 {
            best_value = if excluded_move != Move::none() {
                alpha
            } else if in_check {
                mated_in(ply)
            } else {
                VALUE_DRAW
            };
            trace!(self, TRACE, event1("no_moves", "value", best_value as i64));
        }
        // If there is a move that produces search value greater than alpha,
        // we update the stats of searched moves.
        else if best_move != Move::none() {
            self.update_all_stats::<TRACE>(
                pos,
                ss,
                best_move,
                prev_sq,
                &quiets_searched,
                &captures_searched,
                depth,
                tt_data.mv,
                pv_node,
            );
            if !pv_node {
                let bonus = if best_move == tt_data.mv { 918 } else { -747 };
                self.tt_move_history.update(bonus);
                self.trace_ttmove_update::<TRACE>(bonus);
            }
        }
        // Bonus for prior quiet countermove that caused the fail low
        else if !prior_capture && prev_sq != SQ_NONE {
            let mut bonus_scale = -241;
            bonus_scale -= self.stack[ss - 1].stat_score / 98;
            bonus_scale += (59 * depth).min(420);
            bonus_scale += 186 * (self.stack[ss - 1].move_count > 9) as i32;
            bonus_scale += 142 * (!in_check && best_value <= self.stack[ss].static_eval - 106) as i32;
            bonus_scale +=
                159 * (!self.stack[ss - 1].in_check && best_value <= -self.stack[ss - 1].static_eval - 68) as i32;

            bonus_scale = bonus_scale.max(0);

            // scaledBonus ranges from 0 to roughly 2.3M, overflows happen for
            // multipliers larger than 900
            let scaled_bonus = (150 * depth - 85).min(1337) * bonus_scale;

            let pc = pos.piece_on(prev_sq);
            self.update_continuation_histories(ss - 1, pc, prev_sq, scaled_bonus * 263 / 16384);
            self.trace_continuation_update::<TRACE>(ss - 1, pc, prev_sq, scaled_bonus * 263 / 16384);

            self.main_history[not_color(us) as usize][prev_move.raw() as usize].update(scaled_bonus * 215 / 32768);

            let pawn = type_of(pc) != PAWN && prev_move.type_of() != PROMOTION;
            if pawn {
                self.shared_history.pawn_entry(pos)[pc as usize][prev_sq as usize].update(scaled_bonus * 324 / 8192);
            }
            if TRACE {
                if let Some(t) = self.tracer.as_deref_mut() {
                    t.prior_quiet_update(&self.main_history, &self.shared_history, pos, prev_move, scaled_bonus, pawn);
                }
            }
        }
        // Bonus for prior capture countermove that caused the fail low
        else if prev_sq != SQ_NONE {
            debug_assert!(prior_capture);

            let captured_piece = pos.captured_piece();
            debug_assert!(captured_piece != NO_PIECE);
            self.capture_history[pos.piece_on(prev_sq) as usize][prev_sq as usize][type_of(captured_piece) as usize]
                .update(892);
            if TRACE {
                if let Some(t) = self.tracer.as_deref_mut() {
                    t.prior_capture_update(&self.capture_history, pos, prev_sq);
                }
            }
        }

        if pv_node {
            best_value = best_value.min(max_value);
        }

        // If no good move is found and the previous position was ttPv, then
        // the previous opponent move is probably good and the new position is
        // added to the search tree.
        if best_value <= alpha {
            self.stack[ss].tt_pv = self.stack[ss].tt_pv || self.stack[ss - 1].tt_pv;
        }

        // Step 24. Write gathered information in transposition table. Note
        // that the static evaluation is saved as it was before correction
        // history.
        if excluded_move == Move::none() && !(root_node && self.pv_idx != 0) {
            let bound = if best_value >= beta {
                BOUND_LOWER
            } else if pv_node && best_move != Move::none() {
                BOUND_EXACT
            } else {
                BOUND_UPPER
            };
            let tt_pv = self.stack[ss].tt_pv;
            self.tt.write(
                tt_writer,
                pos_key,
                value_to_tt(best_value, ply),
                tt_pv,
                bound,
                if move_count != 0 { depth } else { (MAX_PLY as Depth - 1).min(depth + 6) },
                best_move,
                unadjusted_static_eval,
                self.tt.generation(),
            );
            self.trace_store::<TRACE>("store", tt_writer);
        }

        // Adjust correction history if the best move is not a capture and the
        // error direction matches whether we are above/below bounds.
        if !in_check
            && !(best_move != Move::none() && pos.capture(best_move))
            && (best_value > self.stack[ss].static_eval) == (best_move != Move::none())
        {
            let bonus =
                ((best_value - self.stack[ss].static_eval) * depth * (if best_move != Move::none() { 12 } else { 18 })
                    / 128)
                    .clamp(-CORRECTION_HISTORY_LIMIT / 4, CORRECTION_HISTORY_LIMIT / 4);
            self.update_correction_history::<TRACE>(pos, ss, 1061 * bonus / 1024);
        }

        // The search is now complete
        debug_assert!(-VALUE_INFINITE < best_value && best_value < VALUE_INFINITE);
        best_value
    }
}
