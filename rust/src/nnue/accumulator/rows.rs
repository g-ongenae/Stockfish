//! Applying feature rows to accumulators: `apply_combined` and the
//! refreshes gather the weight rows of an update in lists, then apply them a
//! tile of lanes at a time, with SSSE3 when the build enables it.

use super::{Acc, FeatureTransformer, ThreatIndexList};
use crate::nnue::features::k32h3;
use crate::nnue::L1;

#[cfg(all(any(target_arch = "x86_64", target_arch = "x86"), target_feature = "ssse3"))]
use super::ssse3;

#[cfg(test)]
pub(super) fn add_row(acc: &mut Acc, row: &[i8; L1]) {
    for (a, &w) in acc.iter_mut().zip(row.iter()) {
        *a = a.wrapping_add(w as i16);
    }
}

#[cfg(test)]
pub(super) fn sub_row(acc: &mut Acc, row: &[i8; L1]) {
    for (a, &w) in acc.iter_mut().zip(row.iter()) {
        *a = a.wrapping_sub(w as i16);
    }
}

#[inline(always)]
pub(super) fn add_acc(acc: &mut Acc, other: &Acc) {
    for (a, &b) in acc.iter_mut().zip(other.iter()) {
        *a = a.wrapping_add(b);
    }
}

#[inline(always)]
pub(super) fn sub_acc(acc: &mut Acc, other: &Acc) {
    for (a, &b) in acc.iter_mut().zip(other.iter()) {
        *a = a.wrapping_sub(b);
    }
}

/// A list of weight rows to apply, at most a full refresh: 32 piece-square
/// rows plus 256 threat and pawn pair rows.
pub(super) type Rows<'w> = crate::misc::ValueList<&'w [i8; L1], 288>;

pub(super) fn rows<'w>() -> Rows<'w> {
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
pub(super) fn apply_rows(dst: &mut Acc, src: &Acc, subs: &[&[i8; L1]], adds: &[&[i8; L1]]) {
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
pub(super) fn refresh_rows(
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
pub(super) fn push_psq_rows<'w>(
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
pub(super) fn push_threat_rows<'w>(rows: &mut Rows<'w>, list: &ThreatIndexList, ft: &'w FeatureTransformer) {
    for &i in list.as_slice() {
        rows.push(ft.threat_row(i));
    }
}

