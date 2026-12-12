//! The output of a search: the score formatting (`to_cp`, `wdl`,
//! `format_score`) and the UCI callbacks that print the `info` and
//! `bestmove` lines.

use super::is_c_space;
use crate::position::Position;
use crate::score::Score;
use crate::search::{InfoFull, InfoIteration, InfoShort};
use crate::sync_println;
use crate::types::*;

/// `win_rate_params()`: the parameters of the win rate model for the
/// material of a position.
///
/// The doubles here reach the output (`score cp` through `to_cp`, `wdl`
/// through `win_rate_model`). They are computed as C++ does, in the same
/// order, which x86-64 evaluates in IEEE doubles on both sides (Rust never
/// fuses operations; the C++ builds have no FMA). On targets that compute
/// with more precision (x87) or another `exp`, the results stay the same
/// because no input comes near a rounding boundary: over every material
/// count and every value, `100 * v / a` stays 3.1e-7 away from a half
/// integer and `0.5 + 1000 / (1 + exp(...))` 2.5e-6 away from an integer,
/// far beyond any error of a double computation. The tests
/// `to_cp_is_far_from_rounding_boundaries` and
/// `win_rate_is_far_from_rounding_boundaries` check this on each target.
fn win_rate_params(pos: &Position) -> (f64, f64) {
    let material = pos.count_both(PAWN)
        + 3 * pos.count_both(KNIGHT)
        + 3 * pos.count_both(BISHOP)
        + 5 * pos.count_both(ROOK)
        + 9 * pos.count_both(QUEEN);
    win_rate_params_of(material)
}

fn win_rate_params_of(material: i32) -> (f64, f64) {
    // The fitted model only uses data for material counts in [17, 78], and is
    // anchored at count 58.
    let m = material.clamp(17, 78) as f64 / 58.0;

    // Return a = p_a(material) and b = p_b(material), see
    // github.com/official-stockfish/WDL_model
    const AS: [f64; 4] = [-142.72052667, 372.35176398, -340.71073572, 415.23490212];
    const BS: [f64; 4] = [5.93832785, 15.61267078, -30.57816876, 69.63866711];

    let a = (((AS[0] * m + AS[1]) * m + AS[2]) * m) + AS[3];
    let b = (((BS[0] * m + BS[1]) * m + BS[2]) * m) + BS[3];

    (a, b)
}

/// The win rate model is 1 / (1 + exp((a - eval) / b)), where a =
/// p_a(material) and b = p_b(material). It fits the LTC fishtest statistics
/// rather accurately. Returns the win rate in per mille units, rounded to
/// the nearest integer.
fn win_rate_model_of(v: Value, a: f64, b: f64) -> i32 {
    (0.5 + 1000.0 / (1.0 + ((a - v as f64) / b).exp())) as i32
}

/// `to_cp()`: turns a Value to an integer centipawn number, without
/// treatment of mate and similar special scores.
pub fn to_cp(v: Value, pos: &Position) -> i32 {
    // In general, the score can be defined via the WDL as
    // (log(1/L - 1) - log(1/W - 1)) / (log(1/L - 1) + log(1/W - 1)).
    // Based on our win_rate_model, this simply yields v / a.
    let (a, _) = win_rate_params(pos);
    to_cp_of(v, a)
}

/// `int(std::round(100 * int(v) / a))`: `round` goes half away from zero, as
/// Rust's does.
fn to_cp_of(v: Value, a: f64) -> i32 {
    ((100 * v) as f64 / a).round() as i32
}

/// `wdl()`: the "wdl W D L" of the `info` lines with `UCI_ShowWDL`.
pub fn wdl(v: Value, pos: &Position) -> String {
    let (a, b) = win_rate_params(pos);
    let wdl_w = win_rate_model_of(v, a, b);
    let wdl_l = win_rate_model_of(-v, a, b);
    let wdl_d = 1000 - wdl_w - wdl_l;
    format!("{wdl_w} {wdl_d} {wdl_l}")
}

/// `format_score()`.
pub fn format_score(s: &Score) -> String {
    const TB_CP: i32 = 20000;
    match *s {
        Score::Mate { plies } => {
            let m = (if plies > 0 { plies + 1 } else { plies }) / 2;
            format!("mate {m}")
        }
        Score::Tablebase { plies, win } => format!("cp {}", (if win { TB_CP } else { -TB_CP }) - plies),
        Score::InternalUnits { value } => format!("cp {value}"),
    }
}

/// `print_info_string()`: each line that is not blank as an `info string`.
pub fn print_info_string(s: &str) {
    let mut out = String::new();
    for line in s.split('\n') {
        if !line.bytes().all(is_c_space) {
            out += "info string ";
            out += line;
            out.push('\n');
        }
    }
    if !out.is_empty() {
        crate::io::write_out(out.as_bytes());
    }
}

pub fn on_update_no_moves(info: &InfoShort) {
    sync_println!("info depth {} score {}", info.depth, format_score(&info.score));
}

pub fn on_update_full(info: &InfoFull) {
    let mut s = format!(
        "info depth {} seldepth {} multipv {} score {}",
        info.depth,
        info.sel_depth,
        info.multi_pv,
        format_score(&info.score)
    );

    if !info.bound.is_empty() {
        s.push(' ');
        s += info.bound;
    }

    // The wdl is computed only when UCI_ShowWDL is set
    if !info.wdl.is_empty() {
        s += " wdl ";
        s += info.wdl;
    }

    s += &format!(
        " nodes {} nps {} hashfull {} tbhits {} time {} pv {}",
        info.nodes, info.nps, info.hashfull, info.tb_hits, info.time_ms, info.pv
    );

    sync_println!("{s}");
}

pub fn on_iter(info: &InfoIteration) {
    sync_println!("info depth {} currmove {} currmovenumber {}", info.depth, info.currmove, info.currmovenumber);
}

pub fn on_bestmove(bestmove: &str, ponder: &str) {
    if ponder.is_empty() {
        sync_println!("bestmove {bestmove}");
    } else {
        sync_println!("bestmove {bestmove} ponder {ponder}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every value `to_cp` can get (not decisive) for every material count:
    /// the quotient is far enough from a half integer that this target's
    /// doubles round it as IEEE doubles on x86-64 do (see win_rate_params).
    #[test]
    fn to_cp_is_far_from_rounding_boundaries() {
        let mut min = f64::MAX;
        for material in 17..=78 {
            let (a, _) = win_rate_params_of(material);
            for v in -(VALUE_TB_WIN_IN_MAX_PLY - 1)..VALUE_TB_WIN_IN_MAX_PLY {
                let q = (100 * v) as f64 / a;
                let d = (q - (q.floor() + 0.5)).abs();
                min = min.min(d);
            }
        }
        assert!(min > 3.0e-7, "{min}");
        // (material, internal value, cp) as the C++ binary prints them, from
        // the golden file of the trace sample
        for (material, v, cp) in
            [(78, -35, -12), (70, -150, -51), (58, 853, 280), (40, -2313, -745), (17, -3100, -902), (10, 2613, 760)]
        {
            let (a, _) = win_rate_params_of(material);
            assert_eq!(to_cp_of(v, a), cp, "material {material}, value {v}");
        }
    }

    /// The same for the win rate of `wdl`, over every value a score can
    /// take.
    #[test]
    fn win_rate_is_far_from_rounding_boundaries() {
        let mut min = f64::MAX;
        for material in 17..=78 {
            let (a, b) = win_rate_params_of(material);
            for v in -VALUE_INFINITE..=VALUE_INFINITE {
                let x = 0.5 + 1000.0 / (1.0 + ((a - v as f64) / b).exp());
                min = min.min((x - x.round()).abs());
            }
        }
        assert!(min > 2.0e-6, "{min}");
    }
}
