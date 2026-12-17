//! Port of `src/search.{h,cpp}`: iterative deepening, aspiration windows,
//! the main search and the quiescence search, with every pruning, reduction
//! and extension of C++, the history updates, the root move handling, and the
//! UCI output of a search.
//!
//! Read it next to `search.cpp`: the functions, their order and the names of
//! the variables are those of C++, and the comments of C++ are kept. The
//! module is cut in files of `search/`, each holding a part of `search.cpp`
//! in its order:
//!
//! - `root_moves.rs`, `manager.rs`: the types of `search.h` (`RootMove`,
//!   `LimitsType`, `SearchManager`, ...), the UCI output and the time check;
//! - `worker.rs`: `Search::Worker`, its stack, making moves, the evaluation;
//! - `root.rs`: `start_searching()` and `iterative_deepening()`;
//! - `node.rs`: `search()`, its entry and steps 1 to 13; `moves.rs`: steps
//!   14 to 24, the move loop, which `node.rs` calls as its tail (inlined, so
//!   the compiled search is one function as in C++);
//! - `quiescence.rs`: `qsearch()`;
//! - `history.rs`: the correction history and the statistics updates
//!   (`update_all_stats()` and the like; the tables are in `src/history.rs`).
//!
//! What differs from C++, and why:
//!
//! - **The search stack** (`Stack ss[]` in C++, with `ss` a pointer into it)
//!   is a vector of the worker, allocated once, and `ss` is an index into it
//!   (`ss - 1` is `ss - 1`). Instead of the pointers `ss->continuationHistory`
//!   and `ss->continuationCorrectionHistory` it holds flat indices into the
//!   tables (see `src/history.rs`); instead of `ss->pv`, a pointer to the local
//!   PV of the parent node or null, a flag: the line it points to is always
//!   `pv_lines[ply]` (see `PVMoves`).
//! - **The PV lines** (`PVMoves pv` local to each node in C++) are rows of a
//!   table of the worker: the local line of a node at ply `p` is row `p + 1`,
//!   row 0 is that of `iterative_deepening()`. A node empties its row on entry,
//!   as the C++ constructor does.
//! - **The move pickers** (local to each node in C++) are kept in the worker,
//!   two per ply, and renewed (see `movepick.rs`): one for the nodes searched
//!   without an excluded move, one for the singular extension searches, which
//!   run at the ply of a node whose picker is still in use. No other search
//!   runs at the ply of a live picker (the null move verification search and
//!   the quiescence search of razoring come before the node makes its first
//!   picker).
//! - **The position** is passed down as in C++; `StateInfo`s live in it.
//! - **Prefetches** as in C++ (`Worker::do_move`, `Position::do_move_history`):
//!   the transposition table cluster and the history entries of the new
//!   position are asked for in the cache before they are read. They change no
//!   result.
//! - **The search trace** (`TRACE(...)` in C++): the search functions take a
//!   `const TRACE: bool`. The default search is the instance with `false`, in
//!   which every hook is removed at compile time; `searchtrace` runs the one
//!   with `true`. See `searchtrace.rs`.
//! - **One thread.** The worker reads what C++ reads from the thread pool
//!   (`threads.stop`, `increaseDepth`, `nodes_searched()`) through the shared
//!   flags of the pool or from itself. See `thread.rs`.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

use crate::fp::{self, F64};
use crate::history::*;
use crate::misc::{Prng, ValueList};
use crate::movegen::MoveList;
use crate::movepick::{Histories, MovePicker};
use crate::nnue::{AccumulatorCaches, AccumulatorStack, Network};
use crate::position::Position;
use crate::score::Score;
use crate::searchtrace::SearchTracer;
use crate::thread::{get_best_thread, Helpers, SharedFlags, ThreadCounters};
use crate::timeman::{TimeManagement, TimePoint, TmOptions};
use crate::tt::*;
use crate::types::*;
use crate::uci;

/// The node types, a const parameter of the search functions as the C++
/// template parameter.
pub type NodeType = u8;
pub const NON_PV: NodeType = 0;
pub const PV: NodeType = 1;
pub const ROOT: NodeType = 2;

#[inline(always)]
fn lmr_divisor(depth: i32) -> i32 {
    let d = depth.min(16);
    3000 + 7 * (d - 8) * (d - 8)
}

const NODES_LIMIT_OUTPUT: u64 = 10_000_000;

const SEARCHEDLIST_CAPACITY: usize = 32;
type SearchedList = ValueList<Move, SEARCHEDLIST_CAPACITY>;

/// `reductions[i] = int(2872 / 128.0 * std::log(i))` (0 for i = 0), as C++
/// computes it at start-up. Kept as constants rather than computed, so that
/// no math library and no x87 rounding can change an entry: the test
/// `reductions_are_the_cpp_ones` recomputes them, and each exact value lies
/// at least 0.0027 from an integer (checked at 60 digits), so any `ln`
/// within a relative 1e-5 of the true one gives this table.
#[rustfmt::skip]
const REDUCTIONS: [i32; MAX_MOVES] = [
    0, 0, 15, 24, 31, 36, 40, 43, 46, 49, 51, 53, 55, 57, 59, 60, 62, 63, 64, 66, 67, 68, 69, 70, 71, 72, 73, 73, 74,
    75, 76, 77, 77, 78, 79, 79, 80, 81, 81, 82, 82, 83, 83, 84, 84, 85, 85, 86, 86, 87, 87, 88, 88, 89, 89, 89, 90,
    90, 91, 91, 91, 92, 92, 92, 93, 93, 94, 94, 94, 95, 95, 95, 95, 96, 96, 96, 97, 97, 97, 98, 98, 98, 98, 99, 99,
    99, 99, 100, 100, 100, 100, 101, 101, 101, 101, 102, 102, 102, 102, 103, 103, 103, 103, 103, 104, 104, 104, 104,
    105, 105, 105, 105, 105, 106, 106, 106, 106, 106, 107, 107, 107, 107, 107, 107, 108, 108, 108, 108, 108, 109,
    109, 109, 109, 109, 109, 110, 110, 110, 110, 110, 110, 111, 111, 111, 111, 111, 111, 111, 112, 112, 112, 112,
    112, 112, 113, 113, 113, 113, 113, 113, 113, 114, 114, 114, 114, 114, 114, 114, 114, 115, 115, 115, 115, 115,
    115, 115, 116, 116, 116, 116, 116, 116, 116, 116, 117, 117, 117, 117, 117, 117, 117, 117, 117, 118, 118, 118,
    118, 118, 118, 118, 118, 118, 119, 119, 119, 119, 119, 119, 119, 119, 119, 120, 120, 120, 120, 120, 120, 120,
    120, 120, 121, 121, 121, 121, 121, 121, 121, 121, 121, 121, 122, 122, 122, 122, 122, 122, 122, 122, 122, 122,
    122, 123, 123, 123, 123, 123, 123, 123, 123, 123, 123, 123, 124, 124, 124, 124,
];

// ---------------------------------------------------------------------------
// The files of the search (see the module documentation)

// First, for its macro `histories!`
#[macro_use]
mod worker;

mod history;
mod manager;
mod moves;
mod node;
mod quiescence;
mod root;
mod root_moves;

pub use self::manager::{
    skill_rng, BestmoveFn, InfoFull, InfoIteration, InfoShort, LimitsType, SearchManager, SearchOptions, Skill,
    TbConfig, UpdateContext,
};
pub use self::root_moves::{PVMoves, RootMove, RootMoves};
pub use self::worker::{Stack, Worker};

use self::node::Node;
use self::root_moves::stable_sort;
use self::worker::{picker_slot, STACK_OFFSET};

// ---------------------------------------------------------------------------
// Free functions of search.cpp

/// Adds a small random component to draw evaluations to avoid 3-fold
/// blindness.
#[inline(always)]
fn value_draw(nodes: u64) -> Value {
    VALUE_DRAW - 1 + (nodes & 0x2) as Value
}

/// Adds the correction history value to the raw static evaluation and
/// guarantees that the evaluation does not hit the tablebase range.
#[inline(always)]
fn to_corrected_static_eval(v: Value, cv: i32) -> Value {
    (v + cv / 131072).clamp(VALUE_TB_LOSS_IN_MAX_PLY + 1, VALUE_TB_WIN_IN_MAX_PLY - 1)
}

/// Adjusts a mate or TB score from "plies to mate from the root" to "plies
/// to mate from the current position". Standard scores are unchanged. The
/// function is called before storing a value in the transposition table.
#[inline(always)]
fn value_to_tt(v: Value, ply: i32) -> Value {
    if is_win(v) {
        v + ply
    } else if is_loss(v) {
        v - ply
    } else {
        v
    }
}

/// Inverse of value_to_tt(): it adjusts a mate or TB score from the
/// transposition table (which refers to the plies to mate/be mated from
/// current position) to "plies to mate/be mated (TB win/loss) from the root".
/// However, to avoid potentially false mate or TB scores related to the 50
/// moves rule and the graph history interaction, we return the highest non-TB
/// score instead.
#[inline(always)]
fn value_from_tt(v: Value, ply: i32, r50c: i32) -> Value {
    if !is_valid(v) {
        return VALUE_NONE;
    }

    // Handle TB win or better
    if is_win(v) {
        // Downgrade a potentially false mate score
        if is_mate(v) && VALUE_MATE - v > 100 - r50c {
            return VALUE_TB_WIN_IN_MAX_PLY - 1;
        }

        // Downgrade a potentially false TB score
        if VALUE_TB - v > 100 - r50c {
            return VALUE_TB_WIN_IN_MAX_PLY - 1;
        }

        return v - ply;
    }

    // Handle TB loss or worse
    if is_loss(v) {
        // Downgrade a potentially false mate score
        if is_mated(v) && VALUE_MATE + v > 100 - r50c {
            return VALUE_TB_LOSS_IN_MAX_PLY + 1;
        }

        // Downgrade a potentially false TB score
        if VALUE_TB + v > 100 - r50c {
            return VALUE_TB_LOSS_IN_MAX_PLY + 1;
        }

        return v + ply;
    }

    v
}

/// Detects shuffling moves in order to limit search explosions. This code
/// was added in #6447 as non-regression, and so its parameters should not be
/// tuned.
#[inline(always)]
fn is_shuffling(m: Move, stack: &[Stack], ss: usize, pos: &Position) -> bool {
    if pos.capture_stage(m) || pos.rule50_count() < 10 {
        return false;
    }
    if pos.st().plies_from_null < 6 || stack[ss].ply < 20 {
        return false;
    }
    m.from_sq() == stack[ss - 2].current_move.to_sq()
        && stack[ss - 2].current_move.from_sq() == stack[ss - 4].current_move.to_sq()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reductions_are_the_cpp_ones() {
        for (i, &r) in REDUCTIONS.iter().enumerate().skip(1) {
            assert_eq!(r, (2872.0 / 128.0 * (i as f64).ln()) as i32, "reductions[{i}]");
        }
    }

    #[test]
    fn stable_sort_keeps_ties_in_order() {
        let mut v: Vec<RootMove> = (1..=6).map(|i| RootMove::new(Move(i))).collect();
        let scores = [5, 7, 5, 7, -VALUE_INFINITE, 7];
        for (rm, s) in v.iter_mut().zip(scores) {
            rm.score = s;
        }
        v[3].previous_score = 100;
        stable_sort(&mut v);
        let order: Vec<u16> = v.iter().map(|rm| rm.pv[0].0).collect();
        assert_eq!(order, vec![4, 2, 6, 1, 3, 5]);
    }

    #[test]
    fn average_score_floors_like_cpp() {
        // (value * w + avg * (32 - w)) / 32 with C++'s conversions to u64:
        // -10 * 12 + -3 * 20 = -180, -180 / 32 = -5.625: C++ gives -6
        let (value, avg, w) = (-10i32, -3i32, 12u64);
        let r =
            ((value as i64 as u64).wrapping_mul(w).wrapping_add((avg as i64 as u64).wrapping_mul(32 - w)) / 32) as i32;
        assert_eq!(r, -6);
    }
}
