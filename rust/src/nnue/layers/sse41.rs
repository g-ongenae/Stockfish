//! The kernel of the sparse layer with SSE4.1, for builds that enable it at
//! compile time (`-C target-feature=+sse4.1` or a `target-cpu` that has it).
//! The module is compiled only then; like the rest of such a build, it then
//! needs a CPU with SSE4.1 to run.
//!
//! The nonzero columns are taken two at a time, `i` and `j`. Their weights,
//! sign-extended to i16, are interleaved, so that `pmaddwd` against the pair
//! `(input[i], input[j])` gives `w_i * x_i + w_j * x_j` in each i32 lane. With
//! x in 0..=255 and w in -128..=127 each product lies in -32640..=32385 and
//! the sum in -65280..=64770: `pmaddwd` multiplies i16 by i16 into i32 and
//! adds, which is exact for these operands (it wraps only for two products
//! of -32768 * -32768, an i16 these operands never reach). The sums then wrap in i32 as the portable
//! kernel's do in a release build, and addition modulo 2^32 does not depend
//! on the order, so the outputs are those of `super::add_columns` for every
//! input, weight and bias.

use core::arch::x86_64::*;

/// The number of outputs this kernel handles, the width of the first hidden
/// layer.
pub const OUT: usize = 32;

#[inline]
pub fn add_columns(weights: &[i8], input: &[u8], nnz: &[u16], output: &mut [i32; OUT]) {
    let column = |i: u16| -> &[i8; OUT] { weights[i as usize * OUT..][..OUT].try_into().unwrap() };
    let pair = |x: u8, y: u8| x as i32 | (y as i32) << 16;
    // SAFETY: SSE4.1 (with SSE2 and SSSE3) is enabled at compile time, the
    // condition of this module, so the build targets CPUs that have it. The
    // loads and stores are unaligned ones, each within an array of the size
    // it reads or writes: 16 bytes at
    // `4 * k` i32 of `output`, k < 8, and 8 bytes at `8 * k` i8 of a column,
    // k < 4.
    unsafe {
        let mut acc: [__m128i; 8] = core::array::from_fn(|k| _mm_loadu_si128(output.as_ptr().add(4 * k).cast()));
        let mut pairs = nnz.chunks_exact(2);
        for p in pairs.by_ref() {
            let (i, j) = (p[0], p[1]);
            let factor = _mm_set1_epi32(pair(input[i as usize], input[j as usize]));
            madd_pair(&mut acc, column(i), column(j), factor);
        }
        if let &[i] = pairs.remainder() {
            // The second column is multiplied by 0.
            let factor = _mm_set1_epi32(pair(input[i as usize], 0));
            madd_pair(&mut acc, column(i), column(i), factor);
        }
        for (k, a) in acc.iter().enumerate() {
            _mm_storeu_si128(output.as_mut_ptr().add(4 * k).cast(), *a);
        }
    }
}

/// Adds `a * factor[0] + b * factor[1]` to the 32 i32 lanes of `acc`, where
/// `factor` holds the two i16 multipliers in each of its i32 lanes.
///
/// SAFETY: needs SSE4.1, see `add_columns`.
#[inline(always)]
unsafe fn madd_pair(acc: &mut [__m128i; 8], a: &[i8; OUT], b: &[i8; OUT], factor: __m128i) {
    for k in 0..4 {
        let wa = _mm_cvtepi8_epi16(_mm_loadl_epi64(a.as_ptr().add(8 * k).cast()));
        let wb = _mm_cvtepi8_epi16(_mm_loadl_epi64(b.as_ptr().add(8 * k).cast()));
        acc[2 * k] = _mm_add_epi32(acc[2 * k], _mm_madd_epi16(_mm_unpacklo_epi16(wa, wb), factor));
        acc[2 * k + 1] = _mm_add_epi32(acc[2 * k + 1], _mm_madd_epi16(_mm_unpackhi_epi16(wa, wb), factor));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The SIMD kernel against the portable one, on the edge values of the
    /// inputs (0, 1, 127, 128, 255), weights (-128, -1, 0, 1, 127) and biases
    /// (i32::MIN, i32::MAX: the sums wrap), with even and odd numbers of
    /// columns, a column twice, and the first and last columns.
    #[test]
    fn sse41_kernel_matches_the_portable_one() {
        const IN: usize = 67;
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        const XS: [u8; 5] = [0, 1, 127, 128, 255];
        const WS: [i8; 5] = [-128, -1, 0, 1, 127];
        const BS: [i32; 5] = [i32::MIN, -1, 0, 1, i32::MAX];
        for round in 0..2000 {
            let weights: Vec<i8> = (0..IN * OUT)
                .map(|_| match round % 3 {
                    0 => WS[next() as usize % 5],
                    1 => [-128, 127][next() as usize % 2],
                    _ => next() as i8,
                })
                .collect();
            let input: Vec<u8> = (0..IN)
                .map(|_| match round % 4 {
                    0 => XS[next() as usize % 5],
                    1 => 255,
                    _ => next() as u8,
                })
                .collect();
            let biases: [i32; OUT] = std::array::from_fn(|_| match round % 2 {
                0 => BS[next() as usize % 5],
                _ => next() as i32,
            });
            let count = match round % 5 {
                0 => 0,
                1 => 1,
                2 => IN,
                _ => next() as usize % (IN + 1),
            };
            let mut nnz: Vec<u16> = (0..count).map(|_| (next() as usize % IN) as u16).collect();
            if count >= 2 && round % 7 == 0 {
                nnz[0] = 0;
                nnz[1] = 0;
                nnz[count - 1] = (IN - 1) as u16;
            }
            let mut expected = biases;
            for &i in &nnz {
                for (o, e) in expected.iter_mut().enumerate() {
                    *e = e.wrapping_add(weights[i as usize * OUT + o] as i32 * input[i as usize] as i32);
                }
            }
            let mut output = biases;
            add_columns(&weights, &input, &nnz, &mut output);
            assert_eq!(output, expected, "round {round}, nnz {nnz:?}");
            // Without wrapping, against the portable kernel itself.
            let small = biases.map(|b| b >> 8);
            let (mut simd, mut portable) = (small, small);
            add_columns(&weights, &input, &nnz, &mut simd);
            super::super::add_columns(&weights, &input, &nnz, &mut portable);
            assert_eq!(simd, portable, "round {round}");
        }
    }
}
