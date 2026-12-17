//! Port of `src/position.{h,cpp}`: the board, its state, FEN input and output,
//! hash keys, making and unmaking moves, and the static exchange evaluation.
//!
//! The C++ `Position` keeps a pointer to the current `StateInfo`, and each
//! `StateInfo` points to the previous one; the caller of `do_move()` owns the
//! storage. Here `Position` owns the chain as a vector used as a stack: the
//! current state is the last element (`st` in C++), `previous` is the element
//! before it. `do_move()` pushes and `undo_move()` pops, so nothing is
//! allocated in the hot path once the vector has the capacity for the game
//! plus the search depth (see `Position::new`).
//!
//! `do_move_dirties()` also fills the dirty piece, threat and pawn lists that
//! the NNUE accumulators are updated from.
//!
//! This file holds `Position`, `StateInfo` and the accessors; the rest is in
//! the submodules: `fen` (`set()`, `fen()`, `flip()`, the printed board),
//! `moves` (board updates, making and unmaking moves), `attacks` (threats,
//! pins, checks, legality, SEE) and `keys` (Zobrist and cuckoo tables, hash
//! keys and repetitions).

use std::cell::Cell;

use crate::attacks::*;
use crate::bitboard::*;
use crate::types::*;

mod attacks;
mod fen;
mod keys;
mod moves;

pub use fen::square_to_string;
pub use keys::{Cuckoo, Zobrist, CUCKOO, ZOBRIST};

const PIECES: [Piece; 12] =
    [W_PAWN, W_KNIGHT, W_BISHOP, W_ROOK, W_QUEEN, W_KING, B_PAWN, B_KNIGHT, B_BISHOP, B_ROOK, B_QUEEN, B_KING];

/// Information needed to restore a position to its previous state when a
/// move is retracted. The first group of members is copied by `do_move()`,
/// the second one is recomputed.
#[derive(Clone, Default)]
pub struct StateInfo {
    // Copied when making a move
    pub material_key: Key,
    pub pawn_key: Key,
    pub minor_piece_key: Key,
    pub non_pawn_key: [Key; COLOR_NB],
    pub non_pawn_material: [Value; COLOR_NB],
    pub castling_rights: CastlingRights,
    pub rule50: i32,
    pub plies_from_null: i32,
    pub ep_square: Square,

    // Not copied when making a move (will be recomputed anyhow)
    pub key: Key,
    pub checkers_bb: Bitboard,
    pub blockers_for_king: [Bitboard; COLOR_NB],
    pub pinners: [Bitboard; COLOR_NB],
    pub check_squares: [Bitboard; PIECE_TYPE_NB],
    /// Computed on first use by `threats_by()`, as in C++; zero until then.
    pub threats: [Cell<Bitboard>; PIECE_TYPE_NB],
    pub captured_piece: Piece,
    pub repetition: i32,
}

impl StateInfo {
    /// The state `do_move()` starts from: the copied members of `prev`, the
    /// others zero (C++ copies up to `offsetof(StateInfo, key)`).
    #[inline(always)]
    fn copied_from(prev: &StateInfo) -> StateInfo {
        StateInfo {
            material_key: prev.material_key,
            pawn_key: prev.pawn_key,
            minor_piece_key: prev.minor_piece_key,
            non_pawn_key: prev.non_pawn_key,
            non_pawn_material: prev.non_pawn_material,
            castling_rights: prev.castling_rights,
            rule50: prev.rule50,
            plies_from_null: prev.plies_from_null,
            ep_square: prev.ep_square,
            ..StateInfo::default()
        }
    }
}

/// Raised for a FEN the engine does not accept. The message is kept as bytes
/// because, as in C++, it may quote an arbitrary byte of the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionSetError(pub Vec<u8>);

impl PositionSetError {
    fn new(msg: &str) -> PositionSetError {
        PositionSetError(msg.as_bytes().to_vec())
    }

    fn with_byte(msg: &str, b: u8) -> PositionSetError {
        let mut v = msg.as_bytes().to_vec();
        v.push(b);
        PositionSetError(v)
    }

    pub fn what(&self) -> &[u8] {
        &self.0
    }
}

#[derive(Clone)]
pub struct Position {
    board: [Piece; SQUARE_NB],
    by_type_bb: [Bitboard; PIECE_TYPE_NB],
    by_color_bb: [Bitboard; COLOR_NB],
    piece_count: [i32; PIECE_NB],
    castling_rights_mask: [CastlingRights; SQUARE_NB],
    castling_rook_square: [Square; CASTLING_RIGHT_NB],
    castling_path: [Bitboard; CASTLING_RIGHT_NB],
    /// The StateInfo chain, current state last.
    states: Vec<StateInfo>,
    game_ply: i32,
    side_to_move: Color,
    chess960: bool,
}

impl Default for Position {
    fn default() -> Self {
        Position::new()
    }
}

impl Position {
    /// An empty position, with room for `MAX_PLY` states plus some game
    /// history before the state stack has to grow.
    pub fn new() -> Position {
        let mut states = Vec::with_capacity(MAX_PLY + 64);
        states.push(StateInfo::default());
        Position {
            board: [NO_PIECE; SQUARE_NB],
            by_type_bb: [0; PIECE_TYPE_NB],
            by_color_bb: [0; COLOR_NB],
            piece_count: [0; PIECE_NB],
            castling_rights_mask: [0; SQUARE_NB],
            castling_rook_square: [SQ_A1; CASTLING_RIGHT_NB],
            castling_path: [0; CASTLING_RIGHT_NB],
            states,
            game_ply: 0,
            side_to_move: WHITE,
            chess960: false,
        }
    }

    // ---------------------------------------------------------------------
    // Accessors (position.h)

    #[inline(always)]
    pub fn st(&self) -> &StateInfo {
        // The stack is never empty: set() and new() push the root state, and
        // undo_move() never pops it.
        self.states.last().unwrap()
    }

    #[inline(always)]
    fn st_mut(&mut self) -> &mut StateInfo {
        self.states.last_mut().unwrap()
    }

    /// The states from the root to the current one.
    pub fn states(&self) -> &[StateInfo] {
        &self.states
    }

    /// Makes sure the next `n` moves made do not allocate.
    pub fn reserve_states(&mut self, n: usize) {
        self.states.reserve(n);
    }

    #[inline(always)]
    pub fn side_to_move(&self) -> Color {
        self.side_to_move
    }

    #[inline(always)]
    pub fn piece_on(&self, s: Square) -> Piece {
        debug_assert!(is_ok_square(s));
        self.board[s as usize & 63]
    }

    #[inline(always)]
    pub fn empty(&self, s: Square) -> bool {
        self.piece_on(s) == NO_PIECE
    }

    #[inline(always)]
    pub fn moved_piece(&self, m: Move) -> Piece {
        self.piece_on(m.from_sq())
    }

    #[inline(always)]
    pub fn pieces(&self) -> Bitboard {
        self.by_type_bb[ALL_PIECES as usize]
    }

    #[inline(always)]
    pub fn pieces_pt(&self, pt: PieceType) -> Bitboard {
        self.by_type_bb[pt as usize & 7]
    }

    #[inline(always)]
    pub fn pieces_pt2(&self, pt1: PieceType, pt2: PieceType) -> Bitboard {
        self.pieces_pt(pt1) | self.pieces_pt(pt2)
    }

    #[inline(always)]
    pub fn pieces_c(&self, c: Color) -> Bitboard {
        self.by_color_bb[c as usize & 1]
    }

    #[inline(always)]
    pub fn pieces_cp(&self, c: Color, pt: PieceType) -> Bitboard {
        self.pieces_c(c) & self.pieces_pt(pt)
    }

    #[inline(always)]
    pub fn pieces_cp2(&self, c: Color, pt1: PieceType, pt2: PieceType) -> Bitboard {
        self.pieces_c(c) & self.pieces_pt2(pt1, pt2)
    }

    #[inline(always)]
    pub fn count(&self, c: Color, pt: PieceType) -> i32 {
        self.piece_count[make_piece(c, pt) as usize & 15]
    }

    #[inline(always)]
    pub fn count_both(&self, pt: PieceType) -> i32 {
        self.count(WHITE, pt) + self.count(BLACK, pt)
    }

    /// `square<KING>(c)`: the square of the king of the given color.
    #[inline(always)]
    pub fn king_square(&self, c: Color) -> Square {
        debug_assert!(self.count(c, KING) == 1);
        lsb(self.pieces_cp(c, KING))
    }

    #[inline(always)]
    pub fn ep_square(&self) -> Square {
        self.st().ep_square
    }

    #[inline(always)]
    pub fn can_castle(&self, cr: CastlingRights) -> bool {
        self.st().castling_rights & cr != 0
    }

    #[inline(always)]
    pub fn castling_impeded(&self, cr: CastlingRights) -> bool {
        debug_assert!(matches!(cr, WHITE_OO | WHITE_OOO | BLACK_OO | BLACK_OOO));
        self.pieces() & self.castling_path[cr as usize & 15] != 0
    }

    #[inline(always)]
    pub fn castling_rook_square(&self, cr: CastlingRights) -> Square {
        debug_assert!(matches!(cr, WHITE_OO | WHITE_OOO | BLACK_OO | BLACK_OOO));
        self.castling_rook_square[cr as usize & 15]
    }

    #[inline(always)]
    pub fn checkers(&self) -> Bitboard {
        self.st().checkers_bb
    }

    #[inline(always)]
    pub fn blockers_for_king(&self, c: Color) -> Bitboard {
        self.st().blockers_for_king[c as usize & 1]
    }

    #[inline(always)]
    pub fn pinners(&self, c: Color) -> Bitboard {
        self.st().pinners[c as usize & 1]
    }

    #[inline(always)]
    pub fn check_squares(&self, pt: PieceType) -> Bitboard {
        self.st().check_squares[pt as usize & 7]
    }

    #[inline(always)]
    pub fn attackers_to_sq(&self, s: Square) -> Bitboard {
        self.attackers_to(s, self.pieces())
    }

    /// Attacks of the pieces of type `pt` and color `c`, including x-rays
    /// through the king of color ~c when `occupied` leaves it out.
    #[inline(always)]
    pub fn xattacks_by(&self, pt: PieceType, c: Color, occupied: Bitboard) -> Bitboard {
        if pt == PAWN {
            pawn_attacks_bb(c, self.pieces_cp(c, PAWN))
        } else {
            let mut threats = 0;
            for s in Squares(self.pieces_cp(c, pt)) {
                threats |= attacks_bb(pt, s, occupied);
            }
            threats
        }
    }

    /// Squares attacked by the opponent's pieces of type pt (ALL_PIECES for
    /// all), sliders seeing through the king of the side to move.
    #[inline(always)]
    pub fn threats_by(&self, pt: PieceType) -> Bitboard {
        let st = self.st();
        if st.threats[ALL_PIECES as usize].get() == 0 {
            self.compute_threats();
        }
        st.threats[pt as usize & 7].get()
    }

    /// `prefetch_key(m)`: the key after a move, for prefetching only: exact
    /// for ordinary moves, approximate for castling, en passant and
    /// promotions.
    #[inline(always)]
    pub fn prefetch_key(&self, m: Move) -> Key {
        let z = &keys::ZOBRIST;
        let (from, to) = (m.from_sq(), m.to_sq());
        let (pc, captured) = (self.piece_on(from), self.piece_on(to));
        let k = self.st().key ^ z.side ^ z.psq[captured as usize][to as usize];
        let k = k ^ z.psq[pc as usize][to as usize] ^ z.psq[pc as usize][from as usize];
        if captured != NO_PIECE || type_of(pc) == PAWN {
            return k;
        }
        self.adjust_key50::<true>(k)
    }

    /// The key, including its adjustment for the rule50 counter.
    #[inline(always)]
    pub fn key(&self) -> Key {
        self.adjust_key50::<false>(self.st().key)
    }

    #[inline(always)]
    fn adjust_key50<const AFTER_MOVE: bool>(&self, k: Key) -> Key {
        let limit = 14 - AFTER_MOVE as i32;
        let rule50 = self.st().rule50;
        if rule50 < limit {
            k
        } else {
            k ^ make_key(((rule50 - limit) / 8) as u64)
        }
    }

    #[inline(always)]
    pub fn pawn_key(&self) -> Key {
        self.st().pawn_key
    }

    #[inline(always)]
    pub fn material_key(&self) -> Key {
        self.st().material_key
    }

    #[inline(always)]
    pub fn minor_piece_key(&self) -> Key {
        self.st().minor_piece_key
    }

    #[inline(always)]
    pub fn non_pawn_key(&self, c: Color) -> Key {
        self.st().non_pawn_key[c as usize & 1]
    }

    #[inline(always)]
    pub fn non_pawn_material(&self, c: Color) -> Value {
        self.st().non_pawn_material[c as usize & 1]
    }

    #[inline(always)]
    pub fn non_pawn_material_both(&self) -> Value {
        self.non_pawn_material(WHITE) + self.non_pawn_material(BLACK)
    }

    #[inline(always)]
    pub fn game_ply(&self) -> i32 {
        self.game_ply
    }

    #[inline(always)]
    pub fn rule50_count(&self) -> i32 {
        self.st().rule50
    }

    #[inline(always)]
    pub fn is_chess960(&self) -> bool {
        self.chess960
    }

    #[inline(always)]
    pub fn captured_piece(&self) -> Piece {
        self.st().captured_piece
    }

    #[inline(always)]
    pub fn capture(&self, m: Move) -> bool {
        debug_assert!(m.is_ok());
        let mt = m.type_of();
        if mt == NORMAL || mt == PROMOTION {
            !self.empty(m.to_sq())
        } else {
            mt == EN_PASSANT
        }
    }

    #[inline(always)]
    pub fn capture_stage(&self, m: Move) -> bool {
        debug_assert!(m.is_ok());
        let mt = m.type_of();
        if mt == NORMAL {
            return !self.empty(m.to_sq());
        }
        if mt == PROMOTION {
            return !self.empty(m.to_sq()) || m.promotion_type() == QUEEN;
        }
        mt == EN_PASSANT
    }

    /// The board as an array of 64 pieces, `piece_array()` in C++.
    #[inline(always)]
    pub fn piece_array(&self) -> &[Piece; SQUARE_NB] {
        &self.board
    }

    // ---------------------------------------------------------------------
    // Consistency checks

    /// Consistency checks of `pos_is_ok()`, panicking on the first failure.
    pub fn pos_is_ok(&self) -> bool {
        let us = self.side_to_move;
        let them = not_color(us);
        assert!(self.count(WHITE, KING) == 1 && self.count(BLACK, KING) == 1, "pos_is_ok: Kings");
        assert!(
            self.piece_on(self.king_square(WHITE)) == W_KING && self.piece_on(self.king_square(BLACK)) == B_KING,
            "pos_is_ok: Default"
        );
        assert!(self.ep_square() == SQ_NONE || relative_rank_of(us, self.ep_square()) == RANK_6, "pos_is_ok: Default");
        assert!(self.attackers_to_sq(self.king_square(them)) & self.pieces_c(us) == 0, "pos_is_ok: Kings");
        let ep = self.ep_square();
        if ep != SQ_NONE {
            let ksq = self.king_square(us);
            let captured = square_bb(sq_add(ep, pawn_push(them))) & self.pieces_cp(them, PAWN);
            let pawns = pawn_attacks(them, ep) & self.pieces_cp(us, PAWN);
            let potential_checkers = self.pieces_c(them) ^ captured;
            assert!(captured != 0 && pawns != 0, "pos_is_ok: En passant square");
            let occ = self.pieces() ^ captured ^ square_bb(ep);
            assert!(
                self.attackers_to(ksq, occ ^ square_bb(lsb(pawns))) & potential_checkers == 0
                    || self.attackers_to(ksq, occ ^ square_bb(msb(pawns))) & potential_checkers == 0,
                "pos_is_ok: En passant square"
            );
        }
        assert!(
            self.pieces_pt(PAWN) & (RANK_1_BB | RANK_8_BB) == 0
                && self.count(WHITE, PAWN) <= 8
                && self.count(BLACK, PAWN) <= 8,
            "pos_is_ok: Pawns"
        );
        assert!(
            self.pieces_c(WHITE) & self.pieces_c(BLACK) == 0
                && self.pieces_c(WHITE) | self.pieces_c(BLACK) == self.pieces()
                && popcount(self.pieces_c(WHITE)) <= 16
                && popcount(self.pieces_c(BLACK)) <= 16,
            "pos_is_ok: Bitboards"
        );
        for p1 in PAWN..=KING {
            for p2 in p1 + 1..=KING {
                assert!(self.pieces_pt(p1) & self.pieces_pt(p2) == 0, "pos_is_ok: Bitboards");
            }
        }
        for pc in PIECES {
            assert!(
                self.piece_count[pc as usize] == popcount(self.pieces_cp(color_of(pc), type_of(pc)))
                    && self.piece_count[pc as usize] == self.board.iter().filter(|&&p| p == pc).count() as i32,
                "pos_is_ok: Pieces"
            );
        }
        for c in [WHITE, BLACK] {
            for cr in [color_castling(c, KING_SIDE), color_castling(c, QUEEN_SIDE)] {
                if !self.can_castle(cr) {
                    continue;
                }
                assert!(
                    self.piece_on(self.castling_rook_square(cr)) == make_piece(c, ROOK)
                        && self.castling_rights_mask[self.castling_rook_square(cr) as usize] == cr
                        && self.castling_rights_mask[self.king_square(c) as usize] & cr == cr,
                    "pos_is_ok: Castling"
                );
            }
        }
        assert!(self.material_key_is_ok(), "pos_is_ok: materialKey");
        true
    }
}
