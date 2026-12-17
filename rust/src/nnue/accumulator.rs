//! Port of `src/nnue/nnue_accumulator.{h,cpp}`: the accumulators, their stack
//! along the moves of a search, updated forward and backward, and the refresh
//! cache ("Finny tables").
//!
//! The C++ scalar path walks the accumulator one element at a time and applies
//! every feature to it; here each feature row is applied to the whole
//! accumulator in turn. Both add the same i8 weights to the same i16 lanes
//! with wrapping arithmetic, so the result is the same whatever the order.

use super::feature_transformer::FeatureTransformer;
use super::features::{full_threats, k32h3, pp_3wide, ThreatIndexList};
use super::L1;
use crate::position::Position;
use crate::types::*;

mod refresh;
#[cfg(all(any(target_arch = "x86_64", target_arch = "x86"), target_feature = "ssse3"))]
mod ssse3;

use refresh::{update_accumulator_hybrid, update_accumulator_refresh_cache};

type Acc = [i16; L1];

/// The result of the affine transformation of the input features, per
/// perspective. Aligned to a cache line as in C++: measured faster.
#[derive(Clone)]
#[repr(C, align(64))]
pub struct Accumulator {
    pub accumulation: [Acc; COLOR_NB],
    pub computed: [bool; COLOR_NB],
}

/// An entry of the refresh cache: the piece-square part of an accumulator
/// (with the biases) for the pieces it was last computed for. Aligned to a
/// cache line as in C++.
#[derive(Clone)]
#[repr(C, align(64))]
pub struct Entry {
    pub accumulation: Acc,
    pub pieces: [Piece; SQUARE_NB],
    pub piece_bb: Bitboard,
}

impl Entry {
    /// An entry for an empty board holds the biases only.
    fn clear(&mut self, biases: &[i16; L1]) {
        self.accumulation = *biases;
        self.pieces = [NO_PIECE; SQUARE_NB];
        self.piece_bb = 0;
    }
}

/// Per-thread refresh cache, one entry per piece-square block, king square
/// and perspective: `entries[block][ksq][perspective]`, flattened.
pub struct AccumulatorCaches {
    entries: Box<[Entry]>,
}

impl AccumulatorCaches {
    pub fn new(network: &super::Network) -> AccumulatorCaches {
        let empty = Entry { accumulation: [0; L1], pieces: [NO_PIECE; SQUARE_NB], piece_bb: 0 };
        let mut caches =
            AccumulatorCaches { entries: vec![empty; k32h3::NUM_BLOCKS * SQUARE_NB * COLOR_NB].into_boxed_slice() };
        caches.clear(network);
        caches
    }

    /// A cache to be cleared with a network before use (`clear()`): for a
    /// worker created before the network is loaded.
    pub fn empty() -> AccumulatorCaches {
        let empty = Entry { accumulation: [0; L1], pieces: [NO_PIECE; SQUARE_NB], piece_bb: 0 };
        AccumulatorCaches { entries: vec![empty; k32h3::NUM_BLOCKS * SQUARE_NB * COLOR_NB].into_boxed_slice() }
    }

    pub fn clear(&mut self, network: &super::Network) {
        for e in self.entries.iter_mut() {
            e.clear(&network.feature_transformer().biases);
        }
    }

    #[inline(always)]
    fn index(block: usize, ksq: Square, perspective: Color) -> usize {
        (block * SQUARE_NB + (ksq as usize & 63)) * COLOR_NB + perspective as usize
    }
}

/// An accumulator of the stack, with what the move leading to it changed and
/// the piece-square blocks before that move.
#[derive(Clone)]
pub struct AccumulatorState {
    pub acc: Accumulator,
    pub dirties: Dirties,
    pub block_before: k32h3::BlockState,
}

impl std::ops::Deref for AccumulatorState {
    type Target = Accumulator;
    fn deref(&self) -> &Accumulator {
        &self.acc
    }
}

pub struct AccumulatorStack {
    accumulators: Box<[AccumulatorState]>,
    size: usize,
}

impl Default for AccumulatorStack {
    fn default() -> Self {
        AccumulatorStack::new()
    }
}

// ---------------------------------------------------------------------------
// Applying feature rows

#[cfg(test)]
fn add_row(acc: &mut Acc, row: &[i8; L1]) {
    for (a, &w) in acc.iter_mut().zip(row.iter()) {
        *a = a.wrapping_add(w as i16);
    }
}

#[cfg(test)]
fn sub_row(acc: &mut Acc, row: &[i8; L1]) {
    for (a, &w) in acc.iter_mut().zip(row.iter()) {
        *a = a.wrapping_sub(w as i16);
    }
}

#[inline(always)]
fn add_acc(acc: &mut Acc, other: &Acc) {
    for (a, &b) in acc.iter_mut().zip(other.iter()) {
        *a = a.wrapping_add(b);
    }
}

#[inline(always)]
fn sub_acc(acc: &mut Acc, other: &Acc) {
    for (a, &b) in acc.iter_mut().zip(other.iter()) {
        *a = a.wrapping_sub(b);
    }
}

/// A list of weight rows to apply, at most a full refresh: 32 piece-square
/// rows plus 256 threat and pawn pair rows.
type Rows<'w> = crate::misc::ValueList<&'w [i8; L1], 288>;

fn rows<'w>() -> Rows<'w> {
    Rows::new()
}

/// Lanes of an accumulator updated at a time, a tile being kept in registers
/// while all the rows are applied to it. Measured on x86-64: 32 lanes when
/// the compiler can vectorize the loops, 8 when it cannot (the Pentium Pro
/// class of CPU this port aims at). Any size gives the same values.
#[cfg(any(target_feature = "sse2", target_feature = "neon", target_feature = "simd128"))]
const TILE: usize = 32;
#[cfg(not(any(target_feature = "sse2", target_feature = "neon", target_feature = "simd128")))]
const TILE: usize = 8;
const _: () = assert!(L1 % TILE == 0);

/// dst = src - Σ subs + Σ adds, a tile at a time, so that the accumulator is
/// read and written once whatever the number of rows (the tiling of C++).
#[inline]
fn apply_rows(dst: &mut Acc, src: &Acc, subs: &[&[i8; L1]], adds: &[&[i8; L1]]) {
    // SAFETY: two accumulators of L1 lanes.
    #[cfg(all(any(target_arch = "x86_64", target_arch = "x86"), target_feature = "ssse3"))]
    return unsafe { ssse3::apply_rows(dst.as_mut_ptr(), src.as_ptr(), subs, adds) };
    #[allow(unreachable_code)]
    for t in (0..L1).step_by(TILE) {
        let mut tile: [i16; TILE] = src[t..t + TILE].try_into().unwrap();
        for row in subs {
            let r: &[i8; TILE] = row[t..t + TILE].try_into().unwrap();
            for (a, &w) in tile.iter_mut().zip(r) {
                *a = a.wrapping_sub(w as i16);
            }
        }
        for row in adds {
            let r: &[i8; TILE] = row[t..t + TILE].try_into().unwrap();
            for (a, &w) in tile.iter_mut().zip(r) {
                *a = a.wrapping_add(w as i16);
            }
        }
        dst[t..t + TILE].copy_from_slice(&tile);
    }
}

/// The same in place.
#[inline]
fn apply_rows_in_place(acc: &mut Acc, subs: &[&[i8; L1]], adds: &[&[i8; L1]]) {
    // SAFETY: one accumulator of L1 lanes, which the kernel reads a tile
    // at a time before writing it.
    #[cfg(all(any(target_arch = "x86_64", target_arch = "x86"), target_feature = "ssse3"))]
    return unsafe {
        let p = acc.as_mut_ptr();
        ssse3::apply_rows(p, p, subs, adds)
    };
    #[allow(unreachable_code)]
    {
        let src = *acc;
        apply_rows(acc, &src, subs, adds);
    }
}

/// The refresh of an accumulator from a cache entry: the entry brought up
/// to date (entry = entry - Σ entry_subs + Σ entry_adds), then
/// dst = entry + plus - minus - Σ subs + Σ adds, `plus` and `minus` being
/// whole accumulators when given. One pass over the lanes with SSSE3, as
/// C++.
#[allow(clippy::too_many_arguments)]
#[inline]
fn refresh_rows(
    entry: &mut Acc,
    entry_subs: &[&[i8; L1]],
    entry_adds: &[&[i8; L1]],
    delta: Option<(&Acc, &Acc)>,
    dst: &mut Acc,
    subs: &[&[i8; L1]],
    adds: &[&[i8; L1]],
) {
    // SAFETY: accumulators of L1 lanes; `dst`, borrowed mutably, overlaps
    // none of the others.
    #[cfg(all(any(target_arch = "x86_64", target_arch = "x86"), target_feature = "ssse3"))]
    return unsafe {
        let delta = delta.map(|(plus, minus)| (plus.as_ptr(), minus.as_ptr()));
        ssse3::refresh_rows(entry.as_mut_ptr(), entry_subs, entry_adds, delta, dst.as_mut_ptr(), subs, adds)
    };
    #[allow(unreachable_code)]
    {
        apply_rows_in_place(entry, entry_subs, entry_adds);
        apply_rows(dst, entry, subs, adds);
        if let Some((plus, minus)) = delta {
            add_acc(dst, plus);
            sub_acc(dst, minus);
        }
    }
}

#[inline]
fn push_psq_rows<'w>(
    rows: &mut Rows<'w>,
    list: &k32h3::IndexList,
    ft: &'w FeatureTransformer,
    block: usize,
) {
    for &i in list.as_slice() {
        rows.push(ft.psq_row(block, i));
    }
}

#[inline]
fn push_threat_rows<'w>(rows: &mut Rows<'w>, list: &ThreatIndexList, ft: &'w FeatureTransformer) {
    for &i in list.as_slice() {
        rows.push(ft.threat_row(i));
    }
}

/// `apply_combined`: to = from - removed + added, piece-square rows of the
/// block and threat/pawn pair rows.
#[allow(clippy::too_many_arguments)]
fn apply_combined(
    perspective: Color,
    ft: &FeatureTransformer,
    from: &Accumulator,
    to: &mut Accumulator,
    psq_added: &k32h3::IndexList,
    psq_removed: &k32h3::IndexList,
    thr_added: &ThreatIndexList,
    thr_removed: &ThreatIndexList,
    psq_block: usize,
) {
    debug_assert!(psq_removed.len() == 1 || psq_removed.len() == 2);
    debug_assert!(psq_added.len() == 1 || psq_added.len() == 2);

    let (src, dst) = (&from.accumulation[perspective as usize], &mut to.accumulation[perspective as usize]);
    let (mut subs, mut adds) = (rows(), rows());
    push_psq_rows(&mut subs, psq_removed, ft, psq_block);
    push_threat_rows(&mut subs, thr_removed, ft);
    push_psq_rows(&mut adds, psq_added, ft, psq_block);
    push_threat_rows(&mut adds, thr_added, ft);
    apply_rows(dst, src, subs.as_slice(), adds.as_slice());
}

/// Computes the accumulator of `target` from the computed one of the state
/// next to it: forward from the state before (the move of `target`), or
/// backward from the state after (the move of `computed`, undone).
fn update_accumulator_incremental<const FORWARD: bool>(
    perspective: Color,
    ft: &FeatureTransformer,
    ksq: Square,
    psq_block: usize,
    target: &mut AccumulatorState,
    computed: &AccumulatorState,
) {
    debug_assert!(computed.computed[perspective as usize]);
    debug_assert!(!target.computed[perspective as usize]);

    let mut psq_removed = k32h3::IndexList::new();
    let mut psq_added = k32h3::IndexList::new();
    let mut thr_removed = ThreatIndexList::new();
    let mut thr_added = ThreatIndexList::new();

    let dirties = if FORWARD { &target.dirties } else { &computed.dirties };

    if FORWARD {
        full_threats::append_changed_indices(
            perspective,
            ksq,
            &dirties.dirty_threats,
            &mut thr_removed,
            &mut thr_added,
            Some(&ft.threat_and_pp_weights),
        );
        pp_3wide::append_changed_indices(perspective, ksq, &dirties.dirty_pawn_pairs, &mut thr_removed, &mut thr_added);
        k32h3::append_changed_indices(perspective, ksq, &dirties.dirty_piece, &mut psq_removed, &mut psq_added);
    } else {
        full_threats::append_changed_indices(
            perspective,
            ksq,
            &dirties.dirty_threats,
            &mut thr_added,
            &mut thr_removed,
            Some(&ft.threat_and_pp_weights),
        );
        pp_3wide::append_changed_indices(perspective, ksq, &dirties.dirty_pawn_pairs, &mut thr_added, &mut thr_removed);
        k32h3::append_changed_indices(perspective, ksq, &dirties.dirty_piece, &mut psq_added, &mut psq_removed);
    }

    apply_combined(
        perspective,
        ft,
        &computed.acc,
        &mut target.acc,
        &psq_added,
        &psq_removed,
        &thr_added,
        &thr_removed,
        psq_block,
    );

    target.acc.computed[perspective as usize] = true;
}

/// `update_accumulator_incremental_both`: both perspectives of `target`
/// forward from `computed`, the changed features listed in one pass.
fn update_accumulator_incremental_both(
    ft: &FeatureTransformer,
    ksq: [Square; COLOR_NB],
    psq_block: [usize; COLOR_NB],
    target: &mut AccumulatorState,
    computed: &AccumulatorState,
) {
    debug_assert!(computed.computed == [true; COLOR_NB] && target.computed == [false; COLOR_NB]);

    let mut psq_removed = [k32h3::IndexList::new(), k32h3::IndexList::new()];
    let mut psq_added = [k32h3::IndexList::new(), k32h3::IndexList::new()];
    let mut thr_removed = [ThreatIndexList::new(), ThreatIndexList::new()];
    let mut thr_added = [ThreatIndexList::new(), ThreatIndexList::new()];

    let dirties = &target.dirties;
    {
        let [w_removed, b_removed] = &mut thr_removed;
        let [w_added, b_added] = &mut thr_added;
        let weights = &ft.threat_and_pp_weights;
        full_threats::append_changed_indices_both(
            ksq,
            &dirties.dirty_threats,
            [&mut *w_removed, &mut *b_removed],
            [&mut *w_added, &mut *b_added],
            weights,
        );
        pp_3wide::append_changed_indices_both(ksq, &dirties.dirty_pawn_pairs, [w_removed, b_removed], [w_added, b_added]);
    }
    for c in [WHITE, BLACK] {
        let i = c as usize;
        k32h3::append_changed_indices(c, ksq[i], &dirties.dirty_piece, &mut psq_removed[i], &mut psq_added[i]);
    }

    for c in [WHITE, BLACK] {
        let i = c as usize;
        let (pa, pr, ta, tr) = (&psq_added[i], &psq_removed[i], &thr_added[i], &thr_removed[i]);
        apply_combined(c, ft, &computed.acc, &mut target.acc, pa, pr, ta, tr, psq_block[i]);
    }
    target.acc.computed = [true; COLOR_NB];
}

// ---------------------------------------------------------------------------
// The stack

impl AccumulatorStack {
    pub const MAX_SIZE: usize = MAX_PLY + 1;

    /// Allocated once; pushing and popping do not allocate.
    pub fn new() -> AccumulatorStack {
        let state = AccumulatorState {
            acc: Accumulator { accumulation: [[0; L1]; COLOR_NB], computed: [false; COLOR_NB] },
            dirties: Dirties::default(),
            block_before: [0; COLOR_NB],
        };
        AccumulatorStack { accumulators: vec![state; Self::MAX_SIZE].into_boxed_slice(), size: 1 }
    }

    /// Number of states on the stack, the root one included.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.size
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        false
    }

    #[inline(always)]
    pub fn latest(&self) -> &AccumulatorState {
        &self.accumulators[self.size - 1]
    }

    #[inline(always)]
    fn mut_latest(&mut self) -> &mut AccumulatorState {
        &mut self.accumulators[self.size - 1]
    }

    pub fn reset(&mut self) {
        let st = &mut self.accumulators[0];
        st.dirties.dirty_piece = DirtyPiece::default();
        st.dirties.dirty_threats.list.clear();
        st.dirties.dirty_pawn_pairs = DirtyPawnPairs::default();
        st.acc.computed = [false; COLOR_NB];
        self.size = 1;
    }

    /// Pushes a state for the move about to be made on `pos`, and returns the
    /// dirties for `do_move` to fill.
    pub fn push(&mut self, pos: &Position) -> &mut Dirties {
        assert!(self.size < Self::MAX_SIZE);
        let st = &mut self.accumulators[self.size];
        st.acc.computed = [false; COLOR_NB];
        st.block_before = k32h3::block_state(pos);
        st.dirties.dirty_threats.list.clear();
        st.dirties.dirty_pawn_pairs = DirtyPawnPairs::default();
        self.size += 1;
        &mut st.dirties
    }

    pub fn pop(&mut self) {
        debug_assert!(self.size > 1);
        self.size -= 1;
    }

    /// Brings the accumulators of the current position up to date.
    pub fn evaluate(&mut self, pos: &Position, ft: &FeatureTransformer, cache: &mut AccumulatorCaches) {
        let last_white = self.find_last_usable_accumulator(WHITE, pos);
        let last_black = self.find_last_usable_accumulator(BLACK, pos);

        if self.accumulators[last_white].computed[WHITE as usize]
            && self.accumulators[last_black].computed[BLACK as usize]
        {
            self.forward_update_incremental_both(pos, ft, last_white, last_black);
        } else {
            self.evaluate_side(WHITE, pos, ft, cache, last_white);
            self.evaluate_side(BLACK, pos, ft, cache, last_black);
        }
    }

    fn evaluate_side(
        &mut self,
        perspective: Color,
        pos: &Position,
        ft: &FeatureTransformer,
        cache: &mut AccumulatorCaches,
        last_usable_accum: usize,
    ) {
        const MIN_PC_COUNT_HYBRID: i32 = 15;
        let p = perspective as usize;

        if self.accumulators[last_usable_accum].computed[p] {
            self.forward_update_incremental(perspective, pos, ft, last_usable_accum);
            return;
        }

        let dirty_piece = self.latest().dirties.dirty_piece;
        if dirty_piece.pc == make_piece(perspective, KING)
            && self.latest().block_before[p] as usize == k32h3::block(pos, perspective)
            && self.accumulators[self.size - 2].computed[p]
            && pos.count_both(ALL_PIECES) >= MIN_PC_COUNT_HYBRID
            && (dirty_piece.from & 0b100) == (dirty_piece.to & 0b100)
            && dirty_piece.add_sq == SQ_NONE
        // excludes castling
        {
            let (below, above) = self.accumulators.split_at_mut(self.size - 1);
            update_accumulator_hybrid(perspective, pos, ft, &mut above[0], &below[self.size - 2], cache);
            return;
        }

        update_accumulator_refresh_cache(perspective, ft, pos, self.mut_latest(), cache);
        self.backward_update_incremental(perspective, pos, ft, last_usable_accum);
    }

    /// The latest accumulator that is computed, or that follows a change
    /// requiring a refresh; all the states above it use the current block.
    fn find_last_usable_accumulator(&self, perspective: Color, pos: &Position) -> usize {
        let psq_block = k32h3::block(pos, perspective);

        for curr_idx in (1..self.size).rev() {
            let st = &self.accumulators[curr_idx];
            if st.computed[perspective as usize] {
                return curr_idx;
            }
            // Threat feature refreshes require a king move across the
            // center, a subset of the piece-square refreshes.
            if k32h3::requires_refresh(
                &st.dirties.dirty_piece,
                perspective,
                st.block_before[perspective as usize] as usize,
                psq_block,
            ) {
                return curr_idx;
            }
        }
        0
    }

    fn forward_update_incremental(
        &mut self,
        perspective: Color,
        pos: &Position,
        ft: &FeatureTransformer,
        begin: usize,
    ) {
        debug_assert!(self.accumulators[begin].computed[perspective as usize]);

        let ksq = pos.king_square(perspective);
        let psq_block = k32h3::block(pos, perspective);

        for next in begin + 1..self.size {
            let (below, above) = self.accumulators.split_at_mut(next);
            update_accumulator_incremental::<true>(perspective, ft, ksq, psq_block, &mut above[0], &below[next - 1]);
        }

        debug_assert!(self.latest().computed[perspective as usize]);
    }

    fn backward_update_incremental(&mut self, perspective: Color, pos: &Position, ft: &FeatureTransformer, end: usize) {
        debug_assert!(end < self.size);
        debug_assert!(self.latest().computed[perspective as usize]);

        let ksq = pos.king_square(perspective);
        let psq_block = k32h3::block(pos, perspective);

        for next in (end..self.size - 1).rev() {
            let (below, above) = self.accumulators.split_at_mut(next + 1);
            update_accumulator_incremental::<false>(perspective, ft, ksq, psq_block, &mut below[next], &above[0]);
        }

        debug_assert!(self.accumulators[end].computed[perspective as usize]);
    }

    /// Catches up the lagging perspective, then updates both along the
    /// common suffix.
    fn forward_update_incremental_both(
        &mut self,
        pos: &Position,
        ft: &FeatureTransformer,
        white_begin: usize,
        black_begin: usize,
    ) {
        debug_assert!(white_begin < self.size && black_begin < self.size);

        let white_ksq = pos.king_square(WHITE);
        let black_ksq = pos.king_square(BLACK);
        let white_block = k32h3::block(pos, WHITE);
        let black_block = k32h3::block(pos, BLACK);
        let shared_begin = white_begin.max(black_begin);

        for next in white_begin + 1..=shared_begin {
            let (below, above) = self.accumulators.split_at_mut(next);
            update_accumulator_incremental::<true>(WHITE, ft, white_ksq, white_block, &mut above[0], &below[next - 1]);
        }
        for next in black_begin + 1..=shared_begin {
            let (below, above) = self.accumulators.split_at_mut(next);
            update_accumulator_incremental::<true>(BLACK, ft, black_ksq, black_block, &mut above[0], &below[next - 1]);
        }
        for next in shared_begin + 1..self.size {
            let (below, above) = self.accumulators.split_at_mut(next);
            let (ksq, block) = ([white_ksq, black_ksq], [white_block, black_block]);
            update_accumulator_incremental_both(ft, ksq, block, &mut above[0], &below[next - 1]);
        }

        debug_assert!(self.latest().computed[WHITE as usize] && self.latest().computed[BLACK as usize]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nnue::feature_transformer::{PSQ_DIMENSIONS, THREAT_AND_PP_DIMENSIONS};

    /// A feature transformer whose rows hold pseudo-random weights; only the
    /// pages of the rows written are touched.
    fn transformer(psq: &[u16], threats: &[u16]) -> FeatureTransformer {
        let mut ft = FeatureTransformer {
            biases: [0; L1],
            weights: vec![0i8; PSQ_DIMENSIONS as usize * L1].into_boxed_slice(),
            threat_and_pp_weights: vec![0i8; THREAT_AND_PP_DIMENSIONS as usize * L1].into_boxed_slice(),
        };
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as i8
        };
        for &i in psq {
            let start = (k32h3::block_offset(0) as usize + i as usize) * L1;
            ft.weights[start..start + L1].iter_mut().for_each(|w| *w = next());
        }
        for &i in threats {
            let start = i as usize * L1;
            ft.threat_and_pp_weights[start..start + L1].iter_mut().for_each(|w| *w = next());
        }
        ft
    }

    /// Compare with applying rows one by one, with odd and even numbers of
    /// rows on either side, up to all 256 threats plus two piece-square rows.
    #[test]
    fn apply_combined_short_and_full_lists() {
        let threat_ids: Vec<u16> = (0..256).map(|i| i * 97 + 5).collect();
        let ft = transformer(&[3, 40, 77, 101], &threat_ids);
        let mut from = Accumulator { accumulation: [[0; L1]; COLOR_NB], computed: [true; COLOR_NB] };
        for (i, a) in from.accumulation[1].iter_mut().enumerate() {
            *a = (i as i16).wrapping_mul(311);
        }
        for (n_sub, n_add) in [(32, 32), (33, 32), (32, 33), (33, 33), (3, 2), (2, 34), (258, 2), (2, 258)] {
            let mut psq_removed = k32h3::IndexList::new();
            let mut psq_added = k32h3::IndexList::new();
            let mut thr_removed = ThreatIndexList::new();
            let mut thr_added = ThreatIndexList::new();
            [3, 40].iter().for_each(|&i| psq_removed.push(i));
            [77, 101].iter().for_each(|&i| psq_added.push(i));
            threat_ids[..n_sub - 2].iter().for_each(|&i| thr_removed.push(i));
            threat_ids[threat_ids.len() - (n_add - 2)..].iter().for_each(|&i| thr_added.push(i));

            let mut expected = from.accumulation[1];
            psq_removed.as_slice().iter().for_each(|&i| sub_row(&mut expected, ft.psq_row(0, i)));
            thr_removed.as_slice().iter().for_each(|&i| sub_row(&mut expected, ft.threat_row(i)));
            psq_added.as_slice().iter().for_each(|&i| add_row(&mut expected, ft.psq_row(0, i)));
            thr_added.as_slice().iter().for_each(|&i| add_row(&mut expected, ft.threat_row(i)));

            let mut to = Accumulator { accumulation: [[7; L1]; COLOR_NB], computed: [false; COLOR_NB] };
            let (pa, pr, ta, tr) = (&psq_added, &psq_removed, &thr_added, &thr_removed);
            apply_combined(BLACK, &ft, &from, &mut to, pa, pr, ta, tr, 0);
            assert!(to.accumulation[1] == expected, "{n_sub} rows removed, {n_add} added");
            assert!(to.accumulation[0] == [7; L1], "the other perspective is left alone");
        }
    }
}
