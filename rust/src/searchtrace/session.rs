//! The sessions of the 'searchtrace' command: their parsing, and the JSON
//! strings of its records.

use crate::types::*;

pub fn json_string(s: &[u8]) -> String {
    let mut r = Vec::with_capacity(s.len() + 2);
    r.push(b'"');
    for &c in s {
        if c == b'"' || c == b'\\' {
            r.push(b'\\');
        }
        if c < 0x20 {
            r.push(b' ');
        } else {
            r.push(c);
        }
    }
    r.push(b'"');
    String::from_utf8_lossy(&r).into_owned()
}

pub fn trim(s: &[u8]) -> &[u8] {
    let is_ws = |c: &u8| matches!(c, b' ' | b'\t' | b'\r' | b'\n');
    let b = match s.iter().position(|c| !is_ws(c)) {
        Some(b) => b,
        None => return &s[..0],
    };
    let e = s.iter().rposition(|c| !is_ws(c)).unwrap();
    &s[b..=e]
}

/// One command of a session: a position to set up, or a search to run.
pub struct TraceCommand {
    pub is_go: bool,
    pub fen: Vec<u8>,
    pub moves: Vec<Vec<u8>>,
    pub depth: i32,
    pub nodes: u64,
    pub text: Vec<u8>,
}

/// `is >> n` of an `i64` on a whole token as `std::istringstream` reads it:
/// an optional sign and digits; the rest of the token would be read as the
/// next token, which the callers below reject anyway.
fn parse_i64_prefix(t: &[u8]) -> Option<(i64, &[u8])> {
    let sign_len = (t.first() == Some(&b'+') || t.first() == Some(&b'-')) as usize;
    let digits = t[sign_len..].iter().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let end = sign_len + digits;
    let v: i64 = std::str::from_utf8(&t[..end]).ok()?.parse().ok()?;
    Some((v, &t[end..]))
}

fn tokens(s: &[u8]) -> Vec<&[u8]> {
    s.split(|c| matches!(c, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r')).filter(|t| !t.is_empty()).collect()
}

/// Parses a session, "position ... ; go depth 5 ; position ... ; go nodes
/// 1000", returns an error message, or none.
pub fn parse_session(line: &[u8], commands: &mut Vec<TraceCommand>) -> Option<String> {
    let mut has_position = false;

    // std::getline(all, part, ';'): a trailing ';' gives no empty last part
    let mut parts: Vec<&[u8]> = line.split(|&c| c == b';').collect();
    if parts.len() > 1 && parts.last().is_some_and(|p| p.is_empty()) {
        parts.pop();
    }

    for part in parts {
        let mut toks = tokens(part).into_iter().peekable();
        let mut cmd = TraceCommand {
            is_go: false,
            fen: Vec::new(),
            moves: Vec::new(),
            depth: 0,
            nodes: 0,
            text: trim(part).to_vec(),
        };

        let Some(token) = toks.next() else {
            return Some("Empty command".into());
        };

        if token == b"position" {
            cmd.is_go = false;
            let mut tok = toks.next();
            // `is >> token` keeps the old token when it fails
            let mut last = tok.unwrap_or(b"position");
            let mut failed = tok.is_none();
            if tok == Some(b"startpos") {
                cmd.fen = crate::uci::START_FEN.as_bytes().to_vec();
                tok = toks.next();
                failed = tok.is_none();
                if let Some(t) = tok {
                    last = t;
                }
            } else if tok == Some(b"fen") {
                loop {
                    match toks.next() {
                        Some(t) => {
                            last = t;
                            if t == b"moves" {
                                break;
                            }
                            cmd.fen.extend_from_slice(t);
                            cmd.fen.push(b' ');
                        }
                        None => {
                            failed = true;
                            break;
                        }
                    }
                }
            } else {
                return Some("Expected startpos or fen after position".into());
            }

            if !failed && last != b"moves" {
                return Some("Expected moves after the position".into());
            }

            for t in toks {
                cmd.moves.push(t.to_vec());
            }
            has_position = true;
        } else if token == b"go" {
            if !has_position {
                return Some("go before any position".into());
            }
            cmd.is_go = true;
            const ONLY: &str = "Only 'go depth N' and 'go nodes N' are allowed";
            while let Some(t) = toks.next() {
                if t != b"depth" && t != b"nodes" {
                    return Some(ONLY.into());
                }
                let n = match toks.next().and_then(parse_i64_prefix) {
                    Some((n, rest)) if n > 0 => {
                        if !rest.is_empty() {
                            // the rest would be read as the next token, which
                            // is neither "depth" nor "nodes"
                            return Some(ONLY.into());
                        }
                        n
                    }
                    _ => return Some(ONLY.into()),
                };
                if t == b"depth" {
                    cmd.depth = n.min(MAX_PLY as i64) as i32;
                } else {
                    cmd.nodes = n as u64;
                }
            }
            if cmd.depth == 0 && cmd.nodes == 0 {
                return Some("go needs a depth or a nodes limit".into());
            }

            // The limits as given back in the records, in a fixed form
            let mut text = String::new();
            if cmd.depth != 0 {
                text = format!("depth {}", cmd.depth);
            }
            if cmd.nodes != 0 {
                if !text.is_empty() {
                    text.push(' ');
                }
                text += &format!("nodes {}", cmd.nodes);
            }
            cmd.text = text.into_bytes();
        } else {
            let mut e = b"Unknown command ".to_vec();
            e.extend_from_slice(token);
            return Some(String::from_utf8_lossy(&e).into_owned());
        }

        commands.push(cmd);
    }

    if commands.is_empty() {
        return Some("Empty session".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_parse_like_cpp() {
        let mut c = Vec::new();
        assert_eq!(parse_session(b"position startpos ; go depth 3 nodes 100", &mut c), None);
        assert_eq!(c.len(), 2);
        assert_eq!(c[1].text, b"depth 3 nodes 100");
        let mut c = Vec::new();
        assert_eq!(parse_session(b"go depth 3", &mut c).as_deref(), Some("go before any position"));
        let mut c = Vec::new();
        assert_eq!(
            parse_session(b"position startpos ; go movetime 3", &mut c).as_deref(),
            Some("Only 'go depth N' and 'go nodes N' are allowed")
        );
        let mut c = Vec::new();
        assert_eq!(parse_session(b"position fen 8/8/8/8/8/8/8/K1k5 w - - 0 1 moves a1a2 ; go nodes 7", &mut c), None);
        assert_eq!(c[0].fen, b"8/8/8/8/8/8/8/K1k5 w - - 0 1 ");
        assert_eq!(c[0].moves, vec![b"a1a2".to_vec()]);
    }
}
