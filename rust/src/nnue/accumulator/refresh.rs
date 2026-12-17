//! Refreshing an accumulator from the refresh cache ("Finny tables"): the
//! hybrid update of a king move that keeps its orientation, and the full
//! refresh from the cache entry of the king square.

use super::refresh_rows;
use super::{push_psq_rows, push_threat_rows, rows, AccumulatorCaches, AccumulatorState};
use crate::bitboard::*;
use crate::nnue::feature_transformer::FeatureTransformer;
use crate::nnue::features::{full_threats, k32h3, pp_3wide, ThreatIndexList};
use crate::position::Position;
use crate::types::*;

/// The squares where two piece arrays differ.
#[inline]
fn get_changed_pieces(old_pieces: &[Piece; SQUARE_NB], new_pieces: &[Piece; SQUARE_NB]) -> Bitboard {
    let mut changed = 0;
    for sq in 0..SQUARE_NB {
        changed |= ((old_pieces[sq] != new_pieces[sq]) as Bitboard) << sq;
    }
    changed
}

/// The piece-square feature indices that differ between two piece arrays,
/// given the bitboards of the pieces before and after.
#[allow(clippy::too_many_arguments)]
#[inline]
fn append_changed_psq_indices(
    perspective: Color,
    ksq: Square,
    old_pieces: &[Piece; SQUARE_NB],
    old_bb: Bitboard,
    new_pieces: &[Piece; SQUARE_NB],
    new_bb: Bitboard,
    removed: &mut k32h3::IndexList,
    added: &mut k32h3::IndexList,
) {
    let changed_bb = get_changed_pieces(old_pieces, new_pieces);
    for sq in Squares(changed_bb & old_bb) {
        removed.push(k32h3::make_index(perspective, sq, old_pieces[sq as usize], ksq));
    }
    for sq in Squares(changed_bb & new_bb) {
        added.push(k32h3::make_index(perspective, sq, new_pieces[sq as usize], ksq));
    }
}

/// Updates the accumulator for a king move that stays on its half of the
/// board (no change of orientation, hence of threat features), from the
/// accumulator before the move and the cache entries of both king squares;
/// also brings the cache entry of the new king square up to date.
pub(super) fn update_accumulator_hybrid(
    perspective: Color,
    pos: &Position,
    ft: &FeatureTransformer,
    target: &mut AccumulatorState,
    computed: &AccumulatorState,
    cache: &mut AccumulatorCaches,
) {
    let dirty_piece = target.dirties.dirty_piece;

    debug_assert!(dirty_piece.pc == make_piece(perspective, KING));
    debug_assert!(dirty_piece.to != SQ_NONE);
    debug_assert!((dirty_piece.from & 0b100) == (dirty_piece.to & 0b100));
    debug_assert!(computed.computed[perspective as usize]);
    debug_assert!(!target.computed[perspective as usize]);

    let old_ksq = dirty_piece.from;
    let new_ksq = dirty_piece.to;
    debug_assert!(old_ksq != new_ksq);

    let current_pieces = pos.piece_array();
    let mut previous_pieces = *current_pieces;
    let mut previous_piece_bb = pos.pieces();

    debug_assert!(previous_pieces[new_ksq as usize] == dirty_piece.pc);

    if dirty_piece.remove_sq != SQ_NONE {
        debug_assert!(dirty_piece.remove_sq == new_ksq);
        previous_pieces[new_ksq as usize] = dirty_piece.remove_pc;
    } else {
        previous_pieces[new_ksq as usize] = NO_PIECE;
        previous_piece_bb &= !square_bb(new_ksq);
    }

    debug_assert!(previous_pieces[old_ksq as usize] == NO_PIECE);
    previous_pieces[old_ksq as usize] = make_piece(perspective, KING);
    previous_piece_bb |= square_bb(old_ksq);

    let psq_block = k32h3::block(pos, perspective);
    let old_index = AccumulatorCaches::index(psq_block, old_ksq, perspective);
    let new_index = AccumulatorCaches::index(psq_block, new_ksq, perspective);

    // Two distinct entries of the cache, one read and one written
    let (old_entry, new_entry) = if old_index < new_index {
        let (lo, hi) = cache.entries.split_at_mut(new_index);
        (&lo[old_index], &mut hi[0])
    } else {
        let (lo, hi) = cache.entries.split_at_mut(old_index);
        (&hi[0], &mut lo[new_index])
    };

    // "Remove" means removing from the cache entry, "add" adding to it, to
    // get the wanted accumulator.
    let mut old_remove = k32h3::IndexList::new();
    let mut old_add = k32h3::IndexList::new();
    let mut new_remove = k32h3::IndexList::new();
    let mut new_add = k32h3::IndexList::new();

    append_changed_psq_indices(
        perspective,
        old_ksq,
        &old_entry.pieces,
        old_entry.piece_bb,
        &previous_pieces,
        previous_piece_bb,
        &mut old_remove,
        &mut old_add,
    );
    append_changed_psq_indices(
        perspective,
        new_ksq,
        &new_entry.pieces,
        new_entry.piece_bb,
        current_pieces,
        pos.pieces(),
        &mut new_remove,
        &mut new_add,
    );

    // Also the pawn pair indices
    let mut thr_removed = ThreatIndexList::new();
    let mut thr_added = ThreatIndexList::new();
    let dirties = &target.dirties;
    full_threats::append_changed_indices(
        perspective,
        new_ksq,
        &dirties.dirty_threats,
        &mut thr_removed,
        &mut thr_added,
        None,
    );
    pp_3wide::append_changed_indices(perspective, new_ksq, &dirties.dirty_pawn_pairs, &mut thr_removed, &mut thr_added);

    let p = perspective as usize;

    let (mut entry_subs, mut entry_adds) = (rows(), rows());
    push_psq_rows(&mut entry_subs, &new_remove, ft, psq_block);
    push_psq_rows(&mut entry_adds, &new_add, ft, psq_block);
    // Adding the old accumulator adds (most of) the threat and pawn pair
    // weights needed, but also the piece-square weights of the wrong king
    // bucket: remove the cached ones of the old king square, then put back
    // what the old entry lacked: its removed piece-square features are added
    // back, its added ones removed.
    let (mut subs, mut adds) = (rows(), rows());
    push_psq_rows(&mut subs, &old_add, ft, psq_block);
    push_threat_rows(&mut subs, &thr_removed, ft);
    push_psq_rows(&mut adds, &old_remove, ft, psq_block);
    push_threat_rows(&mut adds, &thr_added, ft);
    refresh_rows(
        &mut new_entry.accumulation,
        entry_subs.as_slice(),
        entry_adds.as_slice(),
        Some((&computed.accumulation[p], &old_entry.accumulation)),
        &mut target.acc.accumulation[p],
        subs.as_slice(),
        adds.as_slice(),
    );

    new_entry.pieces = *current_pieces;
    new_entry.piece_bb = pos.pieces();

    target.acc.computed[p] = true;
}

/// Refreshes an accumulator: the piece-square part from the cache entry of
/// the king square, brought up to date, and the threat and pawn pair part
/// from the active features.
pub(super) fn update_accumulator_refresh_cache(
    perspective: Color,
    ft: &FeatureTransformer,
    pos: &Position,
    accumulator: &mut AccumulatorState,
    cache: &mut AccumulatorCaches,
) {
    let psq_block = k32h3::block(pos, perspective);
    let ksq = pos.king_square(perspective);
    let entry = &mut cache.entries[AccumulatorCaches::index(psq_block, ksq, perspective)];
    let mut removed = k32h3::IndexList::new();
    let mut added = k32h3::IndexList::new();

    append_changed_psq_indices(
        perspective,
        ksq,
        &entry.pieces,
        entry.piece_bb,
        pos.piece_array(),
        pos.pieces(),
        &mut removed,
        &mut added,
    );

    entry.piece_bb = pos.pieces();
    entry.pieces = *pos.piece_array();

    let mut active = ThreatIndexList::new();
    full_threats::append_active_indices(perspective, pos, &mut active);
    pp_3wide::append_active_indices(perspective, pos, &mut active);

    let p = perspective as usize;
    accumulator.acc.computed[p] = true;

    let (mut subs, mut adds) = (rows(), rows());
    push_psq_rows(&mut subs, &removed, ft, psq_block);
    push_psq_rows(&mut adds, &added, ft, psq_block);
    let mut active_rows = rows();
    push_threat_rows(&mut active_rows, &active, ft);
    refresh_rows(
        &mut entry.accumulation,
        subs.as_slice(),
        adds.as_slice(),
        None,
        &mut accumulator.acc.accumulation[p],
        &[],
        active_rows.as_slice(),
    );
}
