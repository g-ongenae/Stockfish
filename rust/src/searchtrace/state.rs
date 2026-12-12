//! The digests of the tables a search leaves behind for the next one.

use super::{hex64, TraceDigest};
use crate::history::*;
use crate::tt::*;
use crate::types::*;

/// A digest builder over the 16-bit entries of a table in row-major order,
/// four entries to a little-endian 64-bit word (`digest_i16` in C++, which
/// reads the memory of the table: the port reads the values, so the result
/// does not depend on the byte order).
struct I16Digest {
    d: TraceDigest,
    w: u64,
    n: u32,
}

impl I16Digest {
    fn new() -> I16Digest {
        I16Digest { d: TraceDigest::new(), w: 0, n: 0 }
    }

    #[inline(always)]
    fn add(&mut self, v: i16) {
        self.w |= (v as u16 as u64) << (16 * self.n);
        self.n += 1;
        if self.n == 4 {
            self.d.word(self.w);
            self.w = 0;
            self.n = 0;
        }
    }

    fn value(self) -> u64 {
        debug_assert!(self.n == 0, "a table of 16-bit entries whose size is not a multiple of 8 bytes");
        self.d.value
    }
}

fn digest_entries(entries: impl Iterator<Item = i16>) -> u64 {
    let mut d = I16Digest::new();
    for v in entries {
        d.add(v);
    }
    d.value()
}

fn piece_to_values<const D: i32>(t: &[[AtomicStatsEntry<D>; SQUARE_NB]; PIECE_NB]) -> impl Iterator<Item = i16> + '_ {
    t.iter().flat_map(|row| row.iter().map(|e| e.get()))
}

/// `SearchTracer::state_digests()`: the digests of the tables a search
/// leaves behind, as a JSON object. The low ply history is filled at the
/// start of each search and not cleared between games: it is left out
/// (null) when no search ran.
pub fn state_digests(w: &crate::search::Worker, table: &TranspositionTable, searched: bool) -> String {
    let shared = &*w.shared_history;

    let mut continuation = TraceDigest::new();
    for in_check in [false, true] {
        for capture in [NO_CAPTURES, CAPTURES] {
            let start = ContinuationHistoryBlock::index(in_check, capture, 0, 0);
            let tables = &shared.continuation_history_block.tables()[start..start + CONTINUATION_HISTORY_SIZE];
            continuation.word(digest_entries(tables.iter().flat_map(piece_to_values)));
        }
    }

    let main = digest_entries(w.main_history.iter().flat_map(|r| r.iter().map(|e| e.get())));
    let low_ply = digest_entries(w.low_ply_history.iter().flat_map(|r| r.iter().map(|e| e.get())));
    let capture =
        digest_entries(w.capture_history.iter().flat_map(|a| a.iter().flat_map(|b| b.iter().map(|e| e.get()))));

    let mut pawn = TraceDigest::new();
    for i in 0..shared.pawn_history.get_size() {
        pawn.word(digest_entries(piece_to_values(&shared.pawn_history[i])));
    }

    let mut correction = TraceDigest::new();
    for i in 0..shared.correction_history.get_size() {
        let e = &shared.correction_history[i];
        correction.word(digest_entries(
            e.iter().flat_map(|b| [b.pawn.get(), b.minor.get(), b.non_pawn_white.get(), b.non_pawn_black.get()]),
        ));
    }

    let cch = digest_entries(
        w.continuation_correction_history
            .tables()
            .iter()
            .flat_map(|t| t.iter().flat_map(|r| r.iter().map(|e| e.get()))),
    );

    let mut s = String::new();
    let mut add = |name: &str, value: String, quote: bool| {
        s.push(if s.is_empty() { '{' } else { ',' });
        if quote {
            s += &format!("\"{name}\":\"{value}\"");
        } else {
            s += &format!("\"{name}\":{value}");
        }
    };

    add("main_history", hex64(main), true);
    add("low_ply_history", if searched { hex64(low_ply) } else { "null".to_string() }, searched);
    add("capture_history", hex64(capture), true);
    add("continuation_history", hex64(continuation.value), true);
    add("pawn_history", hex64(pawn.value), true);
    add("correction_history", hex64(correction.value), true);
    add("continuation_correction_history", hex64(cch), true);
    add("ttmove_history", w.tt_move_history.get().to_string(), false);
    add("tt_generation", table.generation().to_string(), false);
    add("tt", hex64(table.trace_digest()), true);
    s + "}"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_of_words_is_fnv1a() {
        let mut d = TraceDigest::new();
        d.bytes(b"a");
        assert_eq!(d.value, 0xaf63dc4c8601ec8c);
        let mut d = I16Digest::new();
        for v in [1i16, -1, 0, 2] {
            d.add(v);
        }
        let mut e = TraceDigest::new();
        e.word(0x0002_0000_FFFF_0001);
        assert_eq!(d.value(), e.value);
    }
}
