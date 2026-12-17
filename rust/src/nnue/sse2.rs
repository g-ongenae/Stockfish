//! SSE2 versions of the conversion of the accumulators and of the
//! activations, those of the C++ SSE2 build, for builds that have SSE2 (every
//! x86-64 one). They give the bytes of the portable versions, which the tests
//! check.

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

use super::{FT_MAX_VAL, L1};

/// `transform_perspective`: `out[j] = clamp(a, 0, 255) * clamp(b, 0, 255) / 512`
/// for the j-th lanes a and b of the two halves of the accumulator. The first
/// factor is shifted left by 7 so that `pmulhw`, which keeps the high 16 bits
/// of the product, divides by 512; the lower clip of the second factor is
/// left to `packuswb`, which turns the negative products into 0.
#[inline]
pub fn transform_half(accumulation: &[i16; L1], out: &mut [u8; L1 / 2]) {
    // SAFETY: SSE2 is enabled at compile time, the condition of this module;
    // the loads are 16 bytes at lanes j, j + 8, L1 / 2 + j and L1 / 2 + j + 8
    // of the accumulator, the stores 16 bytes at j of out, j < L1 / 2 a
    // multiple of 16.
    unsafe {
        let (zero, max) = (_mm_setzero_si128(), _mm_set1_epi16(FT_MAX_VAL));
        let lane = |j: usize| _mm_loadu_si128(accumulation.as_ptr().add(j).cast());
        for j in (0..L1 / 2).step_by(16) {
            let a0 = _mm_slli_epi16::<7>(_mm_max_epi16(_mm_min_epi16(lane(j), max), zero));
            let a1 = _mm_slli_epi16::<7>(_mm_max_epi16(_mm_min_epi16(lane(j + 8), max), zero));
            let b0 = _mm_min_epi16(lane(L1 / 2 + j), max);
            let b1 = _mm_min_epi16(lane(L1 / 2 + j + 8), max);
            let packed = _mm_packus_epi16(_mm_mulhi_epi16(a0, b0), _mm_mulhi_epi16(a1, b1));
            _mm_storeu_si128(out.as_mut_ptr().add(j).cast(), packed);
        }
    }
}

/// `SqrClippedReLU` and `ClippedReLU` of the same 32 sums with the same
/// SHIFT: `min(127, x * x >> (2 * SHIFT + 7))` and `clamp(x >> SHIFT, 0, 127)`.
/// The sums are first saturated to i16, which changes only values that are
/// clipped to 127 either way.
#[inline]
pub fn sqr_and_clipped_relu<const SHIFT: u32>(input: &[i32; 32], sqr: &mut [u8], clipped: &mut [u8]) {
    let (sqr, clipped): (&mut [u8; 32], &mut [u8; 32]) = (sqr.try_into().unwrap(), clipped.try_into().unwrap());
    // SAFETY: SSE2 is enabled at compile time; the loads are 16 bytes at
    // 4 * k i32 of the input, k < 8, the stores 16 bytes at 16 * h, h < 2,
    // of each output.
    unsafe {
        let zero = _mm_setzero_si128();
        let sqr_shift = _mm_cvtsi32_si128(2 * SHIFT as i32 + 7 - 16);
        let clip_shift = _mm_cvtsi32_si128(SHIFT as i32);
        let load = |k: usize| _mm_loadu_si128(input.as_ptr().add(4 * k).cast());
        for h in 0..2 {
            let words0 = _mm_packs_epi32(load(4 * h), load(4 * h + 1));
            let words1 = _mm_packs_epi32(load(4 * h + 2), load(4 * h + 3));
            let sqr0 = _mm_srl_epi16(_mm_mulhi_epi16(words0, words0), sqr_shift);
            let sqr1 = _mm_srl_epi16(_mm_mulhi_epi16(words1, words1), sqr_shift);
            _mm_storeu_si128(sqr.as_mut_ptr().add(16 * h).cast(), _mm_packs_epi16(sqr0, sqr1));
            let clip0 = _mm_srl_epi16(_mm_max_epi16(words0, zero), clip_shift);
            let clip1 = _mm_srl_epi16(_mm_max_epi16(words1, zero), clip_shift);
            _mm_storeu_si128(clipped.as_mut_ptr().add(16 * h).cast(), _mm_packs_epi16(clip0, clip1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nnue::feature_transformer;
    use crate::nnue::layers::{clipped_relu, sqr_clipped_relu};

    fn generator(mut seed: u64) -> impl FnMut() -> u64 {
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        }
    }

    /// Lanes at and around the clips (0, 255, i16 limits) and random ones.
    #[test]
    fn transform_matches_the_portable_one() {
        let mut next = generator(0x0BAD_5EED_1234_5678);
        const EDGES: [i16; 9] = [i16::MIN, -256, -1, 0, 1, 254, 255, 256, i16::MAX];
        for round in 0..300 {
            let accumulation: [i16; L1] = std::array::from_fn(|_| match round % 3 {
                0 => EDGES[next() as usize % EDGES.len()],
                1 => (next() % 600) as i16 - 150,
                _ => next() as i16,
            });
            let (mut simd, mut portable) = ([0u8; L1 / 2], [0u8; L1 / 2]);
            transform_half(&accumulation, &mut simd);
            feature_transformer::transform_half(&accumulation, &mut portable);
            assert!(simd == portable, "round {round}");
        }
    }

    /// Sums at and around the clips of both activations and of i16, for
    /// both shifts of the network.
    #[test]
    fn activations_match_the_portable_ones() {
        let mut next = generator(0x5151_7272_9393_B4B4);
        const EDGES: [i32; 12] =
            [i32::MIN, -32769, -32768, -1, 0, 1, 127 << 6, 128 << 7, 32767, 32768, 46341, i32::MAX];
        for round in 0..1000 {
            let input: [i32; 32] = std::array::from_fn(|_| match round % 3 {
                0 => EDGES[next() as usize % EDGES.len()],
                1 => (next() % 70000) as i32 - 35000,
                _ => next() as i32,
            });
            check_activations::<6>(&input);
            check_activations::<7>(&input);
        }
    }

    fn check_activations<const SHIFT: u32>(input: &[i32; 32]) {
        let (mut sqr, mut clipped) = ([0u8; 32], [0u8; 32]);
        sqr_and_clipped_relu::<SHIFT>(input, &mut sqr, &mut clipped);
        let (mut sqr_ref, mut clipped_ref) = ([0u8; 32], [0u8; 32]);
        sqr_clipped_relu::<SHIFT>(input, &mut sqr_ref);
        clipped_relu::<SHIFT>(input, &mut clipped_ref);
        assert_eq!((sqr, clipped), (sqr_ref, clipped_ref), "{input:?}");
    }
}
