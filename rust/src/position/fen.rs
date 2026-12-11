//! FEN input and output: `set()`, `fen()`, `flip()` and the board printed by
//! the `d` command.

use super::{Position, PositionSetError, StateInfo};
use crate::attacks::*;
use crate::bitboard::*;
use crate::types::*;

const PIECE_TO_CHAR: &[u8; 15] = b" PNBRQK  pnbrqk";

/// `isspace()` of the C locale, which unlike `u8::is_ascii_whitespace` also
/// accepts the vertical tab.
#[inline]
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r')
}

/// Just enough of `std::istringstream` to parse a FEN the way `Position::set()`
/// does: unformatted character reads (`noskipws`), `std::ws` and integer
/// extraction with `skipws`, and the sticky failure state, which matters for
/// truncated FENs.
struct FenStream<'a> {
    s: &'a [u8],
    pos: usize,
    fail: bool,
}

impl FenStream<'_> {
    /// `ss >> c` with `noskipws`.
    fn get(&mut self) -> Option<u8> {
        if self.fail {
            return None;
        }
        match self.s.get(self.pos) {
            Some(&c) => {
                self.pos += 1;
                Some(c)
            }
            None => {
                self.fail = true;
                None
            }
        }
    }

    /// `ss >> std::ws`: sets only eofbit at the end, which is not a failure,
    /// but any later read fails there anyway.
    fn skip_ws(&mut self) {
        if self.fail {
            return;
        }
        while self.pos < self.s.len() && is_space(self.s[self.pos]) {
            self.pos += 1;
        }
    }

    /// `ss >> std::skipws >> n` for an int. Returns None, leaving the variable
    /// unchanged, if the stream is in a failed state or holds only whitespace;
    /// Some(0) and fails if no digits follow; saturates on overflow.
    fn read_int(&mut self) -> Option<i32> {
        if self.fail {
            return None;
        }
        self.skip_ws();
        if self.pos >= self.s.len() {
            self.fail = true;
            return None;
        }
        let mut negative = false;
        if self.s[self.pos] == b'+' || self.s[self.pos] == b'-' {
            negative = self.s[self.pos] == b'-';
            self.pos += 1;
        }
        let start = self.pos;
        let mut v: i64 = 0;
        while self.pos < self.s.len() && self.s[self.pos].is_ascii_digit() {
            v = (v * 10 + (self.s[self.pos] - b'0') as i64).min(1 << 40);
            self.pos += 1;
        }
        if self.pos == start {
            self.fail = true;
            return Some(0);
        }
        let v = if negative { -v } else { v };
        if v > i32::MAX as i64 {
            self.fail = true;
            Some(i32::MAX)
        } else if v < i32::MIN as i64 {
            self.fail = true;
            Some(i32::MIN)
        } else {
            Some(v as i32)
        }
    }
}

impl Position {
    // ---------------------------------------------------------------------
    // Setting up a position

    /// Initializes the position from a FEN string, validated as strictly as in
    /// C++ and with the same error messages. Standard FEN, Shredder-FEN and
    /// X-FEN castling rights are accepted.
    pub fn set(&mut self, fen: &[u8], is_chess960: bool) -> Result<(), PositionSetError> {
        // std::memset(this, 0, sizeof(Position)) and of the StateInfo
        self.board = [NO_PIECE; SQUARE_NB];
        self.by_type_bb = [0; PIECE_TYPE_NB];
        self.by_color_bb = [0; COLOR_NB];
        self.piece_count = [0; PIECE_NB];
        self.castling_rights_mask = [0; SQUARE_NB];
        self.castling_rook_square = [SQ_A1; CASTLING_RIGHT_NB];
        self.castling_path = [0; CASTLING_RIGHT_NB];
        self.game_ply = 0;
        self.side_to_move = WHITE;
        self.chess960 = false;
        self.states.clear();
        self.states.push(StateInfo { ep_square: SQ_A1, ..StateInfo::default() });

        let mut ss = FenStream { s: fen, pos: 0, fail: false };

        let mut num_pieces = 0;
        let mut file: i32 = FILE_A as i32;
        let mut rank: i32 = RANK_8 as i32;

        // 1. Piece placement
        loop {
            let Some(token) = ss.get() else {
                return Err(PositionSetError::new("Invalid FEN. Unexpected end of stream."));
            };

            if is_space(token) {
                break;
            }

            if token.is_ascii_digit() {
                let diff = (token - b'0') as i32;
                if !(1..=8).contains(&diff) {
                    return Err(PositionSetError::new("Invalid FEN. Invalid number of squares to skip."));
                }
                file += diff;
                if file > FILE_NB as i32 {
                    return Err(PositionSetError::new("Invalid FEN. Invalid file reached."));
                }
            } else if token == b'/' {
                if file != FILE_NB as i32 {
                    return Err(PositionSetError::new("Invalid FEN. Trying to end rank when not at the end of it."));
                }
                rank -= 1;
                file = FILE_A as i32;
                if rank < RANK_1 as i32 {
                    return Err(PositionSetError::new("Invalid FEN. Invalid rank reached."));
                }
            } else {
                if file >= FILE_NB as i32 {
                    return Err(PositionSetError::new("Invalid FEN. Invalid file reached."));
                }
                let Some(idx) = PIECE_TO_CHAR.iter().position(|&c| c == token) else {
                    return Err(PositionSetError::with_byte("Invalid FEN. Invalid piece: ", token));
                };
                num_pieces += 1;
                if num_pieces > 32 {
                    return Err(PositionSetError::new("Invalid FEN. More than 32 pieces on the board."));
                }
                self.put_piece(idx as Piece, make_square(file as File, rank as Rank));
                file += 1;
            }
        }

        if rank != RANK_1 as i32 || file != FILE_NB as i32 {
            return Err(PositionSetError::new("Invalid FEN. Board state encoding ended but cursor not at end."));
        }

        if self.pieces_pt(PAWN) & (RANK_1_BB | RANK_8_BB) != 0 {
            return Err(PositionSetError::new("Unsupported position. Pawns on the first or eighth rank."));
        }

        if self.count(WHITE, KING) != 1 || self.count(BLACK, KING) != 1 {
            return Err(PositionSetError::new("Unsupported position. Incorrect number of kings."));
        }

        for c in [WHITE, BLACK] {
            if self.count(c, PAWN) > 8 {
                return Err(PositionSetError::new(if c == WHITE {
                    "Unsupported position. WHITE has more than 8 pawns."
                } else {
                    "Unsupported position. BLACK has more than 8 pawns."
                }));
            }
            let additional = (self.count(c, KNIGHT) - 2).max(0)
                + (self.count(c, BISHOP) - 2).max(0)
                + (self.count(c, ROOK) - 2).max(0)
                + (self.count(c, QUEEN) - 1).max(0);
            if additional > 8 - self.count(c, PAWN) {
                return Err(PositionSetError::new(if c == WHITE {
                    "Unsupported position. Too many pieces for WHITE."
                } else {
                    "Unsupported position. Too many pieces for BLACK."
                }));
            }
        }

        // 2. Active color
        let Some(token) = ss.get() else {
            return Err(PositionSetError::new("Invalid FEN. Unexpected end of stream."));
        };
        if token != b'w' && token != b'b' {
            return Err(PositionSetError::with_byte("Invalid FEN. Invalid side to move: ", token));
        }
        self.side_to_move = if token == b'w' { WHITE } else { BLACK };
        // `ss.eof()` cannot be set after a successful character read
        match ss.get() {
            Some(t) if is_space(t) => {}
            _ => return Err(PositionSetError::new("Invalid FEN. Expected whitespace after side to move.")),
        }

        // 3. Castling availability. Compatible with 3 standards: normal FEN,
        // Shredder-FEN (the files of the rooks), and X-FEN. Incorrect castling
        // rights are ignored rather than rejected.
        let mut num_castling_rights = 0;
        loop {
            let Some(mut token) = ss.get() else { break };

            if is_space(token) {
                break;
            }

            if num_castling_rights == 0 && token == b'-' {
                ss.skip_ws();
                break;
            }

            num_castling_rights += 1;
            if num_castling_rights > 4 {
                return Err(PositionSetError::new("Invalid FEN. Maximum of 4 castling rights can be specified."));
            }

            let mut rsq = SQ_NONE;
            let mut ksq = SQ_NONE;
            let c = if token.is_ascii_lowercase() { BLACK } else { WHITE };
            let rook = make_piece(c, ROOK);
            let king = make_piece(c, KING);

            token = token.to_ascii_uppercase();

            if token == b'K' || token == b'Q' {
                let dir: i32 = if token == b'K' { -1 } else { 1 };
                let mut sq = relative_square(c, if token == b'K' { SQ_H1 } else { SQ_A1 });
                // Look for a rook and a king for the castling, the king must
                // come later. Only the first rook is noted.
                for _ in 0..7 {
                    let pc = self.piece_on(sq);
                    if pc == king {
                        ksq = sq;
                        break;
                    } else if pc == rook && rsq == SQ_NONE {
                        rsq = sq;
                    }
                    sq = sq_add(sq, dir);
                }
            } else if (b'A'..=b'H').contains(&token) {
                let candidate = make_square(token - b'A', relative_rank(c, RANK_1));
                if self.piece_on(candidate) == rook {
                    rsq = candidate;
                }
                // With castling rights the king is between files B and G.
                let sq = self.king_square(c);
                if relative_rank_of(c, sq) == RANK_1 && file_of(sq) >= FILE_B && file_of(sq) <= FILE_G {
                    ksq = sq;
                }
            } else {
                return Err(PositionSetError::with_byte("Invalid FEN. Expected castling rights. Got: ", token));
            }

            if ksq != SQ_NONE && rsq != SQ_NONE {
                self.set_castling_right(c, rsq);
            }
        }

        // 4. En passant square. Kept only if an en passant capture is legal.
        let mut legal_ep = false;
        let col = ss.get().unwrap_or(b'-');
        if col != b'-' {
            let Some(row) = ss.get() else {
                return Err(PositionSetError::new("Invalid FEN. Unexpected end of stream."));
            };

            if (b'a'..=b'h').contains(&col) && row == (if self.side_to_move == WHITE { b'6' } else { b'3' }) {
                let us = self.side_to_move;
                let them = not_color(us);
                let ep = make_square(col - b'a', row - b'1');
                self.st_mut().ep_square = ep;

                let mut pawns = pawn_attacks(them, ep) & self.pieces_cp(us, PAWN);
                let target = self.pieces_cp(them, PAWN) & square_bb(sq_add(ep, pawn_push(them)));
                let occ = self.pieces() ^ target ^ square_bb(ep);

                // The en passant square is considered only if
                // a) the side to move has a pawn threatening it
                // b) there is an enemy pawn in front of it
                // c) there is no piece on it or behind it
                let enpassant = pawns != 0
                    && target != 0
                    && self.pieces() & (square_bb(ep) | square_bb(sq_add(ep, pawn_push(us)))) == 0;

                // And only if a pawn can take without leaving its king in check
                while enpassant && pawns != 0 && !legal_ep {
                    let s = pop_lsb(&mut pawns);
                    legal_ep =
                        self.attackers_to(self.king_square(us), occ ^ square_bb(s)) & self.pieces_c(them) & !target
                            == 0;
                }
            } else {
                return Err(PositionSetError::new("Invalid FEN. Invalid en-passant square."));
            }
        }

        if !legal_ep {
            self.st_mut().ep_square = SQ_NONE;
        }

        // 5-6. Halfmove clock and fullmove number
        let mut rule50 = 0;
        let mut game_ply = 0;
        if let Some(v) = ss.read_int() {
            rule50 = v;
        }
        if let Some(v) = ss.read_int() {
            game_ply = v;
        }
        self.st_mut().rule50 = rule50;

        if !(0..=32767).contains(&rule50) {
            return Err(PositionSetError::new("Unsupported position. Rule50 counter out of range."));
        }
        if !(0..=100000).contains(&game_ply) {
            return Err(PositionSetError::new("Unsupported position. Game ply out of range."));
        }

        // Convert from fullmove starting from 1 to gamePly starting from 0,
        // handle also common incorrect FEN with fullmove = 0.
        self.game_ply = (2 * (game_ply - 1)).max(0) + (self.side_to_move == BLACK) as i32;

        self.chess960 = is_chess960;
        self.set_state();

        if self.attackers_to_sq(self.king_square(not_color(self.side_to_move))) & self.pieces_c(self.side_to_move) != 0
        {
            return Err(PositionSetError::new("Unsupported position. King can be captured."));
        }

        debug_assert!(self.pos_is_ok());
        Ok(())
    }

    /// Sets castling rights given the color and the rook starting square.
    fn set_castling_right(&mut self, c: Color, rfrom: Square) {
        let kfrom = self.king_square(c);
        let cr = color_castling(c, if kfrom < rfrom { KING_SIDE } else { QUEEN_SIDE });

        self.st_mut().castling_rights |= cr;
        self.castling_rights_mask[kfrom as usize] |= cr;
        self.castling_rights_mask[rfrom as usize] |= cr;
        self.castling_rook_square[cr as usize] = rfrom;

        let kto = relative_square(c, if cr & KING_SIDE != 0 { SQ_G1 } else { SQ_C1 });
        let rto = relative_square(c, if cr & KING_SIDE != 0 { SQ_F1 } else { SQ_D1 });

        self.castling_path[cr as usize] =
            (between_bb(rfrom, rto) | between_bb(kfrom, kto)) & !(square_bb(kfrom) | square_bb(rfrom));
    }

    /// `flip()`: the position with the colours swapped and the board
    /// mirrored vertically, set from its FEN as in C++ (the history of the
    /// moves before it is not kept, as C++'s set() does not keep it).
    pub fn flip(&mut self) -> Result<(), PositionSetError> {
        let fen = self.fen();
        let mut fields = fen.split(' ');
        let placement = fields.next().unwrap_or("");
        let color = fields.next().unwrap_or("");
        let castling = fields.next().unwrap_or("");
        let ep = fields.next().unwrap_or("-");
        let rest: Vec<&str> = fields.collect();

        // Piece placement, ranks in reverse order
        let mut f = placement.split('/').rev().collect::<Vec<_>>().join("/");
        f.push(' ');
        f += if color == "w" { "B " } else { "W " }; // Will be lowercased later
        f += castling;
        f.push(' ');
        let swap_case = |c: char| if c.is_ascii_lowercase() { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() };
        let mut f: String = f.chars().map(swap_case).collect();

        // En passant square
        if ep == "-" {
            f += ep;
        } else {
            let mut e: Vec<char> = ep.chars().collect();
            if e.len() > 1 {
                e[1] = if e[1] == '3' { '6' } else { '3' };
            }
            f.extend(e);
        }

        // Half and full moves
        for t in rest {
            f.push(' ');
            f += t;
        }
        let chess960 = self.is_chess960();
        self.set(f.as_bytes(), chess960)
    }

    /// `operator<<` (the `d` command): the board, the FEN, the key and the
    /// checkers. (C++ also probes the tablebases when they hold the
    /// position; none are loaded here.)
    pub fn visualize(&self) -> String {
        const PIECE_TO_CHAR: &[u8; 15] = b" PNBRQK  pnbrqk";
        let mut s = String::from("\n +---+---+---+---+---+---+---+---+\n");
        for r in (RANK_1..=RANK_8).rev() {
            for f in FILE_A..=FILE_H {
                s += " | ";
                s.push(PIECE_TO_CHAR[self.piece_on(make_square(f, r)) as usize] as char);
            }
            s += &format!(" | {}\n +---+---+---+---+---+---+---+---+\n", 1 + r);
        }
        s += &format!("   a   b   c   d   e   f   g   h\n\nFen: {}\nKey: {:016X}\nCheckers: ", self.fen(), self.key());
        let mut b = self.checkers();
        while b != 0 {
            s += &square_to_string(crate::bitboard::pop_lsb(&mut b));
            s.push(' ');
        }
        s
    }

    /// FEN of the position, Shredder-FEN castling rights in Chess960.
    pub fn fen(&self) -> String {
        let mut s = String::with_capacity(96);

        for r in (0..8u8).rev() {
            let mut f = 0u8;
            while f < 8 {
                let mut empty_cnt = 0;
                while f < 8 && self.empty(make_square(f, r)) {
                    empty_cnt += 1;
                    f += 1;
                }
                if empty_cnt != 0 {
                    s.push((b'0' + empty_cnt) as char);
                }
                if f < 8 {
                    s.push(PIECE_TO_CHAR[self.piece_on(make_square(f, r)) as usize] as char);
                    f += 1;
                }
            }
            if r > 0 {
                s.push('/');
            }
        }

        s += if self.side_to_move == WHITE { " w " } else { " b " };

        let rights = [(WHITE_OO, b'A', 'K'), (WHITE_OOO, b'A', 'Q'), (BLACK_OO, b'a', 'k'), (BLACK_OOO, b'a', 'q')];
        for (cr, base, letter) in rights {
            if self.can_castle(cr) {
                s.push(if self.chess960 { (base + file_of(self.castling_rook_square(cr))) as char } else { letter });
            }
        }
        if !self.can_castle(ANY_CASTLING) {
            s.push('-');
        }

        let ep = self.ep_square();
        if ep == SQ_NONE {
            s += " - ";
        } else {
            s.push(' ');
            s += &square_to_string(ep);
            s.push(' ');
        }
        s += &format!("{} {}", self.st().rule50, 1 + (self.game_ply - (self.side_to_move == BLACK) as i32) / 2);
        s
    }
}

/// `UCIEngine::square()`.
pub fn square_to_string(s: Square) -> String {
    let mut out = String::with_capacity(2);
    out.push((b'a' + file_of(s)) as char);
    out.push((b'1' + rank_of(s)) as char);
    out
}
