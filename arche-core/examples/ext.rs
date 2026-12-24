use arche_core::extension::Tally;
use arche_core::*;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering::*},
};
// ext <file|bench|games|tactics|strategy> <depth> [mb] [node cap] [off]
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let text;
    let ps = match a[1].as_str() {
        "bench" => bench::positions(),
        "games" => bench::games(),
        f => {
            text = std::fs::read_to_string(f).unwrap();
            bench::parse_epd(&text)
        }
    };
    let depth: u8 = a[2].parse().unwrap();
    let mb: usize = a.get(3).map_or(16, |s| s.parse().unwrap());
    let cap: u64 = a.get(4).map_or(0, |s| s.parse().unwrap());
    let config = if a.get(5).is_some_and(|s| s == "off") {
        SearchConfig::without("singular_extensions")
            .unwrap()
            .config()
    } else {
        SearchConfig::default()
    };
    let next = AtomicUsize::new(0);
    let out = Mutex::new(vec![]);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| loop {
        let i = next.fetch_add(1, SeqCst);
        let Some(p) = ps.get(i) else { break };
        let Ok(b) = Board::from_fen(&p.fen) else { eprintln!("bad {}", p.fen); continue };
        let mut e = AlphaBeta::with_config(b, mb << 20, config);
        e.ext = Some(Box::new(Tally::default()));
        e.bound = std::env::var("BOUND").map_or(0, |b| b.parse().unwrap());
        let lim = if cap == 0 { Limits::unlimited() } else { Limits::starting_now(None, Some(cap)) };
        let r = e.iterative_deepening_search(SearchParameters::new(Some(depth), lim), |_, _, _, _| {});
        let (done, res) = match r { SearchOutcome::Complete(r, _) => (1, r), SearchOutcome::Aborted(Some(r)) => (0, r), _ => continue };
        let t = e.ext.take().unwrap();
        assert_eq!(res.nodes, t.iterations.iter().map(|i| i.nodes).sum::<u64>());
        let mut l = String::new();
        if e.refused.0 > 0 { eprintln!("refused {} {}", p.id, e.refused.0); }
        for it in &t.iterations {
            let v = |v: &Vec<u64>| { let n = v.iter().rposition(|x| *x > 0).map_or(0, |n| n + 1); v[..n].iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",") };
            l += &format!("{i}\t{}\t{}\t{done}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n", p.id, p.fen, it.root_depth, it.nodes,
                it.most_singular, it.most_check, it.most_both, it.deepest, it.deepest_any, it.most_remaining, it.checks,
                v(&it.by_singular), v(&it.by_both), v(&it.by_ply), v(&it.grants_by_ply), res.best_move);
        }
        out.lock().unwrap().push((i, l));
    });
        }
    });
    let mut o = out.into_inner().unwrap();
    o.sort();
    for (_, l) in o {
        print!("{l}");
    }
}
