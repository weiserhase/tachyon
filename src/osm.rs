//! Source: raw OpenStreetMap (an .osm.pbf extract or the planet), without Nominatim in between.
//!
//! The file is never loaded. Four passes read only the parts they need, each on several threads:
//!
//!   1. relations: the administrative boundaries and postcode areas, and which ways draw them
//!   2. ways: which nodes are needed at all (a few per street or building, every one of a boundary)
//!   3. nodes, then boundary ways: the coordinates of exactly those nodes; the boundaries as line segments
//!   4. nodes and ways again: every named object and every address becomes a `Place`, with the town, district,
//!      county and state found by asking which boundaries its point lies in
//!
//! What stays in memory is the list of needed node ids with their coordinates (16 bytes each) and the boundary
//! segments. The importance Nominatim computes from Wikipedia is replaced by a simple estimate from the tags:
//! kind of place, population, whether Wikidata knows it.
use crate::build::{Kind, Place};
use flate2::read::ZlibDecoder;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::sync_channel;

/* ------------------------------------------------------------------------------------- protocol buffers */

enum Val<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}
struct Pb<'a> {
    b: &'a [u8],
    p: usize,
}
impl<'a> Pb<'a> {
    fn new(b: &'a [u8]) -> Pb<'a> {
        Pb { b, p: 0 }
    }
    fn varint(&mut self) -> u64 {
        let (mut v, mut shift) = (0u64, 0);
        while self.p < self.b.len() {
            let x = self.b[self.p];
            self.p += 1;
            v |= ((x & 0x7f) as u64) << shift;
            if x < 0x80 {
                break;
            }
            shift += 7;
        }
        v
    }
    fn next(&mut self) -> Option<(u32, Val<'a>)> {
        if self.p >= self.b.len() {
            return None;
        }
        let key = self.varint();
        let field = (key >> 3) as u32;
        Some(match key & 7 {
            0 => (field, Val::Int(self.varint())),
            2 => {
                let n = self.varint() as usize;
                let end = (self.p + n).min(self.b.len());
                let s = &self.b[self.p..end];
                self.p = end;
                (field, Val::Bytes(s))
            }
            1 => {
                self.p += 8;
                (field, Val::Int(0))
            }
            5 => {
                self.p += 4;
                (field, Val::Int(0))
            }
            _ => return None,
        })
    }
    fn done(&self) -> bool {
        self.p >= self.b.len()
    }
}
fn zigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

/* --------------------------------------------------------------------------------------------- the file */

#[derive(Clone, Copy)]
struct Blob {
    at: u64,
    len: u32,
}

const MAX_PBF_HEADER: usize = 64 * 1024;
const MAX_PBF_BLOB: usize = 64 * 1024 * 1024;

/// Where every data blob of the file is: only the small headers are read.
fn index(f: &File) -> io::Result<Vec<Blob>> {
    let size = f.metadata()?.len();
    let mut out = Vec::new();
    let mut at = 0u64;
    let mut head = [0u8; 4];
    let mut buf = vec![0u8; 64];
    while at + 4 <= size {
        f.read_exact_at(&mut head, at)?;
        let n = u32::from_be_bytes(head) as usize;
        if n > MAX_PBF_HEADER || at.saturating_add(4).saturating_add(n as u64) > size {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "PBF blob header length out of bounds"));
        }
        buf.resize(n, 0);
        f.read_exact_at(&mut buf, at + 4)?;
        let (mut kind, mut len) = (&b""[..], 0u32);
        let mut pb = Pb::new(&buf);
        while let Some((field, v)) = pb.next() {
            match (field, v) {
                (1, Val::Bytes(s)) => kind = s,
                (3, Val::Int(n)) => {
                    if n > MAX_PBF_BLOB as u64 {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "PBF blob exceeds maximum allowed size"));
                    }
                    len = n as u32;
                }
                _ => {}
            }
        }
        let body_at = at + 4 + n as u64;
        if body_at.saturating_add(len as u64) > size {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "PBF blob extends past end of file"));
        }
        if kind == b"OSMData" {
            out.push(Blob { at: body_at, len });
        }
        at = body_at + len as u64;
    }
    Ok(out)
}

/// One decoded block: its strings and its groups of nodes, ways or relations.
struct Block<'a> {
    strings: Vec<&'a str>,
    groups: Vec<&'a [u8]>,
    gran: i64,
    lat_off: i64,
    lon_off: i64,
}
const NODES: u8 = 0;
const WAYS: u8 = 1;
const RELATIONS: u8 = 2;

fn inflate(f: &File, b: Blob, raw: &mut Vec<u8>, out: &mut Vec<u8>) -> io::Result<()> {
    if b.len as usize > MAX_PBF_BLOB {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "PBF blob exceeds maximum allowed size"));
    }
    raw.resize(b.len as usize, 0);
    f.read_exact_at(raw, b.at)?;
    out.clear();
    let mut pb = Pb::new(raw);
    while let Some((field, v)) = pb.next() {
        match (field, v) {
            (1, Val::Bytes(s)) => {
                if out.len().saturating_add(s.len()) > MAX_PBF_BLOB {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "uncompressed PBF blob exceeds limit"));
                }
                out.extend_from_slice(s);
            }
            (3, Val::Bytes(s)) => {
                let cap = MAX_PBF_BLOB.saturating_sub(out.len()) as u64;
                ZlibDecoder::new(s).take(cap + 1).read_to_end(out)?;
                if out.len() > MAX_PBF_BLOB {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "decompressed PBF blob exceeds limit"));
                }
            }
            (4..=7, Val::Bytes(_)) => return Err(io::Error::other("the file is compressed with something other than zlib")),
            _ => {}
        }
    }
    Ok(())
}
fn block(data: &[u8]) -> Block<'_> {
    let mut b = Block { strings: Vec::new(), groups: Vec::new(), gran: 100, lat_off: 0, lon_off: 0 };
    let mut pb = Pb::new(data);
    while let Some((field, v)) = pb.next() {
        match (field, v) {
            (1, Val::Bytes(s)) => {
                let mut st = Pb::new(s);
                while let Some((1, Val::Bytes(x))) = st.next() {
                    b.strings.push(std::str::from_utf8(x).unwrap_or(""));
                }
            }
            (2, Val::Bytes(s)) => b.groups.push(s),
            (17, Val::Int(n)) => b.gran = n as i64,
            (19, Val::Int(n)) => b.lat_off = n as i64,
            (20, Val::Int(n)) => b.lon_off = n as i64,
            _ => {}
        }
    }
    b
}
impl<'a> Block<'a> {
    fn kind(&self) -> u8 {
        for g in &self.groups {
            if let Some((field, _)) = Pb::new(g).next() {
                return match field {
                    3 => WAYS,
                    4 => RELATIONS,
                    _ => NODES,
                };
            }
        }
        NODES
    }
    /// Every node: id, lon and lat in 1e-7 degrees, tags.
    fn nodes(&self, mut each: impl FnMut(u64, i32, i32, &[(&'a str, &'a str)])) {
        let mut tags: Vec<(&str, &str)> = Vec::new();
        for g in &self.groups {
            let mut pb = Pb::new(g);
            while let Some((field, v)) = pb.next() {
                let Val::Bytes(d) = v else { continue };
                if field == 2 {
                    let (mut ids, mut lats, mut lons, mut kv) = (&b""[..], &b""[..], &b""[..], &b""[..]);
                    let mut dn = Pb::new(d);
                    while let Some((f, v)) = dn.next() {
                        if let Val::Bytes(s) = v {
                            match f {
                                1 => ids = s,
                                8 => lats = s,
                                9 => lons = s,
                                10 => kv = s,
                                _ => {}
                            }
                        }
                    }
                    let (mut ids, mut lats, mut lons, mut kv) = (Pb::new(ids), Pb::new(lats), Pb::new(lons), Pb::new(kv));
                    let (mut id, mut lat, mut lon) = (0i64, 0i64, 0i64);
                    while !ids.done() {
                        id += zigzag(ids.varint());
                        lat += zigzag(lats.varint());
                        lon += zigzag(lons.varint());
                        tags.clear();
                        while !kv.done() {
                            let k = kv.varint() as usize;
                            if k == 0 {
                                break;
                            }
                            let v = kv.varint() as usize;
                            tags.push((self.strings.get(k).copied().unwrap_or(""), self.strings.get(v).copied().unwrap_or("")));
                        }
                        let x = ((self.lon_off + self.gran * lon) / 100) as i32;
                        let y = ((self.lat_off + self.gran * lat) / 100) as i32;
                        each(id as u64, x, y, &tags);
                    }
                } else if field == 1 {
                    // a node written on its own (rare)
                    let (mut id, mut lat, mut lon) = (0i64, 0i64, 0i64);
                    let (mut keys, mut vals) = (&b""[..], &b""[..]);
                    let mut n = Pb::new(d);
                    while let Some((f, v)) = n.next() {
                        match (f, v) {
                            (1, Val::Int(x)) => id = zigzag(x),
                            (8, Val::Int(x)) => lat = zigzag(x),
                            (9, Val::Int(x)) => lon = zigzag(x),
                            (2, Val::Bytes(s)) => keys = s,
                            (3, Val::Bytes(s)) => vals = s,
                            _ => {}
                        }
                    }
                    self.tags(keys, vals, &mut tags);
                    each(
                        id as u64,
                        ((self.lon_off + self.gran * lon) / 100) as i32,
                        ((self.lat_off + self.gran * lat) / 100) as i32,
                        &tags,
                    );
                }
            }
        }
    }
    fn tags(&self, keys: &[u8], vals: &[u8], out: &mut Vec<(&'a str, &'a str)>) {
        out.clear();
        let (mut k, mut v) = (Pb::new(keys), Pb::new(vals));
        while !k.done() {
            let (a, b) = (k.varint() as usize, v.varint() as usize);
            out.push((self.strings.get(a).copied().unwrap_or(""), self.strings.get(b).copied().unwrap_or("")));
        }
    }
    /// Every way: id, tags, node ids.
    fn ways(&self, mut each: impl FnMut(u64, &[(&'a str, &'a str)], &[u64])) {
        let mut tags = Vec::new();
        let mut refs: Vec<u64> = Vec::new();
        for g in &self.groups {
            let mut pb = Pb::new(g);
            while let Some((field, v)) = pb.next() {
                let (3, Val::Bytes(d)) = (field, v) else { continue };
                let (mut id, mut keys, mut vals, mut rf) = (0u64, &b""[..], &b""[..], &b""[..]);
                let mut w = Pb::new(d);
                while let Some((f, v)) = w.next() {
                    match (f, v) {
                        (1, Val::Int(x)) => id = x,
                        (2, Val::Bytes(s)) => keys = s,
                        (3, Val::Bytes(s)) => vals = s,
                        (8, Val::Bytes(s)) => rf = s,
                        _ => {}
                    }
                }
                self.tags(keys, vals, &mut tags);
                refs.clear();
                let mut r = Pb::new(rf);
                let mut n = 0i64;
                while !r.done() {
                    n += zigzag(r.varint());
                    refs.push(n as u64);
                }
                each(id, &tags, &refs);
            }
        }
    }
    /// Every relation: id, tags, the ways among its members.
    fn relations(&self, mut each: impl FnMut(u64, &[(&'a str, &'a str)], &[u64])) {
        let mut tags = Vec::new();
        let mut ways: Vec<u64> = Vec::new();
        for g in &self.groups {
            let mut pb = Pb::new(g);
            while let Some((field, v)) = pb.next() {
                let (4, Val::Bytes(d)) = (field, v) else { continue };
                let (mut id, mut keys, mut vals, mut mem, mut types) = (0u64, &b""[..], &b""[..], &b""[..], &b""[..]);
                let mut r = Pb::new(d);
                while let Some((f, v)) = r.next() {
                    match (f, v) {
                        (1, Val::Int(x)) => id = x,
                        (2, Val::Bytes(s)) => keys = s,
                        (3, Val::Bytes(s)) => vals = s,
                        (9, Val::Bytes(s)) => mem = s,
                        (10, Val::Bytes(s)) => types = s,
                        _ => {}
                    }
                }
                self.tags(keys, vals, &mut tags);
                ways.clear();
                let (mut m, mut t) = (Pb::new(mem), Pb::new(types));
                let mut n = 0i64;
                while !m.done() {
                    n += zigzag(m.varint());
                    if t.varint() == 1 {
                        ways.push(n as u64);
                    }
                }
                each(id, &tags, &ways);
            }
        }
    }
}

/// Runs `work` over blobs on several threads; every thread has its own state from `init`, all returned. `work`
/// gets the blob's number in `blobs`: which thread reads which blob depends on timing.
fn each_block<L: Send>(
    path: &Path,
    blobs: &[Blob],
    threads: usize,
    init: impl Fn() -> L + Sync,
    work: impl Fn(usize, &Block, &mut L) + Sync,
) -> io::Result<Vec<L>> {
    let next = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        let handles: Vec<_> = (0..threads.max(1))
            .map(|_| {
                sc.spawn(|| -> io::Result<L> {
                    let f = File::open(path)?;
                    let (mut raw, mut data) = (Vec::new(), Vec::new());
                    let mut local = init();
                    loop {
                        let i = next.fetch_add(1, Relaxed);
                        if i >= blobs.len() {
                            return Ok(local);
                        }
                        inflate(&f, blobs[i], &mut raw, &mut data)?;
                        work(i, &block(&data), &mut local);
                    }
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("a reading thread")).collect()
    })
}

/* ------------------------------------------------------------------------------------------- boundaries */

struct Area {
    /// 2 to 10 as in OpenStreetMap; 255 a postcode area
    level: u8,
    name: String,
    name_en: String,
    wikidata: bool,
    /// west, south, east, north
    bbox: [i32; 4],
    segs: Vec<[i32; 4]>,
    slab: i32,
    slab_at: Vec<u32>,
}
impl Area {
    fn finish(&mut self) {
        let (mut b, n) = ([i32::MAX, i32::MAX, i32::MIN, i32::MIN], self.segs.len());
        for s in &self.segs {
            b = [b[0].min(s[0]).min(s[2]), b[1].min(s[1]).min(s[3]), b[2].max(s[0]).max(s[2]), b[3].max(s[1]).max(s[3])];
        }
        self.bbox = b;
        if n == 0 {
            return;
        }
        // horizontal slabs: a point is tested against the segments of its slab only
        let slabs = ((n as f64).sqrt() as i32).clamp(1, 512);
        self.slab = ((b[3] - b[1]) / slabs).max(1);
        let slab_of = |y: i32| ((y - b[1]) / self.slab).clamp(0, slabs - 1) as usize;
        let mut buckets: Vec<Vec<[i32; 4]>> = vec![Vec::new(); slabs as usize];
        for s in &self.segs {
            for k in slab_of(s[1].min(s[3]))..=slab_of(s[1].max(s[3])) {
                buckets[k].push(*s);
            }
        }
        self.segs.clear();
        self.slab_at.clear();
        for bk in buckets {
            self.slab_at.push(self.segs.len() as u32);
            self.segs.extend(bk);
        }
        self.slab_at.push(self.segs.len() as u32);
    }
    fn contains(&self, x: i32, y: i32) -> bool {
        let b = self.bbox;
        if x < b[0] || x > b[2] || y < b[1] || y > b[3] || self.slab_at.len() < 2 {
            return false;
        }
        let k = (((y - b[1]) / self.slab) as usize).min(self.slab_at.len() - 2);
        let mut inside = false;
        for s in &self.segs[self.slab_at[k] as usize..self.slab_at[k + 1] as usize] {
            if (s[1] > y) != (s[3] > y) {
                let xi = s[0] as f64 + (y - s[1]) as f64 * (s[2] - s[0]) as f64 / (s[3] - s[1]) as f64;
                if (x as f64) < xi {
                    inside = !inside;
                }
            }
        }
        inside
    }
}

struct Areas {
    areas: Vec<Area>,
    /// a tenth of a degree a cell: the areas whose box touches it
    grid: HashMap<(i32, i32), Vec<u32>>,
}
const GRID: i32 = 1_000_000;
#[derive(Default)]
struct Found<'a> {
    state: &'a str,
    county: &'a str,
    city: &'a str,
    district: &'a str,
    postcode: &'a str,
}
impl Areas {
    fn new(mut areas: Vec<Area>) -> Areas {
        areas.iter_mut().for_each(Area::finish);
        areas.retain(|a| !a.segs.is_empty());
        let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        for (i, a) in areas.iter().enumerate() {
            for cx in a.bbox[0].div_euclid(GRID)..=a.bbox[2].div_euclid(GRID) {
                for cy in a.bbox[1].div_euclid(GRID)..=a.bbox[3].div_euclid(GRID) {
                    grid.entry((cx, cy)).or_default().push(i as u32);
                }
            }
        }
        Areas { areas, grid }
    }
    fn locate(&self, x: i32, y: i32) -> Found<'_> {
        let mut by_level: [&str; 11] = [""; 11];
        let mut f = Found::default();
        for &i in self.grid.get(&(x.div_euclid(GRID), y.div_euclid(GRID))).map(|v| v.as_slice()).unwrap_or(&[]) {
            let a = &self.areas[i as usize];
            if a.contains(x, y) {
                if a.level == 255 {
                    f.postcode = &a.name;
                } else if (a.level as usize) < by_level.len() {
                    by_level[a.level as usize] = &a.name;
                }
            }
        }
        f.state = by_level[4];
        // the town: the municipality, else the next larger area that is one (Wien and Berlin are states)
        f.city = [8, 7, 6, 4].iter().map(|&l| by_level[l]).find(|n| !n.is_empty()).unwrap_or("");
        f.county = if f.city == by_level[6] { "" } else { by_level[6] };
        if f.city == f.state && by_level[5].is_empty() {
            f.state = "";
        }
        f.district = [9, 10].iter().map(|&l| by_level[l]).find(|n| !n.is_empty()).unwrap_or("");
        f
    }
}

/* ---------------------------------------------------------------------------------- what becomes a Place */

const MAIN_KEYS: [&str; 14] = [
    "place", "highway", "railway", "aeroway", "amenity", "shop", "tourism", "leisure", "historic", "office", "craft", "man_made",
    "natural", "building",
];
const PLACES: [&str; 14] = [
    "city",
    "town",
    "village",
    "hamlet",
    "suburb",
    "quarter",
    "neighbourhood",
    "locality",
    "isolated_dwelling",
    "farm",
    "island",
    "islet",
    "municipality",
    "borough",
];
const NOT_STREETS: [&str; 12] = [
    "bus_stop",
    "platform",
    "crossing",
    "traffic_signals",
    "street_lamp",
    "elevator",
    "rest_area",
    "services",
    "motorway_junction",
    "speed_camera",
    "emergency_access_point",
    "milestone",
];

fn tag<'a>(tags: &[(&'a str, &'a str)], k: &str) -> &'a str {
    tags.iter().find(|t| t.0 == k).map(|t| t.1).unwrap_or("")
}

/// Whether an object is worth looking at: it has a name with a main key, or a house number.
fn interesting(tags: &[(&str, &str)]) -> bool {
    if tags.is_empty() {
        return false;
    }
    let mut name = false;
    let mut main = false;
    for (k, _) in tags {
        if *k == "addr:housenumber" {
            return true;
        }
        name |= *k == "name";
        main |= MAIN_KEYS.contains(k);
    }
    name && main
}

/// The importance Nominatim takes from Wikipedia, estimated from the tags.
fn importance(key: &str, value: &str, tags: &[(&str, &str)]) -> f32 {
    let known = if tag(tags, "wikidata").is_empty() { 0.0 } else { 0.08 } + if tag(tags, "wikipedia").is_empty() { 0.0 } else { 0.07 };
    let base = match (key, value) {
        ("place", "city") => 0.45,
        ("place", "town") => 0.35,
        ("place", "village") => 0.27,
        ("place", "suburb" | "borough" | "municipality") => 0.25,
        ("place", "quarter" | "neighbourhood" | "hamlet") => 0.2,
        ("place", _) => 0.15,
        ("aeroway", "aerodrome") => 0.3,
        ("railway", "station") => 0.25,
        ("highway", "motorway" | "trunk" | "primary") => 0.1,
        ("highway", "secondary" | "tertiary") => 0.08,
        ("tourism", "attraction" | "museum") | ("historic", _) => 0.12,
        _ => 0.05,
    };
    let people: f32 = tag(tags, "population").parse().unwrap_or(0.0);
    let capital = if tag(tags, "capital") == "yes" { 0.1 } else { 0.0 };
    (base + known + capital + (0.03 * (people + 1.0).log10()).min(0.2)).min(0.95)
}

fn to_place(
    cc: &str,
    tags: &[(&str, &str)],
    osm_type: u8,
    id: u64,
    x: i32,
    y: i32,
    bbox: Option<[i32; 4]>,
    areas: &Areas,
    langs: &[String],
) -> Option<Place> {
    let name = tag(tags, "name");
    let hn = tag(tags, "addr:housenumber");
    let (mut key, mut value) = ("", "");
    for k in MAIN_KEYS {
        let v = tag(tags, k);
        if !v.is_empty() && v != "no" {
            (key, value) = (k, v);
            break;
        }
    }
    if name.is_empty() || key.is_empty() {
        if hn.is_empty() {
            return None;
        }
        (key, value) = ("place", "house");
    }
    let kind = if name.is_empty() {
        Kind::House
    } else if key == "place" && PLACES.contains(&value) {
        Kind::Place
    } else if key == "highway" && !NOT_STREETS.contains(&value) {
        Kind::Street
    } else {
        Kind::Poi
    };
    let mut names: Vec<String> = Vec::new();
    if !name.is_empty() {
        names.push(name.to_string());
        for (k, v) in tags {
            let other = matches!(*k, "alt_name" | "old_name" | "loc_name" | "short_name" | "official_name" | "int_name" | "name:en")
                || k.strip_prefix("name:").is_some_and(|l| l.ends_with("-Latn") || l.ends_with("_rm") || langs.iter().any(|x| x == l));
            if other {
                for v in v.split(';').map(str::trim) {
                    if !v.is_empty() && names.len() < 12 && !names.iter().any(|n| n == v) {
                        names.push(v.to_string());
                    }
                }
            }
        }
    }
    let f = areas.locate(x, y);
    let locality = match tag(tags, "addr:neighbourhood") {
        "" => tag(tags, "addr:quarter"),
        l => l,
    };
    let mut street = match tag(tags, "addr:street") {
        "" => tag(tags, "addr:place"),
        s => s,
    }
    .to_string();
    let mut housenumber = hn.to_string();
    if cc == "jp" && !housenumber.is_empty() {
        let block = if !street.is_empty() && street.bytes().all(|b| b.is_ascii_digit()) {
            street.clone()
        } else {
            tag(tags, "addr:block_number").to_string()
        };
        if !block.is_empty() && !locality.is_empty() {
            housenumber = format!("{block}-{housenumber}");
            street = locality.to_string();
        } else if street.is_empty() && !locality.is_empty() {
            street = locality.to_string();
        }
    } else if street.is_empty() && !housenumber.is_empty() && !locality.is_empty() {
        street = locality.to_string();
    }
    let mut city = if f.city.is_empty() { tag(tags, "addr:city") } else { f.city }.to_string();
    if kind == Kind::Place && name.eq_ignore_ascii_case(&city) {
        city.clear();
    }
    let atype = match (kind, value) {
        (Kind::Street, _) => "street",
        (Kind::Place, "city" | "town" | "village" | "municipality") => "city",
        (Kind::Place, "suburb" | "quarter" | "neighbourhood" | "borough") => "district",
        (Kind::Place, _) => "locality",
        _ => "house",
    };
    let postcode = match tag(tags, "addr:postcode") {
        "" => f.postcode,
        p => p,
    };
    let mut lang_names = Vec::new();
    for (code, k) in [(1u8, "name:de"), (2u8, "name:fr"), (3u8, "name:it")] {
        let v = tag(tags, k).trim();
        if !v.is_empty() {
            lang_names.push((code, v.to_string()));
        }
    }
    Some(Place {
        kind,
        key: key.to_string(),
        value: value.to_string(),
        names,
        name_en: tag(tags, "name:en").to_string(),
        housenumber,
        street: if kind == Kind::Street { String::new() } else { street },
        postcode: postcode.to_string(),
        city,
        district: f.district.to_string(),
        county: f.county.to_string(),
        state: f.state.to_string(),
        cc: cc.to_string(),
        locality: locality.to_string(),
        lon: x as f64 / 1e7,
        lat: y as f64 / 1e7,
        bbox: bbox.map(|b| [b[0] as f64 / 1e7, b[3] as f64 / 1e7, b[2] as f64 / 1e7, b[1] as f64 / 1e7]),
        importance: importance(key, value, tags),
        osm_type,
        osm_id: id,
        atype: atype.to_string(),
        lang_names,
        lines: Vec::new(),
    })
}

/// The few nodes of a way that give its point and its extent.
fn sample(refs: &[u64], out: &mut Vec<u64>) {
    let n = refs.len();
    if n <= 5 {
        out.extend_from_slice(refs);
    } else {
        out.extend_from_slice(&[refs[0], refs[n / 4], refs[n / 2], refs[3 * n / 4], refs[n - 1]]);
    }
}

pub struct Stats {
    pub blobs: usize,
    pub boundaries: usize,
    pub nodes_kept: usize,
    pub places: u64,
}

/// Reads an extract and hands every place to `each`. `cc` is the country the extract is of.
pub fn read(
    path: &Path,
    cc: &str,
    threads: usize,
    langs: &[String],
    log: impl Fn(String),
    mut each: impl FnMut(Place),
) -> io::Result<Stats> {
    let f = File::open(path)?;
    let blobs = index(&f)?;
    // nodes come first, then ways, then relations: where each part begins
    let kind_at = |i: usize| -> io::Result<u8> {
        let (mut raw, mut data) = (Vec::new(), Vec::new());
        inflate(&f, blobs[i], &mut raw, &mut data)?;
        Ok(block(&data).kind())
    };
    let first = |kind: u8| -> io::Result<usize> {
        let (mut lo, mut hi) = (0, blobs.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if kind_at(mid)? < kind {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    };
    let (w0, r0) = (first(WAYS)?, first(RELATIONS)?);
    log(format!("{} blocks: {} of nodes, {} of ways, {} of relations", blobs.len(), w0, r0 - w0, blobs.len() - r0));

    // 1. the boundaries and the ways that draw them
    let found = each_block(path, &blobs[r0..], threads, Vec::new, |_, b, out: &mut Vec<(u64, Area, Vec<u64>)>| {
        b.relations(|id, tags, ways| {
            let kind = tag(tags, "boundary");
            let (level, name) = match kind {
                "administrative" => (tag(tags, "admin_level").parse::<u8>().unwrap_or(0), tag(tags, "name")),
                "postal_code" => (255, tag(tags, "postal_code")),
                _ => return,
            };
            if name.is_empty() || !(level == 255 || (2..=10).contains(&level)) {
                return;
            }
            let area = Area {
                level,
                name: name.to_string(),
                name_en: tag(tags, "name:en").to_string(),
                wikidata: !tag(tags, "wikidata").is_empty(),
                bbox: [0; 4],
                segs: Vec::new(),
                slab: 1,
                slab_at: Vec::new(),
            };
            out.push((id, area, ways.to_vec()));
        })
    })?;
    // in relation order, not thread order: where areas of one level overlap, the last one wins
    let mut found: Vec<_> = found.into_iter().flatten().collect();
    found.sort_unstable_by_key(|f| f.0);
    let mut areas: Vec<Area> = Vec::new();
    let mut owner: Vec<(u64, u32)> = Vec::new();
    for (_, area, ways) in found {
        owner.extend(ways.into_iter().map(|w| (w, areas.len() as u32)));
        areas.push(area);
    }
    owner.sort_unstable();
    let owned = |way: u64| -> &[(u64, u32)] {
        let lo = owner.partition_point(|o| o.0 < way);
        let hi = lo + owner[lo..].partition_point(|o| o.0 == way);
        &owner[lo..hi]
    };
    log(format!("{} boundaries drawn by {} ways", areas.len(), owner.len()));

    // 2. the nodes needed
    let parts = each_block(path, &blobs[w0..r0], threads, Vec::new, |_, b, out: &mut Vec<u64>| {
        b.ways(|id, tags, refs| {
            if !owned(id).is_empty() {
                out.extend_from_slice(refs);
            } else if interesting(tags) {
                sample(refs, out);
            }
        })
    })?;
    let mut ids: Vec<u64> = parts.into_iter().flatten().collect();
    ids.sort_unstable();
    ids.dedup();
    ids.shrink_to_fit();
    log(format!("{} nodes needed for ways and boundaries", ids.len()));

    // 3. their coordinates, then the boundaries as segments
    const UNSET: u64 = u64::MAX;
    let coords: Vec<AtomicU64> = (0..ids.len()).map(|_| AtomicU64::new(UNSET)).collect();
    each_block(
        path,
        &blobs[..w0],
        threads,
        || (),
        |_, b, _| {
            let mut at = usize::MAX;
            b.nodes(|id, x, y, _| {
                // (ids rise within a block: found once, then walked)
                if at == usize::MAX || at >= ids.len() || ids[at] < id {
                    at = ids.partition_point(|&n| n < id);
                }
                if at < ids.len() && ids[at] == id {
                    coords[at].store((x as u32 as u64) << 32 | y as u32 as u64, Relaxed);
                }
            })
        },
    )?;
    let point = |id: u64| -> Option<(i32, i32)> {
        let i = ids.binary_search(&id).ok()?;
        let v = coords[i].load(Relaxed);
        (v != UNSET).then_some(((v >> 32) as u32 as i32, v as u32 as i32))
    };
    let parts = each_block(path, &blobs[w0..r0], threads, Vec::new, |_, b, out: &mut Vec<(u32, [i32; 4])>| {
        b.ways(|id, _, refs| {
            let owners = owned(id);
            if owners.is_empty() {
                return;
            }
            let pts: Vec<(i32, i32)> = refs.iter().filter_map(|&r| point(r)).collect();
            for (_, a) in owners {
                for p in pts.windows(2) {
                    out.push((*a, [p[0].0, p[0].1, p[1].0, p[1].1]));
                }
            }
        })
    })?;
    for (a, seg) in parts.into_iter().flatten() {
        areas[a as usize].segs.push(seg);
    }
    let areas = Areas::new(areas);
    let n_areas = areas.areas.len();
    log(format!("{n_areas} boundaries with a shape"));

    // 4. every named object and every address
    // (every block sends one batch, numbered: node blocks 0.., way blocks w0.., the states and counties r0; the
    // builder depends on the order places come in, so they are handed on in that order, not as threads finish)
    let (tx, rx) = sync_channel::<(usize, Vec<Place>)>(64);
    let mut places = 0u64;
    std::thread::scope(|sc| -> io::Result<()> {
        let areas = &areas;
        let point = &point;
        let blobs = &blobs;
        let worker = sc.spawn(move || -> io::Result<()> {
            let send = |seq: usize, out: Vec<Place>| {
                let _ = tx.send((seq, out));
            };
            // (in rounds of 64 blocks: a slow block holds back at most one round of later batches)
            let rounds = |from: usize, to: usize, work: &(dyn Fn(usize, &Block) + Sync)| -> io::Result<()> {
                let mut at = from;
                while at < to {
                    let end = (at + 64).min(to);
                    each_block(path, &blobs[at..end], threads, || (), |i, b, _| work(at + i, b))?;
                    at = end;
                }
                Ok(())
            };
            rounds(0, w0, &|seq, b| {
                let mut out = Vec::new();
                b.nodes(|id, x, y, tags| {
                    if interesting(tags) {
                        out.extend(to_place(cc, tags, b'N', id, x, y, None, areas, langs));
                    }
                });
                send(seq, out);
            })?;
            rounds(w0, r0, &|seq, b| {
                let mut out = Vec::new();
                let mut some = Vec::new();
                b.ways(|id, tags, refs| {
                    if !interesting(tags) {
                        return;
                    }
                    some.clear();
                    sample(refs, &mut some);
                    let pts: Vec<(i32, i32)> = some.iter().filter_map(|&r| point(r)).collect();
                    if pts.is_empty() {
                        return;
                    }
                    let mut bb = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
                    for p in &pts {
                        bb = [bb[0].min(p.0), bb[1].min(p.1), bb[2].max(p.0), bb[3].max(p.1)];
                    }
                    // a street's point is a node on it, a building's the middle of its box (widen to i64 to avoid i32 overflow near +/-180 deg)
                    let (x, y) = if tag(tags, "highway").is_empty() {
                        (((bb[0] as i64 + bb[2] as i64) / 2) as i32, ((bb[1] as i64 + bb[3] as i64) / 2) as i32)
                    } else {
                        pts[pts.len() / 2]
                    };
                    out.extend(to_place(cc, tags, b'W', id, x, y, Some(bb), areas, langs));
                });
                send(seq, out);
            })?;
            // states and counties as places of their own
            let mut out = Vec::new();
            for a in areas.areas.iter().filter(|a| matches!(a.level, 4 | 6)) {
                let (x, y) = (((a.bbox[0] as i64 + a.bbox[2] as i64) / 2) as i32, ((a.bbox[1] as i64 + a.bbox[3] as i64) / 2) as i32);
                let f = areas.locate(x, y);
                out.push(Place {
                    kind: Kind::Place,
                    key: "boundary".into(),
                    value: "administrative".into(),
                    names: vec![a.name.clone()],
                    name_en: a.name_en.clone(),
                    state: if a.level == 6 { f.state.to_string() } else { String::new() },
                    cc: cc.to_string(),
                    lon: x as f64 / 1e7,
                    lat: y as f64 / 1e7,
                    bbox: Some([a.bbox[0] as f64 / 1e7, a.bbox[3] as f64 / 1e7, a.bbox[2] as f64 / 1e7, a.bbox[1] as f64 / 1e7]),
                    importance: if a.level == 4 { 0.5 } else { 0.35 } + if a.wikidata { 0.05 } else { 0.0 },
                    atype: if a.level == 4 { "state" } else { "county" }.into(),
                    ..Default::default()
                });
            }
            send(r0, out);
            Ok(())
        });
        let mut waiting: HashMap<usize, Vec<Place>> = HashMap::new();
        let mut next = 0;
        for (seq, batch) in rx {
            waiting.insert(seq, batch);
            while let Some(batch) = waiting.remove(&next) {
                next += 1;
                places += batch.len() as u64;
                batch.into_iter().for_each(&mut each);
            }
        }
        worker.join().expect("the reading threads")
    })?;
    Ok(Stats { blobs: blobs.len(), boundaries: n_areas, nodes_kept: ids.len(), places })
}
