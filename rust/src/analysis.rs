//! Blocking, in-process analysis with a reusable engine and NNUE network.

use std::fmt;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::engine::Engine;
use crate::nnue::Network;
use crate::position::{Position, PositionSetError};
use crate::search::{LimitsType, UpdateContext};
use crate::timeman::now;
use crate::types::{BLACK, KING, MAX_PLY, WHITE};
use crate::uci::to_move;

pub use crate::score::Score;
pub use crate::types::Move;

/// Node and time limits are approximate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchLimit {
    /// Search depth in plies, positive and below the engine's maximum ply.
    Depth(u16),
    /// Positive node budget.
    Nodes(u64),
    /// Wall time budget of at least one millisecond.
    Time(Duration),
}

impl SearchLimit {
    fn limits(self) -> Result<LimitsType, AnalysisError> {
        let mut limits = LimitsType::default();
        match self {
            Self::Depth(depth) if (1..MAX_PLY).contains(&(depth as usize)) => limits.depth = i32::from(depth),
            Self::Nodes(nodes) if nodes > 0 => limits.nodes = nodes,
            Self::Time(time) => {
                limits.movetime = i64::try_from(time.as_millis())
                    .ok()
                    .filter(|&ms| ms > 0)
                    .ok_or(AnalysisError::InvalidLimit(self))?;
            }
            _ => return Err(AnalysisError::InvalidLimit(self)),
        }
        Ok(limits)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScoreBound {
    Exact,
    Lower,
    Upper,
}

/// The search result from the root side to move's perspective.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Analysis {
    /// No move is available in checkmate or stalemate.
    pub best_move: Option<Move>,
    /// The reported best line. Castling uses the engine's king-to-rook encoding.
    pub principal_variation: Vec<Move>,
    pub score: Score,
    pub score_bound: ScoreBound,
    pub depth: i32,
    pub selective_depth: i32,
    pub nodes: u64,
    pub elapsed: Duration,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum AnalysisError {
    Network { path: PathBuf, source: io::Error },
    Setup(io::Error),
    Position(PositionSetError),
    InvalidLimit(SearchLimit),
    NoResult,
}

impl fmt::Display for AnalysisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network { path, source } => write!(f, "cannot load NNUE {}: {source}", path.display()),
            Self::Setup(error) => write!(f, "cannot start analysis engine: {error}"),
            Self::Position(error) => write!(f, "invalid position: {}", String::from_utf8_lossy(error.what())),
            Self::InvalidLimit(limit) => write!(f, "invalid search limit: {limit:?}"),
            Self::NoResult => f.write_str("search finished without a usable result"),
        }
    }
}

impl std::error::Error for AnalysisError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Network { source, .. } | Self::Setup(source) => Some(source),
            _ => None,
        }
    }
}

#[derive(Default)]
struct SearchOutput {
    report: Option<(Analysis, String)>,
    best_move: Option<String>,
}

/// Reuses one search thread, a 16 MiB hash table and an explicitly loaded NNUE network.
pub struct Analyzer {
    engine: Engine,
    output: Arc<Mutex<SearchOutput>>,
}

impl Analyzer {
    /// Loads a compatible NNUE file. A missing or invalid file returns an error.
    pub fn new(network_path: impl AsRef<Path>) -> Result<Self, AnalysisError> {
        let path = network_path.as_ref();
        let error = |source| AnalysisError::Network { path: path.to_path_buf(), source };
        let file = File::open(path).map_err(error)?;
        let network = Network::load(BufReader::with_capacity(1 << 16, file))
            .ok_or_else(|| error(io::Error::new(io::ErrorKind::InvalidData, "invalid or incompatible NNUE")))?;

        crate::attacks::init();
        let mut engine = Engine::with_analysis_network(network).map_err(AnalysisError::Setup)?;
        let output = Arc::new(Mutex::new(SearchOutput::default()));
        let no_moves = output.clone();
        let full = output.clone();
        let best = output.clone();
        engine.set_update_context(UpdateContext {
            on_update_no_moves: Box::new(move |info| {
                let analysis = Analysis {
                    best_move: None,
                    principal_variation: Vec::new(),
                    score: info.score,
                    score_bound: ScoreBound::Exact,
                    depth: info.depth,
                    selective_depth: 0,
                    nodes: 0,
                    elapsed: Duration::ZERO,
                };
                no_moves.lock().unwrap().report = Some((analysis, String::new()));
            }),
            on_update_full: Box::new(move |info| {
                let analysis = Analysis {
                    best_move: None,
                    principal_variation: Vec::new(),
                    score: info.score,
                    score_bound: match info.bound {
                        "lowerbound" => ScoreBound::Lower,
                        "upperbound" => ScoreBound::Upper,
                        _ => ScoreBound::Exact,
                    },
                    depth: info.depth,
                    selective_depth: info.sel_depth,
                    nodes: info.nodes,
                    elapsed: Duration::from_millis(info.time_ms),
                };
                full.lock().unwrap().report = Some((analysis, info.pv.to_owned()));
            }),
            on_iter: Box::new(|_| {}),
            on_bestmove: Box::new(move |mv, _| best.lock().unwrap().best_move = Some(mv.to_owned())),
            on_start: Box::new(|| {}),
        });
        Ok(Self { engine, output })
    }

    /// Analyze a standard chess FEN. Use `analyze_game` to supply repetition history.
    pub fn analyze(&mut self, fen: &str, limit: SearchLimit) -> Result<Analysis, AnalysisError> {
        self.analyze_game(fen, &[], false, limit)
    }

    /// Analyze after applying legal UCI moves to a starting FEN.
    pub fn analyze_game(
        &mut self,
        fen: &str,
        moves: &[&str],
        chess960: bool,
        limit: SearchLimit,
    ) -> Result<Analysis, AnalysisError> {
        let limits = limit.limits()?;
        let moves: Vec<_> = moves.iter().map(|mv| mv.as_bytes()).collect();
        self.engine.setoption("UCI_Chess960", if chess960 { "true" } else { "false" });
        self.engine.set_position(fen.as_bytes(), &moves).map_err(AnalysisError::Position)?;
        self.search(limits)
    }

    /// Analyze an existing position, preserving its variant and repetition history.
    pub fn analyze_position(&mut self, position: &Position, limit: SearchLimit) -> Result<Analysis, AnalysisError> {
        let limits = limit.limits()?;
        if position.count(WHITE, KING) != 1 || position.count(BLACK, KING) != 1 {
            return Err(AnalysisError::Position(PositionSetError(b"each side must have one king".to_vec())));
        }
        self.engine.pos = position.clone();
        self.search(limits)
    }

    /// Clear search history and the hash table before starting an unrelated game.
    pub fn clear(&mut self) {
        self.engine.search_clear();
    }

    fn search(&mut self, mut limits: LimitsType) -> Result<Analysis, AnalysisError> {
        *self.output.lock().unwrap() = SearchOutput::default();
        limits.start_time = now();
        self.engine.go(limits);
        self.engine.wait_for_search_finished();

        let SearchOutput { report, best_move } = std::mem::take(&mut *self.output.lock().unwrap());
        let (mut analysis, pv) = report.ok_or(AnalysisError::NoResult)?;
        let best_move = best_move.ok_or(AnalysisError::NoResult)?;
        if best_move != "(none)" {
            analysis.best_move = Some(parse_move(&self.engine.pos, &best_move)?);
        }

        let mut pos = self.engine.pos.clone();
        for token in pv.split_ascii_whitespace() {
            let mv = parse_move(&pos, token)?;
            analysis.principal_variation.push(mv);
            pos.do_move(mv);
        }
        Ok(analysis)
    }
}

fn parse_move(pos: &Position, token: &str) -> Result<Move, AnalysisError> {
    let mv = to_move(pos, token.as_bytes());
    if mv == Move::none() {
        Err(AnalysisError::NoResult)
    } else {
        Ok(mv)
    }
}
