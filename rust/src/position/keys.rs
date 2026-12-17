//! Hash keys: the Zobrist and cuckoo tables, the keys of a position set up
//! from scratch, and the detection of repetitions.

use super::{Position, PIECES};
use crate::attacks::*;
use crate::bitboard::*;
use crate::movegen::MoveList;
use crate::types::*;

/// The Zobrist keys, `namespace Zobrist` in C++.
pub struct Zobrist {
    pub psq: [[Key; SQUARE_NB]; PIECE_NB],
    pub enpassant: [Key; FILE_NB],
    pub castling: [Key; CASTLING_RIGHT_NB],
    pub side: Key,
    pub no_pawns: Key,
}

/// The keys are drawn in the order of `Position::init()`, from the same seed.
/// They are part of the output (`key`, `key_after`, ...), so the order of the
/// draws matters: pieces in `Pieces` order and squares a1 to h8, then the en
/// passant files, then the 16 castling right sets, then the side and the key
/// of positions without pawns. Computed at compile time.
pub static ZOBRIST: Zobrist = {
    const fn next(s: u64) -> (u64, u64) {
        let s = s ^ (s >> 12);
        let s = s ^ (s << 25);
        let s = s ^ (s >> 27);
        (s, s.wrapping_mul(2685821657736338717))
    }
    let mut z = Zobrist {
        psq: [[0; SQUARE_NB]; PIECE_NB],
        enpassant: [0; FILE_NB],
        castling: [0; CASTLING_RIGHT_NB],
        side: 0,
        no_pawns: 0,
    };
    let mut s = 1070372u64;
    let mut r;
    let mut i = 0;
    while i < PIECES.len() {
        let mut sq = 0;
        while sq < 64 {
            (s, r) = next(s);
            z.psq[PIECES[i] as usize][sq] = r;
            sq += 1;
        }
        i += 1;
    }
    // pawns on these squares will promote
    let mut f = 0;
    while f < 8 {
        z.psq[W_PAWN as usize][SQ_A8 as usize + f] = 0;
        z.psq[B_PAWN as usize][f] = 0;
        f += 1;
    }
    f = 0;
    while f < 8 {
        (s, r) = next(s);
        z.enpassant[f] = r;
        f += 1;
    }
    let mut cr = 0;
    while cr < 16 {
        (s, r) = next(s);
        z.castling[cr] = r;
        cr += 1;
    }
    (s, r) = next(s);
    z.side = r;
    (_, r) = next(s);
    z.no_pawns = r;
    z
};

/// Marcel van Kervinck's cuckoo algorithm to detect repetitions of positions
/// for 3-fold repetition draws: two hash tables with the Zobrist hashes of the
/// reversible moves (`cuckoo` and `cuckooMove` in C++). First and second hash
/// functions for indexing them:
#[inline(always)]
const fn h1(h: Key) -> usize {
    (h & 0x1fff) as usize
}

#[inline(always)]
const fn h2(h: Key) -> usize {
    ((h >> 16) & 0x1fff) as usize
}

pub struct Cuckoo {
    pub keys: [Key; 8192],
    pub moves: [Move; 8192],
}

/// Filled as in `Position::init()`, in the same order, so that the moves land
/// in the same slots (a key may sit in either of its two slots depending on
/// the order of the insertions). Computed at compile time.
pub static CUCKOO: Cuckoo = {
    let mut c = Cuckoo { keys: [0; 8192], moves: [Move::none(); 8192] };
    let mut count = 0;
    let mut i = 0;
    while i < PIECES.len() {
        let pc = PIECES[i];
        let mut s1 = 0;
        while s1 < 64 {
            let mut s2 = s1 + 1;
            while s2 < 64 {
                // attacks_bb(type_of(pc), s1, 0) for pieces other than pawns
                if type_of(pc) != PAWN && PSEUDO_ATTACKS[type_of(pc) as usize][s1] & (1u64 << s2) != 0 {
                    let mut mv = Move::new(s1 as Square, s2 as Square);
                    let mut key = ZOBRIST.psq[pc as usize][s1] ^ ZOBRIST.psq[pc as usize][s2] ^ ZOBRIST.side;
                    let mut j = h1(key);
                    loop {
                        let (k, m) = (c.keys[j], c.moves[j]);
                        c.keys[j] = key;
                        c.moves[j] = mv;
                        key = k;
                        mv = m;
                        if mv.0 == Move::none().0 {
                            break; // Arrived at an empty slot
                        }
                        // Push the victim to its alternative slot
                        j = if j == h1(key) { h2(key) } else { h1(key) };
                    }
                    count += 1;
                }
                s2 += 1;
            }
            s1 += 1;
        }
        i += 1;
    }
    assert!(count == 3668);
    c
};

impl Position {
    /// Computes the hash keys and the other data that are then updated
    /// incrementally. Only used when a position is set up.
    pub(super) fn set_state(&mut self) {
        let us = self.side_to_move;
        let checkers = self.attackers_to_sq(self.king_square(us)) & self.pieces_c(not_color(us));
        {
            let st = self.st_mut();
            st.key = 0;
            st.minor_piece_key = 0;
            st.non_pawn_key = [0, 0];
            st.pawn_key = ZOBRIST.no_pawns;
            st.non_pawn_material = [VALUE_ZERO, VALUE_ZERO];
            st.checkers_bb = checkers;
        }

        self.set_extra_bitboards();

        let mut key = 0;
        let mut pawn_key = ZOBRIST.no_pawns;
        let mut non_pawn_key = [0; COLOR_NB];
        let mut non_pawn_material = [VALUE_ZERO; COLOR_NB];
        let mut minor_piece_key = 0;

        for s in Squares(self.pieces()) {
            let pc = self.piece_on(s);
            let z = ZOBRIST.psq[pc as usize][s as usize];
            key ^= z;

            if type_of(pc) == PAWN {
                pawn_key ^= z;
            } else {
                non_pawn_key[color_of(pc) as usize] ^= z;

                if type_of(pc) != KING {
                    non_pawn_material[color_of(pc) as usize] += PIECE_VALUE[pc as usize];

                    if type_of(pc) <= BISHOP {
                        minor_piece_key ^= z;
                    }
                }
            }
        }

        let ep = self.st().ep_square;
        if ep != SQ_NONE {
            key ^= ZOBRIST.enpassant[file_of(ep) as usize];
        }
        if us == BLACK {
            key ^= ZOBRIST.side;
        }
        key ^= ZOBRIST.castling[self.st().castling_rights as usize];

        let material_key = self.compute_material_key();
        let st = self.st_mut();
        st.key = key;
        st.pawn_key = pawn_key;
        st.non_pawn_key = non_pawn_key;
        st.non_pawn_material = non_pawn_material;
        st.minor_piece_key = minor_piece_key;
        st.material_key = material_key;
    }

    pub fn compute_material_key(&self) -> Key {
        let mut k = 0;
        for pc in PIECES {
            for cnt in 0..self.piece_count[pc as usize] {
                k ^= ZOBRIST.psq[pc as usize][8 + cnt as usize];
            }
        }
        k
    }

    // ---------------------------------------------------------------------
    // Draws

    /// Tests whether the position is drawn by the 50-move rule or by
    /// repetition. It does not detect stalemates.
    pub fn is_draw(&self, ply: i32) -> bool {
        if self.st().rule50 > 99 && (self.checkers() == 0 || !MoveList::legal(self).is_empty()) {
            return true;
        }
        self.is_repetition(ply)
    }

    /// A draw score if a position repeats once earlier but strictly after the
    /// root, or repeats twice before or at the root.
    pub fn is_repetition(&self, ply: i32) -> bool {
        let r = self.st().repetition;
        r != 0 && r < ply
    }

    /// Tests whether there has been at least one repetition of positions
    /// since the last capture or pawn move.
    pub fn has_repeated(&self) -> bool {
        let st = self.st();
        let mut end = st.rule50.min(st.plies_from_null);
        let mut idx = self.states.len() - 1;
        while end >= 4 {
            end -= 1;
            if self.states[idx].repetition != 0 {
                return true;
            }
            idx -= 1;
        }
        false
    }

    /// Tests whether the position has a move which draws by repetition. It
    /// matches the outcome of is_draw() over all legal moves.
    #[inline(always)]
    pub fn upcoming_repetition(&self, ply: i32) -> bool {
        let st = self.st();
        let end = st.rule50.min(st.plies_from_null);

        if end < 3 {
            return false;
        }

        // stp walks back two states at a time, as `stp->previous->previous`
        let cur = self.states.len() - 1;
        let original_key = st.key;
        let mut stp = cur - 1;
        let mut other = original_key ^ self.states[stp].key ^ ZOBRIST.side;

        let mut i = 3;
        while i <= end {
            stp -= 1;
            other ^= self.states[stp].key ^ self.states[stp - 1].key ^ ZOBRIST.side;
            stp -= 1;

            if other == 0 {
                let move_key = original_key ^ self.states[stp].key;
                let mut j = h1(move_key);
                let found = CUCKOO.keys[j] == move_key || {
                    j = h2(move_key);
                    CUCKOO.keys[j] == move_key
                };
                if found {
                    let mv = CUCKOO.moves[j];
                    let s1 = mv.from_sq();
                    let s2 = mv.to_sq();

                    // For nodes before or at the root, check that the move is
                    // a repetition rather than a move to the current position.
                    if (between_bb(s1, s2) ^ square_bb(s2)) & self.pieces() == 0
                        && (ply > i || self.states[stp].repetition != 0)
                    {
                        return true;
                    }
                }
            }
            i += 2;
        }
        false
    }

    // ---------------------------------------------------------------------
    // Consistency checks

    pub fn material_key_is_ok(&self) -> bool {
        self.compute_material_key() == self.st().material_key
    }
}
