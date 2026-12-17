//! The kernels of the layer stack with SSSE3, for builds that enable it at
//! compile time (`-C target-feature=+ssse3` or a `target-cpu` that has it),
//! the kernels of the C++ SSSE3 build. The module is compiled only then; like
//! the rest of such a build, it then needs a CPU with SSSE3 to run.
//!
//! The weights of a layer with 32 outputs are stored in chunks of four inputs
//! (`chunked_index` in `layers.rs`): for each chunk, the four weights of each
//! output next to each other. One `pmaddubsw` multiplies the four inputs of a
//! chunk, broadcast to every lane, by the weights of four outputs and adds the
//! products in pairs to i16, then `pmaddwd` by 1 adds the pairs to i32.
//!
//! `pmaddubsw` saturates its i16 sums, so the inputs must not exceed 127:
//! then each pair lies in -32512..=32258 and nothing saturates. The inputs of
//! every layer of the network are at most 127 (the feature transformer
//! divides a product of two values up to 255 by 512, the activations clip to
//! 127), as C++ assumes. The i32 sums wrap like the portable ones, so the
//! order of the additions does not change them, even for extreme biases.

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

/// The number of outputs of the kernels of layers with several outputs.
pub const OUT: usize = 32;

/// The i32 lanes of 32 outputs.
type Acc = [__m128i; OUT / 4];

/// The 32 outputs of the sparse layer, from the chunks of four inputs that
/// are not all zero (`AffineTransformSparseInput` with SSSE3 in C++). The
/// chunks are found 16 at a time from a mask of 16 blocks of 16 bytes.
#[inline]
pub fn sparse<const IN: usize>(weights: &[i8], biases: &[i32; OUT], input: &[u8; IN], output: &mut [i32; OUT]) {
    assert!(IN % 16 == 0);
    assert!(weights.len() >= IN * OUT);
    debug_assert!(input.iter().all(|&x| x <= 127));
    // SAFETY: SSSE3 is enabled at compile time, the condition of this
    // module. The loads of the input are 16 bytes at a multiple of 16 below
    // IN, or 4 bytes at 4 * c, c < IN / 4; those of the weights 16 bytes at
    // 128 * c + 16 * k, k < 8, within the IN * OUT bytes checked above.
    unsafe {
        let mut acc = load(biases);
        let zero = _mm_setzero_si128();
        for base in (0..IN / 4).step_by(64) {
            let mut bits = 0u64;
            for b in 0..(IN / 4 - base).min(64) / 4 {
                let v = _mm_loadu_si128(input.as_ptr().add(4 * (base + 4 * b)).cast());
                let zeros = _mm_movemask_ps(_mm_castsi128_ps(_mm_cmpeq_epi32(v, zero))) as u64;
                bits |= (!zeros & 0xF) << (4 * b);
            }
            while bits != 0 {
                let c = base + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                add_chunk(&mut acc, weights, input, c);
            }
        }
        store(&acc, output);
    }
}

/// The 32 outputs of a dense layer of IN inputs, chunk after chunk
/// (`AffineTransform` with SSSE3 in C++).
#[inline]
pub fn dense<const IN: usize>(weights: &[i8], biases: &[i32; OUT], input: &[u8; IN], output: &mut [i32; OUT]) {
    assert!(IN % 4 == 0);
    assert!(weights.len() >= IN * OUT);
    debug_assert!(input.iter().all(|&x| x <= 127));
    // SAFETY: as in `sparse`, for every chunk c < IN / 4.
    unsafe {
        let mut acc = load(biases);
        for c in 0..IN / 4 {
            add_chunk(&mut acc, weights, input, c);
        }
        store(&acc, output);
    }
}

/// The dot product of IN inputs and weights, for a layer with one output.
#[inline]
pub fn dot<const IN: usize>(weights: &[i8; IN], input: &[u8; IN]) -> i32 {
    assert!(IN % 16 == 0);
    debug_assert!(input.iter().all(|&x| x <= 127));
    // SAFETY: SSSE3 is enabled at compile time; the loads are 16 bytes at
    // multiples of 16 below IN in both arrays.
    unsafe {
        let mut acc = _mm_setzero_si128();
        for b in 0..IN / 16 {
            let x = _mm_loadu_si128(input.as_ptr().add(16 * b).cast());
            let w = _mm_loadu_si128(weights.as_ptr().add(16 * b).cast());
            add_dpbusd(&mut acc, x, w);
        }
        let acc = _mm_add_epi32(acc, _mm_shuffle_epi32::<0x4E>(acc));
        let acc = _mm_add_epi32(acc, _mm_shuffle_epi32::<0xB1>(acc));
        _mm_cvtsi128_si32(acc)
    }
}

/// SAFETY: needs SSSE3.
#[inline(always)]
unsafe fn load(values: &[i32; OUT]) -> Acc {
    core::array::from_fn(|k| _mm_loadu_si128(values.as_ptr().add(4 * k).cast()))
}

/// SAFETY: needs SSSE3.
#[inline(always)]
unsafe fn store(acc: &Acc, output: &mut [i32; OUT]) {
    for (k, a) in acc.iter().enumerate() {
        _mm_storeu_si128(output.as_mut_ptr().add(4 * k).cast(), *a);
    }
}

/// Adds the four inputs of chunk `c` times their weights to the outputs.
///
/// SAFETY: needs SSSE3, `4 * c + 4 <= input.len()` and
/// `OUT * 4 * (c + 1) <= weights.len()`.
#[inline(always)]
unsafe fn add_chunk(acc: &mut Acc, weights: &[i8], input: &[u8], c: usize) {
    let x = _mm_set1_epi32(input.as_ptr().add(4 * c).cast::<i32>().read_unaligned());
    let column = weights.as_ptr().add(c * OUT * 4);
    for (k, a) in acc.iter_mut().enumerate() {
        add_dpbusd(a, x, _mm_loadu_si128(column.add(16 * k).cast()));
    }
}

/// `m128_add_dpbusd_epi32`: adds the products of the u8 lanes of `x` and the
/// i8 lanes of `w`, four by four, to the i32 lanes of `acc`.
///
/// SAFETY: needs SSSE3.
#[inline(always)]
unsafe fn add_dpbusd(acc: &mut __m128i, x: __m128i, w: __m128i) {
    let pairs = _mm_maddubs_epi16(x, w);
    *acc = _mm_add_epi32(*acc, _mm_madd_epi16(pairs, _mm_set1_epi16(1)));
}
