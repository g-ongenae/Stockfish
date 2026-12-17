//! `Search::Worker`: its tables, the search stack, the making of moves and
//! the evaluation.

use super::*;

/// `Stack`: what a node keeps for the nodes above and below it. See the
/// module documentation for the members that replace pointers.
#[derive(Clone, Copy, Default)]
pub struct Stack {
    /// `pv != nullptr`: the node's PV line, `pv_lines[ply]`, is in use
    pub pv: bool,
    pub continuation_history: usize,
    pub continuation_correction_history: usize,
    pub ply: i32,
    pub current_move: Move,
    pub excluded_move: Move,
    pub static_eval: Value,
    pub stat_score: i32,
    pub move_count: i32,
    pub in_check: bool,
    pub tt_pv: bool,
    pub tt_hit: bool,
    pub follow_pv: bool,
    pub cutoff_cnt: i32,
    pub reduction: i32,
    pub prior_nmp_fail_high: i32,
}

/// The stack has room for `(ss - 7)` to `(ss + 2)` around plies 0 to
/// `MAX_PLY`, as in C++.
const STACK_SIZE: usize = MAX_PLY + 10;
pub(super) const STACK_OFFSET: usize = 7;

// ---------------------------------------------------------------------------
// The worker

/// `Search::Worker`: the search of one thread, and its tables.
pub struct Worker {
    // Public because they need to be updatable by the stats
    pub main_history: Box<ButterflyHistory>,
    pub low_ply_history: Box<LowPlyHistory>,
    pub capture_history: Box<CapturePieceToHistory>,
    pub continuation_correction_history: ContinuationCorrectionHistory,
    pub tt_move_history: TTMoveHistory,
    /// The histories shared with the other threads of the NUMA node (one
    /// thread for now); the continuation history is in it.
    pub shared_history: Arc<SharedHistories>,

    /// Receives the events of the search when set, see `searchtrace.rs`.
    pub tracer: Option<Box<SearchTracer>>,

    pub limits: LimitsType,
    pub search_options: SearchOptions,

    pub(super) pv_idx: usize,
    pub(super) pv_last: usize,
    /// `nodes`, `tbHits` and `bestMoveChanges`, which C++ keeps in the
    /// worker as `RelaxedAtomic<u64>`: shared with the main thread, which
    /// reads them during the search (`SharedFlags::counters`)
    pub counters: Arc<ThreadCounters>,
    pub(super) sel_depth: i32,
    pub nmp_min_ply: i32,

    pub(super) optimism: [Value; COLOR_NB],

    pub root_pos: Position,
    pub root_moves: RootMoves,
    pub root_depth: Depth,
    pub(super) seek_mate: bool,

    pub(super) last_iteration_idx_pv: PVMoves,

    pub thread_idx: usize,
    pub numa_thread_idx: usize,
    pub numa_total: usize,

    /// The main thread has a SearchManager, the others have none
    pub manager: Option<Box<SearchManager>>,
    /// The threads the main worker starts and waits for (none for the
    /// others): see thread.rs
    pub helpers: Helpers,

    pub tb_config: TbConfig,

    pub tt: Arc<TranspositionTable>,
    pub network: Option<Arc<Network>>,
    pub flags: Arc<SharedFlags>,

    // Used by NNUE
    pub(super) accumulator_stack: AccumulatorStack,
    refresh_table: AccumulatorCaches,

    // Allocated once, see the module documentation
    pub(super) stack: Box<[Stack]>,
    pub(super) pv_lines: Box<[PVMoves]>,
    pub(super) pickers: Box<[MovePicker]>,
}

/// The tables a move picker reads (`Histories`), with the continuation
/// histories of `(ss - 1)` to `(ss - 6)`, borrowing only the fields of the
/// worker it reads, so that its pickers can be borrowed at the same time.
macro_rules! histories {
    ($w:ident, $ss:expr) => {{
        let block = &$w.shared_history.continuation_history_block;
        let st = &$w.stack;
        let ss = $ss;
        Histories {
            main_history: &$w.main_history,
            low_ply_history: &$w.low_ply_history,
            capture_history: &$w.capture_history,
            continuation_history: [
                block.at(st[ss - 1].continuation_history),
                block.at(st[ss - 2].continuation_history),
                block.at(st[ss - 3].continuation_history),
                block.at(st[ss - 4].continuation_history),
                block.at(st[ss - 5].continuation_history),
                block.at(st[ss - 6].continuation_history),
            ],
            shared_history: &$w.shared_history,
        }
    }};
}

/// The two pickers of a ply (see the module documentation).
#[inline(always)]
pub(super) fn picker_slot(ply: i32, excluded: bool) -> usize {
    2 * ply as usize + excluded as usize
}

impl Worker {
    pub fn new(
        shared_history: Arc<SharedHistories>,
        manager: Option<Box<SearchManager>>,
        thread_id: usize,
        numa_thread_id: usize,
        numa_total_threads: usize,
        tt: Arc<TranspositionTable>,
        flags: Arc<SharedFlags>,
    ) -> Worker {
        let mut root_pos = Position::new();
        root_pos.set(uci::START_FEN.as_bytes(), false).expect("start position");
        let mut w = Worker {
            main_history: new_butterfly_history(),
            low_ply_history: new_low_ply_history(),
            capture_history: new_capture_piece_to_history(),
            continuation_correction_history: ContinuationCorrectionHistory::new(),
            tt_move_history: TTMoveHistory::new(0),
            shared_history,
            tracer: None,
            limits: LimitsType::default(),
            search_options: SearchOptions::default(),
            pv_idx: 0,
            pv_last: 0,
            counters: flags.counters.get(thread_id).cloned().unwrap_or_default(),
            sel_depth: 0,
            nmp_min_ply: 0,
            optimism: [0; COLOR_NB],
            root_pos,
            root_moves: Vec::new(),
            root_depth: 0,
            seek_mate: false,
            last_iteration_idx_pv: PVMoves::default(),
            thread_idx: thread_id,
            numa_thread_idx: numa_thread_id,
            numa_total: numa_total_threads,
            manager,
            helpers: Helpers::default(),
            tb_config: TbConfig::default(),
            tt,
            network: None,
            flags,
            accumulator_stack: AccumulatorStack::new(),
            refresh_table: AccumulatorCaches::empty(),
            stack: vec![Stack::default(); STACK_SIZE].into_boxed_slice(),
            pv_lines: vec![PVMoves::default(); MAX_PLY + 3].into_boxed_slice(),
            pickers: (0..2 * (MAX_PLY + 1)).map(|_| MovePicker::empty_for_search()).collect(),
        };
        w.clear();
        w
    }

    pub fn is_mainthread(&self) -> bool {
        self.thread_idx == 0
    }

    /// `threadIdx` where the search depends on it (the aspiration window,
    /// the null move reduction). The feature `thread_idx_offset` adds the
    /// value of `SF_THREAD_IDX_OFFSET` to it, so that a single thread
    /// searches as thread k would, to compare with a C++ engine patched
    /// alike (`bench/thread_idx_offset.patch`, README.md, "Threads").
    #[inline(always)]
    pub(super) fn search_idx(&self) -> usize {
        #[cfg(feature = "thread_idx_offset")]
        {
            static OFFSET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
            self.thread_idx
                + *OFFSET.get_or_init(|| {
                    std::env::var("SF_THREAD_IDX_OFFSET").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
                })
        }
        #[cfg(not(feature = "thread_idx_offset"))]
        {
            self.thread_idx
        }
    }

    /// `nodes`, this worker's count, read by this worker.
    #[inline(always)]
    pub fn nodes(&self) -> u64 {
        self.counters.nodes.get_own()
    }

    /// Gives the worker the network to evaluate with (C++ reaches it through
    /// the shared state). The refresh table is cleared by `clear()`, which
    /// the engine calls whenever the network changes, as C++ does.
    pub fn set_network(&mut self, network: Arc<Network>) {
        self.network = Some(network);
    }

    /// `clear()`: resets the histories, usually before a new game.
    pub fn clear(&mut self) {
        self.main_history.fill_all(-5);
        self.capture_history.fill_all(-742);

        // Each thread clears its part of the dynamically-sized shared
        // histories. The constant-size continuation history is initialized by
        // thread 0 of each NUMA node. Both through shared references, as in
        // C++, so that this works unchanged with several threads.
        self.shared_history.correction_history.clear_range(-5, self.numa_thread_idx, self.numa_total);
        self.shared_history.pawn_history.clear_range(-1338, self.numa_thread_idx, self.numa_total);

        if self.numa_thread_idx == 0 {
            self.shared_history.continuation_history_block.fill_shared(-586);
        }

        self.tt_move_history = TTMoveHistory::new(0);

        self.continuation_correction_history.tables_mut().fill_all(5);

        if let Some(net) = &self.network {
            self.refresh_table.clear(net);
        }
    }

    // -----------------------------------------------------------------------
    // Access to the tables through the indices of the stack

    #[inline(always)]
    pub(super) fn cont_hist(&self, index: usize) -> &PieceToHistory {
        self.shared_history.continuation_history_block.at(index)
    }

    /// `pv_lines[ply] = [m] + (pv_lines[ply + 1] if child)`: C++
    /// `ss->pv->update(move, (ss + 1)->pv)`.
    #[inline(always)]
    pub(super) fn pv_update(&mut self, ply: usize, m: Move, child: bool) {
        let (head, tail) = self.pv_lines.split_at_mut(ply + 1);
        let dst = &mut head[ply];
        let len = if child { tail[0].length } else { 0 };
        debug_assert!(len <= MAX_PLY);
        if child {
            dst.moves[1..=len].copy_from_slice(&tail[0].moves[..len]);
        }
        dst.moves[0] = m;
        dst.length = len + 1;
    }

    #[inline(always)]
    pub(super) fn main_manager(&mut self) -> &mut SearchManager {
        debug_assert!(self.thread_idx == 0);
        self.manager.as_deref_mut().unwrap()
    }

    // -----------------------------------------------------------------------
    // Making moves

    /// `do_move(pos, move, st, givesCheck, capture, ss)`: makes a move of the
    /// search, counts the node, and records it in the stack (`ss` none for
    /// the moves outside the tree).
    #[inline(always)]
    pub(super) fn do_move(&mut self, pos: &mut Position, m: Move, gives_check: bool, capture: bool, ss: usize) {
        self.tt.prefetch(pos.prefetch_key(m));
        let (pc, to) = (pos.moved_piece(m) as usize, m.to_sq() as usize);
        for i in [1, 3, 5] {
            let cch = self.continuation_correction_history.at(self.stack[ss - i].continuation_correction_history);
            crate::misc::prefetch(&cch[pc][to]);
        }
        self.counters.nodes.increment();

        let dirties = self.accumulator_stack.push(pos);
        pos.do_move_history(m, gives_check, dirties, &self.shared_history);

        let pc = self.accumulator_stack.latest().dirties.dirty_piece.pc;
        let in_check = self.stack[ss].in_check;
        let s = &mut self.stack[ss];
        s.current_move = m;
        s.continuation_history = ContinuationHistoryBlock::index(in_check, capture as StatsType, pc, m.to_sq());
        s.continuation_correction_history = ContinuationCorrectionHistory::index(pc, m.to_sq());
    }

    #[inline(always)]
    pub(super) fn do_null_move(&mut self, pos: &mut Position, ss: usize) {
        pos.do_null_move();
        let s = &mut self.stack[ss];
        s.current_move = Move::null();
        s.continuation_history = ContinuationHistoryBlock::index(false, NO_CAPTURES, NO_PIECE, 0);
        s.continuation_correction_history = ContinuationCorrectionHistory::index(NO_PIECE, 0);
    }

    #[inline(always)]
    pub(super) fn undo_move(&mut self, pos: &mut Position, m: Move) {
        pos.undo_move(m);
        self.accumulator_stack.pop();
    }

    #[inline(always)]
    pub(super) fn undo_null_move(&mut self, pos: &mut Position) {
        pos.undo_null_move();
    }

    /// Evaluates the current position of the game tree, from the point of
    /// view of the side to move.
    #[inline(always)]
    pub(super) fn evaluate(&mut self, pos: &Position) -> Value {
        let net = self.network.as_deref().expect("a network");
        crate::evaluate::evaluate(
            net,
            pos,
            &mut self.accumulator_stack,
            &mut self.refresh_table,
            self.optimism[pos.side_to_move() as usize],
        )
    }

    #[inline(always)]
    pub(super) fn reduction(&self, i: bool, d: Depth, mn: i32) -> i32 {
        let reduction_scale = REDUCTIONS[d as usize] * REDUCTIONS[mn as usize];
        reduction_scale + (!i) as i32 * reduction_scale * 197 / 512 + 948
    }

    #[inline(always)]
    pub(super) fn trace_store<const TRACE: bool>(&mut self, name: &'static str, w: TTWriter) {
        if TRACE {
            if let Some(t) = self.tracer.as_deref_mut() {
                t.store(name, &self.tt, w);
            }
        }
    }

    #[inline(always)]
    pub(super) fn trace_pick<const TRACE: bool>(&mut self, slot: usize, mv: Move) {
        if TRACE {
            if let Some(t) = self.tracer.as_deref_mut() {
                t.pick(&self.pickers[slot], mv);
            }
        }
    }
}
