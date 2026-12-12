//! Portable network layers and an x86-64 SSE4.1 kernel for the sparse layer.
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

/// A fully connected layer, `AffineTransform<IN, OUT>`, its weights in the row
/// order of the file (the C++ order without SSSE3): `weights[o * PADDED + i]`.
pub struct AffineTransform<const IN: usize, const PADDED: usize, const OUT: usize> {
    pub biases: [i32; OUT],
    pub weights: Box<[i8]>,
}

impl<const IN: usize, const PADDED: usize, const OUT: usize> AffineTransform<IN, PADDED, OUT> {
    pub fn read_parameters<R: std::io::Read>(stream: &mut super::LeReader<R>) -> Self {
        assert!(PADDED == ceil_to_multiple(IN, MAX_SIMD_WIDTH));
        let mut biases = [0i32; OUT];
        stream.i32s(&mut biases);
        let mut weights = vec![0i8; OUT * PADDED].into_boxed_slice();
        stream.i8s(&mut weights);
        AffineTransform { biases, weights }
    }

    /// `write_parameters()`: the biases, then the weights in the row order
    /// of the file, padding included.
    pub fn write_parameters<W: std::io::Write>(&self, stream: &mut W) -> std::io::Result<()> {
        write_i32s(stream, &self.biases)?;
        write_i8s(stream, &self.weights)
    }

    /// Dense propagation, one dot product per output.
    #[inline]
    pub fn propagate(&self, input: &[u8], output: &mut [i32]) {
        let input = &input[..IN];
        for (o, out) in output[..OUT].iter_mut().enumerate() {
            let row = &self.weights[o * PADDED..o * PADDED + IN];
            let mut sum = self.biases[o];
            for (&w, &x) in row.iter().zip(input) {
                sum += w as i32 * x as i32;
            }
            *out = sum;
        }
    }
}

/// The first layer, `AffineTransformSparseInput<IN, OUT>`, whose input is
/// mostly zeros. Its weights are stored input-major, `weights[i * OUT + o]`
/// (C++ scrambles them likewise for SSSE3), so that the outputs of one
/// non-zero input are updated from contiguous weights. The sums are exact in
/// i32, so the order does not change them.
pub struct AffineTransformSparseInput<const IN: usize, const PADDED: usize, const OUT: usize> {
    pub biases: [i32; OUT],
    pub weights: Box<[i8]>,
}

impl<const IN: usize, const PADDED: usize, const OUT: usize> AffineTransformSparseInput<IN, PADDED, OUT> {
    /// Reads the weights in the row order of the file and transposes them.
    pub fn read_parameters<R: std::io::Read>(stream: &mut super::LeReader<R>) -> Self {
        let dense = AffineTransform::<IN, PADDED, OUT>::read_parameters(stream);
        let mut weights = vec![0i8; PADDED * OUT].into_boxed_slice();
        for o in 0..OUT {
            for i in 0..PADDED {
                weights[i * OUT + o] = dense.weights[o * PADDED + i];
            }
        }
        AffineTransformSparseInput { biases: dense.biases, weights }
    }

    /// `write_parameters()`: the weights transposed back to the row order of
    /// the file.
    pub fn write_parameters<W: std::io::Write>(&self, stream: &mut W) -> std::io::Result<()> {
        write_i32s(stream, &self.biases)?;
        let mut dense = vec![0i8; OUT * PADDED];
        for o in 0..OUT {
            for i in 0..PADDED {
                dense[o * PADDED + i] = self.weights[i * OUT + o];
            }
        }
        write_i8s(stream, &dense)
    }

    /// Collect nonzero indices eight bytes at a time, without branching on
    /// the input values. Each little-endian word gets the high bit of every
    /// nonzero byte, folded into an 8-bit mask that selects the offsets of
    /// those bytes from `NNZ_OFFSETS`. All eight slots are written and
    /// `count` advances by the number of nonzero bytes. Before each word,
    /// count <= base, so the eight slots stay within `IN`.
    #[inline]
    pub fn propagate(&self, input: &[u8], output: &mut [i32; OUT]) {
        const { assert!(IN <= u16::MAX as usize + 1) };
        let input: &[u8; IN] = input[..IN].try_into().unwrap();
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
        let weights = &self.weights;
        #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
        if OUT == sse41::OUT {
            let output: &mut [i32; sse41::OUT] = output.as_mut_slice().try_into().unwrap();
            return sse41::add_columns(weights, input, &nnz[..count], output);
        }
        add_columns(weights, input, &nnz[..count], output);
    }
}

/// Adds `input[i]` times column `i` of `weights` (input-major, `OUT` weights
/// per column) to `output`, for each index `i` of `nnz`: the portable kernel
/// of the sparse layer, and the reference of the SIMD ones.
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

#[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
mod sse41;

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

    #[test]
    fn sparse_input_wraps_extreme_biases() {
        let mut biases = [0; 32];
        biases[0] = i32::MAX;
        biases[1] = i32::MIN;
        let mut weights = vec![0; 32 * 32].into_boxed_slice();
        weights[0] = 1;
        weights[1] = -1;
        let layer = AffineTransformSparseInput::<32, 32, 32> { biases, weights };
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

        let mut weights = vec![1i8; L1 * L2].into_boxed_slice();
        // Distinguish the final column from any truncated index.
        weights[(L1 - 1) * L2..].fill(-2);
        let layer = AffineTransformSparseInput::<L1, L1, L2> { biases: [7; L2], weights };
        let mut output = [0; L2];
        layer.propagate(&[0; L1], &mut output);
        assert_eq!(output, layer.biases);
        layer.propagate(&[1; L1], &mut output);
        assert_eq!(output, [7 + (L1 as i32 - 1) - 2; L2]);
    }

    /// The sparse layer gives the dot products of the dense definition, for
    /// inputs with zeros in runs and alone, at the ends included, with and
    /// without a tail shorter than a word.
    #[test]
    fn sparse_input_matches_the_dense_sums() {
        sparse_input_matches_the_dense_sums_at::<64, 8>();
        sparse_input_matches_the_dense_sums_at::<67, 8>();
        // The width of the network, that of the SIMD kernels.
        sparse_input_matches_the_dense_sums_at::<64, 32>();
        sparse_input_matches_the_dense_sums_at::<67, 32>();
    }

    fn sparse_input_matches_the_dense_sums_at<const IN: usize, const OUT: usize>() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let biases: [i32; OUT] = std::array::from_fn(|_| next() as i32 >> 8);
        let weights: Box<[i8]> = (0..IN * OUT).map(|_| next() as i8).collect();
        let layer = AffineTransformSparseInput::<IN, IN, OUT> { biases, weights };
        for round in 0..200 {
            let input: [u8; IN] = std::array::from_fn(|i| match round % 4 {
                0 if i < IN - 1 => 0,
                1 => (next() % 3 == 0) as u8 * next() as u8,
                2 if i % 5 != 0 => 0,
                _ => next() as u8,
            });
            let mut output = [0i32; OUT];
            layer.propagate(&input, &mut output);
            for (o, &out) in output.iter().enumerate() {
                let dense: i32 = (0..IN).map(|i| layer.weights[i * OUT + o] as i32 * input[i] as i32).sum();
                assert_eq!(out, biases[o] + dense, "width {IN}, round {round}, output {o}");
            }
        }
    }
}
