//! Performance probe for the parts of the daemon that run all the time.
//!
//!   cargo run --release --example perf -- [pulse|files] [root]
//!
//! pulse: CPU time of one background-recorder tick (Monitor::light).
//! files: build time, heap growth and per-keystroke search time of the
//!        built-in file index over `root` (default: $HOME).
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use vela::search::files::{BuiltinIndex, FileFilter, query_words};

fn cpu_time() -> Duration {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn hwm_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn pulse() {
    let mut m = vela::pulse::engine::Monitor::light();
    m.tick(false);
    std::thread::sleep(Duration::from_millis(300));
    let n = 20;
    let (c0, w0) = (cpu_time(), Instant::now());
    for _ in 0..n {
        m.tick(false);
    }
    let (c, w) = (cpu_time() - c0, w0.elapsed());
    let mut sampler = vela::pulse::sample::Sampler::light();
    sampler.sample();
    let c0 = cpu_time();
    for _ in 0..n {
        std::hint::black_box(sampler.sample());
    }
    println!("  of which Sampler::sample: {:.2} ms CPU", (cpu_time() - c0).as_secs_f64() * 1e3 / n as f64);
    let c0 = cpu_time();
    for _ in 0..n {
        std::hint::black_box(vela::hyprland::clients_json());
    }
    println!("  of which hyprland clients: {:.2} ms CPU", (cpu_time() - c0).as_secs_f64() * 1e3 / n as f64);
    let sys = std::path::Path::new("/sys");
    let time = |label: &str, f: &mut dyn FnMut()| {
        let c0 = cpu_time();
        for _ in 0..n {
            f();
        }
        println!("  {label}: {:.2} ms CPU", (cpu_time() - c0).as_secs_f64() * 1e3 / n as f64);
    };
    use vela::pulse::hw;
    time("hw::cpu_freq", &mut || drop(std::hint::black_box(hw::cpu_freq(sys))));
    time("hw::sensors", &mut || drop(std::hint::black_box(hw::sensors(sys))));
    time("hw::power", &mut || drop(std::hint::black_box(hw::power(sys))));
    time("/proc/*/stat", &mut || {
        for e in std::fs::read_dir("/proc").unwrap().flatten() {
            let _ = std::hint::black_box(std::fs::read_to_string(e.path().join("stat")));
        }
    });
    time("/proc/*/status", &mut || {
        for e in std::fs::read_dir("/proc").unwrap().flatten() {
            let _ = std::hint::black_box(std::fs::read_to_string(e.path().join("status")));
        }
    });
    time("/proc/*/statm", &mut || {
        for e in std::fs::read_dir("/proc").unwrap().flatten() {
            let _ = std::hint::black_box(std::fs::read_to_string(e.path().join("statm")));
        }
    });
    time("/proc/*/io", &mut || {
        for e in std::fs::read_dir("/proc").unwrap().flatten() {
            let _ = std::hint::black_box(std::fs::read_to_string(e.path().join("io")));
        }
    });
    println!(
        "pulse light tick: {:.2} ms CPU, {:.2} ms wall (avg of {n})",
        c.as_secs_f64() * 1e3 / n as f64,
        w.as_secs_f64() * 1e3 / n as f64
    );
}

fn files(root: &str) {
    let cfg = vela::config::Config::default().search;
    let mut filter = FileFilter::from_config(&cfg);
    filter.roots = vec![root.into()];
    let rss0 = rss_kib();
    let (t, c) = (Instant::now(), cpu_time());
    let idx = BuiltinIndex::build(&filter, &AtomicBool::new(false));
    println!(
        "index: {} entries, built in {} ms ({} ms CPU), +{} MiB RSS, peak {} MiB",
        idx.len(),
        t.elapsed().as_millis(),
        (cpu_time() - c).as_millis(),
        rss_kib().saturating_sub(rss0) / 1024,
        hwm_kib() / 1024
    );
    // Typing "rechnung" and a two-word query, one keystroke at a time.
    for q in ["rechnung", "vela src"] {
        let mut total = Duration::ZERO;
        let mut worst = Duration::ZERO;
        for i in 2..=q.len() {
            let words = query_words(&q[..i]);
            let t = Instant::now();
            for _ in 0..5 {
                std::hint::black_box(idx.search(&words, &filter, 10));
            }
            let d = t.elapsed() / 5;
            total += d;
            worst = worst.max(d);
        }
        if std::env::var_os("PERF_VERBOSE").is_some() {
            for i in 2..=q.len() {
                let words = query_words(&q[..i]);
                let t = Instant::now();
                std::hint::black_box(idx.search(&words, &filter, 10));
                println!("  {:?}: {:.2} ms", &q[..i], t.elapsed().as_secs_f64() * 1e3);
            }
        }
        println!(
            "search {q:?}: avg {:.2} ms, worst {:.2} ms per keystroke",
            total.as_secs_f64() * 1e3 / (q.len() - 1) as f64,
            worst.as_secs_f64() * 1e3
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let home = std::env::var("HOME").unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("pulse") => pulse(),
        Some("files") => files(args.get(1).unwrap_or(&home)),
        _ => {
            pulse();
            files(&home);
        }
    }
}
