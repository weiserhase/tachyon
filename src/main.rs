//! tachyon: a geocoder for the whole world that runs on a small server.
//!
//!   tachyon build --dump <photon dump .jsonl, or - for stdin> --out <dir> [--only at,de] [--world]
//!   tachyon build --pbf <extract.osm.pbf> --cc <country code> --out <dir>
//!                 [--register-at <dir>] [--name-langs de,fr] [--threads 4] [--stamp <text>]
//!   tachyon serve --data <dir or shard> [--listen 127.0.0.1:8789] [--expand-cache-mb 32] [--workers <cpus>] [--io-workers <cpus>]
//!                 [--warm at,de | --no-warm] [--queue-ms 250] [--answer-cache-mb 0]
//!   tachyon query --data <dir or shard> [--at lon,lat] [--zoom 12] [--lang en] [--limit 10] [--json] [--repeat 5] <words...>
//!   tachyon reverse --data <dir or shard> --at lon,lat
//!   tachyon check --data <dir or shard> --expect <file>   exit 1 unless every line's first answer is as expected
//!   tachyon load  --at host:port --paths <file> --clients 8 --seconds 10   a load generator for the benchmark
//!   tachyon load  --at host:port --schedule <file> --out <file> [--connections 256] [--give-up-ms 10000] [--session]
//!                 the same in an open loop: each line of the schedule is "microseconds<TAB>path[<TAB>session]"
//!   tachyon info  --data <dir or shard>                    what is in the shards and how large each part is
#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

use tachyon::build::{Builder, Kind, Place};
use tachyon::{dump, format, load, osm, register_at, search, serve, text, world};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// the shard files this run has written
static FRESH: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

fn arg(args: &[String], k: &str) -> Option<String> {
    args.iter().position(|a| a == k).and_then(|i| args.get(i + 1).cloned())
}
fn flag(args: &[String], k: &str) -> bool {
    args.iter().any(|a| a == k)
}

/// Whether a place belongs into the world shard: what people search for from anywhere.
fn worldwide(p: &Place) -> bool {
    match p.kind {
        // every town, village and part of a town: a question that names one finds its country
        Kind::Place => !matches!(p.value.as_str(), "isolated_dwelling" | "farm" | "locality" | "islet"),
        Kind::Poi => p.importance >= 0.45,
        _ => false,
    }
}

fn is_safe_cc(cc: &str) -> bool {
    !cc.is_empty() && cc.len() <= 16 && cc.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn sanitize_cc(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if is_safe_cc(&lower) {
        lower
    } else {
        "xx".into()
    }
}

fn prune_stale_parts(out: &Path) {
    let fresh: Vec<PathBuf> = FRESH.lock().unwrap().clone();
    let mut built_ccs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for p in &fresh {
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
            let cc = stem.split('.').next().unwrap_or(stem);
            built_ccs.insert(cc.to_string());
        }
    }
    let Ok(entries) = std::fs::read_dir(out) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        if fresh.contains(&p) || p.extension().and_then(|e| e.to_str()) != Some("idx") {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else { continue };
        if let Some((cc, part)) = stem.split_once('.') {
            if built_ccs.contains(cc) && part.chars().all(|c| c.is_ascii_digit()) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

const BATCH: usize = 4096;

/// A builder on its own thread; runs `then` once all batches are added.
struct Worker<T> {
    tx: std::sync::mpsc::SyncSender<Vec<Place>>,
    handle: std::thread::JoinHandle<T>,
}
impl<T: Send + 'static> Worker<T> {
    fn start(mut b: Builder, then: impl FnOnce(Builder) -> T + Send + 'static) -> Worker<T> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<Place>>(16);
        let handle = std::thread::Builder::new()
            .name(format!("build {}", b.cc))
            .stack_size(8 << 20)
            .spawn(move || {
                for batch in rx {
                    for p in &batch {
                        b.add(p);
                    }
                }
                then(b)
            })
            .expect("a builder thread");
        Worker { tx, handle }
    }
    fn send(&self, batch: Vec<Place>) {
        if !batch.is_empty() {
            self.tx.send(batch).expect("a shard's builder stopped");
        }
    }
    fn close(self) -> std::thread::JoinHandle<T> {
        drop(self.tx);
        self.handle
    }
}

fn finish(b: Builder, out: &Path, stamp: &str) {
    if b.is_empty() {
        return;
    }
    let t = Instant::now();
    let cc = b.cc.clone();
    if !is_safe_cc(&cc) {
        eprintln!("invalid country code for shard file name: {cc:?}");
        std::process::exit(1);
    }
    // (a country that comes a second time in a dump that is not sorted gets a second file)
    let file = {
        let mut fresh = FRESH.lock().unwrap();
        let mut file = out.join(format!("{cc}.idx"));
        let mut part = 2;
        while fresh.contains(&file) {
            file = out.join(format!("{cc}.{part}.idx"));
            part += 1;
        }
        fresh.push(file.clone());
        file
    };
    match b.finish(&file, stamp) {
        Ok(s) => eprintln!(
            "{cc}: {} entries ({} places, {} streets of which {} parts of a town, {} objects), {} house numbers, {} words, {} MB, written in {:.1} s",
            s.entries,
            s.places,
            s.streets,
            s.street_parts,
            s.pois,
            s.house_numbers,
            s.words,
            s.bytes >> 20,
            t.elapsed().as_secs_f64()
        ),
        Err(e) => {
            eprintln!("{cc}: {e}");
            std::process::exit(1)
        }
    }
}

fn build(args: &[String]) {
    let out = PathBuf::from(arg(args, "--out").expect("--out <dir>"));
    std::fs::create_dir_all(&out).expect("the output directory");
    let only: Option<Vec<String>> = arg(args, "--only").map(|s| s.split(',').map(|c| c.trim().to_lowercase()).collect());
    let register_at = arg(args, "--register-at");
    let stamp = arg(args, "--stamp").unwrap_or_default();
    if let Some(l) = arg(args, "--name-langs") {
        let _ = dump::NAME_LANGS.set(l.split(',').map(|x| x.trim().to_string()).collect());
    }
    let threads: usize = arg(args, "--threads").and_then(|t| t.parse().ok()).unwrap_or(4);
    if let Some(pbf) = arg(args, "--pbf") {
        let Some(cc) = arg(args, "--cc").map(|c| c.to_ascii_lowercase()) else {
            eprintln!("--pbf <extract.osm.pbf> needs --cc <the country's ISO code>");
            std::process::exit(2)
        };
        if !is_safe_cc(&cc) {
            eprintln!("--cc must be 1..16 lowercase ASCII letters, digits or '_'");
            std::process::exit(2)
        }
        let t = Instant::now();
        let mut b = Builder::new(&cc, text::country_langs(&cc));
        b.sources.push("OpenStreetMap (ODbL), read from the raw extract".into());
        b.data_date = stamp.clone();
        if let (true, Some(dir)) = (cc == "at", register_at.as_ref()) {
            let d = register_at::read(Path::new(dir), |s| b.add_register_street(s)).expect("the register");
            b.sources.push(format!("Österreichisches Adressregister, BEV (CC BY 4.0), {d}"));
        }
        let langs = dump::NAME_LANGS.get().cloned().unwrap_or_default();
        let st = osm::read(
            Path::new(&pbf),
            &cc,
            threads,
            &langs,
            |m| eprintln!("{cc}: {m} ({:.0} s)", t.elapsed().as_secs_f64()),
            |mut p| {
                if cc == "at" && p.city == "Wien" {
                    if let Some(d) = register_at::wien_district(&p.postcode) {
                        p.district = d.to_string();
                    }
                }
                b.add(&p)
            },
        )
        .expect("reading the extract");
        eprintln!(
            "{cc}: {} places from {} blocks, {} boundaries, {} nodes kept ({:.0} s)",
            st.places,
            st.blobs,
            st.boundaries,
            st.nodes_kept,
            t.elapsed().as_secs_f64()
        );
        finish(b, &out, &stamp);
        prune_stale_parts(&out);
        return;
    }
    let input: Box<dyn std::io::Read + Send> = match arg(args, "--dump").as_deref() {
        Some("-") => Box::new(std::io::stdin()),
        Some(p) => Box::new(std::fs::File::open(p).expect("the dump")),
        None => {
            eprintln!("--dump <file or ->");
            std::process::exit(2)
        }
    };
    let t = Instant::now();
    // one builder thread per shard, so a country finishes while the next is read
    let jobs = (threads / 2).clamp(2, 8);
    let world = flag(args, "--world").then(|| Worker::start(Builder::new("world", 0), |b| b));
    let mut world_batch: Vec<Place> = Vec::new();
    let mut cur: Option<(String, Worker<()>)> = None;
    let mut batch: Vec<Place> = Vec::with_capacity(BATCH);
    let mut running: std::collections::VecDeque<std::thread::JoinHandle<()>> = Default::default();
    let mut done: Vec<String> = Vec::new();
    let mut date = String::new();
    let mut countries = std::collections::BTreeMap::new();
    let mut seen = 0u64;
    let res = dump::read(input, threads, |ev| match ev {
        dump::Event::Header(d) => date = d,
        dump::Event::Countries(c) => countries.extend(c),
        dump::Event::Place(mut p) => {
            seen += 1;
            if seen % 5_000_000 == 0 {
                eprintln!("{seen} objects read ({:.0} s)", t.elapsed().as_secs_f64());
            }
            p.cc = sanitize_cc(&p.cc);
            if only.as_ref().is_some_and(|o| !o.contains(&p.cc)) {
                return;
            }
            if cur.as_ref().is_none_or(|c| c.0 != p.cc) {
                if let Some((cc, w)) = cur.take() {
                    done.push(cc);
                    w.send(std::mem::take(&mut batch));
                    running.push_back(w.close());
                }
                while running.len() >= jobs {
                    running.pop_front().unwrap().join().expect("a shard's builder");
                }
                if done.contains(&p.cc) {
                    eprintln!("the dump is not sorted by country: {} comes again and gets another shard", p.cc);
                }
                let mut b = Builder::new(&p.cc, text::country_langs(&p.cc));
                b.data_date = date.clone();
                b.sources.push("OpenStreetMap (ODbL) via a Photon dump".into());
                if let Some(c) = countries.get(&p.cc) {
                    b.countries.insert(p.cc.clone(), c.clone());
                }
                if let (true, Some(dir)) = (p.cc == "at", register_at.as_ref()) {
                    match register_at::read(Path::new(dir), |s| b.add_register_street(s)) {
                        Ok(d) => {
                            b.sources.push(format!("Österreichisches Adressregister, BEV (CC BY 4.0), {d}"));
                            eprintln!(
                                "at: register of {d}: {} streets, {} house numbers",
                                b.stats.register_streets, b.stats.register_numbers
                            );
                        }
                        Err(e) => {
                            eprintln!("at: the register: {e}");
                            std::process::exit(1)
                        }
                    }
                }
                let (out, stamp) = (out.clone(), stamp.clone());
                cur = Some((p.cc.clone(), Worker::start(b, move |b| finish(b, &out, &stamp))));
            }
            if p.cc == "at" && p.city == "Wien" {
                if let Some(d) = register_at::wien_district(&p.postcode) {
                    p.district = d.to_string();
                }
            }
            if let Some(w) = world.as_ref() {
                if worldwide(&p) {
                    let mut q = p.clone();
                    q.housenumber.clear();
                    q.street.clear();
                    q.keys = None;
                    world_batch.push(q);
                    if world_batch.len() >= BATCH {
                        w.send(std::mem::take(&mut world_batch));
                    }
                }
            }
            batch.push(p);
            if batch.len() >= BATCH {
                cur.as_ref().unwrap().1.send(std::mem::replace(&mut batch, Vec::with_capacity(BATCH)));
            }
        }
    });
    let (lines, bad) = res.expect("reading the dump");
    if let Some((_, w)) = cur.take() {
        w.send(batch);
        running.push_back(w.close());
    }
    for h in running {
        h.join().expect("a shard's builder");
    }
    if let Some(w) = world {
        w.send(world_batch);
        let mut w = w.close().join().expect("the world shard's builder");
        w.data_date = date.clone();
        w.sources.push("OpenStreetMap (ODbL) via a Photon dump".into());
        w.countries = countries.clone();
        finish(w, &out, &stamp);
    }
    prune_stale_parts(&out);
    eprintln!("{lines} lines, {bad} unreadable, {seen} objects, {:.1} s", t.elapsed().as_secs_f64());
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("");
    let open = || {
        let data = arg(&args, "--data").unwrap_or_else(|| {
            eprintln!("--data <dir or shard>");
            std::process::exit(2)
        });
        match world::World::open(Path::new(&data)) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1)
            }
        }
    };
    match cmd {
        "build" => build(&args),
        "serve" => {
            let data = arg(&args, "--data").expect("--data");
            let memo = arg(&args, "--expand-cache-mb").and_then(|v| v.parse().ok()).unwrap_or(world::MEMO_MB);
            let workers = arg(&args, "--workers")
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
            // warm start: on unless --no-warm; --warm at,de names the countries read ahead first
            let warm = (!flag(&args, "--no-warm"))
                .then(|| arg(&args, "--warm").map(|v| v.split(',').map(|c| c.trim().to_lowercase()).collect()).unwrap_or_default());
            // (--exit-after: end cleanly after so many seconds, which a profiling build needs to write its profile)
            if let Some(secs) = arg(&args, "--exit-after").and_then(|v| v.parse::<u64>().ok()) {
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(secs));
                    std::process::exit(0);
                });
            }
            let queue_ms = arg(&args, "--queue-ms").and_then(|v| v.parse().ok()).unwrap_or(250);
            let answer_cache_mb = arg(&args, "--answer-cache-mb").and_then(|v| v.parse().ok()).unwrap_or(0);
            // extra workers (by default as many again) search only while the data is not all in memory: being read
            // ahead, or larger than the memory the process may use, when searches wait for the disk
            let io_workers = arg(&args, "--io-workers").and_then(|v| v.parse().ok()).unwrap_or(workers);
            let cors_origin = arg(&args, "--cors-origin");
            let o = serve::Options { memo_mb: memo, workers, io_workers, warm, queue_ms, answer_cache_mb, cors_origin };
            serve::run(&data, &arg(&args, "--listen").unwrap_or_else(|| "127.0.0.1:8789".into()), &o);
        }
        "load" if arg(&args, "--schedule").is_some() => {
            let at = arg(&args, "--at").expect("--at host:port");
            let file = arg(&args, "--schedule").unwrap();
            // each line: microseconds, the path, and optionally the session the request belongs to, which
            // --session sends along as the parameter `session` (only to an engine that reads it)
            let session = flag(&args, "--session");
            let schedule: Vec<(u64, String)> = std::fs::read_to_string(&file)
                .expect("the schedule")
                .lines()
                .filter_map(|l| {
                    let mut f = l.split('\t');
                    let t = f.next()?.parse().expect("microseconds");
                    let mut path = f.next()?.to_string();
                    if let (true, Some(s)) = (session, f.next()) {
                        path.push_str(if path.contains('?') { "&session=" } else { "?session=" });
                        path.push_str(s);
                    }
                    Some((t, path))
                })
                .collect();
            let connections = arg(&args, "--connections").and_then(|v| v.parse().ok()).unwrap_or(256);
            let give_up = arg(&args, "--give-up-ms").and_then(|v| v.parse().ok()).unwrap_or(10_000);
            let mut out = std::fs::File::create(arg(&args, "--out").expect("--out <file>")).expect("the output");
            load::open_loop(&at, &schedule, connections, give_up, &mut out);
        }
        "load" => {
            // for the benchmark: tachyon load --at 127.0.0.1:8789 --paths <file of request paths> --clients 8 --seconds 10
            let at = arg(&args, "--at").expect("--at host:port");
            let file = arg(&args, "--paths").expect("--paths <file>");
            let paths: Vec<String> =
                std::fs::read_to_string(&file).expect("the paths").lines().filter(|l| !l.is_empty()).map(String::from).collect();
            let clients = arg(&args, "--clients").and_then(|v| v.parse().ok()).unwrap_or(1);
            let seconds = arg(&args, "--seconds").and_then(|v| v.parse().ok()).unwrap_or(10.0);
            load::run(&at, &paths, clients, seconds);
        }
        "info" => {
            let w = open();
            for s in &w.shards {
                println!(
                    "{}  {} entries, {} house numbers, {} words, {} strings, {:.1} MB, data of {}",
                    s.meta.cc,
                    s.meta.entries,
                    s.meta.house_numbers,
                    s.meta.words,
                    s.meta.strings,
                    s.file_len() as f64 / 1e6,
                    s.meta.data_date
                );
                if flag(&args, "--sections") {
                    const NAMES: [&str; 32] = [
                        "",
                        "meta",
                        "string blocks",
                        "strings",
                        "word blocks",
                        "words",
                        "word masks",
                        "word lengths",
                        "posting offsets",
                        "postings",
                        "entry blocks",
                        "entries",
                        "place offsets",
                        "places",
                        "class offsets",
                        "classes",
                        "house numbers",
                        "grid keys",
                        "grid offsets",
                        "grid",
                        "sounds",
                        "prefix keys",
                        "prefix entries",
                        "coverage",
                        "word pairs",
                        "place words",
                        "place member offsets",
                        "place members",
                        "geom offsets",
                        "street lines",
                        "lang names",
                        "word bloom",
                    ];
                    for (id, len) in s.section_sizes() {
                        println!("    {:16} {:>10.2} MB", NAMES[id as usize], len as f64 / 1e6);
                    }
                }
            }
            println!("total {:.1} MB in {} shards", w.bytes() as f64 / 1e6, w.shards.len());
        }
        "query" => {
            let mut w = open();
            if let Some(mb) = arg(&args, "--expand-cache-mb").and_then(|v| v.parse::<usize>().ok()) {
                w.memo = tachyon::memo::Memo::new(mb << 20);
            }
            let at = arg(&args, "--at").map(|s| s.split(',').filter_map(|v| v.parse::<f64>().ok()).collect::<Vec<_>>());
            let lang = arg(&args, "--lang").unwrap_or_default();
            let limit = arg(&args, "--limit").and_then(|v| v.parse().ok()).unwrap_or(10);
            let mut q = Vec::new();
            let mut i = 2;
            while i < args.len() {
                if matches!(args[i].as_str(), "--data" | "--at" | "--zoom" | "--lang" | "--limit" | "--repeat" | "--expand-cache-mb") {
                    i += 2;
                    continue;
                }
                if args[i] != "--json" {
                    q.push(args[i].clone());
                }
                i += 1;
            }
            let p = search::Query {
                q: q.join(" "),
                lon: at.as_ref().and_then(|v| v.first().copied()),
                lat: at.as_ref().and_then(|v| v.get(1).copied()),
                limit,
                bbox: None,
                typos: true,
                zoom: arg(&args, "--zoom").and_then(|v| v.parse().ok()),
            };
            let mut took = std::time::Duration::MAX;
            let mut hits = Vec::new();
            // (--repeat: the fastest of several runs, the first of which pages the data in)
            for _ in 0..arg(&args, "--repeat").and_then(|v| v.parse().ok()).unwrap_or(1usize).max(1) {
                let t = Instant::now();
                hits = w.search(&p);
                took = took.min(t.elapsed());
            }
            if flag(&args, "--json") {
                println!("{}", w.photon_json(&hits, &lang));
            } else {
                for h in &hits {
                    println!("{:6.2}  {}", h.score, line(&w, h));
                }
            }
            eprintln!("{} µs", took.as_micros());
        }
        "reverse" => {
            let w = open();
            let at: Vec<f64> = arg(&args, "--at").unwrap_or_default().split(',').filter_map(|v| v.parse().ok()).collect();
            if at.len() != 2 {
                eprintln!("--at lon,lat");
                std::process::exit(2);
            }
            let t = Instant::now();
            let hits = w.reverse(at[0], at[1], 5, 1.0);
            let took = t.elapsed();
            for h in &hits {
                println!("{:5.0} m  {}", h.score, line(&w, h));
            }
            eprintln!("{} µs", took.as_micros());
        }
        "check" => {
            let w = open();
            let file = arg(&args, "--expect").expect("--expect <file>");
            let text = std::fs::read_to_string(&file).expect("the file of expectations");
            let mut bad = 0;
            // each line: the query, a tab, "lon,lat" or nothing, a tab, what the first answer must contain
            for l in text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')) {
                let f: Vec<&str> = l.split('\t').collect();
                if f.len() < 3 {
                    continue;
                }
                let at: Vec<f64> = f[1].split(',').filter_map(|v| v.trim().parse().ok()).collect();
                let p = search::Query {
                    q: f[0].into(),
                    lon: at.first().copied(),
                    lat: at.get(1).copied(),
                    limit: 5,
                    bbox: None,
                    typos: true,
                    zoom: None,
                };
                let first = w.search(&p).first().map(|h| line(&w, h)).unwrap_or_default();
                let ok = text::fold(&first).contains(&text::fold(f[2]));
                if !ok {
                    bad += 1;
                }
                println!("{} {:?} -> {first:?}", if ok { "ok  " } else { "FAIL" }, f[0]);
            }
            std::process::exit(if bad > 0 { 1 } else { 0 });
        }
        _ => {
            eprintln!("tachyon build | serve | query | reverse | check | info   (see the README)");
            std::process::exit(2);
        }
    }
}

/// A hit as one line of text.
fn line(w: &world::World, h: &search::Hit) -> String {
    let s = &w.shards[h.shard as usize];
    let e = s.ent(h.ent);
    let mut out = s.str(e.name).unwrap_or_default();
    if h.num != format::NONE {
        if let Some(n) = s.num(&e, h.num) {
            out = format!("{out} {}", n.0);
        }
    }
    let class = s.class(e.class);
    let mut parts = vec![s.str(e.postcode).unwrap_or_default()];
    if e.adm != format::NONE {
        let a = s.adm(e.adm);
        parts.extend([
            s.str(a.city).unwrap_or_default(),
            s.str(a.district).unwrap_or_default(),
            s.str(a.state).unwrap_or_default(),
            s.str(a.cc).unwrap_or_default().to_uppercase(),
        ]);
    }
    parts.retain(|p| !p.is_empty());
    format!("{out} | {} | {}={}", parts.join(", "), s.str(class.key).unwrap_or_default(), s.str(class.value).unwrap_or_default())
}
