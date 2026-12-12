#!/usr/bin/env python3
"""Play a paced, color-swapped match and record search and move quality data."""

import argparse
import csv
import json
import math
import os
from collections import Counter
from contextlib import ExitStack
from pathlib import Path
from random import Random
from statistics import mean, median
from time import perf_counter, sleep

import chess
import chess.engine
import chess.pgn

from play_games import S, openings

MOVE_FIELDS = (
    "game", "start", "ply", "color", "engine", "move", "wall_ms", "search_ms",
    "depth", "nodes", "nps", "score", "judge_best_move", "judge_best_score",
    "judge_played_score", "judge_cp_loss",
)


def schedule(games, plies, seed):
    pairs = games // 2
    unique = {}
    for moves in openings(plies):
        if len(moves) != plies:
            continue
        board = chess.Board()
        for move in moves:
            board.push_uci(move)
        if not board.is_game_over():
            unique.setdefault(board.epd(), moves)
    if pairs // 2 > len(unique):
        raise ValueError(f"Only {len(unique)} distinct {plies}-ply openings are available")
    varied = iter(Random(seed).sample(list(unique.values()), pairs // 2))
    for pair in range(pairs):
        opening = next(varied) if pair % 2 else []
        first_rust_white = pair % 4 < 2
        yield opening, first_rust_white
        yield opening, not first_rust_white


def start_engine(stack, executable, hash_mb):
    engine = stack.enter_context(chess.engine.SimpleEngine.popen_uci(str(executable)))
    engine.configure({"Threads": 1, "Hash": hash_mb})
    engine.ping()
    return engine


def judge_move(judge, board, move, limit):
    # Reset the judge's search state for each sample, including the forced search.
    best = judge.analyse(board, limit, game=object())
    best_move = best["pv"][0]
    played = best if best_move == move else judge.analyse(
        board, limit, game=object(), root_moves=[move],
    )
    best_score = best["score"].pov(board.turn)
    played_score = played["score"].pov(board.turn)
    best_cp, played_cp = best_score.score(), played_score.score()
    loss = max(0, best_cp - played_cp) if best_cp is not None and played_cp is not None else None
    return {
        "judge_best_move": best_move.uci(),
        "judge_best_score": str(best_score),
        "judge_played_score": str(played_score),
        "judge_cp_loss": loss,
    }


def play(engines, judge, game_number, opening, rust_white, args):
    board = chess.Board()
    for move in opening:
        board.push_uci(move)
    names = ("Rust", "C++") if rust_white else ("C++", "Rust")
    sides = dict(zip((chess.WHITE, chess.BLACK), names))
    start = "varied" if opening else "standard"
    limit = chess.engine.Limit(time=args.move_ms / 1000)
    judge_limit = chess.engine.Limit(nodes=args.judge_nodes)
    records = []
    outcome = board.outcome(claim_draw=True)
    while outcome is None and len(records) < args.max_plies:
        name = sides[board.turn]
        t0 = perf_counter()
        result = engines[name].play(board, limit, game=game_number, info=chess.engine.INFO_ALL)
        wall_ms = (perf_counter() - t0) * 1000
        if result.move not in board.legal_moves:
            raise ValueError(f"Game {game_number}, ply {board.ply() + 1}: {name} played {result.move}")
        info = result.info
        records.append({
            "game": game_number,
            "start": start,
            "ply": board.ply() + 1,
            "color": "white" if board.turn else "black",
            "engine": name,
            "move": result.move.uci(),
            "wall_ms": round(wall_ms, 3),
            "search_ms": round(info["time"] * 1000),
            "depth": info["depth"],
            "nodes": info["nodes"],
            "nps": info["nps"],
            "score": str(info["score"].pov(board.turn)),
            **judge_move(judge, board, result.move, judge_limit),
        })
        board.push(result.move)
        outcome = board.outcome(claim_draw=True)
        if outcome is None and len(records) < args.max_plies:
            sleep(args.move_delay)
    result = outcome.result() if outcome else "*"
    reason = outcome.termination.name.lower() if outcome else "ply limit"
    game = chess.pgn.Game.from_board(board)
    game.headers.update({
        "Event": "Stockfish C++ vs Rust", "Round": str(game_number),
        "White": names[0], "Black": names[1], "Result": result,
        "Termination": reason, "StartType": start, "OpeningPlies": str(len(opening)),
    })
    return game, records, result, reason


def summarize(results, records):
    return {
        "results_by_rust_color": results,
        "moves": {
            name: {
                "count": len(data["nodes"]),
                "nodes_per_second": round(1000 * sum(data["nodes"]) / sum(data["search_ms"])),
                "median_wall_ms": round(median(data["wall_ms"]), 3),
                "median_depth": median(data["depth"]),
                "judge_mean_cp_loss": round(mean(data["judge_cp_loss"]), 2)
                if data["judge_cp_loss"] else None,
                "judge_cp_samples": len(data["judge_cp_loss"]),
                "judge_best_move_pct": round(
                    100 * sum(data["judge_match"]) / len(data["judge_match"]), 2,
                ),
            }
            for name, data in records.items()
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True, help="new directory for match results")
    parser.add_argument("--games", type=int, default=200, help="a positive multiple of four")
    parser.add_argument("--move-ms", type=int, default=25, help="search budget per turn (ms)")
    parser.add_argument("--move-delay", type=float, default=0.025, help="seconds between turns")
    parser.add_argument("--game-delay", type=float, default=0.5, help="seconds between games")
    parser.add_argument("--opening-plies", type=int, default=8)
    parser.add_argument("--max-plies", type=int, default=400, help="searched plies per game")
    parser.add_argument("--seed", type=int, default=43)
    parser.add_argument("--judge-nodes", type=int, default=3000)
    args = parser.parse_args()
    if args.games < 4 or args.games % 4:
        parser.error("--games must be a positive multiple of four")
    if min(args.move_ms, args.opening_plies, args.max_plies, args.judge_nodes) < 1:
        parser.error("search budget, opening plies, max plies and judge nodes must be positive")
    if any(not math.isfinite(delay) or delay < 0 for delay in (args.move_delay, args.game_delay)):
        parser.error("delays must be finite and nonnegative")
    if not os.environ.get("EXE"):
        parser.error("EXE must name the Rust engine")
    exe = Path(os.environ["EXE"]).resolve()
    ref = Path(os.environ.get("REF", Path(S) / "oracle" / "stockfish")).resolve()
    try:
        games = list(schedule(args.games, args.opening_plies, args.seed))
        args.output.mkdir()
    except (OSError, ValueError) as error:
        parser.error(str(error))

    results = {
        start: {color: Counter() for color in ("white", "black")}
        for start in ("standard", "varied")
    }
    stats = {
        name: {key: [] for key in ("nodes", "search_ms", "wall_ms", "depth", "judge_cp_loss",
                                  "judge_match")}
        for name in ("Rust", "C++")
    }
    with ExitStack() as stack:
        engines = {"Rust": start_engine(stack, exe, 16), "C++": start_engine(stack, ref, 16)}
        judge = start_engine(stack, ref, 4)
        metadata = {k: v for k, v in vars(args).items() if k != "output"}
        metadata["engines"] = {"Rust": engines["Rust"].id, "C++": engines["C++"].id}
        print(json.dumps(metadata), flush=True)
        pgn = stack.enter_context((args.output / "games.pgn").open("w", encoding="utf-8"))
        csv_file = stack.enter_context((args.output / "moves.csv").open("w", encoding="utf-8", newline=""))
        writer = csv.DictWriter(csv_file, fieldnames=MOVE_FIELDS)
        writer.writeheader()
        for number, (opening, rust_white) in enumerate(games, start=1):
            if number > 1:
                sleep(args.game_delay)
            game, records, result, reason = play(engines, judge, number, opening, rust_white, args)
            print(game, file=pgn, end="\n\n")
            writer.writerows(records)
            pgn.flush()
            csv_file.flush()
            for record in records:
                data = stats[record["engine"]]
                for key in ("nodes", "search_ms", "wall_ms", "depth", "judge_cp_loss"):
                    if record[key] is not None:
                        data[key].append(record[key])
                data["judge_match"].append(record["move"] == record["judge_best_move"])
            start = game.headers["StartType"]
            color = "white" if rust_white else "black"
            results[start][color][result] += 1
            print(f"Game {number}/{len(games)}  {start}  Rust {color}  "
                  f"{result}  {reason}  {len(records)} searched plies", flush=True)
    summary = json.dumps({**metadata, **summarize(results, stats)}, indent=2)
    (args.output / "summary.json").write_text(summary + "\n", encoding="utf-8")
    print(summary)


if __name__ == "__main__":
    main()
