//! The history tables of `movepick_check`: their fixtures (fill values,
//! the random stream, digests), the traversal of every entry in the order of
//! the C++ layout, the random updates and the digests of the update operator.
//! Keep in step with `bench/movepick_check.cpp`.

use stockfish::history::*;
use stockfish::movepick::Histories;
use stockfish::types::*;

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        mix(self.0)
    }
    /// uniform in [0, n)
    pub fn below(&mut self, n: u32) -> u32 {
        (((self.next() >> 32) * n as u64) >> 32) as u32
    }
    /// uniform in [lo, hi]
    pub fn range(&mut self, lo: i32, hi: i32) -> i32 {
        lo + self.below((hi - lo + 1) as u32) as i32
    }
}

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}

/// The value of the entry of flat index i of table t, in [-d, d]
fn fill_value(t: u64, i: u64, d: i32) -> i16 {
    ((mix((t << 40) ^ i ^ 0x5851F42D4C957F2D) % (2 * d + 1) as u64) as i32 - d) as i16
}

/// The same rounded to a multiple of 1000 (toward zero), for the coarse pass:
/// sums of such values often fall exactly on the thresholds of the picker
/// (-14000 for good quiets), and tie often, which tests the sort on ties
fn coarse_value(t: u64, i: u64, d: i32) -> i16 {
    fill_value(t, i, d) / 1000 * 1000
}

pub struct Digest(pub u64);

impl Digest {
    pub fn new() -> Self {
        Digest(0xCBF29CE484222325)
    }
    pub fn add(&mut self, v: i64) {
        self.0 = (self.0 ^ v as u64).wrapping_mul(0x100000001B3);
        self.0 ^= self.0 >> 32;
    }
}

/// A bonus for the update operator: mostly within a few D, sometimes huge
pub fn random_bonus(rng: &mut Rng, d: i32) -> i32 {
    match rng.below(8) {
        0 => (rng.next() >> 32) as u32 as i32, // any int
        1 => rng.range(-d / 8, d / 8),
        _ => rng.range(-3 * d, 3 * d),
    }
}

/// An entry of any table, for `Tables::for_each`.
trait Entry {
    fn value(&self) -> i16;
    fn assign(&mut self, v: i16);
}

impl<const D: i32> Entry for StatsEntry<D> {
    fn value(&self) -> i16 {
        self.get()
    }
    fn assign(&mut self, v: i16) {
        self.set(v)
    }
}

impl<const D: i32> Entry for AtomicStatsEntry<D> {
    fn value(&self) -> i16 {
        self.get()
    }
    fn assign(&mut self, v: i16) {
        self.set(v)
    }
}

pub struct Tables {
    pub main_history: Box<ButterflyHistory>,
    pub low_ply_history: Box<LowPlyHistory>,
    pub capture_history: Box<CapturePieceToHistory>,
    pub cont_corr_history: ContinuationCorrectionHistory,
    pub shared: SharedHistories,
    pub tt_move_history: TTMoveHistory,
}

/// The flat index of `continuationHistory[ic][cap][pc][s]`.
pub fn cont(ic: u32, cap: u32, pc: u32, s: u32) -> usize {
    ContinuationHistoryBlock::index(ic != 0, cap as usize, pc as Piece, s as Square)
}

impl Tables {
    pub fn new(threads: usize) -> Self {
        Tables {
            main_history: new_butterfly_history(),
            low_ply_history: new_low_ply_history(),
            capture_history: new_capture_piece_to_history(),
            cont_corr_history: ContinuationCorrectionHistory::new(),
            shared: SharedHistories::new(threads),
            tt_move_history: TTMoveHistory::new(0),
        }
    }

    /// The tables lent to one call of `next_move()`.
    pub fn histories(&self, cont_hist: &[usize; 6]) -> Histories<'_> {
        let block = &self.shared.continuation_history_block;
        Histories {
            main_history: &self.main_history,
            low_ply_history: &self.low_ply_history,
            capture_history: &self.capture_history,
            continuation_history: cont_hist.map(|i| block.at(i)),
            shared_history: &self.shared,
        }
    }

    /// Every entry, in the order of the C++ layout, given to f with its table
    /// number, flat index and bound
    // the loops mirror the nested C++ loops of the C++ driver, index by index
    #[allow(clippy::needless_range_loop)]
    fn for_each(&mut self, f: &mut dyn FnMut(u64, u64, i32, &mut dyn Entry)) {
        let mut i = 0;
        for c in 0..COLOR_NB {
            for m in 0..UINT_16_HISTORY_SIZE {
                f(1, i, 7183, &mut self.main_history[c][m]);
                i += 1;
            }
        }
        i = 0;
        for p in 0..LOW_PLY_HISTORY_SIZE {
            for m in 0..UINT_16_HISTORY_SIZE {
                f(2, i, 7183, &mut self.low_ply_history[p][m]);
                i += 1;
            }
        }
        i = 0;
        for pc in 0..PIECE_NB {
            for s in 0..SQUARE_NB {
                for t in 0..PIECE_TYPE_NB {
                    f(3, i, 10692, &mut self.capture_history[pc][s][t]);
                    i += 1;
                }
            }
        }
        i = 0;
        for ic in 0..2 {
            for cap in 0..2 {
                // through the C++ ContinuationHistory of [ic][cap]
                let ch = self.shared.continuation_history_block.continuation_history_mut(ic != 0, cap);
                for pc in 0..PIECE_NB {
                    for s in 0..SQUARE_NB {
                        for pc2 in 0..PIECE_NB {
                            for s2 in 0..SQUARE_NB {
                                f(4, i, 30000, &mut ch[pc * SQUARE_NB + s][pc2][s2]);
                                i += 1;
                            }
                        }
                    }
                }
            }
        }
        i = 0;
        for k in 0..self.shared.pawn_history.get_size() {
            for pc in 0..PIECE_NB {
                for s in 0..SQUARE_NB {
                    f(5, i, 8192, &mut self.shared.pawn_history[k][pc][s]);
                    i += 1;
                }
            }
        }
        i = 0;
        for k in 0..self.shared.correction_history.get_size() {
            for c in 0..COLOR_NB {
                let b = &mut self.shared.correction_history[k][c];
                f(6, i, 1024, &mut b.pawn);
                f(6, i + 1, 1024, &mut b.minor);
                f(6, i + 2, 1024, &mut b.non_pawn_white);
                f(6, i + 3, 1024, &mut b.non_pawn_black);
                i += 4;
            }
        }
        i = 0;
        for pc in 0..PIECE_NB {
            for s in 0..SQUARE_NB {
                let t = self.cont_corr_history.at_mut(ContinuationCorrectionHistory::index(pc as Piece, s as Square));
                for pc2 in 0..PIECE_NB {
                    for s2 in 0..SQUARE_NB {
                        f(7, i, 1024, &mut t[pc2][s2]);
                        i += 1;
                    }
                }
            }
        }
        f(8, 0, 8192, &mut self.tt_move_history);
    }

    pub fn fill(&mut self) {
        self.for_each(&mut |t, i, d, e| e.assign(fill_value(t, i, d)));
    }

    pub fn fill_coarse(&mut self) {
        self.for_each(&mut |t, i, d, e| e.assign(coarse_value(t, i, d)));
    }

    /// One digest per table, in order
    pub fn digests(&mut self) -> String {
        let mut dg: Vec<Digest> = (0..9).map(|_| Digest::new()).collect();
        self.for_each(&mut |t, _, _, e| dg[t as usize].add(e.value() as i64));
        dg[1..].iter().fold(String::new(), |out, d| out + &format!(" {:016X}", d.0))
    }

    /// Random updates of random entries of every table, by update()
    pub fn random_updates(&mut self, rng: &mut Rng, n: i32) {
        for _ in 0..n {
            let c = rng.below(COLOR_NB as u32) as usize;
            let m = rng.below(UINT_16_HISTORY_SIZE as u32) as usize;
            self.main_history[c][m].update(random_bonus(rng, 7183));
            let p = rng.below(LOW_PLY_HISTORY_SIZE as u32) as usize;
            let m = rng.below(UINT_16_HISTORY_SIZE as u32) as usize;
            self.low_ply_history[p][m].update(random_bonus(rng, 7183));
            let pc = rng.below(PIECE_NB as u32) as usize;
            let s = rng.below(SQUARE_NB as u32) as usize;
            let t = rng.below(PIECE_TYPE_NB as u32) as usize;
            self.capture_history[pc][s][t].update(random_bonus(rng, 10692));
            let ic = rng.below(2);
            let cap = rng.below(2);
            let pc1 = rng.below(PIECE_NB as u32);
            let s1 = rng.below(SQUARE_NB as u32);
            let pc2 = rng.below(PIECE_NB as u32) as usize;
            let s2 = rng.below(SQUARE_NB as u32) as usize;
            self.shared.continuation_history_block.at(cont(ic, cap, pc1, s1))[pc2][s2].update(random_bonus(rng, 30000));
            let kk = rng.below(self.shared.pawn_history.get_size() as u32) as usize;
            let pc = rng.below(PIECE_NB as u32) as usize;
            let s = rng.below(SQUARE_NB as u32) as usize;
            self.shared.pawn_history[kk][pc][s].update(random_bonus(rng, 8192));
            let kk = rng.below(self.shared.correction_history.get_size() as u32) as usize;
            let c = rng.below(COLOR_NB as u32) as usize;
            let b = &self.shared.correction_history[kk][c];
            match rng.below(4) {
                0 => b.pawn.update(random_bonus(rng, 1024)),
                1 => b.minor.update(random_bonus(rng, 1024)),
                2 => b.non_pawn_white.update(random_bonus(rng, 1024)),
                _ => b.non_pawn_black.update(random_bonus(rng, 1024)),
            }
            let pc1 = rng.below(PIECE_NB as u32);
            let s1 = rng.below(SQUARE_NB as u32);
            let pc2 = rng.below(PIECE_NB as u32) as usize;
            let s2 = rng.below(SQUARE_NB as u32) as usize;
            self.cont_corr_history.at_mut(ContinuationCorrectionHistory::index(pc1 as Piece, s1 as Square))[pc2][s2]
                .update(random_bonus(rng, 1024));
            self.tt_move_history.update(random_bonus(rng, 8192));
        }
    }
}

/// The update operator on every value of [-D, D] and a set of bonuses
fn update_digest(d: i32, rng: &mut Rng, update: impl Fn(i16, i32) -> i16) -> u64 {
    let mut bonuses = vec![
        i32::MIN,
        i32::MIN + 1,
        -1000000000,
        -3 * d,
        -d - 1,
        -d,
        -d + 1,
        -d / 2,
        -1000,
        -100,
        -7,
        -1,
        0,
        1,
        7,
        100,
        1000,
        d / 2,
        d - 1,
        d,
        d + 1,
        3 * d,
        1000000000,
        i32::MAX,
    ];
    for _ in 0..16 {
        bonuses.push(random_bonus(rng, d));
    }
    let mut dg = Digest::new();
    for v in -d..=d {
        for &b in &bonuses {
            dg.add(update(v as i16, b) as i64);
        }
    }
    dg.0
}

/// The update operator on each kind of entry, in the order of the C++
/// driver (which consumes the rng in that order)
pub fn update_digests(rng: &mut Rng) -> [u64; 7] {
    [
        update_digest(7183, rng, |v, b| {
            let mut e = StatsEntry::<7183>::new(v);
            e.update(b);
            e.get()
        }),
        update_digest(10692, rng, |v, b| {
            let mut e = StatsEntry::<10692>::new(v);
            e.update(b);
            e.get()
        }),
        update_digest(30000, rng, |v, b| {
            let e = AtomicStatsEntry::<30000>::new(v);
            e.update(b);
            e.get()
        }),
        update_digest(8192, rng, |v, b| {
            let e = AtomicStatsEntry::<8192>::new(v);
            e.update(b);
            e.get()
        }),
        update_digest(1024, rng, |v, b| {
            let e = AtomicStatsEntry::<1024>::new(v);
            e.update(b);
            e.get()
        }),
        update_digest(1024, rng, |v, b| {
            let mut e = StatsEntry::<1024>::new(v);
            e.update(b);
            e.get()
        }),
        update_digest(8192, rng, |v, b| {
            let mut e = TTMoveHistory::new(v);
            e.update(b);
            e.get()
        }),
    ]
}
