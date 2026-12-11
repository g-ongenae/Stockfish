//! `Engine::search_trace()`: the `searchtrace` command of the fork (see
//! `searchtrace.rs` and the README of `tests/differential`).

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::{Arc, Mutex};

use super::Engine;
use crate::search::*;
use crate::searchtrace::{self, json_string, parse_session, trim, SearchTraceWindow, SearchTracer};
use crate::sync_println;
use crate::timeman::now;
use crate::uci;

impl Engine {
    /// `Engine::search_trace()`: runs the sessions of a file with the trace
    /// (see `searchtrace.rs` and the README of `tests/differential`). Returns
    /// false if the file cannot be read.
    pub fn search_trace(&mut self, file: &[u8], window: SearchTraceWindow) -> bool {
        let Ok(f) = File::open(uci::path_from_bytes(file)) else { return false };
        let mut input = BufReader::new(f);

        self.verify_network();

        // The options the trace depends on, fixed to a deterministic search
        for (name, value) in [
            ("Threads", "1"),
            ("Hash", "2"),
            ("MultiPV", "1"),
            ("Skill Level", "20"),
            ("UCI_LimitStrength", "false"),
            ("UCI_ShowWDL", "false"),
            ("SyzygyPath", "<empty>"),
            ("nodestime", "0"),
            ("Ponder", "false"),
        ] {
            if let Some(info) = self.setoption(name, value) {
                uci::print_info_string(&info);
            }
        }

        let chess960 = self.chess960();
        let mut tracer = Box::new(SearchTracer::new(chess960, searchtrace::CHECKPOINT_INTERVAL));
        if window.counts {
            tracer.count_kinds();
        }

        #[derive(Default)]
        struct Collected {
            infos: Vec<String>,
            bestmove: String,
            ponder: String,
        }
        let collected = Arc::new(Mutex::new(Collected::default()));

        let saved_context = self.update_context.clone();
        let (c1, c2, c3) = (collected.clone(), collected.clone(), collected.clone());
        self.set_update_context(UpdateContext {
            on_update_no_moves: Box::new(move |i: &InfoShort| {
                c1.lock().unwrap().infos.push(format!("depth {} score {}", i.depth, uci::format_score(&i.score)));
            }),
            on_update_full: Box::new(move |i: &InfoFull| {
                let mut s = format!(
                    "depth {} seldepth {} multipv {} score {}",
                    i.depth,
                    i.sel_depth,
                    i.multi_pv,
                    uci::format_score(&i.score)
                );
                if !i.bound.is_empty() {
                    s.push(' ');
                    s += i.bound;
                }
                s += &format!(" nodes {} hashfull {} tbhits {} pv {}", i.nodes, i.hashfull, i.tb_hits, i.pv);
                c2.lock().unwrap().infos.push(s);
            }),
            on_iter: Box::new(|_| {}),
            on_bestmove: Box::new(move |bm: &str, p: &str| {
                let mut c = c3.lock().unwrap();
                c.bestmove = bm.to_string();
                c.ponder = p.to_string();
            }),
            on_start: Box::new(|| {}),
        });

        let mut line = Vec::new();
        let mut session = 0;
        let mut read_error = false;

        loop {
            line.clear();
            match input.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => {
                    read_error = true;
                    break;
                }
            }
            let l = trim(&line).to_vec();
            if l.is_empty() || l[0] == b'#' {
                continue;
            }
            session += 1;

            let mut commands = Vec::new();
            if let Some(error) = parse_session(&l, &mut commands) {
                sync_println!(
                    "{{\"session\":{session},\"error\":{},\"input\":{}}}",
                    json_string(error.as_bytes()),
                    json_string(&l)
                );
                continue;
            }

            // Each session starts from a cleared state, as after 'ucinewgame'
            self.search_clear();

            let mut search = 0;
            for cmd in &commands {
                if !cmd.is_go {
                    let moves: Vec<&[u8]> = cmd.moves.iter().map(|m| m.as_slice()).collect();
                    if let Err(e) = self.set_position(&cmd.fen, &moves) {
                        sync_println!(
                            "{{\"session\":{session},\"search\":{},\"error\":{},\"input\":{}}}",
                            search + 1,
                            json_string(e.what()),
                            json_string(&cmd.text)
                        );
                        break;
                    }
                    continue;
                }

                search += 1;
                *collected.lock().unwrap() = Collected::default();

                tracer.begin_search();
                if search == window.search || window.search == -1 {
                    tracer.set_window(window.from, window.to, true);
                } else {
                    tracer.set_window(0, 0, false);
                }

                let root_fen = self.pos.fen();
                let limits =
                    LimitsType { depth: cmd.depth, nodes: cmd.nodes, start_time: now(), ..LimitsType::default() };

                self.network();
                self.threads.main_worker().tracer = Some(tracer);
                let options = self.search_options();
                self.threads.start_thinking(&self.pos, limits, options, true);
                self.wait_for_search_finished();
                tracer = self.threads.main_worker().tracer.take().unwrap();

                let c = collected.lock().unwrap();
                let mut r = format!(
                    "{{\"session\":{session},\"search\":{search},\"fen\":{},\"go\":{},\"info\":[",
                    json_string(root_fen.as_bytes()),
                    json_string(&cmd.text)
                );
                for (i, info) in c.infos.iter().enumerate() {
                    if i > 0 {
                        r.push(',');
                    }
                    r += &json_string(info.as_bytes());
                }
                r += &format!(
                    "],\"bestmove\":{},\"ponder\":{},\"nodes\":{},\"iterations\":[",
                    json_string(c.bestmove.as_bytes()),
                    if c.ponder.is_empty() { "null".to_string() } else { json_string(c.ponder.as_bytes()) },
                    self.threads.nodes_searched()
                );
                for (i, it) in tracer.iterations.iter().enumerate() {
                    let pv = it.pv.iter().map(|&m| uci::move_to_string(m, chess960)).collect::<Vec<_>>().join(" ");
                    if i > 0 {
                        r.push(',');
                    }
                    r += &format!(
                        "{{\"depth\":{},\"completed\":{},\"score\":{},\"uci_score\":{},\"bound\":\"{}\",\"seldepth\":{},\"nodes\":{},\"pv\":{}}}",
                        it.depth,
                        it.completed,
                        it.score,
                        it.uci_score,
                        it.bound,
                        it.sel_depth,
                        it.nodes,
                        json_string(pv.as_bytes())
                    );
                }
                let tt = self.tt.clone();
                let state = searchtrace::state_digests(&self.threads.main_worker(), &tt, tracer.events() > 0);
                r += &format!(
                    "],\"state\":{state},\"events\":{},\"digest\":\"{:016X}\",\"checkpoints\":[",
                    tracer.events(),
                    tracer.digest()
                );
                for (i, cp) in tracer.checkpoints().iter().enumerate() {
                    if i > 0 {
                        r.push(',');
                    }
                    r += &format!("\"{cp:016X}\"");
                }
                r += "]}";
                sync_println!("{r}");
            }
        }

        self.set_update_context_arc(saved_context);

        if window.counts {
            let counts = tracer
                .kinds()
                .iter()
                .map(|(k, n)| format!("{}:{n}", json_string(k.as_bytes())))
                .collect::<Vec<_>>()
                .join(",");
            sync_println!("{{\"counts\":{{{counts}}}}}");
        }

        // A read error must not pass for the end of the file
        !read_error
    }
}
