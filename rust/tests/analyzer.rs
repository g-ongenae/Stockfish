use std::time::Duration;

use stockfish::analysis::{AnalysisError, Analyzer, Score, SearchLimit};
use stockfish::position::Position;
use stockfish::uci::{move_to_string, START_FEN};

#[test]
fn rejects_incompatible_network() {
    let executable = std::env::current_exe().unwrap();
    assert!(matches!(Analyzer::new(executable), Err(AnalysisError::Network { .. })));
}

#[test]
#[ignore = "requires STOCKFISH_TEST_NET to point to a compatible NNUE file"]
fn analyze_with_nnue() {
    let path = std::env::var_os("STOCKFISH_TEST_NET").expect("set STOCKFISH_TEST_NET");
    let mut analyzer = Analyzer::new(path).unwrap();

    assert!(matches!(analyzer.analyze(START_FEN, SearchLimit::Depth(0)), Err(AnalysisError::InvalidLimit(_))));
    assert!(matches!(analyzer.analyze("invalid", SearchLimit::Depth(1)), Err(AnalysisError::Position(_))));
    assert!(matches!(
        analyzer.analyze_game(START_FEN, &["e2e5"], false, SearchLimit::Depth(1)),
        Err(AnalysisError::Position(_))
    ));
    assert!(matches!(
        analyzer.analyze_position(&Position::new(), SearchLimit::Depth(1)),
        Err(AnalysisError::Position(_))
    ));

    let game = analyzer.analyze_game(START_FEN, &["e2e4"], false, SearchLimit::Depth(4)).unwrap();
    assert_eq!(game.principal_variation.first().copied(), game.best_move);
    assert_eq!(game.depth, 4);
    assert!(game.nodes > 0);

    let terminal = analyzer.analyze("7k/6Q1/6K1/8/8/8/8/8 b - - 0 1", SearchLimit::Depth(1)).unwrap();
    assert_eq!(terminal.best_move, None);
    assert!(terminal.principal_variation.is_empty());
    assert_eq!(terminal.score, Score::Mate { plies: 0 });
    assert_eq!(terminal.nodes, 0);

    let mut chess960 = Position::new();
    chess960.set(b"4k3/8/8/8/8/8/8/RK5R w AH - 0 1", true).unwrap();
    let result = analyzer.analyze_position(&chess960, SearchLimit::Nodes(1)).unwrap();
    assert_eq!(result.principal_variation.first().copied(), result.best_move);

    analyzer.clear();
    let timed = analyzer.analyze(START_FEN, SearchLimit::Time(Duration::from_millis(10))).unwrap();
    assert_eq!(timed.principal_variation.first().copied(), timed.best_move);
    assert_ne!(move_to_string(timed.best_move.unwrap(), false), "(none)");
}
