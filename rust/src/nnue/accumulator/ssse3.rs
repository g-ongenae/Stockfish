//! Applying feature rows to an accumulator with SSSE3, as the C++ SSSE3
//! build does (`USE_PAIRED_WIDENING_ADD` in `simd.h`), for builds that enable
//! it at compile time. The module is compiled only then; like the rest of
//! such a build, it then needs a CPU with SSSE3 to run.
//!
//! The accumulator is updated a tile at a time, held in registers while
//! every row is applied to it. Two rows of the same sign are added with one
//! `pmaddubsw` against ones on their interleaved bytes, which sums each pair
//! of i8 weights into an i16 lane (-256..=254, no saturation). A last removed
//! row and a last added row are combined likewise: both are biased to u8 and
//! `pmaddubsw` by (+1, -1) gives their difference (-255..=255). The lanes
//! then take wrapping i16 additions of the same values as the portable path,
//! so the result does not depend on the grouping.

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

use super::super::L1;

/// The registers of a tile: 8 of the 16 of x86-64 (64 lanes, as C++), 4 of
/// the 8 of 32-bit x86.
#[cfg(target_arch = "x86_64")]
const REGS: usize = 8;
#[cfg(target_arch = "x86")]
const REGS: usize = 4;
/// The i16 lanes of a tile.
const TILE: usize = REGS * 8;
const _: () = assert!(L1 % TILE == 0);

type Tile = [__m128i; REGS];

/// dst = src - Σ subs + Σ adds. `src` and `dst` may be the same accumulator:
/// each tile is read whole before it is written.
///
/// SAFETY: `src` and `dst` point to L1 i16 each, valid for reads and for
/// writes respectively; SSSE3 is enabled at compile time, the condition of
/// this module.
#[inline]
pub(super) unsafe fn apply_rows(dst: *mut i16, src: *const i16, subs: &[&[i8; L1]], adds: &[&[i8; L1]]) {
    for t in (0..L1).step_by(TILE) {
        let mut tile = load_tile(src, t);
        apply_tile(&mut tile, subs, adds, t);
        store_tile(dst, t, &tile);
    }
}

/// The refresh of an accumulator from a cache entry, in one pass as C++:
/// entry = entry - Σ entry_subs + Σ entry_adds, then
/// dst = entry + plus - minus - Σ subs + Σ adds, `plus` and `minus` being
/// whole accumulators when given.
///
/// SAFETY: `entry` points to L1 i16 valid for reads and writes, `dst` to L1
/// i16 valid for writes, `plus` and `minus` to L1 i16 valid for reads, and
/// `dst` overlaps none of the others; SSSE3 is enabled at compile time.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) unsafe fn refresh_rows(
    entry: *mut i16,
    entry_subs: &[&[i8; L1]],
    entry_adds: &[&[i8; L1]],
    delta: Option<(*const i16, *const i16)>,
    dst: *mut i16,
    subs: &[&[i8; L1]],
    adds: &[&[i8; L1]],
) {
    for t in (0..L1).step_by(TILE) {
        let mut tile = load_tile(entry, t);
        apply_tile(&mut tile, entry_subs, entry_adds, t);
        store_tile(entry, t, &tile);
        if let Some((plus, minus)) = delta {
            let (plus, minus) = (load_tile(plus, t), load_tile(minus, t));
            for k in 0..REGS {
                tile[k] = _mm_sub_epi16(_mm_add_epi16(tile[k], plus[k]), minus[k]);
            }
        }
        apply_tile(&mut tile, subs, adds, t);
        store_tile(dst, t, &tile);
    }
}

/// SAFETY: needs SSSE3 and `t + TILE <= L1` lanes at `src`.
#[inline(always)]
unsafe fn load_tile(src: *const i16, t: usize) -> Tile {
    core::array::from_fn(|k| _mm_loadu_si128(src.add(t + 8 * k).cast()))
}

/// SAFETY: needs SSSE3 and `t + TILE <= L1` lanes at `dst`.
#[inline(always)]
unsafe fn store_tile(dst: *mut i16, t: usize, tile: &Tile) {
    for (k, v) in tile.iter().enumerate() {
        _mm_storeu_si128(dst.add(t + 8 * k).cast(), *v);
    }
}

/// tile -= Σ subs, tile += Σ adds, on the lanes from `t`.
///
/// SAFETY: needs SSSE3 and `t + TILE <= L1`.
#[inline(always)]
unsafe fn apply_tile(tile: &mut Tile, subs: &[&[i8; L1]], adds: &[&[i8; L1]], t: usize) {
    for pair in subs.chunks_exact(2) {
        apply_pair::<false>(tile, pair[0], pair[1], t);
    }
    for pair in adds.chunks_exact(2) {
        apply_pair::<true>(tile, pair[0], pair[1], t);
    }
    match (subs.chunks_exact(2).remainder().first(), adds.chunks_exact(2).remainder().first()) {
        (Some(sub), Some(add)) => apply_diff(tile, add, sub, t),
        (Some(sub), None) => apply_single::<false>(tile, sub, t),
        (None, Some(add)) => apply_single::<true>(tile, add, t),
        (None, None) => {}
    }
}

/// The 16 weights of `row` from lane `t + 16 * k`.
///
/// SAFETY: needs SSSE3 and `t + 16 * k + 16 <= L1`.
#[inline(always)]
unsafe fn load(row: &[i8; L1], t: usize, k: usize) -> __m128i {
    _mm_loadu_si128(row.as_ptr().add(t + 16 * k).cast())
}

/// Adds (ADD) or subtracts two rows.
///
/// SAFETY: needs SSSE3 and `t + TILE <= L1`.
#[inline(always)]
unsafe fn apply_pair<const ADD: bool>(tile: &mut Tile, a: &[i8; L1], b: &[i8; L1], t: usize) {
    let ones = _mm_set1_epi8(1);
    for k in 0..REGS / 2 {
        let (wa, wb) = (load(a, t, k), load(b, t, k));
        let lo = _mm_maddubs_epi16(ones, _mm_unpacklo_epi8(wa, wb));
        let hi = _mm_maddubs_epi16(ones, _mm_unpackhi_epi8(wa, wb));
        add_or_sub::<ADD>(tile, k, lo, hi);
    }
}

/// Adds (ADD) or subtracts one row, each byte widened by an arithmetic
/// shift of its i16 lane.
///
/// SAFETY: needs SSSE3 and `t + TILE <= L1`.
#[inline(always)]
unsafe fn apply_single<const ADD: bool>(tile: &mut Tile, row: &[i8; L1], t: usize) {
    let zero = _mm_setzero_si128();
    for k in 0..REGS / 2 {
        let w = load(row, t, k);
        let lo = _mm_srai_epi16::<8>(_mm_unpacklo_epi8(zero, w));
        let hi = _mm_srai_epi16::<8>(_mm_unpackhi_epi8(zero, w));
        add_or_sub::<ADD>(tile, k, lo, hi);
    }
}

/// Adds `add - sub`, both rows biased by 128 to be the unsigned operand.
///
/// SAFETY: needs SSSE3 and `t + TILE <= L1`.
#[inline(always)]
unsafe fn apply_diff(tile: &mut Tile, add: &[i8; L1], sub: &[i8; L1], t: usize) {
    let bias = _mm_set1_epi8(-128);
    // The i8 pair (+1, -1) in each i16 lane
    let signs = _mm_set1_epi16(-255);
    for k in 0..REGS / 2 {
        let ua = _mm_xor_si128(load(add, t, k), bias);
        let us = _mm_xor_si128(load(sub, t, k), bias);
        let lo = _mm_maddubs_epi16(_mm_unpacklo_epi8(ua, us), signs);
        let hi = _mm_maddubs_epi16(_mm_unpackhi_epi8(ua, us), signs);
        add_or_sub::<true>(tile, k, lo, hi);
    }
}

/// SAFETY: needs SSSE3.
#[inline(always)]
unsafe fn add_or_sub<const ADD: bool>(tile: &mut Tile, k: usize, lo: __m128i, hi: __m128i) {
    if ADD {
        tile[2 * k] = _mm_add_epi16(tile[2 * k], lo);
        tile[2 * k + 1] = _mm_add_epi16(tile[2 * k + 1], hi);
    } else {
        tile[2 * k] = _mm_sub_epi16(tile[2 * k], lo);
        tile[2 * k + 1] = _mm_sub_epi16(tile[2 * k + 1], hi);
    }
}
