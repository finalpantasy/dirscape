//! `estimate FILE...` prints `bytes byte_tokens word_tokens tokens` per file (or stdin with `-`).
use std::io::Read;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args = if args.is_empty() { vec!["-".to_string()] } else { args };
    for a in args {
        let raw = if a == "-" {
            let mut b = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut b);
            b
        } else {
            std::fs::read(&a).unwrap_or_default()
        };
        let e = dirscape_agent::tokens::estimate_bytes(&raw);
        println!("{} {} {} {}", e.bytes, e.byte_tokens, e.word_tokens, e.tokens);
    }
}
