//! Changes to the board: putting, removing and moving pieces, and making
//! and unmaking moves, with the dirty lists the NNUE accumulators use.

use super::{Position, StateInfo, ZOBRIST};
use crate::attacks::*;
use crate::bitboard::*;
use crate::history::SharedHistories;
use crate::misc::prefetch;
use crate::types::*;

impl Position {
    // ---------------------------------------------------------------------
    // Board updates

    #[inline(always)]
    pub(super) fn put_piece(&mut self, pc: Piece, s: Square) {
        let b = square_bb(s);
        self.board[s as usize & 63] = pc;
        self.by_type_bb[ALL_PIECES as usize] |= b;
        self.by_type_bb[type_of(pc) as usize] |= b;
        self.by_color_bb[color_of(pc) as usize & 1] |= b;
        self.piece_count[pc as usize & 15] += 1;
        self.piece_count[make_piece(color_of(pc), ALL_PIECES) as usize & 15] += 1;
    }

    /// `put_piece(pc, s, dts)`: also records the threats that appear.
    #[inline(always)]
    fn put_piece_d(&mut self, pc: Piece, s: Square, dts: Option<&mut DirtyThreats>) {
        self.put_piece(pc, s);
        if let Some(dts) = dts {
            self.update_piece_threats::<true>(pc, true, s, dts, !0);
        }
    }

    #[inline(always)]
    fn remove_piece(&mut self, s: Square) {
        let pc = self.board[s as usize & 63];
        let b = square_bb(s);
        self.by_type_bb[ALL_PIECES as usize] ^= b;
        self.by_type_bb[type_of(pc) as usize] ^= b;
        self.by_color_bb[color_of(pc) as usize & 1] ^= b;
        self.board[s as usize & 63] = NO_PIECE;
        self.piece_count[pc as usize & 15] -= 1;
        self.piece_count[make_piece(color_of(pc), ALL_PIECES) as usize & 15] -= 1;
    }

    /// `remove_piece(s, dts)`: the threats that disappear are recorded before
    /// the piece is removed.
    #[inline(always)]
    fn remove_piece_d(&mut self, s: Square, dts: Option<&mut DirtyThreats>) {
        if let Some(dts) = dts {
            let pc = self.board[s as usize & 63];
            self.update_piece_threats::<true>(pc, false, s, dts, !0);
        }
        self.remove_piece(s);
    }

    #[inline(always)]
    fn move_piece(&mut self, from: Square, to: Square) {
        let pc = self.board[from as usize & 63];
        let from_to = square_bb(from) | square_bb(to);
        self.by_type_bb[ALL_PIECES as usize] ^= from_to;
        self.by_type_bb[type_of(pc) as usize] ^= from_to;
        self.by_color_bb[color_of(pc) as usize & 1] ^= from_to;
        self.board[from as usize & 63] = NO_PIECE;
        self.board[to as usize & 63] = pc;
    }

    /// `move_piece(from, to, dts)`: the rays through both squares are left
    /// out of the discovered threats, as the piece stays on them.
    #[inline(always)]
    fn move_piece_d(&mut self, from: Square, to: Square, mut dts: Option<&mut DirtyThreats>) {
        let pc = self.board[from as usize & 63];
        let from_to = square_bb(from) | square_bb(to);
        if let Some(dts) = dts.as_deref_mut() {
            self.update_piece_threats::<true>(pc, false, from, dts, from_to);
        }
        self.move_piece(from, to);
        if let Some(dts) = dts {
            self.update_piece_threats::<true>(pc, true, to, dts, from_to);
        }
    }

    #[inline(always)]
    fn swap_piece(&mut self, s: Square, pc: Piece) {
        self.remove_piece(s);
        self.put_piece(pc, s);
    }

    /// `swap_piece(s, pc, dts)`. As in C++, the threats of the old piece are
    /// computed once it is off the board, and no discovered threats are
    /// recorded: the square stays occupied.
    #[inline(always)]
    fn swap_piece_d(&mut self, s: Square, pc: Piece, mut dts: Option<&mut DirtyThreats>) {
        let old = self.board[s as usize & 63];
        self.remove_piece(s);
        if let Some(dts) = dts.as_deref_mut() {
            self.update_piece_threats::<false>(old, false, s, dts, !0);
        }
        self.put_piece(pc, s);
        if let Some(dts) = dts {
            self.update_piece_threats::<false>(pc, true, s, dts, !0);
        }
    }

    // ---------------------------------------------------------------------
    // Doing and undoing moves

    /// Makes a move, which must be legal, and pushes the new state.
    #[inline]
    pub fn do_move(&mut self, m: Move) {
        let gives_check = self.gives_check(m);
        self.do_move_gc(m, gives_check);
    }

    /// `do_move(m, newSt, givesCheck, ...)` without the NNUE bookkeeping.
    #[inline]
    pub fn do_move_gc(&mut self, m: Move, gives_check: bool) {
        self.do_move_impl(m, gives_check, None, None);
    }

    /// `do_move(m, newSt, givesCheck, dirties)`: also records in `dirties`
    /// what the NNUE accumulators need to be updated (the moved pieces, the
    /// threats that change and the pawns before and after the move).
    #[inline]
    pub fn do_move_dirties(&mut self, m: Move, gives_check: bool, dirties: &mut Dirties) {
        self.do_move_impl(m, gives_check, Some(dirties), None);
    }

    /// `do_move(m, newSt, givesCheck, dirties, history)` of the search: also
    /// asks for the entries of the shared histories of the new position in
    /// the cache, as soon as its keys are known, as C++ does.
    #[inline]
    pub fn do_move_history(&mut self, m: Move, gives_check: bool, dirties: &mut Dirties, history: &SharedHistories) {
        self.do_move_impl(m, gives_check, Some(dirties), Some(history));
    }

    fn do_move_impl(
        &mut self,
        m: Move,
        gives_check: bool,
        mut dirties: Option<&mut Dirties>,
        history: Option<&SharedHistories>,
    ) {
        debug_assert!(m.is_ok());

        let mut k = self.st().key ^ ZOBRIST.side;

        // Copy the members of the old state that are not recomputed, and
        // make the new state the current one.
        let prev_blockers = self.st().blockers_for_king;
        let new_st = StateInfo::copied_from(self.st());
        self.states.push(new_st);

        // Increment ply counters. rule50 is reset to zero later on in case
        // of a capture or a pawn move.
        self.game_ply += 1;
        {
            let st = self.st_mut();
            st.rule50 += 1;
            st.plies_from_null += 1;
        }

        let us = self.side_to_move;
        let them = not_color(us);
        let from = m.from_sq();
        let mut to = m.to_sq();
        let pc = self.piece_on(from);
        let mut captured = if m.type_of() == EN_PASSANT { make_piece(them, PAWN) } else { self.piece_on(to) };

        if let Some(d) = dirties.as_deref_mut() {
            d.dirty_pawn_pairs.before = [self.pieces_cp(WHITE, PAWN), self.pieces_cp(BLACK, PAWN)];
            d.dirty_piece.pc = pc;
            d.dirty_piece.from = from;
            d.dirty_piece.to = to;
            d.dirty_piece.add_sq = SQ_NONE;
        }

        debug_assert!(color_of(pc) == us);
        debug_assert!(captured == NO_PIECE || color_of(captured) == if m.type_of() != CASTLING { them } else { us });
        debug_assert!(type_of(captured) != KING);

        let z = &ZOBRIST;

        if m.type_of() == CASTLING {
            debug_assert!(pc == make_piece(us, KING));
            debug_assert!(captured == make_piece(us, ROOK));

            let (rfrom, rto) = self.do_castling::<true>(us, from, &mut to, dirties.as_deref_mut());

            let rook_keys = z.psq[captured as usize][rfrom as usize] ^ z.psq[captured as usize][rto as usize];
            k ^= rook_keys;
            self.st_mut().non_pawn_key[us as usize] ^= rook_keys;
            captured = NO_PIECE;
        } else if captured != NO_PIECE {
            let mut capsq = to;

            // If the captured piece is a pawn, update the pawn hash key,
            // otherwise the non-pawn material.
            if type_of(captured) == PAWN {
                if m.type_of() == EN_PASSANT {
                    capsq = sq_add(capsq, -pawn_push(us));

                    debug_assert!(pc == make_piece(us, PAWN));
                    debug_assert!(to == self.st().ep_square);
                    debug_assert!(relative_rank_of(us, to) == RANK_6);
                    debug_assert!(self.piece_on(to) == NO_PIECE);
                    debug_assert!(self.piece_on(capsq) == make_piece(them, PAWN));

                    // Update the board in the en passant case, normal captures are updated later
                    self.remove_piece_d(capsq, dirties.as_deref_mut().map(|d| &mut d.dirty_threats));
                }
                self.st_mut().pawn_key ^= z.psq[captured as usize][capsq as usize];
            } else {
                let zc = z.psq[captured as usize][capsq as usize];
                let st = self.st_mut();
                st.non_pawn_material[them as usize] -= PIECE_VALUE[captured as usize];
                st.non_pawn_key[them as usize] ^= zc;
                if type_of(captured) <= BISHOP {
                    st.minor_piece_key ^= zc;
                }
            }

            if let Some(d) = dirties.as_deref_mut() {
                d.dirty_piece.remove_pc = captured;
                d.dirty_piece.remove_sq = capsq;
            }

            k ^= z.psq[captured as usize][capsq as usize];
            // The count of an en passant pawn is already decremented
            let cnt = self.piece_count[captured as usize] - (m.type_of() != EN_PASSANT) as i32;
            let st = self.st_mut();
            st.material_key ^= z.psq[captured as usize][(8 + cnt) as usize];

            // Reset rule 50 counter
            st.rule50 = 0;
        } else if let Some(d) = dirties.as_deref_mut() {
            d.dirty_piece.remove_sq = SQ_NONE;
        }

        // Update hash key
        k ^= z.psq[pc as usize][from as usize] ^ z.psq[pc as usize][to as usize];

        // Reset en passant square
        let ep = self.st().ep_square;
        if ep != SQ_NONE {
            k ^= z.enpassant[file_of(ep) as usize];
            self.st_mut().ep_square = SQ_NONE;
        }

        // Update castling rights
        {
            let mask = self.castling_rights_mask[from as usize] | self.castling_rights_mask[to as usize];
            let st = self.st_mut();
            k ^= z.castling[st.castling_rights as usize];
            st.castling_rights &= !mask;
            k ^= z.castling[st.castling_rights as usize];
        }

        if type_of(pc) == PAWN {
            // Set the en passant square only if a legal capture exists: the
            // key and the repetition detection depend on it.
            if (to ^ from) == 16 {
                let ep_square = sq_add(to, -pawn_push(us));
                let pawns = pawn_attacks(us, ep_square) & self.pieces_cp(them, PAWN);

                // If there are no pawns attacking the ep square, ep is not possible.
                if pawns != 0 {
                    let ksq = self.king_square(them);
                    let not_blockers = !prev_blockers[them as usize];
                    let no_discovery = square_bb(from) & not_blockers != 0 || file_of(from) == file_of(ksq);

                    // If the pawn gives discovered check, ep is never legal.
                    // Else, if at least one pawn was not a blocker for the
                    // enemy king or lies on the same line as the enemy king
                    // and the en passant square, a legal capture exists.
                    if no_discovery && pawns & (not_blockers | line_bb(ep_square, ksq)) != 0 {
                        self.st_mut().ep_square = ep_square;
                        k ^= z.enpassant[file_of(ep_square) as usize];
                    }
                }
            } else if m.type_of() == PROMOTION {
                let pt = m.promotion_type();
                let promotion = make_piece(us, pt);

                debug_assert!(relative_rank_of(us, to) == RANK_8);
                debug_assert!((KNIGHT..=QUEEN).contains(&pt));

                if let Some(d) = dirties.as_deref_mut() {
                    d.dirty_piece.add_pc = promotion;
                    d.dirty_piece.add_sq = to;
                    d.dirty_piece.to = SQ_NONE;
                }

                // Zobrist::psq[pc][to] is zero, so it need not be cleared
                let zp = z.psq[promotion as usize][to as usize];
                k ^= zp;
                let mk = z.psq[promotion as usize][(8 + self.piece_count[promotion as usize]) as usize]
                    ^ z.psq[pc as usize][(8 + self.piece_count[pc as usize] - 1) as usize];
                let st = self.st_mut();
                st.material_key ^= mk;
                st.non_pawn_key[us as usize] ^= zp;
                if pt <= BISHOP {
                    st.minor_piece_key ^= zp;
                }
                st.non_pawn_material[us as usize] += PIECE_VALUE[promotion as usize];
            }

            let st = self.st_mut();
            st.pawn_key ^= z.psq[pc as usize][from as usize] ^ z.psq[pc as usize][to as usize];
            st.rule50 = 0;
        } else {
            let zm = z.psq[pc as usize][from as usize] ^ z.psq[pc as usize][to as usize];
            let st = self.st_mut();
            st.non_pawn_key[us as usize] ^= zm;
            if type_of(pc) <= BISHOP {
                st.minor_piece_key ^= zm;
            }
        }

        self.st_mut().key = k;

        if let Some(history) = history {
            prefetch(&history.pawn_entry(self)[pc as usize][to as usize]);
            prefetch(history.pawn_correction_entry(self));
            prefetch(history.minor_piece_correction_entry(self));
            prefetch(history.nonpawn_correction_entry::<WHITE>(self));
            prefetch(history.nonpawn_correction_entry::<BLACK>(self));
        }

        // Move the piece. The tricky Chess960 castling is handled earlier
        if m.type_of() != CASTLING {
            let to_pc = if m.type_of() == PROMOTION { make_piece(us, m.promotion_type()) } else { pc };

            let mut dts = dirties.as_deref_mut().map(|d| &mut d.dirty_threats);
            if captured != NO_PIECE && m.type_of() != EN_PASSANT {
                self.remove_piece_d(from, dts.as_deref_mut());
                self.swap_piece_d(to, to_pc, dts);
            } else if pc == to_pc {
                self.move_piece_d(from, to, dts);
            } else {
                self.remove_piece_d(from, dts.as_deref_mut());
                self.put_piece_d(to_pc, to, dts);
            }
        }

        let checkers = if gives_check { self.attackers_to_sq(self.king_square(them)) & self.pieces_c(us) } else { 0 };
        {
            let st = self.st_mut();
            st.captured_piece = captured;
            st.checkers_bb = checkers;
        }

        self.side_to_move = them;

        // Update king attacks used for fast check detection
        self.set_extra_bitboards();

        // The repetition info: the ply distance from the previous occurrence
        // of the same position, negative in the 3-fold case, or zero.
        let cur = self.states.len() - 1;
        let st = &self.states[cur];
        let end = st.rule50.min(st.plies_from_null);
        let mut repetition = 0;
        let mut i = 4;
        while i <= end {
            let stp = &self.states[cur - i as usize];
            if stp.key == st.key {
                repetition = if stp.repetition != 0 { -i } else { i };
                break;
            }
            i += 2;
        }
        self.states[cur].repetition = repetition;

        debug_assert!(self.pos_is_ok());

        if let Some(d) = dirties {
            d.dirty_pawn_pairs.after = [self.pieces_cp(WHITE, PAWN), self.pieces_cp(BLACK, PAWN)];

            debug_assert!(d.dirty_piece.pc != NO_PIECE);
            debug_assert!((captured != NO_PIECE || m.type_of() == CASTLING) == (d.dirty_piece.remove_sq != SQ_NONE));
            debug_assert!((d.dirty_piece.add_sq != SQ_NONE) == (m.type_of() == PROMOTION || m.type_of() == CASTLING));
        }
    }

    /// Unmakes a move, restoring the position exactly as it was before.
    pub fn undo_move(&mut self, m: Move) {
        debug_assert!(m.is_ok());

        self.side_to_move = not_color(self.side_to_move);

        let us = self.side_to_move;
        let from = m.from_sq();
        let mut to = m.to_sq();
        let mut pc = self.piece_on(to);

        debug_assert!(self.empty(from) || m.type_of() == CASTLING);
        debug_assert!(type_of(self.st().captured_piece) != KING);

        if m.type_of() == PROMOTION {
            debug_assert!(relative_rank_of(us, to) == RANK_8);
            debug_assert!(type_of(pc) == m.promotion_type());

            pc = make_piece(us, PAWN);
            self.swap_piece(to, pc);
        }

        if m.type_of() == CASTLING {
            self.do_castling::<false>(us, from, &mut to, None);
        } else {
            self.move_piece(to, from); // Put the piece back at the source square

            let captured = self.st().captured_piece;
            if captured != NO_PIECE {
                let mut capsq = to;

                if m.type_of() == EN_PASSANT {
                    capsq = sq_add(capsq, -pawn_push(us));
                    debug_assert!(type_of(pc) == PAWN);
                    debug_assert!(self.piece_on(capsq) == NO_PIECE);
                }

                self.put_piece(captured, capsq); // Restore the captured piece
            }
        }

        // Finally make the previous state the current one
        self.states.pop();
        self.game_ply -= 1;

        debug_assert!(self.pos_is_ok());
    }

    /// Does or undoes a castling move, a bit tricky in Chess960 where the
    /// origin and destination squares can overlap. On return `to` is the
    /// destination of the king; returns the origin and destination of the rook.
    fn do_castling<const DO: bool>(
        &mut self,
        us: Color,
        from: Square,
        to: &mut Square,
        dirties: Option<&mut Dirties>,
    ) -> (Square, Square) {
        let king_side = *to > from;
        let rfrom = *to; // Castling is encoded as "king captures friendly rook"
        let rto = relative_square(us, if king_side { SQ_F1 } else { SQ_D1 });
        *to = relative_square(us, if king_side { SQ_G1 } else { SQ_C1 });

        let mut dts = None;
        if let Some(d) = dirties {
            debug_assert!(DO);
            d.dirty_piece.to = *to;
            d.dirty_piece.remove_pc = make_piece(us, ROOK);
            d.dirty_piece.add_pc = make_piece(us, ROOK);
            d.dirty_piece.remove_sq = rfrom;
            d.dirty_piece.add_sq = rto;
            dts = Some(&mut d.dirty_threats);
        }

        // Remove both pieces first since squares could overlap in Chess960
        self.remove_piece_d(if DO { from } else { *to }, dts.as_deref_mut());
        self.remove_piece_d(if DO { rfrom } else { rto }, dts.as_deref_mut());
        self.put_piece_d(make_piece(us, KING), if DO { *to } else { from }, dts.as_deref_mut());
        self.put_piece_d(make_piece(us, ROOK), if DO { rto } else { rfrom }, dts);
        (rfrom, rto)
    }

    /// Flips the side to move without executing any move on the board.
    pub fn do_null_move(&mut self) {
        debug_assert!(self.checkers() == 0);

        // C++ copies up to blockersForKing: the copied members plus the key
        // and the checkers, which are zero here since the side is not in check.
        let mut new_st = StateInfo::copied_from(self.st());
        new_st.key = self.st().key;
        new_st.checkers_bb = self.st().checkers_bb;
        self.states.push(new_st);

        let st = self.st_mut();
        if st.ep_square != SQ_NONE {
            st.key ^= ZOBRIST.enpassant[file_of(st.ep_square) as usize];
            st.ep_square = SQ_NONE;
        }
        st.key ^= ZOBRIST.side;
        st.plies_from_null = 0;
        st.captured_piece = NO_PIECE;

        self.side_to_move = not_color(self.side_to_move);

        self.set_extra_bitboards();

        self.st_mut().repetition = 0;

        debug_assert!(self.pos_is_ok());
    }

    pub fn undo_null_move(&mut self) {
        debug_assert!(self.checkers() == 0);
        self.states.pop();
        self.side_to_move = not_color(self.side_to_move);
    }
}
