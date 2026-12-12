//! `start_searching()` and the iterative deepening loop.

use super::*;

/// `interpolate()` of `misc.h` with doubles: `y0 + (y1 - y0) * (x - x0) /
/// (x1 - x0)`.
#[inline]
fn interpolate_f64(x: F64, x0: f64, x1: f64, y0: f64, y1: f64) -> F64 {
    debug_assert!(x0 != x1);
    y0 + (F64(y1) - y0) * (x - x0) / (F64(x1) - x0)
}

/// `interpolate()` of `misc.h` with `i64` abscissae and double ordinates:
/// the differences of the abscissae are taken in integers, then converted.
#[inline]
fn interpolate_i64(x: i64, x0: i64, x1: i64, y0: f64, y1: f64) -> F64 {
    debug_assert!(x0 != x1);
    y0 + (F64(y1) - y0) * F64::from_i64(x.wrapping_sub(x0)) / F64::from_i64(x1.wrapping_sub(x0))
}

impl Worker {
    // -----------------------------------------------------------------------
    // start_searching and iterative deepening

    /// `start_searching()`: called when the program receives the UCI 'go'
    /// command. It searches from the root position and outputs the
    /// "bestmove". `TRACE` selects the instance of the search with the trace
    /// hooks (see `searchtrace.rs`).
    pub fn start_searching<const TRACE: bool>(&mut self) {
        self.accumulator_stack.reset();

        // Non-main threads go directly to iterative_deepening()
        if !self.is_mainthread() {
            self.iterative_deepening::<TRACE>();
            return;
        }

        let us = self.root_pos.side_to_move();
        let game_ply = self.root_pos.game_ply();
        let tm_options = TmOptions::of(&self.search_options);
        let mm = self.manager.as_deref_mut().unwrap();
        mm.tm.init(&mut self.limits, us, game_ply, tm_options, &mut mm.original_time_adjust);
        self.tt.new_search();
        (self.main_manager().updates.on_start)();

        if self.root_moves.is_empty() {
            let v = if self.root_pos.checkers() != 0 { -VALUE_MATE } else { VALUE_DRAW };
            let info = InfoShort { depth: 0, score: Score::new(v, &self.root_pos) };
            let updates = self.main_manager().updates.clone();
            (updates.on_update_no_moves)(&info);
            (updates.on_bestmove)(&uci::move_to_string(Move::none(), false), "");
            return;
        }

        // Main thread starts non-main threads, and begins own search
        self.helpers.start_searching();
        let mut uci_pv_sent = self.iterative_deepening::<TRACE>();

        // When we reach the maximum depth, we can arrive here without a raise
        // of threads.stop. However, if we are pondering or in an infinite
        // search, the UCI protocol states that we shouldn't print the best
        // move before the GUI sends a "stop" or "ponderhit" command. We
        // therefore simply wait here until the GUI sends one of those
        // commands.
        while !self.flags.stop.load(Relaxed) && (self.flags.ponder.load(Relaxed) || self.limits.infinite != 0) {
            std::thread::yield_now();
        }

        // Stop the threads if not already stopped (also raise the stop if
        // "ponderhit" just reset threads.ponder).
        self.flags.stop.store(true, Relaxed);

        // Wait until all threads have finished
        self.helpers.wait_for_search_finished();

        // When playing in 'nodes as time' mode, subtract the searched nodes
        // from the available ones before exiting.
        if self.limits.npmsec != 0 {
            let n = (self.flags.nodes_searched() as i64).wrapping_sub(self.limits.inc[us as usize]);
            self.main_manager().tm.advance_nodes_time(n);
        }

        let skill = Skill::new(
            self.search_options.skill_level,
            if self.search_options.limit_strength { self.search_options.uci_elo } else { 0 },
        );

        // The workers of the other threads, idle now; bestThread is this one
        // (index 0) or one of them (index i is helpers[i - 1])
        let helpers = self.helpers.clone();
        let mut others = helpers.workers();

        let best_thread = if self.limits.depth == 0 && !skill.enabled() {
            let mut all: Vec<&RootMoves> = Vec::with_capacity(1 + others.len());
            all.push(&self.root_moves);
            all.extend(others.iter().map(|w| &w.root_moves));
            get_best_thread(&all)
        } else {
            0
        };

        let tt = self.tt.clone();
        let nodes = self.flags.nodes_searched();
        let tb_hits = self.flags.tb_hits();
        let mut mm = self.manager.take().unwrap();
        let best: &mut Worker = if best_thread == 0 { self } else { &mut others[best_thread - 1] };

        mm.best_previous_score = best.root_moves[0].score;
        mm.best_previous_average_score = best.root_moves[0].average_score;

        // C++ passes the root position of the main worker; every worker has
        // the same one (set from the same position by start_thinking()), and
        // it comes back unchanged
        if best.root_moves[0].pv.len() == 1 && best.root_moves[0].extract_ponder_from_tt(&tt, &mut best.root_pos) {
            uci_pv_sent = false;
        }

        // Send PV info if it has changed since last output in
        // iterative_deepening()
        if !uci_pv_sent || best_thread != 0 {
            let depth = best.root_depth;
            best.output_pv_of(&mm, nodes, tb_hits, depth);
        }

        // In rare cases, output_pv() may change the ponder move through
        // syzygy_extend_pv()
        let chess960 = best.root_pos.is_chess960();
        let ponder = if best.root_moves[0].pv.len() > 1 {
            uci::move_to_string(best.root_moves[0].pv[1], chess960)
        } else {
            String::new()
        };

        let bestmove = uci::move_to_string(best.root_moves[0].pv[0], chess960);
        drop(others);
        (mm.updates.on_bestmove)(&bestmove, &ponder);
        self.manager = Some(mm);
    }

    /// Main iterative deepening loop. It calls search() repeatedly with
    /// increasing depth until the allocated thinking time has been consumed,
    /// the user stops the search, or the maximum search depth is reached.
    fn iterative_deepening<const TRACE: bool>(&mut self) -> bool {
        let main_thread = self.is_mainthread();

        let mut last_best_move_pv: Vec<Move> = Vec::with_capacity(MAX_PLY);
        let mut last_best_move_depth: Depth = 0;
        let mut last_best_move_score: Value = -VALUE_INFINITE;

        let mut alpha: Value;
        let mut beta: Value;
        let mut best_value: Value = -VALUE_INFINITE;
        let us = self.root_pos.side_to_move();
        let mut time_reduction = F64(1.0);
        let mut tot_best_move_changes = F64(0.0);
        let mut delta: i32;
        let mut iter_idx: usize = 0;

        // The stack, as C++ allocates it zeroed for each search, with room
        // for (ss - 7) to (ss + 2)
        self.stack.fill(Stack::default());
        let ss = STACK_OFFSET;

        for i in (1..=7).rev() {
            let s = &mut self.stack[ss - i];
            s.continuation_history = ContinuationHistoryBlock::index(false, NO_CAPTURES, NO_PIECE, 0); // Use as a sentinel
            s.continuation_correction_history = ContinuationCorrectionHistory::index(NO_PIECE, 0);
            s.static_eval = VALUE_NONE;
        }

        for i in 0..=MAX_PLY + 2 {
            self.stack[ss + i].ply = i as i32;
        }

        // ss->pv = &pv: row 0 of the PV lines
        self.stack[ss].pv = true;
        self.pv_lines[0].clear();

        if main_thread {
            let mm = self.main_manager();
            if mm.best_previous_score == VALUE_INFINITE {
                mm.iter_value = [VALUE_ZERO; 4];
            } else {
                mm.iter_value = [mm.best_previous_score; 4];
            }
        }

        let mut multi_pv = self.search_options.multi_pv;
        let mut skill = Skill::new(
            self.search_options.skill_level,
            if self.search_options.limit_strength { self.search_options.uci_elo } else { 0 },
        );

        // When playing with strength handicap enable MultiPV search that we
        // will use behind-the-scenes to retrieve a set of possible moves.
        if skill.enabled() {
            multi_pv = multi_pv.max(4);
        }

        multi_pv = multi_pv.min(self.root_moves.len());

        let mut search_again_counter = 0;
        let mut fail_high_recovery = 0;
        let mut uci_pv_sent = false;

        self.low_ply_history.fill_all(102);

        for c in [WHITE, BLACK] {
            for e in self.main_history[c as usize].iter_mut() {
                e.set((e.get() as i32 * 729 / 1024) as i16);
            }
        }

        let (generation, n_root) = (self.tt.generation(), self.root_moves.len());
        trace!(self, TRACE, start(generation, n_root));

        // The position searched: the root position, lent to the search
        let mut pos = std::mem::take(&mut self.root_pos);
        pos.reserve_states(MAX_PLY + 10);

        // Iterative deepening loop until requested to stop or the target
        // depth is reached
        while self.root_depth + 1 < MAX_PLY as Depth
            && !self.flags.stop.load(Relaxed)
            && !(self.limits.depth != 0 && main_thread && self.root_depth >= self.limits.depth)
        {
            self.root_depth += 1;
            let root_depth = self.root_depth;
            trace!(self, TRACE, iteration(root_depth));

            // Do not tune these values. They are not intended for playing
            // strength.
            let seek_mate_threshold = 750 + 220000 / (self.root_depth * self.root_depth);

            // Signal the start of a new iteration
            if main_thread {
                uci_pv_sent = false;
            }

            // Save the last iteration's scores before the first PV line is
            // searched and all the move scores except the (new) PV are set to
            // -VALUE_INFINITE.
            for (i, rm) in self.root_moves.iter_mut().enumerate() {
                rm.previous_score = rm.score;
                rm.previous_pv.clone_from(&rm.pv);
                rm.previous_score_exact = i < multi_pv;
            }

            let mut pv_first = 0;
            self.pv_last = 0;

            if !self.flags.increase_depth.load(Relaxed) {
                search_again_counter += 1;
            }

            // MultiPV loop: we perform a full root search for each PV line
            self.pv_idx = 0;
            while self.pv_idx < multi_pv {
                let pv_idx = self.pv_idx;
                if pv_idx == self.pv_last {
                    pv_first = self.pv_last;
                    self.pv_last += 1;
                    while self.pv_last < self.root_moves.len() {
                        if self.root_moves[self.pv_last].tb_rank != self.root_moves[pv_first].tb_rank {
                            break;
                        }
                        self.pv_last += 1;
                    }
                }

                self.last_iteration_idx_pv.assign(&self.root_moves[pv_idx].previous_pv);

                // Reset UCI info selDepth for each depth and each PV line
                self.sel_depth = 0;

                // Reset aspiration window starting size
                let mss = self.root_moves[pv_idx].mean_squared_score;
                delta = (5 + self.search_idx() % 8 + (mss.abs() / 10193) as usize) as i32;
                let avg = self.root_moves[pv_idx].average_score;
                alpha = (avg - delta).max(-VALUE_INFINITE);
                beta = (avg + delta).min(VALUE_INFINITE);

                self.seek_mate = self.root_moves[pv_idx].previous_score != -VALUE_INFINITE
                    && self.root_moves[pv_idx].previous_score.abs() >= seek_mate_threshold;

                // Adjust optimism based on root move's averageScore
                self.optimism[us as usize] = 456 * avg / (avg.abs() + 85);
                self.optimism[not_color(us) as usize] = -self.optimism[us as usize];

                // Start with a small aspiration window and, in the case of a
                // fail high/low, enlarge the window progressively.
                let mut failed_high_cnt = 0;
                if pv_idx == 0 {
                    fail_high_recovery = (fail_high_recovery - 2).max(0);
                }
                loop {
                    // Adjust the effective depth searched, but ensure at least
                    // one effective increment for every four searchAgain steps
                    // (see issue #2717).
                    let adjusted_depth = 1.max(
                        self.root_depth - failed_high_cnt - fail_high_recovery - 3 * (search_again_counter + 1) / 4,
                    );
                    let (opt, seek_mate) = (self.optimism[us as usize], self.seek_mate);
                    trace!(self, TRACE, aspiration(adjusted_depth, alpha, beta, delta, avg, opt, seek_mate));
                    best_value = self.search::<ROOT, TRACE>(&mut pos, ss, alpha, beta, adjusted_depth, false);

                    // Bring the best move to the front. It is critical that
                    // sorting is done with a stable algorithm because all the
                    // values but the first and eventually the new best one is
                    // set to -VALUE_INFINITE and we want to keep the same
                    // order for all the moves except the new PV that goes to
                    // the front. Note that in the case of MultiPV search the
                    // already searched PV lines are preserved.
                    stable_sort(&mut self.root_moves[pv_idx..self.pv_last]);
                    let stopped = self.flags.stop.load(Relaxed);
                    trace!(self, TRACE, aspiration_result(best_value, alpha, beta, stopped));

                    // If search has been stopped, we break immediately.
                    // Sorting is safe because RootMoves is still valid,
                    // although it refers to the previous iteration.
                    if stopped {
                        break;
                    }

                    // When failing high/low give some update before a
                    // re-search. To avoid excessive output that could hang
                    // GUIs like Fritz 19, only start at nodes > 10M (rather
                    // than depth N, which can be reached quickly).
                    if main_thread
                        && multi_pv == 1
                        && (best_value <= alpha || best_value >= beta)
                        && self.nodes() > NODES_LIMIT_OUTPUT
                    {
                        self.root_pos = std::mem::take(&mut pos);
                        self.output_pv(self.root_depth);
                        pos = std::mem::take(&mut self.root_pos);
                    }

                    // In case of failing low/high increase aspiration window
                    // and re-search, otherwise exit the loop.
                    if best_value <= alpha {
                        beta = alpha;
                        alpha = (best_value - delta).max(-VALUE_INFINITE);

                        failed_high_cnt = 0;
                        if main_thread {
                            self.main_manager().stop_on_ponderhit = false;
                        }
                    } else if best_value >= beta {
                        alpha = (beta - delta).max(alpha);
                        beta = (best_value + delta).min(VALUE_INFINITE);
                        failed_high_cnt += 1;
                    } else {
                        break;
                    }

                    delta += 47 * delta / 128;

                    debug_assert!(alpha >= -VALUE_INFINITE && beta <= VALUE_INFINITE);
                }

                // Gradually increase depth after reduced depth search
                if failed_high_cnt > 0 && pv_idx == 0 {
                    fail_high_recovery = (failed_high_cnt + 1) / 2 + 2;
                }

                let stopped = self.flags.stop.load(Relaxed);
                if stopped && pv_idx != 0 {
                    self.guard_aborted_multipv_line(pv_idx, multi_pv);
                }

                // Sort the PV lines searched so far and update the GUI
                stable_sort(&mut self.root_moves[pv_first..pv_idx + 1]);

                if main_thread && !stopped && (pv_idx + 1 == multi_pv || self.nodes() > NODES_LIMIT_OUTPUT) {
                    self.root_pos = std::mem::take(&mut pos);
                    self.output_pv(self.root_depth);
                    pos = std::mem::take(&mut self.root_pos);
                    uci_pv_sent = pv_idx + 1 == multi_pv;
                }

                if stopped {
                    break;
                }
                self.pv_idx += 1;
            }

            let stopped = self.flags.stop.load(Relaxed);
            let forgotten_mate = last_best_move_score != -VALUE_INFINITE
                && is_mate_or_mated(last_best_move_score)
                && (self.root_moves[0].score.abs() < last_best_move_score.abs() || self.root_moves[0].is_inexact());

            if !stopped {
                if last_best_move_pv.is_empty() || last_best_move_pv[0] != self.root_moves[0].pv[0] {
                    last_best_move_depth = self.root_depth;
                }

                // Do not replace (shorter) mate scores from a previous
                // iteration
                if !forgotten_mate {
                    last_best_move_pv.clone_from(&self.root_moves[0].pv);
                    last_best_move_score = self.root_moves[0].score;
                }
            }

            let aborted_loss_search = stopped && self.pv_idx == 0 && self.root_moves[0].is_exact_loss();

            // An exact mated-in/TB-loss score from an aborted search cannot be
            // trusted: the loss could be delayed or refuted upon exploring the
            // remaining root-moves. Thus here we roll back to the score from
            // the previous iteration. We do the same if a search has failed to
            // recover a mate score that was found in a previous iteration.
            if aborted_loss_search || (self.root_moves[0].score != -VALUE_INFINITE && forgotten_mate) {
                // Bring the last best move to the front for best thread
                // selection
                if !last_best_move_pv.is_empty() {
                    if let Some(i) = self.root_moves.iter().position(|rm| rm.pv[0] == last_best_move_pv[0]) {
                        self.root_moves[..=i].rotate_right(1);
                    }
                    let rm = &mut self.root_moves[0];
                    rm.score = last_best_move_score;
                    rm.uci_score = last_best_move_score;
                    rm.pv.clone_from(&last_best_move_pv);
                    rm.unset_inexact();

                    if main_thread {
                        uci_pv_sent = false;
                    }
                }
                // For an aborted d1 search we label the loss score as inexact
                else if aborted_loss_search {
                    self.root_moves[0].inexact_lower = true;
                }
            }

            // Have we found a "mate in x" after a completed iteration?
            if self.limits.mate != 0
                && !stopped
                && is_mate_or_mated(self.root_moves[0].score)
                && VALUE_MATE - self.root_moves[0].score.abs() <= 2 * self.limits.mate
            {
                self.flags.stop.store(true, Relaxed);
            }

            if TRACE {
                let stopped = self.flags.stop.load(Relaxed);
                if let Some(t) = self.tracer.as_deref_mut() {
                    t.iteration_end(&self.root_moves[0], self.counters.nodes.get_own(), self.root_depth, stopped);
                }
            }

            if !main_thread {
                continue;
            }

            // If the skill level is enabled and time is up, pick a
            // sub-optimal best move
            if skill.enabled() && skill.time_to_pick(self.root_depth) {
                let mm = self.manager.as_deref_mut().unwrap();
                skill.pick_best(&self.root_moves, multi_pv, skill_rng(&mut mm.skill_rng));
            }

            // Do we have time for the next iteration? Can we stop searching
            // now?
            if self.limits.use_time_management()
                && !self.flags.stop.load(Relaxed)
                && !self.manager.as_deref().unwrap().stop_on_ponderhit
            {
                let nodes_effort: u64 = self.root_moves[0].effort.wrapping_mul(100000) / 1u64.max(self.nodes());

                let mm = self.manager.as_deref_mut().unwrap();
                let by_average = F64::from_i32(mm.best_previous_average_score - best_value);
                let by_iteration = F64::from_i32(mm.iter_value[iter_idx] - best_value);
                let mut falling_eval = (11.48 + 2.30 * by_average + 1.1 * by_iteration) / 100.0;
                falling_eval = fp::clamp(falling_eval, 0.576, 1.728);

                // If the bestMove is stable over several iterations, reduce
                // time accordingly
                let age = F64::from_i32(self.root_depth - last_best_move_depth);
                time_reduction = fp::clamp(interpolate_f64(age, 4.96, 18.79, 0.639, 1.712), 0.629, 1.544);

                let reduction = (1.468 + F64(mm.previous_time_reduction)) / (2.284 * time_reduction);

                // Age out and update PV variability metric
                tot_best_move_changes = tot_best_move_changes / 2.0;
                for c in self.flags.counters.iter() {
                    // (a u32 on 32-bit targets: see misc.rs)
                    #[allow(clippy::useless_conversion)]
                    let changes = u64::from(c.best_move_changes.load(Relaxed));
                    tot_best_move_changes = tot_best_move_changes + F64::from_u64(changes);
                    c.best_move_changes.store(0, Relaxed);
                }

                let threads_size = F64::from_u64(self.flags.size() as u64);
                let best_move_instability = 1.077 + 2.229 * tot_best_move_changes / threads_size;

                let effort = interpolate_i64(nodes_effort as i64, 75800, 104510, 0.969, 0.714);
                let high_best_move_effort = fp::clamp(effort, 0.693, 0.838);

                let optimum = F64::from_i64(mm.tm.optimum());
                // C++'s left-to-right order of the products
                let partial = optimum * falling_eval * reduction;
                let mut total_time = partial * best_move_instability * high_best_move_effort;

                if self.root_moves.len() == 1 {
                    // Cap used time to 0.5s for a better viewer experience
                    total_time = fp::min(500.0 * F64::from_i64(self.limits.npmsec.max(1)), total_time);
                }

                let flags = &self.flags;
                let elapsed_time = F64::from_i64(mm.tm.elapsed(|| flags.nodes_searched()));

                // Stop the search if we have exceeded totalTime or maximum
                // time, or if we know that there are no better moves in the
                // analysed line(s).
                if elapsed_time > fp::min(total_time, F64::from_i64(mm.tm.maximum()))
                    || self.root_moves[multi_pv - 1].score >= mate_in(3)
                    || self.root_moves[0].score == mated_in(2)
                {
                    // If we are allowed to ponder do not stop the search now
                    // but keep pondering until the GUI sends "ponderhit" or
                    // "stop".
                    if self.flags.ponder.load(Relaxed) {
                        mm.stop_on_ponderhit = true;
                    } else {
                        self.flags.stop.store(true, Relaxed);
                    }
                } else {
                    self.flags
                        .increase_depth
                        .store(self.flags.ponder.load(Relaxed) || elapsed_time <= total_time * 0.50, Relaxed);
                }
            }

            self.main_manager().iter_value[iter_idx] = best_value;
            iter_idx = (iter_idx + 1) & 3;
        }

        self.root_pos = pos;

        if !main_thread {
            return false;
        }

        self.main_manager().previous_time_reduction = time_reduction.0;

        // If the skill level is enabled, swap the best PV line with the
        // sub-optimal one
        if skill.enabled() {
            let pick = if skill.best != Move::none() {
                skill.best
            } else {
                let mm = self.manager.as_deref_mut().unwrap();
                skill.pick_best(&self.root_moves, multi_pv, skill_rng(&mut mm.skill_rng))
            };
            if pick != self.root_moves[0].pv[0] {
                let i = self.root_moves.iter().position(|rm| rm.pv[0] == pick).unwrap();
                self.root_moves.swap(0, i);
                uci_pv_sent = false;
            }
        }

        uci_pv_sent
    }

    /// The handling of an aborted search of a MultiPV line other than the
    /// first, in `iterative_deepening()`. MultiPV is checked by nothing yet.
    fn guard_aborted_multipv_line(&mut self, pv_idx: usize, multi_pv: usize) {
        let rms = &mut self.root_moves;
        // In multiPV analysis we do not let aborted searches spoil
        // mated-in/TB loss scores from a completed search in an earlier PV
        // line. Hence we guard against an aborted pvIdx line overtaking
        // pvIdx - 1 when pvIdx - 1 is a proven loss. Moreover, we do not
        // trust an exact loss score from an aborted search.
        if (is_loss(rms[pv_idx - 1].score) && rms[pv_idx].before(&rms[pv_idx - 1])) || rms[pv_idx].is_exact_loss() {
            // If previousScore is exact and worse than pvIdx - 1, we can
            // safely use it. If it is equal, we make sure it cannot overtake
            // pvIdx - 1.
            if rms[pv_idx].previous_score != -VALUE_INFINITE
                && rms[pv_idx].previous_score_exact
                && rms[pv_idx].previous_score <= rms[pv_idx - 1].score
            {
                let rm = &mut rms[pv_idx];
                rm.score = rm.previous_score;
                rm.uci_score = rm.previous_score;
                rm.previous_score = -VALUE_INFINITE;
                let prev = std::mem::take(&mut rm.previous_pv);
                rm.pv.clone_from(&prev);
                rm.previous_pv = prev;
                rm.unset_inexact();
            }
            // Otherwise, if we can, we cap the score to the best possible, and
            // mark the score as inexact (also a valid excuse for the
            // incomplete PV).
            else {
                if is_loss(rms[pv_idx - 1].score) {
                    let s = rms[pv_idx - 1].score;
                    let rm = &mut rms[pv_idx];
                    rm.score = s;
                    rm.uci_score = s;
                    rm.previous_score = -VALUE_INFINITE;
                    rm.pv.truncate(1);
                    rm.inexact_upper = true;
                } else {
                    rms[pv_idx].inexact_upper = false;
                }

                rms[pv_idx].inexact_lower = !rms[pv_idx].inexact_upper;
            }
        }

        // Finally, we mark all loss scores from partially searched moves as
        // inexact.
        for rm in &mut rms[pv_idx + 1..multi_pv] {
            if rm.is_exact_loss() {
                rm.inexact_lower = true;
            }
        }
    }
}
