//! Attacks on the board: the threats recorded for the NNUE, pins, checks and
//! threats of the side to move, the legality of moves and the static exchange
//! evaluation.

use super::Position;
use crate::attacks::*;
use crate::bitboard::*;
use crate::movegen::MoveList;
use crate::types::*;

impl Position {
    /// Records the threats a piece put on (or removed from) square `s` makes
    /// and receives, and with COMPUTE_RAY the threats of sliders it uncovers
    /// (or blocks), except along rays containing all of `no_rays_containing`.
    /// The non-AVX512 path of `Position::update_piece_threats`; the order of
    /// the list does not matter, as the updates are additions modulo 2^16.
    pub(super) fn update_piece_threats<const COMPUTE_RAY: bool>(
        &self,
        pc: Piece,
        put_piece: bool,
        s: Square,
        dts: &mut DirtyThreats,
        no_rays_containing: Bitboard,
    ) {
        #[inline(always)]
        fn can_slider_threat(pc: Piece, slider: Piece) -> bool {
            type_of(pc) != QUEEN || type_of(slider) == QUEEN
        }

        let occupied = self.pieces();
        let (b_attacks, r_attacks) = both_attacks_bb(s, occupied);
        let slider_attacks = b_attacks | r_attacks;
        let occupied_no_k = occupied ^ self.pieces_pt(KING);
        let pt = type_of(pc);
        let sliders = (self.pieces_pt2(BISHOP, QUEEN) & b_attacks) | (self.pieces_pt2(ROOK, QUEEN) & r_attacks);

        let process_sliders = |dts: &mut DirtyThreats, add_direct_attacks: bool| {
            for slider_sq in Squares(sliders) {
                let slider = self.piece_on(slider_sq);
                let ray = ray_pass_bb(slider_sq, s);
                let discovered = ray & slider_attacks & occupied_no_k;

                debug_assert!(!more_than_one(discovered));
                if discovered != 0 && (ray & no_rays_containing) != no_rays_containing {
                    let threatened_sq = lsb(discovered);
                    let threatened_pc = self.piece_on(threatened_sq);
                    if can_slider_threat(threatened_pc, slider) {
                        dts.list.push(DirtyThreat::new(slider, threatened_pc, slider_sq, threatened_sq, !put_piece));
                    }
                }

                if add_direct_attacks && can_slider_threat(pc, slider) {
                    dts.list.push(DirtyThreat::new(slider, pc, slider_sq, s, put_piece));
                }
            }
        };

        // Kings emit no direct threats
        if pt == KING {
            if COMPUTE_RAY {
                process_sliders(dts, false);
            }
            return;
        }

        let threat_targets = match pt {
            PAWN => self.pieces_pt2(KNIGHT, ROOK),
            BISHOP | ROOK => self.pieces_pt2(PAWN, KNIGHT) | self.pieces_pt2(BISHOP, ROOK),
            _ => occupied_no_k,
        };
        let threatened = match pt {
            BISHOP => b_attacks,
            ROOK => r_attacks,
            QUEEN => slider_attacks,
            PAWN => pawn_attacks(color_of(pc), s),
            _ => pseudo_attacks(pt, s),
        } & threat_targets;
        let mut incoming_threats = pseudo_attacks(KNIGHT, s) & self.pieces_pt(KNIGHT);

        if pt == KNIGHT || pt == ROOK {
            incoming_threats |= (pawn_attacks(WHITE, s) & self.pieces_cp(BLACK, PAWN))
                | (pawn_attacks(BLACK, s) & self.pieces_cp(WHITE, PAWN));
        }

        for threatened_sq in Squares(threatened) {
            let threatened_pc = self.piece_on(threatened_sq);
            debug_assert!(threatened_sq != s && threatened_pc != NO_PIECE);
            dts.list.push(DirtyThreat::new(pc, threatened_pc, s, threatened_sq, put_piece));
        }

        if COMPUTE_RAY {
            process_sliders(dts, true);
        } else {
            incoming_threats |= if pt == QUEEN { sliders & self.pieces_pt(QUEEN) } else { sliders };
        }

        for src_sq in Squares(incoming_threats) {
            let src_pc = self.piece_on(src_sq);
            debug_assert!(src_sq != s && src_pc != NO_PIECE);
            dts.list.push(DirtyThreat::new(src_pc, pc, src_sq, s, put_piece));
        }
    }

    /// Sets the pins and the check squares. The threats are computed lazily.
    pub(super) fn set_extra_bitboards(&mut self) {
        self.update_slider_blockers(WHITE);
        self.update_slider_blockers(BLACK);

        let them = not_color(self.side_to_move);
        let ksq = self.king_square(them);
        let (bishop_attacks, rook_attacks) = both_attacks_bb(ksq, self.pieces());

        let st = self.st_mut();
        st.check_squares[PAWN as usize] = pawn_attacks(them, ksq);
        st.check_squares[KNIGHT as usize] = pseudo_attacks(KNIGHT, ksq);
        st.check_squares[BISHOP as usize] = bishop_attacks;
        st.check_squares[ROOK as usize] = rook_attacks;
        st.check_squares[QUEEN as usize] = bishop_attacks | rook_attacks;
        st.check_squares[KING as usize] = 0;

        st.threats[ALL_PIECES as usize].set(0);
    }

    pub(super) fn compute_threats(&self) {
        let them = not_color(self.side_to_move);
        let occ = self.pieces() ^ square_bb(self.king_square(self.side_to_move));
        let st = self.st();
        let mut all = 0;
        for pt in [PAWN, KNIGHT, BISHOP, ROOK, QUEEN, KING] {
            let t = self.xattacks_by(pt, them, occ);
            st.threats[pt as usize].set(t);
            all |= t;
        }
        st.threats[ALL_PIECES as usize].set(all);
    }

    /// Computes the blockers for the king of color c and the pinners of ~c:
    /// the pieces of either color alone between the king and an enemy slider.
    #[inline(always)]
    fn update_slider_blockers(&mut self, c: Color) {
        let ksq = self.king_square(c);
        let them = not_color(c);

        let mut blockers = 0;
        let mut pinners = 0;

        // Snipers are sliders that attack 's' when a piece and other snipers are removed
        let snipers = ((pseudo_attacks(ROOK, ksq) & self.pieces_pt2(QUEEN, ROOK))
            | (pseudo_attacks(BISHOP, ksq) & self.pieces_pt2(QUEEN, BISHOP)))
            & self.pieces_c(them);
        let occupancy = self.pieces() ^ snipers;

        for sniper_sq in Squares(snipers) {
            let b = between_bb(ksq, sniper_sq) & occupancy;

            if b != 0 && !more_than_one(b) {
                blockers |= b;
                if b & self.pieces_c(c) != 0 {
                    pinners |= square_bb(sniper_sq);
                }
            }
        }

        let st = self.st_mut();
        st.blockers_for_king[c as usize] = blockers;
        st.pinners[them as usize] = pinners;
    }

    /// All the pieces attacking a square, with the given occupancy for sliders.
    #[inline(always)]
    pub fn attackers_to(&self, s: Square, occupied: Bitboard) -> Bitboard {
        let (bishop_attacks, rook_attacks) = both_attacks_bb(s, occupied);

        (rook_attacks & self.pieces_pt2(ROOK, QUEEN))
            | (bishop_attacks & self.pieces_pt2(BISHOP, QUEEN))
            | (pawn_attacks(BLACK, s) & self.pieces_cp(WHITE, PAWN))
            | (pawn_attacks(WHITE, s) & self.pieces_cp(BLACK, PAWN))
            | (pseudo_attacks(KNIGHT, s) & self.pieces_pt(KNIGHT))
            | (pseudo_attacks(KING, s) & self.pieces_pt(KING))
    }

    // ---------------------------------------------------------------------
    // Properties of moves

    /// Tests whether a move of unknown origin (such as a TT move) is legal.
    pub fn legal(&self, m: Move) -> bool {
        let us = self.side_to_move;
        let from = m.from_sq();
        let to = m.to_sq();
        let pc = self.moved_piece(m);

        // Use a slower but simpler function for uncommon cases
        if m.type_of() != NORMAL {
            return MoveList::legal(self).contains(m);
        }

        // Is not a promotion, so the promotion piece must be empty
        debug_assert!(m.promotion_type() == KNIGHT);

        if pc == NO_PIECE || color_of(pc) != us {
            return false;
        }

        // The destination square cannot be occupied by a friendly piece
        if self.pieces_c(us) & square_bb(to) != 0 {
            return false;
        }

        if type_of(pc) == PAWN {
            // Promotions were handled above, so the destination cannot be on the 8th/1st rank
            if (RANK_8_BB | RANK_1_BB) & square_bb(to) != 0 {
                return false;
            }

            let is_capture = pawn_attacks(us, from) & self.pieces_c(not_color(us)) & square_bb(to) != 0;
            let is_single_push = from as i32 + pawn_push(us) == to as i32 && self.empty(to);
            let is_double_push = from as i32 + 2 * pawn_push(us) == to as i32
                && relative_rank_of(us, from) == RANK_2
                && self.empty(to)
                && self.empty(sq_add(to, -pawn_push(us)));

            if !(is_capture || is_single_push || is_double_push) {
                return false;
            }
        } else if attacks_bb(type_of(pc), from, self.pieces()) & square_bb(to) == 0 {
            return false;
        }

        if type_of(pc) != KING {
            if self.checkers() != 0 {
                // In double check, only a king move can evade
                if more_than_one(self.checkers()) {
                    return false;
                }
                // The move must block the check or capture the checker
                if between_bb(self.king_square(us), lsb(self.checkers())) & square_bb(to) == 0 {
                    return false;
                }
            }
            // A non-king move is legal if and only if it is not pinned or it
            // is moving along the ray towards or away from the king.
            self.blockers_for_king(us) & square_bb(from) == 0 || line_bb(from, to) & self.pieces_cp(us, KING) != 0
        } else {
            // A king move is legal if the destination is not attacked
            square_bb(to) & self.threats_by(ALL_PIECES) == 0
        }
    }

    /// Tests whether a legal move gives check.
    pub fn gives_check(&self, m: Move) -> bool {
        debug_assert!(m.is_ok());
        debug_assert!(color_of(self.moved_piece(m)) == self.side_to_move);

        let us = self.side_to_move;
        let them = not_color(us);
        let from = m.from_sq();
        let to = m.to_sq();

        // Is there a direct check?
        if self.check_squares(type_of(self.piece_on(from))) & square_bb(to) != 0 {
            return true;
        }

        // Is there a discovered check?
        if self.blockers_for_king(them) & square_bb(from) != 0 {
            return line_bb(from, to) & self.pieces_cp(them, KING) == 0 || m.type_of() == CASTLING;
        }

        match m.type_of() {
            NORMAL => false,
            PROMOTION => {
                attacks_bb(m.promotion_type(), to, self.pieces() ^ square_bb(from)) & self.pieces_cp(them, KING) != 0
            }
            // En passant capture with check? Direct checks and ordinary
            // discovered checks are handled above, so the only case left is a
            // discovered check through the captured pawn.
            EN_PASSANT => {
                let capsq = make_square(file_of(to), rank_of(from));
                let b = (self.pieces() ^ square_bb(from) ^ square_bb(capsq)) | square_bb(to);
                let (bishop_attacks, rook_attacks) = both_attacks_bb(self.king_square(them), b);

                (rook_attacks & self.pieces_cp2(us, QUEEN, ROOK))
                    | (bishop_attacks & self.pieces_cp2(us, QUEEN, BISHOP))
                    != 0
            }
            _ => {
                // Castling is encoded as 'king captures the rook'
                let rto = relative_square(us, if to > from { SQ_F1 } else { SQ_D1 });
                self.check_squares(ROOK) & square_bb(rto) != 0
            }
        }
    }

    // ---------------------------------------------------------------------
    // Static exchange evaluation

    /// Tests whether the static exchange evaluation of a move is greater than
    /// or equal to the threshold, with an algorithm similar to alpha-beta
    /// pruning with a null window.
    pub fn see_ge(&self, m: Move, threshold: i32) -> bool {
        debug_assert!(m.is_ok());

        // Only deal with normal moves, assume others pass a simple SEE
        if m.type_of() != NORMAL {
            return VALUE_ZERO >= threshold;
        }

        let from = m.from_sq();
        let to = m.to_sq();

        debug_assert!(self.piece_on(from) != NO_PIECE);

        let mut swap = PIECE_VALUE[self.piece_on(to) as usize] - threshold;
        if swap < 0 {
            return false;
        }

        swap = PIECE_VALUE[self.piece_on(from) as usize] - swap;
        if swap <= 0 {
            return true;
        }

        debug_assert!(color_of(self.piece_on(from)) == self.side_to_move);
        // xoring to is important for pinned piece logic
        let mut occupied = self.pieces() ^ square_bb(from) ^ square_bb(to);
        let mut stm = self.side_to_move;
        let mut attackers = self.attackers_to(to, occupied);
        let mut res = 1;

        loop {
            stm = not_color(stm);
            attackers &= occupied;

            // If stm has no more attackers then give up: stm loses
            let mut stm_attackers = attackers & self.pieces_c(stm);
            if stm_attackers == 0 {
                break;
            }

            // Don't allow pinned pieces to attack as long as there are
            // pinners on their original square.
            if self.pinners(not_color(stm)) & occupied != 0 {
                stm_attackers &= !self.blockers_for_king(stm);
                if stm_attackers == 0 {
                    break;
                }
            }

            res ^= 1;

            // Locate and remove the next least valuable attacker, and add to
            // the bitboard 'attackers' any X-ray attackers behind it.
            let mut bb = stm_attackers & self.pieces_pt(PAWN);
            if bb != 0 {
                swap = PAWN_VALUE - swap;
                if swap < res {
                    break;
                }
                occupied ^= least_significant_square_bb(bb);
                attackers |= attacks_bb(BISHOP, to, occupied) & self.pieces_pt2(BISHOP, QUEEN);
                continue;
            }

            bb = stm_attackers & self.pieces_pt(KNIGHT);
            if bb != 0 {
                swap = KNIGHT_VALUE - swap;
                if swap < res {
                    break;
                }
                occupied ^= least_significant_square_bb(bb);
                continue;
            }

            bb = stm_attackers & self.pieces_pt(BISHOP);
            if bb != 0 {
                swap = BISHOP_VALUE - swap;
                if swap < res {
                    break;
                }
                occupied ^= least_significant_square_bb(bb);
                attackers |= attacks_bb(BISHOP, to, occupied) & self.pieces_pt2(BISHOP, QUEEN);
                continue;
            }

            bb = stm_attackers & self.pieces_pt(ROOK);
            if bb != 0 {
                swap = ROOK_VALUE - swap;
                if swap < res {
                    break;
                }
                occupied ^= least_significant_square_bb(bb);
                attackers |= attacks_bb(ROOK, to, occupied) & self.pieces_pt2(ROOK, QUEEN);
                continue;
            }

            bb = stm_attackers & self.pieces_pt(QUEEN);
            if bb != 0 {
                swap = QUEEN_VALUE - swap;
                // implies that the previous recapture was done by a higher
                // rated piece than a Queen (King is excluded)
                debug_assert!(swap >= res);
                occupied ^= least_significant_square_bb(bb);
                let (bishop_attacks, rook_attacks) = both_attacks_bb(to, occupied);
                attackers |=
                    (bishop_attacks & self.pieces_pt2(BISHOP, QUEEN)) | (rook_attacks & self.pieces_pt2(ROOK, QUEEN));
                continue;
            }

            // KING: if we "capture" with the king but the opponent still has
            // attackers, reverse the result.
            return if attackers & !self.pieces_c(stm) != 0 { res ^ 1 != 0 } else { res != 0 };
        }

        res != 0
    }
}
