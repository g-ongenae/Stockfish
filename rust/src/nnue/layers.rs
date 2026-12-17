//! The network layers: portable ones, and the SSSE3 kernels of `ssse3.rs`.
//! Inputs are u8, weights are i8 and layer sums are i32.

use super::IndexType;

pub const MAX_SIMD_WIDTH: usize = 32;

pub const fn ceil_to_multiple(n: usize, base: usize) -> usize {
    n.div_ceil(base) * base
}

/// `AffineTransform::get_hash_value` (also that of the sparse input variant).
pub const fn affine_hash(prev_hash: u32, output_dimensions: IndexType) -> u32 {
    let mut hash_value: u32 = 0xCC03_DAE4u32.wrapping_add(output_dimensions);
    hash_value ^= prev_hash >> 1;
    hash_value ^= prev_hash << 31;
    hash_value
}

/// `ClippedReLU::get_hash_value`.
pub const fn clipped_relu_hash(prev_hash: u32) -> u32 {
    0x538D_24C7u32.wrapping_add(prev_hash)
}

/// Whether the SSSE3 kernels of `ssse3.rs` are compiled in.
const SSSE3: bool = cfg!(all(any(target_arch = "x86_64", target_arch = "x86"), target_feature = "ssse3"));

#[cfg(all(any(target_arch = "x86_64", target_arch = "x86"), target_feature = "ssse3"))]
mod ssse3;

/// The number of outputs of the SIMD kernels of layers with several outputs.
const SIMD_OUT: usize = 32;

/// The position of the weight of input `i` for output `o` in the chunked
/// order of the SIMD kernels (`get_weight_index_scrambled` in C++): chunks of
/// four inputs one after the other, in each the four weights of output 0,
/// then those of output 1, and so on.
const fn chunked_index(outputs: usize, o: usize, i: usize) -> usize {
    (i / 4) * outputs * 4 + o * 4 + i % 4
}

/// A fully connected layer, `AffineTransform<IN, OUT>`. Its weights are in
/// the row order of the file (`weights[o * PADDED + i]`, the C++ order
/// without SSSE3), or in the chunked order where the SSSE3 kernel applies.
/// For one output both orders are the same.
pub struct AffineTransform<const IN: usize, const PADDED: usize, const OUT: usize> {
    pub biases: [i32; OUT],
    weights: Box<[i8]>,
}

impl<const IN: usize, const PADDED: usize, const OUT: usize> AffineTransform<IN, PADDED, OUT> {
    /// Whether the weights are in the chunked order of the SSSE3 kernel.
    const CHUNKED: bool = SSSE3 && OUT == SIMD_OUT && IN % 4 == 0;
    /// Whether the SSSE3 dot product applies, for one output.
    const DOT: bool = SSSE3 && OUT == 1 && IN % 16 == 0;

    #[inline(always)]
    fn index(o: usize, i: usize) -> usize {
        if Self::CHUNKED {
            chunked_index(OUT, o, i)
        } else {
            o * PADDED + i
        }
    }

    /// The layer of the given biases and weights, in the row order of the file.
    pub fn from_rows(biases: [i32; OUT], rows: &[i8]) -> Self {
        assert!(PADDED == ceil_to_multiple(IN, MAX_SIMD_WIDTH) && rows.len() == OUT * PADDED);
        let mut weights = vec![0i8; OUT * PADDED].into_boxed_slice();
        for o in 0..OUT {
            for i in 0..PADDED {
                weights[Self::index(o, i)] = rows[o * PADDED + i];
            }
        }
        AffineTransform { biases, weights }
    }

    /// The weight of input `i` for output `o`.
    pub fn weight(&self, o: usize, i: usize) -> i8 {
        self.weights[Self::index(o, i)]
    }

    pub fn read_parameters<R: std::io::Read>(stream: &mut super::LeReader<R>) -> Self {
        let mut biases = [0i32; OUT];
        stream.i32s(&mut biases);
        let mut rows = vec![0i8; OUT * PADDED];
        stream.i8s(&mut rows);
        Self::from_rows(biases, &rows)
    }

    /// `write_parameters()`: the biases, then the weights in the row order
    /// of the file, padding included.
    pub fn write_parameters<W: std::io::Write>(&self, stream: &mut W) -> std::io::Result<()> {
        write_i32s(stream, &self.biases)?;
        let rows: Vec<i8> = (0..OUT * PADDED).map(|k| self.weight(k / PADDED, k % PADDED)).collect();
        write_i8s(stream, &rows)
    }

    /// Dense propagation, one dot product per output. With the SSSE3
    /// kernels, the inputs must not exceed 127 (see `ssse3.rs`).
    #[inline]
    pub fn propagate(&self, input: &[u8], output: &mut [i32]) {
        let input: &[u8; IN] = input[..IN].try_into().unwrap();
        #[cfg(all(any(target_arch = "x86_64", target_arch = "x86"), target_feature = "ssse3"))]
        if Self::CHUNKED {
            let biases: &[i32; SIMD_OUT] = self.biases.as_slice().try_into().unwrap();
            let output: &mut [i32; SIMD_OUT] = (&mut output[..SIMD_OUT]).try_into().unwrap();
            return ssse3::dense(&self.weights, biases, input, output);
        } else if Self::DOT {
            let weights: &[i8; IN] = self.weights[..IN].try_into().unwrap();
            output[0] = self.biases[0].wrapping_add(ssse3::dot(weights, input));
            return;
        }
        for (o, out) in output[..OUT].iter_mut().enumerate() {
            let row = &self.weights[o * PADDED..o * PADDED + IN];
            let mut sum = self.biases[o];
            for (&w, &x) in row.iter().zip(input) {
                sum = sum.wrapping_add(w as i32 * x as i32);
            }
            *out = sum;
        }
    }
}

/// The first layer, `AffineTransformSparseInput<IN, OUT>`, whose input is
/// mostly zeros. Its weights are stored input-major, `weights[i * OUT + o]`,
/// so that the outputs of one non-zero input are updated from contiguous
/// weights, or in the chunked order where the SSSE3 kernel applies (C++
/// scrambles them likewise for SSSE3). The sums are exact modulo 2^32, so the
/// order does not change them.
pub struct AffineTransformSparseInput<const IN: usize, const PADDED: usize, const OUT: usize> {
    pub biases: [i32; OUT],
    weights: Box<[i8]>,
}

impl<const IN: usize, const PADDED: usize, const OUT: usize> AffineTransformSparseInput<IN, PADDED, OUT> {
    /// Whether the weights are in the chunked order of the SSSE3 kernel.
    const CHUNKED: bool = SSSE3 && OUT == SIMD_OUT && IN % 16 == 0;

    #[inline(always)]
    fn index(o: usize, i: usize) -> usize {
        if Self::CHUNKED {
            chunked_index(OUT, o, i)
        } else {
            i * OUT + o
        }
    }

    /// The layer of the given biases and weights, in the row order of the
    /// file (`rows[o * PADDED + i]`).
    pub fn from_rows(biases: [i32; OUT], rows: &[i8]) -> Self {
        assert!(PADDED == ceil_to_multiple(IN, MAX_SIMD_WIDTH) && rows.len() == OUT * PADDED);
        let mut weights = vec![0i8; PADDED * OUT].into_boxed_slice();
        for o in 0..OUT {
            for i in 0..PADDED {
                weights[Self::index(o, i)] = rows[o * PADDED + i];
            }
        }
        AffineTransformSparseInput { biases, weights }
    }

    /// The weight of input `i` for output `o`.
    pub fn weight(&self, o: usize, i: usize) -> i8 {
        self.weights[Self::index(o, i)]
    }

    /// Reads the weights in the row order of the file and reorders them.
    pub fn read_parameters<R: std::io::Read>(stream: &mut super::LeReader<R>) -> Self {
        let mut biases = [0i32; OUT];
        stream.i32s(&mut biases);
        let mut rows = vec![0i8; OUT * PADDED];
        stream.i8s(&mut rows);
        Self::from_rows(biases, &rows)
    }

    /// `write_parameters()`: the weights back in the row order of the file.
    pub fn write_parameters<W: std::io::Write>(&self, stream: &mut W) -> std::io::Result<()> {
        write_i32s(stream, &self.biases)?;
        let rows: Vec<i8> = (0..OUT * PADDED).map(|k| self.weight(k / PADDED, k % PADDED)).collect();
        write_i8s(stream, &rows)
    }

    /// With the SSSE3 kernel, the inputs must not exceed 127 (see
    /// `ssse3.rs`). Otherwise, collect nonzero indices eight bytes at a
    /// time, without branching on the input values. Each little-endian word
    /// gets the high bit of every nonzero byte, folded into an 8-bit mask
    /// that selects the offsets of those bytes from `NNZ_OFFSETS`. All eight
    /// slots are written and `count` advances by the number of nonzero
    /// bytes. Before each word, count <= base, so the eight slots stay
    /// within `IN`.
    #[inline]
    pub fn propagate(&self, input: &[u8], output: &mut [i32; OUT]) {
        const { assert!(IN <= u16::MAX as usize + 1) };
        let input: &[u8; IN] = input[..IN].try_into().unwrap();
        #[cfg(all(any(target_arch = "x86_64", target_arch = "x86"), target_feature = "ssse3"))]
        if Self::CHUNKED {
            let biases: &[i32; SIMD_OUT] = self.biases.as_slice().try_into().unwrap();
            let output: &mut [i32; SIMD_OUT] = output.as_mut_slice().try_into().unwrap();
            return ssse3::sparse(&self.weights, biases, input, output);
        }
        let mut nnz = [0u16; IN];
        let mut count = 0;
        let mut words = input.chunks_exact(8);
        for (word, base) in words.by_ref().zip((0..).step_by(8)) {
            let mask = nonzero_byte_mask(u64::from_le_bytes(word.try_into().unwrap()));
            let slots: &mut [u16; 8] = (&mut nnz[count..count + 8]).try_into().unwrap();
            for (slot, &offset) in slots.iter_mut().zip(&NNZ_OFFSETS[mask as usize]) {
                *slot = base + offset as u16;
            }
            count += mask.count_ones() as usize;
        }
        let tail = IN - words.remainder().len();
        for (i, &x) in words.remainder().iter().enumerate() {
            nnz[count] = (tail + i) as u16;
            count += (x != 0) as usize;
        }
        *output = self.biases;
        add_columns(&self.weights, input, &nnz[..count], output);
    }
}

/// Adds `input[i]` times column `i` of `weights` (input-major, `OUT` weights
/// per column) to `output`, for each index `i` of `nnz`: the portable kernel
/// of the sparse layer.
/// A custom network can supply any i32 bias. Accumulate modulo 2^32
/// just like the SIMD lanes, including when overflow checks are enabled.
#[inline]
fn add_columns<const OUT: usize>(weights: &[i8], input: &[u8], nnz: &[u16], output: &mut [i32; OUT]) {
    for &i in nnz {
        let i = i as usize;
        let x = input[i] as i32;
        let column: &[i8; OUT] = weights[i * OUT..(i + 1) * OUT].try_into().unwrap();
        for (out, &w) in output.iter_mut().zip(column) {
            *out = out.wrapping_add(w as i32 * x);
        }
    }
}

/// The positions of the set bits of each 8-bit mask, lowest first.
static NNZ_OFFSETS: [[u8; 8]; 256] = {
    let mut table = [[0u8; 8]; 256];
    let mut mask = 0;
    while mask < 256 {
        let (mut bit, mut n) = (0, 0);
        while bit < 8 {
            if (mask >> bit) & 1 != 0 {
                table[mask][n] = bit as u8;
                n += 1;
            }
            bit += 1;
        }
        mask += 1;
    }
    table
};

/// Bit k of the result is set iff byte k of `x` is nonzero, for any bytes:
/// adding 0x7f to the low seven bits carries into the high bit iff they are
/// nonzero, without carrying into the next byte, and `| x` adds the high bit
/// itself. The multiply then gathers bit 8k + 7 into bit 56 + k; the partial
/// products land on distinct bits, so nothing carries.
#[inline]
fn nonzero_byte_mask(x: u64) -> u8 {
    const LOW7: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    const HIGHS: u64 = !LOW7;
    let highs = (((x & LOW7) + LOW7) | x) & HIGHS;
    ((highs >> 7).wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
}

/// `ClippedReLU<N, SHIFT>`: clamp(x >> SHIFT, 0, 127), the shift arithmetic.
#[inline]
pub fn clipped_relu<const SHIFT: u32>(input: &[i32], output: &mut [u8]) {
    for (o, &x) in output.iter_mut().zip(input) {
        *o = (x >> SHIFT).clamp(0, 127) as u8;
    }
}

/// `SqrClippedReLU<N, SHIFT>`: min(127, x * x >> (2 * SHIFT + 7)), squared in
/// 64 bits. The SSE2 path of C++ saturates x to 16 bits first, which only
/// changes values that are clipped to 127 anyway.
#[inline]
pub fn sqr_clipped_relu<const SHIFT: u32>(input: &[i32], output: &mut [u8]) {
    for (o, &x) in output.iter_mut().zip(input) {
        *o = 127i64.min((x as i64 * x as i64) >> (2 * SHIFT + 7)) as u8;
    }
}

/// `write_little_endian()` of an array of `i8`.
pub fn write_i8s<W: std::io::Write>(stream: &mut W, values: &[i8]) -> std::io::Result<()> {
    let bytes: Vec<u8> = values.iter().map(|&v| v as u8).collect();
    stream.write_all(&bytes)
}

/// `write_little_endian()` of an array of `i16`.
pub fn write_i16s<W: std::io::Write>(stream: &mut W, values: &[i16]) -> std::io::Result<()> {
    let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    stream.write_all(&bytes)
}

/// `write_little_endian()` of an array of `i32`.
pub fn write_i32s<W: std::io::Write>(stream: &mut W, values: &[i32]) -> std::io::Result<()> {
    let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    stream.write_all(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonzero_byte_mask_of_every_byte_value_in_every_lane() {
        for lane in 0..8 {
            for v in 0..=255u8 {
                for fill in [0u8, 1, 0x7f, 0x80, 0xff] {
                    let mut bytes = [fill; 8];
                    bytes[lane] = v;
                    let expected = bytes.iter().enumerate().fold(0u8, |m, (k, &b)| m | (((b != 0) as u8) << k));
                    assert_eq!(nonzero_byte_mask(u64::from_le_bytes(bytes)), expected, "{bytes:?}");
                }
            }
        }
    }

    /// A xorshift generator for the tests.
    fn generator(mut seed: u64) -> impl FnMut() -> u64 {
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        }
    }

    #[test]
    fn sparse_input_wraps_extreme_biases() {
        let mut biases = [0; 32];
        biases[0] = i32::MAX;
        biases[1] = i32::MIN;
        let mut rows = vec![0; 32 * 32];
        rows[0] = 1;
        rows[32] = -1;
        let layer = AffineTransformSparseInput::<32, 32, 32>::from_rows(biases, &rows);
        let mut input = [0; 32];
        input[0] = 1;
        let mut output = [0; 32];
        layer.propagate(&input, &mut output);
        assert_eq!(output[0], i32::MIN);
        assert_eq!(output[1], i32::MAX);
    }

    #[test]
    fn sparse_input_empty_and_full_at_network_width() {
        use crate::nnue::{L1, L2};

        let mut rows = vec![1i8; L1 * L2];
        // Distinguish the final column from any truncated index.
        for o in 0..L2 {
            rows[o * L1 + L1 - 1] = -2;
        }
        let layer = AffineTransformSparseInput::<L1, L1, L2>::from_rows([7; L2], &rows);
        let mut output = [0; L2];
        layer.propagate(&[0; L1], &mut output);
        assert_eq!(output, layer.biases);
        layer.propagate(&[1; L1], &mut output);
        assert_eq!(output, [7 + (L1 as i32 - 1) - 2; L2]);
        layer.propagate(&[127; L1], &mut output);
        assert_eq!(output, [7 + 127 * (L1 as i32 - 1) - 2 * 127; L2]);
    }

    /// The sparse layer gives the dot products of the dense definition, for
    /// inputs with zeros in runs and alone, at the ends included, with and
    /// without a tail shorter than a word. The inputs of the layers are at
    /// most 127, those of the network included.
    #[test]
    fn sparse_input_matches_the_dense_sums() {
        sparse_input_matches_the_dense_sums_at::<64, 64, 8>();
        sparse_input_matches_the_dense_sums_at::<67, 96, 8>();
        // The width of the SIMD kernels, and that of the network.
        sparse_input_matches_the_dense_sums_at::<64, 64, 32>();
        sparse_input_matches_the_dense_sums_at::<67, 96, 32>();
        sparse_input_matches_the_dense_sums_at::<1024, 1024, 32>();
    }

    /// Random biases and weights, weights at the extremes in some rounds,
    /// and inputs of one of four kinds.
    fn random_layer_data(next: &mut impl FnMut() -> u64, round: usize, n: usize) -> Vec<i8> {
        (0..n)
            .map(|_| match round % 3 {
                0 => [-128, -1, 0, 1, 127][next() as usize % 5],
                1 => [-128, 127][next() as usize % 2],
                _ => next() as i8,
            })
            .collect()
    }

    fn random_input<const IN: usize>(next: &mut impl FnMut() -> u64, round: usize) -> [u8; IN] {
        std::array::from_fn(|i| match round % 5 {
            0 if i < IN - 1 => 0,
            1 => (next() % 3 == 0) as u8 * (next() as u8 & 0x7f),
            2 if i % 5 != 0 => 0,
            3 => 127,
            _ => next() as u8 & 0x7f,
        })
    }

    fn random_biases<const OUT: usize>(next: &mut impl FnMut() -> u64, round: usize) -> [i32; OUT] {
        std::array::from_fn(|_| match round % 4 {
            0 => [i32::MIN, -1, 0, 1, i32::MAX][next() as usize % 5],
            _ => next() as i32 >> 8,
        })
    }

    /// The sum of the biases and the products, modulo 2^32.
    fn reference<const OUT: usize>(biases: &[i32; OUT], rows: &[i8], input: &[u8], padded: usize) -> [i32; OUT] {
        std::array::from_fn(|o| {
            input.iter().enumerate().fold(biases[o], |sum, (i, &x)| sum.wrapping_add(rows[o * padded + i] as i32 * x as i32))
        })
    }

    fn sparse_input_matches_the_dense_sums_at<const IN: usize, const PADDED: usize, const OUT: usize>() {
        let mut next = generator(0x9E37_79B9_7F4A_7C15);
        for round in 0..200 {
            let biases = random_biases::<OUT>(&mut next, round);
            let rows = random_layer_data(&mut next, round, OUT * PADDED);
            let layer = AffineTransformSparseInput::<IN, PADDED, OUT>::from_rows(biases, &rows);
            let input = random_input::<IN>(&mut next, round);
            let mut output = [0i32; OUT];
            layer.propagate(&input, &mut output);
            assert_eq!(output, reference(&biases, &rows, &input, PADDED), "width {IN}, round {round}");
        }
    }

    /// The dense layers of the network (64 inputs and 32 outputs, 128 inputs
    /// and one output), and widths that the SIMD kernels do not take.
    #[test]
    fn dense_layer_matches_the_dense_sums() {
        dense_layer_matches_the_dense_sums_at::<64, 64, 32>();
        dense_layer_matches_the_dense_sums_at::<128, 128, 1>();
        dense_layer_matches_the_dense_sums_at::<30, 32, 32>();
        dense_layer_matches_the_dense_sums_at::<40, 64, 1>();
        dense_layer_matches_the_dense_sums_at::<64, 64, 8>();
    }

    fn dense_layer_matches_the_dense_sums_at<const IN: usize, const PADDED: usize, const OUT: usize>() {
        let mut next = generator(0x2545_F491_4F6C_DD1D);
        for round in 0..500 {
            let biases = random_biases::<OUT>(&mut next, round);
            let rows = random_layer_data(&mut next, round, OUT * PADDED);
            let layer = AffineTransform::<IN, PADDED, OUT>::from_rows(biases, &rows);
            let input = random_input::<IN>(&mut next, round);
            let mut output = [0i32; OUT];
            layer.propagate(&input, &mut output);
            assert_eq!(output, reference(&biases, &rows, &input, PADDED), "width {IN}x{OUT}, round {round}");
        }
    }

    /// Both layers write back the weights in the row order of the file
    /// whatever order they keep them in.
    #[test]
    fn layers_write_the_rows_they_read() {
        let mut next = generator(0x1234_5678_9ABC_DEF1);
        let rows = random_layer_data(&mut next, 2, 32 * 1024);
        let bytes = |biases: &[i32]| -> Vec<u8> {
            let mut v: Vec<u8> = biases.iter().flat_map(|b| b.to_le_bytes()).collect();
            v.extend(rows.iter().map(|&w| w as u8));
            v
        };
        let biases: [i32; 32] = std::array::from_fn(|o| o as i32 * 1000 - 7);
        let file = bytes(&biases);
        let sparse = AffineTransformSparseInput::<1024, 1024, 32>::read_parameters(&mut super::super::LeReader::new(&file[..]));
        let mut out = Vec::new();
        sparse.write_parameters(&mut out).unwrap();
        assert!(out == file);
        let file = {
            let mut v: Vec<u8> = biases.iter().flat_map(|b| b.to_le_bytes()).collect();
            v.extend(rows[..32 * 64].iter().map(|&w| w as u8));
            v
        };
        let dense = AffineTransform::<64, 64, 32>::read_parameters(&mut super::super::LeReader::new(&file[..]));
        let mut out = Vec::new();
        dense.write_parameters(&mut out).unwrap();
        assert!(out == file);
    }
}
