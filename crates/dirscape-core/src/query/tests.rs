//! Parser tests: one group per operator, plus error positions.

use super::*;

fn q(s: &str) -> Expr {
    parse(s).unwrap_or_else(|e| panic!("{s:?}: {e}")).expr
}
fn pe(s: &str) -> ParseError {
    parse(s).expect_err(s)
}
fn name(p: &str, mode: MatchMode, cs: bool) -> Expr {
    Expr::Pred(Predicate::Name(TextMatch { pattern: p.into(), mode, case_sensitive: cs }))
}
fn sub(p: &str) -> Expr {
    name(p, MatchMode::Substring, false)
}
fn path(p: &str, mode: MatchMode) -> Expr {
    Expr::Pred(Predicate::Path(TextMatch { pattern: p.into(), mode, case_sensitive: false }))
}
fn pred(p: Predicate) -> Expr {
    Expr::Pred(p)
}
const SEP: &str = if cfg!(windows) { "\\" } else { "/" };
const D: i64 = 86_400_000_000;

#[test]
fn empty_and_whitespace_is_all() {
    assert_eq!(q(""), Expr::All);
    assert_eq!(q("   \t "), Expr::All);
    assert_eq!(parse("abc").unwrap().raw, "abc");
}

#[test]
fn plain_terms_are_and() {
    assert_eq!(q("report"), sub("report"));
    assert_eq!(q("annual  report"), Expr::And(vec![sub("annual"), sub("report")]));
}

#[test]
fn quoted_phrases() {
    assert_eq!(q("\"annual report\""), sub("annual report"));
    assert_eq!(q("\"a:b\""), sub("a:b"), "quoted text is never a key");
    assert_eq!(q("name:\"x y\""), sub("x y"));
    assert_eq!(q("\"(x)|y\""), sub("(x)|y"));
    let e = pe("say \"hello");
    assert_eq!(e.pos, 4);
}

#[test]
fn or_not_and_groups() {
    assert_eq!(q("a | b"), Expr::Or(vec![sub("a"), sub("b")]));
    assert_eq!(
        q("a b|c d"),
        Expr::Or(vec![Expr::And(vec![sub("a"), sub("b")]), Expr::And(vec![sub("c"), sub("d")])])
    );
    assert_eq!(q("!tmp"), Expr::Not(Box::new(sub("tmp"))));
    assert_eq!(q("! tmp"), Expr::Not(Box::new(sub("tmp"))));
    assert_eq!(q("!!tmp"), Expr::Not(Box::new(Expr::Not(Box::new(sub("tmp"))))));
    assert_eq!(
        q("(a | b) c"),
        Expr::And(vec![Expr::Or(vec![sub("a"), sub("b")]), sub("c")])
    );
    assert_eq!(q("!(a b)"), Expr::Not(Box::new(Expr::And(vec![sub("a"), sub("b")]))));
    // Parentheses and `!` inside a word are literal.
    assert_eq!(q("foo(1).txt"), sub("foo(1).txt"));
    assert_eq!(q("a!b"), sub("a!b"));
    assert_eq!(q("(foo(1))"), sub("foo(1)"));
    assert_eq!(q("(a (b))"), Expr::And(vec![sub("a"), sub("b")]));
}

#[test]
fn structure_errors_have_positions() {
    assert_eq!(pe("a |").pos, 3);
    assert_eq!(pe("| a").pos, 0);
    assert_eq!(pe("(a").pos, 0);
    assert_eq!(pe("a )").pos, 2);
    assert_eq!(q("a)"), sub("a)"), "a stray `)` inside a word is literal");
    assert_eq!(pe("()").pos, 0);
    assert_eq!(pe("a !").pos, 3);
    assert_eq!(pe("x bogus:1").pos, 2);
    assert!(pe("bogus:1").message.contains("bogus"));
    assert_eq!(pe("case:").pos, 0);
}

#[test]
fn wildcards_are_globs() {
    assert_eq!(q("*.rs"), name("*.rs", MatchMode::Glob, false));
    assert_eq!(q("a?c"), name("a?c", MatchMode::Glob, false));
    assert_eq!(q("name:*.rs"), name("*.rs", MatchMode::Glob, false));
}

#[test]
fn name_modes() {
    assert_eq!(q("exact:Cargo.toml"), name("Cargo.toml", MatchMode::Exact, false));
    assert_eq!(q("startswith:read"), name("read", MatchMode::Prefix, false));
    assert_eq!(q("endswith:.bak"), name(".bak", MatchMode::Suffix, false));
    assert_eq!(q("EXACT:x"), name("x", MatchMode::Exact, false), "keys are case-insensitive");
    assert!(pe("exact:").message.contains("needs a value"));
}

#[test]
fn regex_terms() {
    assert_eq!(q("regex:^a.*z$"), name("^a.*z$", MatchMode::Regex, false));
    assert_eq!(q("regex:\"a b\""), name("a b", MatchMode::Regex, false));
    let e = pe("x regex:(unclosed");
    assert_eq!(e.pos, 8);
    assert!(e.message.contains("regex"));
}

#[test]
fn case_modifier() {
    assert_eq!(q("case:Foo"), name("Foo", MatchMode::Substring, true));
    assert_eq!(q("case: Foo bar"), Expr::And(vec![name("Foo", MatchMode::Substring, true), sub("bar")]));
    assert_eq!(q("case: exact:A"), name("A", MatchMode::Exact, true));
    assert_eq!(pe("case: case: x").pos, 6);
}

#[test]
fn path_terms_and_separators() {
    let p = format!("{SEP}target{SEP}");
    assert_eq!(q("path:\"/target/\""), path(&p, MatchMode::Substring));
    assert_eq!(q("path:*/target/*"), path(&format!("*{p}*"), MatchMode::Glob));
    assert_eq!(q("src/main"), path(&format!("src{SEP}main"), MatchMode::Substring));
    assert_eq!(q("path:regex:a.b"), path("a.b", MatchMode::Regex));
    if cfg!(windows) {
        assert_eq!(q("src\\main"), path("src\\main", MatchMode::Substring));
        assert_eq!(q("C:\\dev"), path("C:\\dev", MatchMode::Substring), "drive letter is not a key");
    } else {
        assert_eq!(q("a\\b"), sub("a\\b"), "backslash is a name character on Unix");
    }
}

#[test]
fn ext_and_type() {
    assert_eq!(q("ext:pdf"), pred(Predicate::Ext(vec!["pdf".into()])));
    assert_eq!(q("ext:PDF;.Jpg,png"), pred(Predicate::Ext(vec!["pdf".into(), "jpg".into(), "png".into()])));
    assert!(pe("ext:pdf;;jpg").message.contains("empty"));
    assert_eq!(q("type:file"), pred(Predicate::Kind(vec![KindFilter::File])));
    assert_eq!(q("type:dir;link"), pred(Predicate::Kind(vec![KindFilter::Dir, KindFilter::Link])));
    assert_eq!(q("type:folder"), pred(Predicate::Kind(vec![KindFilter::Dir])));
    assert_eq!(
        q("type:file|type:dir"),
        Expr::Or(vec![pred(Predicate::Kind(vec![KindFilter::File])), pred(Predicate::Kind(vec![KindFilter::Dir]))])
    );
    assert_eq!(pe("type:blob").pos, 5);
}

fn size(min: Option<u64>, max: Option<u64>) -> Expr {
    pred(Predicate::Size(NumRange { min, max }))
}

#[test]
fn size_terms() {
    const K: u64 = 1024;
    assert_eq!(q("size:>10mb"), size(Some(10 * K * K + 1), None));
    assert_eq!(q("size:>=1gb"), size(Some(K * K * K), None));
    assert_eq!(q("size:<5kb"), size(None, Some(5 * K - 1)));
    assert_eq!(q("size:<=5KB"), size(None, Some(5 * K)));
    assert_eq!(q("size:=0"), size(Some(0), Some(0)));
    assert_eq!(q("size:empty"), size(Some(0), Some(0)));
    assert_eq!(q("size:1024"), size(Some(1024), Some(1024)));
    assert_eq!(q("size:1mb..5mb"), size(Some(K * K), Some(5 * K * K)));
    assert_eq!(q("size:..5mb"), size(None, Some(5 * K * K)));
    assert_eq!(q("size:1.5gb"), size(Some(3 * K * K * K / 2), Some(3 * K * K * K / 2)));
    assert_eq!(q("size:2kib"), size(Some(2048), Some(2048)));
    assert_eq!(q("size:<0"), size(Some(1), Some(0)), "matches nothing");
    assert_eq!(
        q("disk:>1mb"),
        pred(Predicate::Allocated(NumRange { min: Some(K * K + 1), max: None }))
    );
    assert_eq!(q("allocated:0"), pred(Predicate::Allocated(NumRange { min: Some(0), max: Some(0) })));
    assert_eq!(pe("size:>10zb").pos, 8);
    assert_eq!(pe("size:abc").pos, 5);
    assert!(pe("size:99999999999tb").message.contains("too large"));
    assert!(pe("size:").message.contains("number"));
    assert!(pe("size:..").message.contains("range"));
}

#[test]
fn depth_terms() {
    assert_eq!(q("depth:<=3"), pred(Predicate::Depth(NumRange { min: None, max: Some(3) })));
    assert_eq!(q("depth:2"), pred(Predicate::Depth(NumRange { min: Some(2), max: Some(2) })));
    assert!(pe("depth:2kb").message.contains("unit"));
}

fn modified(from: Option<TimeSpec>, to: Option<TimeSpec>) -> Expr {
    pred(Predicate::Modified(TimeRange { from, to }))
}

#[test]
fn time_terms() {
    use TimeSpec::*;
    assert_eq!(q("modified:<7d"), modified(Some(Ago(7 * D)), None));
    assert_eq!(q("dm:>30d"), modified(None, Some(Ago(30 * D))));
    assert_eq!(q("modified:<2h"), modified(Some(Ago(2 * 3_600_000_000)), None));
    assert_eq!(q("modified:<1w"), modified(Some(Ago(7 * D)), None));
    assert_eq!(q("modified:<1mo"), modified(Some(Ago(30 * D)), None));
    assert_eq!(q("modified:<1y"), modified(Some(Ago(365 * D)), None));
    assert_eq!(q("modified:<90s"), modified(Some(Ago(90_000_000)), None));
    assert_eq!(q("modified:<5m"), modified(Some(Ago(300_000_000)), None));
    assert_eq!(q("modified:7d..30d"), modified(Some(Ago(30 * D)), Some(Ago(7 * D))));
    // 2025-01-01T00:00:00Z = 1735689600 s.
    let jan1 = 1_735_689_600_000_000i64;
    assert_eq!(q("modified:>=2025-01-01"), modified(Some(Absolute(jan1)), None));
    assert_eq!(q("modified:>2025-01-01"), modified(Some(Absolute(jan1 + D)), None));
    assert_eq!(q("modified:<2025-01-01"), modified(None, Some(Absolute(jan1 - 1))));
    assert_eq!(q("modified:2025-01-01"), modified(Some(Absolute(jan1)), Some(Absolute(jan1 + D - 1))));
    let feb1 = jan1 + 31 * D;
    assert_eq!(
        q("modified:2025-01-01..2025-02-01"),
        modified(Some(Absolute(jan1)), Some(Absolute(feb1 + D - 1)))
    );
    assert_eq!(
        q("modified:2025-01-01T10:30"),
        modified(Some(Absolute(jan1 + 37_800_000_000)), Some(Absolute(jan1 + 37_860_000_000 - 1)))
    );
    assert_eq!(q("modified:today"), modified(Some(DayStart { days_ago: 0 }), None));
    assert_eq!(
        q("dm:yesterday"),
        modified(Some(DayStart { days_ago: 1 }), Some(DayStart { days_ago: 0 }))
    );
    assert_eq!(
        q("created:<1d"),
        pred(Predicate::Created(TimeRange { from: Some(Ago(D)), to: None }))
    );
    assert_eq!(q("dc:today"), pred(Predicate::Created(TimeRange { from: Some(DayStart { days_ago: 0 }), to: None })));
    assert_eq!(pe("modified:2025-02-30").pos, 9);
    assert_eq!(pe("modified:<7q").pos, 10);
    assert!(pe("modified:").message.contains("time"));
}

#[test]
fn time_resolution() {
    let now = 1_735_689_600_000_000i64 + 5 * 3_600_000_000; // 2025-01-01 05:00 UTC
    assert_eq!(TimeSpec::Ago(D).resolve(now), now - D);
    assert_eq!(TimeSpec::DayStart { days_ago: 0 }.resolve(now), 1_735_689_600_000_000);
    assert_eq!(TimeSpec::DayStart { days_ago: 1 }.resolve(now), 1_735_689_600_000_000 - D);
    assert_eq!(TimeSpec::DayStart { days_ago: 0 }.resolve(-1), -D, "before 1970 rounds down");
}

#[test]
fn in_parent_attr_dupe() {
    let dev = if cfg!(windows) { "A:\\dev" } else { "/dev" };
    assert_eq!(q(&format!("in:{dev}")), pred(Predicate::In(PathBuf::from(dev))));
    assert_eq!(q("in:\"/my docs/x\""), pred(Predicate::In(PathBuf::from(format!("{SEP}my docs{SEP}x")))));
    assert_eq!(q(&format!("parent:{dev}")), pred(Predicate::Parent(PathBuf::from(dev))));
    assert_eq!(q("attr:h"), pred(Predicate::Attr(EntryFlags::HIDDEN)));
    assert_eq!(q("attr:HS"), pred(Predicate::Attr(EntryFlags::HIDDEN | EntryFlags::SYSTEM)));
    assert_eq!(q("!attr:h"), Expr::Not(Box::new(pred(Predicate::Attr(EntryFlags::HIDDEN)))));
    assert_eq!(pe("attr:hq").pos, 6);
    assert_eq!(q("dupe:"), pred(Predicate::Dupe));
    assert!(pe("dupe:yes").message.contains("no value"));
    assert!(pe("in:").message.contains("needs a value"));
}

#[test]
fn full_example_from_the_grammar() {
    let e = q("report ext:pdf size:>10mb modified:<7d in:/dev !node_modules dupe: path:\"/target/\" regex:^a.*z$");
    let Expr::And(terms) = e else { panic!("not an AND") };
    assert_eq!(terms.len(), 9);
    assert_eq!(terms[0], sub("report"));
    assert_eq!(terms[5], Expr::Not(Box::new(sub("node_modules"))));
    assert_eq!(terms[8], name("^a.*z$", MatchMode::Regex, false));
}

#[test]
fn parser_never_panics_on_junk() {
    let pieces = [
        "a", "\"", "(", ")", "|", "!", ":", "size:", ">", "..", "*", "?", "\\", "/", " ", "case:",
        "ext:", "regex:[", "dm:", "\u{e9}", "in:", "type:", "0", "9999999999999999999999",
    ];
    let mut seed = 12345u64;
    for _ in 0..20_000 {
        let mut s = String::new();
        for _ in 0..(seed % 7) {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            s.push_str(pieces[(seed >> 33) as usize % pieces.len()]);
        }
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let _ = parse(&s);
    }
}
