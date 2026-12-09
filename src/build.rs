//! Building a shard: every source hands in `Place`s, the builder joins streets and their house numbers, ranks
//! the entries and writes the file.
//!
//! Entries are numbered by rank (importance first), so every posting list starts with its most important
//! entries and a search that cannot look at all of a common word's entries looks at the best ones.
use crate::category;
use crate::format::{self, put, put_signed, Meta, Sec, Writer, CELL, ENT_BLOCK, NONE, PFX_KEY, PFX_MIN_WORDS, PFX_TOP};
use crate::text;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::hash::BuildHasherDefault;
use std::io;
use std::path::Path;

/// Fast hasher for the builder's maps (never iterated, so the shard is unchanged).
#[derive(Default)]
struct Fx(u64);
impl std::hash::Hasher for Fx {
    fn write(&mut self, b: &[u8]) {
        for c in b.chunks(8) {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(w)).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
    }
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}
type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Kind {
    Place = 0,
    Street = 1,
    #[default]
    Poi = 2,
    /// an address without a name of its own: a house number on a street
    House = 3,
}

/// What a source knows about one object.
#[derive(Default, Clone, Debug)]
pub struct Place {
    pub kind: Kind,
    pub key: String,
    pub value: String,
    /// the name to show first, then every other name it is known by
    pub names: Vec<String>,
    pub name_en: String,
    pub housenumber: String,
    pub street: String,
    pub postcode: String,
    pub city: String,
    pub district: String,
    pub county: String,
    pub state: String,
    /// lower case ISO code
    pub cc: String,
    /// the neighbourhood or quarter in the town (Photon's `locality`)
    pub locality: String,
    pub lon: f64,
    pub lat: f64,
    /// west, north, east, south
    pub bbox: Option<[f64; 4]>,
    pub importance: f32,
    pub osm_type: u8,
    pub osm_id: u64,
    /// what it is as part of an address: "house", "street", "city", ... (format::ATYPE)
    pub atype: String,
    /// translated display names: (lang code: 1=de, 2=fr, 3=it, name)
    pub lang_names: Vec<(u8, String)>,
    /// simplified street polylines in 1e-5 degree units (for reverse geocoding)
    pub lines: Vec<Vec<(i32, i32)>>,
    /// (languages, street key, first-name key), computed on a reading thread
    pub keys: Option<Box<(u32, String, String)>>,
}

impl Place {
    pub fn precompute_keys(&mut self, langs: u32) {
        let house = !self.housenumber.is_empty() && !self.street.is_empty();
        let street = self.kind == Kind::Street && self.names.first().is_some_and(|n| !n.is_empty());
        if !house && !street {
            return;
        }
        let ks = if house { street_key_text(&self.street, langs) } else { String::new() };
        let kn = if street { street_key_text(&self.names[0], langs) } else { String::new() };
        self.keys = Some(Box::new((langs, ks, kn)));
    }
}

/// A street of an address register with all its house numbers.
pub struct RegisterStreet {
    pub names: Vec<String>,
    pub postcode: String,
    pub city: String,
    pub district: String,
    pub cc: String,
    /// number as written, lon, lat
    pub numbers: Vec<(String, f64, f64)>,
}

#[derive(Default)]
struct Interner {
    map: FxMap<Box<str>, u32>,
    list: Vec<Box<str>>,
}
impl Interner {
    fn new() -> Interner {
        let mut i = Interner::default();
        i.id("");
        i
    }
    fn id(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.map.get(s) {
            return i;
        }
        let i = self.list.len() as u32;
        self.list.push(s.into());
        self.map.insert(s.into(), i);
        i
    }
    fn get(&self, id: u32) -> &str {
        &self.list[id as usize]
    }
}

struct Draft {
    kind: u8,
    rank: u8,
    osm_type: u8,
    /// its point and extent come from its house numbers
    from_houses: bool,
    /// a street of an address register
    register: bool,
    class: u32,
    names: Vec<u32>,
    name_en: u32,
    street: u32,
    hnr: u32,
    postcode: u32,
    adm: u32,
    // 1e-7 degrees
    x: i32,
    y: i32,
    ext: [i32; 4],
    imp: f32,
    span: f32,
    osm_id: u64,
    nums: Vec<(u32, i32, i32)>,
    lang_names: Vec<(u8, u32)>,
    lines: Vec<Vec<(i32, i32)>>,
}

struct House {
    key: u32,
    street: u32,
    adm: u32,
    postcode: u32,
    hn: u32,
    x: i32,
    y: i32,
}

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub places: u64,
    pub streets: u64,
    pub street_pieces_joined: u64,
    /// pieces of streets made for the houses of a part of a town the street's entry does not name
    pub street_parts: u64,
    pub pois: u64,
    pub houses_seen: u64,
    pub register_streets: u64,
    pub register_numbers: u64,
    pub entries: u64,
    pub house_numbers: u64,
    pub words: u64,
    pub postings: u64,
    pub bytes: u64,
}

pub struct Builder {
    pub cc: String,
    pub langs: u32,
    pub sources: Vec<String>,
    pub data_date: String,
    pub countries: BTreeMap<String, BTreeMap<String, String>>,
    pub stats: Stats,
    strs: Interner,
    keys: Interner,
    classes: Vec<(u32, u32)>,
    class_at: FxMap<(u32, u32), u32>,
    adms: Vec<[u32; 6]>,
    adm_at: FxMap<[u32; 6], u32>,
    drafts: Vec<Draft>,
    houses: Vec<House>,
    street_at: FxMap<(u32, u32, u32), u32>,
    by_name: FxMap<u32, Vec<u32>>,
}

fn e7(v: f64) -> i32 {
    (v * 1e7).round() as i32
}
fn unit(v7: i32) -> i32 {
    (v7 as f64 / 100.0).round() as i32
}
fn km(ax: i32, ay: i32, bx: i32, by: i32) -> f64 {
    let lat = (ay as f64 / 1e7).to_radians();
    ((ax - bx) as f64 / 1e7 * 111.32 * lat.cos()).hypot((ay - by) as f64 / 1e7 * 110.54)
}
fn leading(h: &str) -> u32 {
    let d: String = h.chars().take_while(|c| c.is_ascii_digit()).collect();
    d.parse().unwrap_or(u32::MAX)
}
pub fn norm_num(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}
pub fn street_key_text(name: &str, langs: u32) -> String {
    text::words(name, langs).join(" ")
}

impl Builder {
    pub fn new(cc: &str, langs: u32) -> Builder {
        Builder {
            cc: cc.to_string(),
            langs,
            sources: Vec::new(),
            data_date: String::new(),
            countries: BTreeMap::new(),
            stats: Stats::default(),
            strs: Interner::new(),
            keys: Interner::new(),
            classes: Vec::new(),
            class_at: FxMap::default(),
            adms: Vec::new(),
            adm_at: FxMap::default(),
            drafts: Vec::new(),
            houses: Vec::new(),
            street_at: FxMap::default(),
            by_name: FxMap::default(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.drafts.is_empty() && self.houses.is_empty()
    }
    fn class(&mut self, key: &str, value: &str) -> u32 {
        let k = (self.strs.id(key), self.strs.id(value));
        if let Some(&c) = self.class_at.get(&k) {
            return c;
        }
        self.classes.push(k);
        self.class_at.insert(k, self.classes.len() as u32 - 1);
        self.classes.len() as u32 - 1
    }
    fn adm(&mut self, city: &str, district: &str, county: &str, state: &str, cc: &str, locality: &str) -> u32 {
        let k = [self.strs.id(city), self.strs.id(district), self.strs.id(county), self.strs.id(state), self.strs.id(cc), self.strs.id(locality)];
        self.adm_of(k)
    }
    fn adm_of(&mut self, k: [u32; 6]) -> u32 {
        if let Some(&a) = self.adm_at.get(&k) {
            return a;
        }
        self.adms.push(k);
        self.adm_at.insert(k, self.adms.len() as u32 - 1);
        self.adms.len() as u32 - 1
    }
    fn street_key(&mut self, name: &str) -> u32 {
        let k = street_key_text(name, self.langs);
        self.keys.id(&k)
    }
    /// Uses the precomputed key when the languages match.
    fn place_key(&mut self, p: &Place, first_name: bool) -> u32 {
        match p.keys.as_deref() {
            Some((langs, ks, kn)) if *langs == self.langs => self.keys.id(if first_name { kn } else { ks }),
            _ => self.street_key(if first_name { &p.names[0] } else { &p.street }),
        }
    }

    pub fn add_register_street(&mut self, s: RegisterStreet) {
        if s.names.is_empty() || s.numbers.is_empty() {
            return;
        }
        let key = self.street_key(&s.names[0]);
        let adm = self.adm(&s.city, &s.district, "", "", &s.cc, "");
        let postcode = self.strs.id(&s.postcode);
        let class = self.class("highway", "residential");
        let names = s.names.iter().map(|n| self.strs.id(n)).collect();
        let mut nums = Vec::with_capacity(s.numbers.len());
        let (mut x, mut y) = (0, 0);
        for (h, lon, lat) in &s.numbers {
            (x, y) = (e7(*lon), e7(*lat));
            if !h.is_empty() {
                nums.push((self.strs.id(h), x, y));
            }
        }
        self.stats.register_streets += 1;
        self.stats.register_numbers += nums.len() as u64;
        // (a street's weight before the map's importance joins it: how many houses it has)
        let imp = 0.05 + 0.01 * (s.numbers.len() as f32).ln_1p().min(5.0);
        let (ext, px, py) = spread(s.numbers.iter().map(|n| (e7(n.1), e7(n.2)))).unwrap_or(([0; 4], x, y));
        let id = self.drafts.len() as u32;
        self.drafts.push(Draft {
            kind: Kind::Street as u8,
            rank: 1,
            osm_type: 0,
            from_houses: false,
            register: true,
            class,
            names,
            name_en: 0,
            street: 0,
            hnr: 0,
            postcode,
            adm,
            x: px,
            y: py,
            ext,
            imp,
            span: 0.0,
            osm_id: 0,
            nums,
            lang_names: Vec::new(),
            lines: Vec::new(),
        });
        let city = self.adms[adm as usize][0];
        self.street_at.insert((key, city, postcode), id);
        self.by_name.entry(key).or_default().push(id);
    }

    pub fn add(&mut self, p: &Place) {
        let (x, y) = (e7(p.lon), e7(p.lat));
        let adm = self.adm(&p.city, &p.district, &p.county, &p.state, &p.cc, &p.locality);
        let postcode = self.strs.id(&p.postcode);
        if !p.housenumber.is_empty() && !p.street.is_empty() && p.housenumber.len() <= 24 {
            self.stats.houses_seen += 1;
            let key = self.place_key(p, false);
            let (street, hn) = (self.strs.id(&p.street), self.strs.id(p.housenumber.trim()));
            self.houses.push(House { key, street, adm, postcode, hn, x, y });
        }
        if p.kind == Kind::House || p.names.is_empty() || p.names[0].is_empty() {
            return;
        }
        let ext = p.bbox.map(|b| [e7(b[0]), e7(b[1]), e7(b[2]), e7(b[3])]).unwrap_or([0; 4]);
        let span = p.bbox.map(|b| ((b[2] - b[0]).abs() + (b[1] - b[3]).abs()) as f32).unwrap_or(0.0);
        let names: Vec<u32> = p.names.iter().map(|n| self.strs.id(n)).collect();
        if p.kind == Kind::Street {
            let key = self.place_key(p, true);
            let city = self.adms[adm as usize][0];
            let mut target = self.street_at.get(&(key, city, postcode)).copied();
            if target.is_none() {
                // a piece of a street already known under another postcode, or of a register street nearby;
                // never merge non-register streets across different towns
                let mut best = (1.5f64, None);
                for &i in self.by_name.get(&key).map(|v| v.as_slice()).unwrap_or(&[]) {
                    let d = &self.drafts[i as usize];
                    if !d.register && self.adms[d.adm as usize][0] != city {
                        continue;
                    }
                    let m = km(d.x, d.y, x, y);
                    if m < best.0 {
                        best = (m, Some(i));
                    }
                }
                target = best.1;
            }
            if let Some(i) = target {
                self.stats.street_pieces_joined += 1;
                let class = if p.key == "highway" { self.class("highway", &p.value) } else { u32::MAX };
                let extra_langs: Vec<(u8, u32)> = p.lang_names.iter().map(|(l, s)| (*l, self.strs.id(s))).collect();
                let d = &mut self.drafts[i as usize];
                if d.osm_id == 0 || span > d.span {
                    d.osm_type = p.osm_type;
                    d.osm_id = p.osm_id;
                    if class != u32::MAX {
                        d.class = class;
                    }
                    if d.nums.is_empty() {
                        d.x = x;
                        d.y = y;
                    }
                    d.span = span;
                }
                d.imp = d.imp.max(p.importance);
                if ext != [0; 4] {
                    d.ext = if d.ext == [0; 4] {
                        ext
                    } else {
                        [d.ext[0].min(ext[0]), d.ext[1].max(ext[1]), d.ext[2].max(ext[2]), d.ext[3].min(ext[3])]
                    };
                }
                for n in &names[1..] {
                    if !d.names.contains(n) && d.names.len() < 12 {
                        d.names.push(*n);
                    }
                }
                for (l, sid) in extra_langs {
                    if !d.lang_names.iter().any(|x| x.0 == l) {
                        d.lang_names.push((l, sid));
                    }
                }
                for line in &p.lines {
                    if d.lines.len() >= 16 {
                        break;
                    }
                    if line.len() >= 2 && !d.lines.iter().any(|l| l.first() == line.first() && l.last() == line.last()) {
                        d.lines.push(line.clone());
                    }
                }
                return;
            }
            let id = self.drafts.len() as u32;
            self.street_at.insert((key, city, postcode), id);
            self.by_name.entry(key).or_default().push(id);
            self.stats.streets += 1;
        } else if p.kind == Kind::Place {
            self.stats.places += 1;
        } else {
            self.stats.pois += 1;
        }
        let class = self.class(&p.key, &p.value);
        let poi = p.kind == Kind::Poi;
        let rank = match p.kind {
            Kind::Street => 1,
            Kind::Place => format::atype(&p.atype) | format::psize(&p.key, &p.value) << 4,
            _ => 0,
        };
        let lang_names: Vec<(u8, u32)> = p.lang_names.iter().map(|(l, s)| (*l, self.strs.id(s))).collect();
        let d = Draft {
            kind: p.kind as u8,
            rank,
            osm_type: p.osm_type,
            from_houses: false,
            register: false,
            class,
            names,
            name_en: self.strs.id(&p.name_en),
            street: if poi { self.strs.id(&p.street) } else { 0 },
            hnr: if poi { self.strs.id(&p.housenumber) } else { 0 },
            postcode,
            adm,
            x,
            y,
            ext,
            imp: {
                // subtle street-class tie-breaker (zero index size cost; breaks ties between equal street names)
                let bonus = if p.kind == Kind::Street && p.key == "highway" {
                    match p.value.as_str() {
                        "motorway" | "trunk" | "primary" => 0.02,
                        "secondary" | "tertiary" => 0.01,
                        "residential" | "living_street" | "pedestrian" => 0.005,
                        _ => 0.0,
                    }
                } else {
                    0.0
                };
                (p.importance + bonus).min(1.0)
            },
            span,
            osm_id: p.osm_id,
            nums: Vec::new(),
            lang_names,
            lines: p.lines.clone(),
        };
        self.drafts.push(d);
    }

    /// House numbers onto their streets: the street of that name in that town and postcode, else the nearest
    /// street of that name, else a street made of the addresses themselves.
    /// The street a house belongs to, if it is known: by name, town and postcode, else the nearest of that name
    /// within 2 km.
    fn street_of(&self, h: &House) -> Option<u32> {
        let city = self.adms[h.adm as usize][0];
        if let Some(&t) = self.street_at.get(&(h.key, city, h.postcode)) {
            return Some(t);
        }
        let mut best = (2.0f64, None);
        for &i in self.by_name.get(&h.key).map(|v| v.as_slice()).unwrap_or(&[]) {
            let d = &self.drafts[i as usize];
            // (a street of the same name in the next town is another street; a register names towns its own way,
            // so its streets are matched by distance alone)
            if !d.register && self.adms[d.adm as usize][0] != city {
                continue;
            }
            let m = km(d.x, d.y, h.x, h.y);
            if m < best.0 {
                best = (m, Some(i));
            }
        }
        best.1
    }

    fn attach_houses(&mut self) {
        let houses = std::mem::take(&mut self.houses);
        let class = self.class("highway", "residential");
        let empty = self.strs.id("");
        // pieces of a street for the houses of one part of the town (suburb or district) that the street's own
        // entry does not name: "Fischerweg 5a, Nofels" where the street is known as "Fischerweg, Feldkirch"
        let mut part_at: HashMap<(u32, u32, u32, u32), u32> = HashMap::new();
        // (piece, the street it was taken from)
        let mut taken: Vec<(u32, u32)> = Vec::new();
        // a register's street that names no part of the town takes the part most of its houses on the map name
        // (the others get pieces of their own, below)
        let mut tally: HashMap<(u32, u32), u32> = HashMap::new();
        // (and the county, state and locality a register does not name, from its houses on the map)
        let mut above: HashMap<u32, (u32, u32, u32)> = HashMap::new();
        for h in &houses {
            let part = self.adms[h.adm as usize][1];
            if let Some(t) = self.street_of(h) {
                let ha = self.adms[h.adm as usize];
                if self.drafts[t as usize].register && (ha[3] != empty || ha[5] != empty) {
                    let e = above.entry(t).or_insert((empty, empty, empty));
                    if e.0 == empty && ha[2] != empty {
                        e.0 = ha[2];
                    }
                    if e.1 == empty && ha[3] != empty {
                        e.1 = ha[3];
                    }
                    if e.2 == empty && ha[5] != empty {
                        e.2 = ha[5];
                    }
                }
            }
            if part == empty {
                continue;
            }
            if let Some(t) = self.street_of(h) {
                let d = &self.drafts[t as usize];
                if d.register && self.adms[d.adm as usize][1] == empty {
                    *tally.entry((t, part)).or_default() += 1;
                }
            }
        }
        let mut most: HashMap<u32, (u32, u32)> = HashMap::new();
        for (&(t, part), &n) in &tally {
            let m = most.entry(t).or_insert((0, part));
            if (n, part) > (m.0, m.1) {
                *m = (n, part);
            }
        }
        for (t, (_, part)) in most {
            let mut k = self.adms[self.drafts[t as usize].adm as usize];
            k[1] = part;
            self.drafts[t as usize].adm = self.adm_of(k);
        }
        for (t, (county, state, loc)) in above {
            let mut k = self.adms[self.drafts[t as usize].adm as usize];
            let mut changed = false;
            if k[2] == empty && county != empty {
                k[2] = county;
                changed = true;
            }
            if k[3] == empty && state != empty {
                k[3] = state;
                changed = true;
            }
            if k[5] == empty && loc != empty {
                k[5] = loc;
                changed = true;
            }
            if changed {
                self.drafts[t as usize].adm = self.adm_of(k);
            }
        }
        for h in &houses {
            let city = self.adms[h.adm as usize][0];
            let part = self.adms[h.adm as usize][1];
            let mut target = self.street_of(h);
            if let Some(t) = target {
                let d = &self.drafts[t as usize];
                if part != empty && self.adms[d.adm as usize][1] != part {
                    let (p_osm_type, p_osm_id, p_class) = (d.osm_type, d.osm_id, d.class);
                    let piece = *part_at.entry((h.key, city, h.postcode, part)).or_insert_with(|| {
                        let id = self.drafts.len() as u32;
                        self.drafts.push(Draft {
                            kind: Kind::Street as u8,
                            rank: 1,
                            osm_type: p_osm_type,
                            from_houses: true,
                            register: false,
                            class: p_class,
                            names: vec![h.street],
                            name_en: 0,
                            street: 0,
                            hnr: 0,
                            postcode: h.postcode,
                            adm: h.adm,
                            x: h.x,
                            y: h.y,
                            ext: [0; 4],
                            imp: 0.05,
                            span: 0.0,
                            osm_id: p_osm_id,
                            nums: Vec::new(),
                            lang_names: Vec::new(),
                            lines: Vec::new(),
                        });
                        self.stats.streets += 1;
                        self.stats.street_parts += 1;
                        id
                    });
                    taken.push((piece, t));
                    target = Some(piece);
                }
            }
            let i = target.unwrap_or_else(|| {
                let id = self.drafts.len() as u32;
                self.drafts.push(Draft {
                    kind: Kind::Street as u8,
                    rank: 1,
                    osm_type: 0,
                    from_houses: true,
                    register: false,
                    class,
                    names: vec![h.street],
                    name_en: 0,
                    street: 0,
                    hnr: 0,
                    postcode: h.postcode,
                    adm: h.adm,
                    x: h.x,
                    y: h.y,
                    ext: [0; 4],
                    imp: 0.05,
                    span: 0.0,
                    osm_id: 0,
                    nums: Vec::new(),
                    lang_names: Vec::new(),
                    lines: Vec::new(),
                });
                self.street_at.insert((h.key, city, h.postcode), id);
                self.by_name.entry(h.key).or_default().push(id);
                self.stats.streets += 1;
                id
            });
            let d = &mut self.drafts[i as usize];
            if d.nums.len() < 30_000 {
                d.nums.push((h.hn, h.x, h.y));
            }
        }
        // a number a piece holds is not also on the street it was taken from (a register's street names the same
        // houses without the part of the town)
        taken.sort_unstable();
        taken.dedup();
        for &(piece, from) in &taken {
            if !self.drafts[from as usize].register {
                continue;
            }
            let have: std::collections::HashSet<String> = self.drafts[piece as usize].nums.iter().map(|n| norm_num(self.strs.get(n.0))).collect();
            let strs = &self.strs;
            self.drafts[from as usize].nums.retain(|n| !have.contains(&norm_num(strs.get(n.0))));
        }
        for d in self.drafts.iter_mut().filter(|d| d.from_houses) {
            if let Some((ext, x, y)) = spread(d.nums.iter().map(|n| (n.1, n.2))) {
                (d.x, d.y) = (x, y);
                if d.nums.len() > 1 {
                    d.ext = ext;
                }
            }
            d.imp = 0.05 + 0.01 * (d.nums.len() as f32).ln_1p().min(5.0);
        }
    }

    pub fn finish(mut self, out: &Path, built: &str) -> io::Result<Stats> {
        self.attach_houses();
        self.street_at = FxMap::default();
        self.by_name = FxMap::default();
        let langs = self.langs;
        let strs = &self.strs;
        let classes = &self.classes;

        // ---- rank: importance, places a little before streets before objects
        let rank = |d: &Draft| {
            d.imp
                + match (d.kind, strs.get(classes[d.class as usize].1)) {
                    (0, "city") => 0.3,
                    (0, "town") => 0.2,
                    (0, "village" | "suburb" | "borough") => 0.1,
                    (0, _) => 0.02,
                    (1, _) => 0.03,
                    _ => 0.0,
                }
        };
        let mut drafts = std::mem::take(&mut self.drafts);
        drafts.sort_by(|a, b| rank(b).total_cmp(&rank(a)));
        let n = drafts.len();

        // ---- house numbers in order, each spelling once (the first source to name it wins)
        for d in drafts.iter_mut() {
            if d.nums.is_empty() {
                continue;
            }
            let mut keyed: Vec<(u32, String, (u32, i32, i32))> =
                d.nums.drain(..).map(|n| (leading(strs.get(n.0)), norm_num(strs.get(n.0)), n)).collect();
            keyed.sort_by(|a, b| (a.0, a.1.len(), &a.1).cmp(&(b.0, b.1.len(), &b.1)));
            keyed.dedup_by(|a, b| a.1 == b.1);
            d.nums = keyed.into_iter().map(|k| k.2).collect();
            d.nums.shrink_to_fit();
        }

        // ---- words: every entry's names and extras, every place tuple's and every class's words
        let mut words = Interner::default();
        let mut tok: Vec<u32> = Vec::new();
        let mut tok_at: Vec<u32> = Vec::with_capacity(n + 1);
        let mut counts: Vec<[u8; 4]> = Vec::with_capacity(n);
        let mut joined: Vec<bool> = Vec::with_capacity(n);
        let plain = |w: &str| w.is_ascii() || !text::words(w, 0).iter().any(|x| x != w);
        for d in &drafts {
            tok_at.push(tok.len() as u32);
            let (mut nn, mut xx): (Vec<u32>, Vec<u32>) = (Vec::new(), Vec::new());
            let push = |t: u32, list: &mut Vec<u32>, cap: usize| {
                if !list.contains(&t) && list.len() < cap {
                    list.push(t)
                }
            };
            let disp = text::words(strs.get(d.names[0]), langs);
            for w in &disp {
                push(words.id(w), &mut nn, 40);
            }
            let nw = nn.len() as u8;
            let join = (2..=4).contains(&disp.len()) && disp.iter().all(|w| plain(w)) && disp.concat().len() <= 40;
            if join {
                push(words.id(&disp.concat()), &mut xx, 24);
            }
            for name in &d.names[1..] {
                let ws = text::words(strs.get(*name), langs);
                for w in &ws {
                    push(words.id(w), &mut nn, 40);
                }
                if (2..=4).contains(&ws.len()) && ws.iter().all(|w| plain(w)) && ws.concat().len() <= 40 {
                    push(words.id(&ws.concat()), &mut xx, 24);
                }
            }
            for w in &disp {
                if let Some((stem, suffix)) = text::split_suffix(w, langs) {
                    push(words.id(stem), &mut xx, 24);
                    push(words.id(suffix), &mut xx, 24);
                }
            }
            for i in 0..nn.len() {
                if let Some(t) = text::translit(words.get(nn[i])) {
                    let t = words.id(&t);
                    if !nn.contains(&t) {
                        push(t, &mut xx, 24);
                    }
                }
            }
            // a named object's street: "Billa Mariahilfer Straße"
            let mut cc: Vec<u32> = Vec::new();
            if d.street != 0 {
                for w in text::words(strs.get(d.street), langs) {
                    let t = words.id(&w);
                    if !nn.contains(&t) && !xx.contains(&t) {
                        push(t, &mut cc, 8);
                    }
                }
            }
            joined.push(join);
            counts.push([nw, nn.len() as u8, xx.len() as u8, cc.len() as u8]);
            tok.extend_from_slice(&nn);
            tok.extend_from_slice(&xx);
            tok.extend_from_slice(&cc);
        }
        tok_at.push(tok.len() as u32);
        let mut adm_words: Vec<(Vec<u32>, Vec<u32>)> = Vec::with_capacity(self.adms.len());
        for a in &self.adms {
            let mut near = Vec::new();
            for f in [a[0], a[1], a[5]] {
                for w in text::words(strs.get(f), langs) {
                    for w in std::iter::once(text::translit(&w)).flatten().chain(std::iter::once(w.clone())) {
                        let t = words.id(&w);
                        if !near.contains(&t) {
                            near.push(t);
                        }
                    }
                }
            }
            let mut far = Vec::new();
            let mut texts: Vec<String> = vec![strs.get(a[2]).to_string(), strs.get(a[3]).to_string()];
            if let Some(c) = self.countries.get(strs.get(a[4])) {
                texts.extend(c.values().cloned());
            }
            for f in &texts {
                for w in text::words(f, langs) {
                    for w in std::iter::once(text::translit(&w)).flatten().chain(std::iter::once(w.clone())) {
                        let t = words.id(&w);
                        if !far.contains(&t) && !near.contains(&t) && far.len() < 32 {
                            far.push(t);
                        }
                    }
                }
            }
            adm_words.push((near, far));
        }
        let mut class_words: Vec<Vec<u32>> = Vec::with_capacity(classes.len());
        for (k, v) in classes {
            let mut list = Vec::new();
            for c in category::words(strs.get(*k), strs.get(*v), langs) {
                for w in text::words(c, langs) {
                    let t = words.id(&w);
                    if !list.contains(&t) {
                        list.push(t);
                    }
                }
            }
            class_words.push(list);
        }
        // the dictionary sorted (words that begin alike are one range), numbers rewritten
        let n_words = words.list.len();
        let mut order: Vec<u32> = (0..n_words as u32).collect();
        order.sort_unstable_by(|&a, &b| words.list[a as usize].cmp(&words.list[b as usize]));
        let mut new_id = vec![0u32; n_words];
        for (i, &o) in order.iter().enumerate() {
            new_id[o as usize] = i as u32;
        }
        let dict: Vec<Box<str>> = order.iter().map(|&o| std::mem::take(&mut words.list[o as usize])).collect();
        drop(words);
        drop(order);
        for t in tok.iter_mut() {
            *t = new_id[*t as usize];
        }
        for (a, b) in adm_words.iter_mut() {
            a.iter_mut().chain(b.iter_mut()).for_each(|t| *t = new_id[*t as usize]);
        }
        for l in class_words.iter_mut() {
            l.iter_mut().for_each(|t| *t = new_id[*t as usize]);
        }
        drop(new_id);

        // ---- postings: an entry is listed under its names, its extras, its street's words and what its kind is called
        let mut post_at = vec![0u32; n_words + 1];
        let each_word = |i: usize, f: &mut dyn FnMut(u32)| {
            for &t in &tok[tok_at[i] as usize..tok_at[i + 1] as usize] {
                f(t);
            }
            for &t in &class_words[drafts[i].class as usize] {
                f(t);
            }
        };
        for i in 0..n {
            each_word(i, &mut |t| post_at[t as usize + 1] += 1);
        }
        for i in 0..n_words {
            post_at[i + 1] += post_at[i];
        }
        let mut fill = post_at.clone();
        let mut post = vec![0u32; post_at[n_words] as usize];
        for i in 0..n {
            each_word(i, &mut |t| {
                post[fill[t as usize] as usize] = i as u32;
                fill[t as usize] += 1;
            });
        }
        drop(fill);
        let list = |w: usize| &post[post_at[w] as usize..post_at[w + 1] as usize];

        // ---- strings in use, sorted
        let mut used = vec![false; strs.list.len()];
        for d in &drafts {
            for &s in d.names.iter().chain([d.name_en, d.street, d.hnr, d.postcode].iter()) {
                used[s as usize] = true;
            }
            for &(_, s) in &d.lang_names {
                used[s as usize] = true;
            }
        }
        for a in &self.adms {
            a.iter().for_each(|&s| used[s as usize] = true);
        }
        for (k, v) in classes {
            used[*k as usize] = true;
            used[*v as usize] = true;
        }
        used[0] = false;
        let mut sorted: Vec<u32> = (0..strs.list.len() as u32).filter(|&i| used[i as usize]).collect();
        sorted.sort_unstable_by(|&a, &b| strs.list[a as usize].cmp(&strs.list[b as usize]));
        let mut sid = vec![NONE; strs.list.len()];
        for (i, &o) in sorted.iter().enumerate() {
            sid[o as usize] = i as u32;
        }
        // (a string number plus one, 0 for none)
        let opt = |s: u32| if s == 0 { 0u64 } else { sid[s as usize] as u64 + 1 };

        // ---- the file
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for d in &drafts {
            let (x, y) = (unit(d.x), unit(d.y));
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
        if n == 0 {
            (x0, y0, x1, y1) = (0, 0, 0, 0);
        }
        let house_numbers: u64 = drafts.iter().map(|d| d.nums.len() as u64).sum();
        let meta = Meta {
            cc: self.cc.clone(),
            langs,
            built: built.to_string(),
            data_date: self.data_date.clone(),
            sources: self.sources.clone(),
            entries: n as u64,
            words: n_words as u64,
            strings: sorted.len() as u64,
            house_numbers,
            bbox: [x0 as f64 / 1e5, y0 as f64 / 1e5, x1 as f64 / 1e5, y1 as f64 / 1e5],
            origin: [x0, y0],
            countries: self.countries.clone(),
        };
        let tmp = out.with_extension("part");
        let mut w = Writer::create(&tmp)?;
        w.section(Sec::Meta, &serde_json::to_vec(&meta).unwrap())?;

        w.begin(Sec::StrData)?;
        let names: Vec<&str> = sorted.iter().map(|&o| strs.get(o)).collect();
        let blocks = format::write_front_coded(&mut w, &names)?;
        w.end();
        w.section_u32(Sec::StrBlocks, &blocks)?;
        drop(names);

        w.begin(Sec::DictData)?;
        let blocks = format::write_front_coded(&mut w, &dict)?;
        w.end();
        w.section_u32(Sec::DictBlocks, &blocks)?;
        let masks: Vec<u64> = dict.iter().map(|d| text::mask(d)).collect();
        w.section_u64(Sec::DictMask, &masks)?;
        drop(masks);
        let pairs: Vec<u64> = dict.iter().map(|d| text::pairs(d)).collect();
        w.section_u64(Sec::DictPairs, &pairs)?;
        drop(pairs);
        let lens: Vec<u8> = dict.iter().map(|d| d.chars().count().min(255) as u8).collect();
        w.section(Sec::DictLen, &lens)?;

        // postings: how many, then the gaps between entry numbers
        let mut off = Vec::with_capacity(n_words + 1);
        let mut buf = Vec::new();
        w.begin(Sec::PostData)?;
        for i in 0..n_words {
            assert!(w.len() <= u32::MAX as u64, "postings over 4 GB: split the shard");
            off.push(w.len() as u32);
            let l = list(i);
            if l.is_empty() {
                continue;
            }
            buf.clear();
            put(l.len() as u64, &mut buf);
            let mut last = 0;
            for &e in l {
                put((e - last) as u64, &mut buf);
                last = e;
            }
            w.write(&buf)?;
        }
        off.push(w.len() as u32);
        w.end();
        w.section_u32(Sec::PostOff, &off)?;

        // the house numbers of each street
        let mut num_at = vec![0u64; n];
        w.begin(Sec::NumData)?;
        for (i, d) in drafts.iter().enumerate() {
            if d.nums.is_empty() {
                continue;
            }
            num_at[i] = w.len();
            buf.clear();
            let (mut pn, mut px, mut py) = (0u32, unit(d.x), unit(d.y));
            for (h, x, y) in &d.nums {
                let h = strs.get(*h);
                let lead = leading(h);
                let digits = h.chars().take_while(|c| c.is_ascii_digit()).count();
                let rest = if lead == u32::MAX { h } else { &h[digits..] };
                let rest = &rest[..rest.len().min(255)];
                let rest = if rest.is_char_boundary(rest.len()) { rest } else { "" };
                let v = if lead == u32::MAX {
                    2
                } else {
                    let dn = lead - pn;
                    pn = lead;
                    (dn as u64) << 2
                };
                put(v | u64::from(!rest.is_empty()), &mut buf);
                if !rest.is_empty() {
                    buf.push(rest.len() as u8);
                    buf.extend_from_slice(rest.as_bytes());
                }
                let (ux, uy) = (unit(*x), unit(*y));
                put_signed((ux - px) as i64, &mut buf);
                put_signed((uy - py) as i64, &mut buf);
                (px, py) = (ux, uy);
            }
            w.write(&buf)?;
        }
        w.end();

        // the entries
        let mut blocks: Vec<u64> = Vec::with_capacity(n / ENT_BLOCK + 1);
        let mut rec = Vec::new();
        w.begin(Sec::EntData)?;
        for (i, d) in drafts.iter().enumerate() {
            if i % ENT_BLOCK == 0 {
                blocks.push(w.len());
            }
            rec.clear();
            let has_addr = d.street != 0 || d.hnr != 0;
            let mut flags = d.kind;
            if d.ext != [0; 4] {
                flags |= format::F_EXT;
            }
            if !d.nums.is_empty() {
                flags |= format::F_NUM;
            }
            if d.osm_id != 0 {
                flags |= format::F_OSM;
            }
            if d.name_en != 0 && d.name_en != d.names[0] {
                flags |= format::F_EN;
            }
            if has_addr {
                flags |= format::F_ADDR;
            }
            if joined[i] {
                flags |= format::F_JOINED;
            }
            rec.push(flags);
            put(d.class as u64, &mut rec);
            put(sid[d.names[0] as usize] as u64, &mut rec);
            put(d.adm as u64 + 1, &mut rec);
            put(opt(d.postcode), &mut rec);
            let (x, y) = (unit(d.x), unit(d.y));
            put((x - x0) as u64, &mut rec);
            put((y - y0) as u64, &mut rec);
            rec.push((d.imp.clamp(0.0, 1.0) * 255.0).round() as u8);
            rec.push(d.rank);
            if flags & format::F_OSM != 0 {
                rec.push(d.osm_type);
                put(d.osm_id, &mut rec);
            }
            if flags & format::F_EXT != 0 {
                let e = d.ext.map(unit);
                put((x - e[0]).max(0) as u64, &mut rec);
                put((e[1] - y).max(0) as u64, &mut rec);
                put((e[2] - x).max(0) as u64, &mut rec);
                put((y - e[3]).max(0) as u64, &mut rec);
            }
            if flags & format::F_EN != 0 {
                put(sid[d.name_en as usize] as u64, &mut rec);
            }
            if has_addr {
                put(opt(d.street), &mut rec);
                put(opt(d.hnr), &mut rec);
            }
            rec.extend_from_slice(&counts[i]);
            for &t in &tok[tok_at[i] as usize..tok_at[i + 1] as usize] {
                put(t as u64, &mut rec);
            }
            if flags & format::F_NUM != 0 {
                put(num_at[i], &mut rec);
                put(d.nums.len() as u64, &mut rec);
            }
            buf.clear();
            put(rec.len() as u64, &mut buf);
            w.write(&buf)?;
            w.write(&rec)?;
        }
        w.end();
        w.section_u64(Sec::EntBlocks, &blocks)?;

        // the place tuples and the classes
        let mut off = Vec::with_capacity(self.adms.len() + 1);
        w.begin(Sec::AdmData)?;
        for (a, (near, far)) in self.adms.iter().zip(&adm_words) {
            off.push(w.len() as u32);
            buf.clear();
            a.iter().for_each(|&s| put(opt(s), &mut buf));
            let mut t = Vec::new();
            near.iter().for_each(|&x| put(x as u64, &mut t));
            put(t.len() as u64, &mut buf);
            buf.extend_from_slice(&t);
            far.iter().for_each(|&x| put(x as u64, &mut buf));
            w.write(&buf)?;
        }
        off.push(w.len() as u32);
        w.end();
        w.section_u32(Sec::AdmOff, &off)?;
        // which tuples a word names, and which entries lie in a tuple: "Hauptstraße" in "Hanau" without looking at
        // every Hauptstraße of the country
        let mut named: Vec<u64> = Vec::new();
        for (a, (near, far)) in adm_words.iter().enumerate() {
            named.extend(near.iter().chain(far).map(|&t| (t as u64) << 32 | a as u64));
        }
        named.sort_unstable();
        w.section_u64(Sec::AdmWords, &named)?;
        drop(named);
        let mut mem_at = vec![0u32; self.adms.len() + 1];
        for d in &drafts {
            mem_at[d.adm as usize + 1] += 1;
        }
        for i in 0..self.adms.len() {
            mem_at[i + 1] += mem_at[i];
        }
        let mut fill = mem_at.clone();
        let mut mem = vec![0u32; n];
        for (i, d) in drafts.iter().enumerate() {
            mem[fill[d.adm as usize] as usize] = i as u32;
            fill[d.adm as usize] += 1;
        }
        let mut off = Vec::with_capacity(self.adms.len() + 1);
        w.begin(Sec::AdmMem)?;
        for a in 0..self.adms.len() {
            off.push(w.len() as u32);
            buf.clear();
            let mut last = 0;
            for &e in &mem[mem_at[a] as usize..mem_at[a + 1] as usize] {
                put((e - last) as u64, &mut buf);
                last = e;
            }
            w.write(&buf)?;
        }
        off.push(w.len() as u32);
        w.end();
        w.section_u32(Sec::AdmMemOff, &off)?;
        drop(mem);

        let mut off = Vec::with_capacity(classes.len() + 1);
        w.begin(Sec::ClsData)?;
        for ((k, v), list) in classes.iter().zip(&class_words) {
            off.push(w.len() as u32);
            buf.clear();
            put(sid[*k as usize] as u64, &mut buf);
            put(sid[*v as usize] as u64, &mut buf);
            list.iter().for_each(|&x| put(x as u64, &mut buf));
            w.write(&buf)?;
        }
        off.push(w.len() as u32);
        w.end();
        w.section_u32(Sec::ClsOff, &off)?;

        // the grid: the entries of every cell of about a kilometre, in rank order; streets with polylines are
        // placed in every cell their line crosses so reverse lookup finds long streets everywhere along them
        let (ox_cell, oy_cell) = (x0.div_euclid(CELL), y0.div_euclid(CELL));
        let mut cells: Vec<(u32, u32)> = Vec::with_capacity(n + n / 4);
        for (i, d) in drafts.iter().enumerate() {
            let push_cell = |ux: i32, uy: i32, cells: &mut Vec<(u32, u32)>| {
                let cx = (ux.div_euclid(CELL) - ox_cell).clamp(0, 65535) as u32;
                let cy = (uy.div_euclid(CELL) - oy_cell).clamp(0, 65535) as u32;
                cells.push((cx << 16 | cy, i as u32));
            };
            push_cell(unit(d.x), unit(d.y), &mut cells);
            for &(_, hx, hy) in &d.nums {
                push_cell(hx, hy, &mut cells);
            }
            for line in &d.lines {
                for seg in line.windows(2) {
                    let (ax, ay) = seg[0];
                    let (bx, by) = seg[1];
                    let steps = (((bx - ax).abs().max((by - ay).abs())) / (CELL / 2)).clamp(1, 64);
                    for s in 0..=steps {
                        let ux = ax + (bx - ax) * s / steps;
                        let uy = ay + (by - ay) * s / steps;
                        push_cell(ux, uy, &mut cells);
                    }
                }
            }
        }
        cells.sort_unstable();
        cells.dedup();
        let (mut keys, mut off) = (Vec::new(), Vec::new());
        w.begin(Sec::GridData)?;
        let mut i = 0;
        while i < cells.len() {
            keys.push(cells[i].0);
            off.push(w.len() as u32);
            buf.clear();
            let mut last = 0;
            let mut j = i;
            while j < cells.len() && cells[j].0 == cells[i].0 {
                put((cells[j].1 - last) as u64, &mut buf);
                last = cells[j].1;
                j += 1;
            }
            w.write(&buf)?;
            i = j;
        }
        off.push(w.len() as u32);
        w.end();
        w.section_u32(Sec::GridKeys, &keys)?;
        w.section_u32(Sec::GridOff, &off)?;
        drop(cells);

        // German sounds: words by their phonetic code
        let mut phon: Vec<u64> = Vec::new();
        if langs & text::DE != 0 {
            for (i, d) in dict.iter().enumerate() {
                if d.len() >= 4 && d.bytes().all(|b| b.is_ascii_lowercase()) {
                    let c = text::koeln(d);
                    if c.len() >= 3 {
                        phon.push((text::code_hash(&c) as u64) << 32 | i as u64);
                    }
                }
            }
            phon.sort_unstable();
        }
        w.section_u64(Sec::Phon, &phon)?;

        // very common beginnings of words keep their most important entries ready
        let mut pfx: Vec<([u8; PFX_KEY], Vec<u32>)> = Vec::new();
        for k in 1..=6usize {
            let cut = |s: &str| s.char_indices().nth(k).map(|(i, _)| i).or((s.chars().count() == k).then_some(s.len()));
            let mut i = 0;
            while i < n_words {
                let Some(end) = cut(&dict[i]) else {
                    i += 1;
                    continue;
                };
                let p = &dict[i][..end];
                let mut j = i + 1;
                while j < n_words && dict[j].starts_with(p) {
                    j += 1;
                }
                if j - i > PFX_MIN_WORDS && p.len() <= PFX_KEY {
                    let mut heap: BinaryHeap<u32> = BinaryHeap::new();
                    for wd in i..j {
                        for &e in list(wd) {
                            if heap.len() >= PFX_TOP * 2 {
                                if e >= *heap.peek().unwrap() {
                                    break;
                                }
                                heap.pop();
                            }
                            heap.push(e);
                        }
                    }
                    let mut top = heap.into_sorted_vec();
                    top.dedup();
                    top.truncate(PFX_TOP);
                    let mut key = [0u8; PFX_KEY];
                    key[..p.len()].copy_from_slice(p.as_bytes());
                    pfx.push((key, top));
                }
                i = j;
            }
        }
        pfx.sort();
        w.begin(Sec::PfxKeys)?;
        for (k, _) in &pfx {
            w.write(k)?;
        }
        w.end();
        w.begin(Sec::PfxIds)?;
        for (_, top) in &pfx {
            for i in 0..PFX_TOP {
                w.write(&top.get(i).copied().unwrap_or(NONE).to_le_bytes())?;
            }
        }
        w.end();

        // which one-degree cells of the world the shard has anything in
        let mut cover = vec![0u8; 360 * 180 / 8];
        for d in &drafts {
            let (x, y) = ((d.x as f64 / 1e7 + 180.0).floor() as i32, (d.y as f64 / 1e7 + 90.0).floor() as i32);
            if (0..360).contains(&x) && (0..180).contains(&y) {
                let bit = (y * 360 + x) as usize;
                cover[bit / 8] |= 1 << (bit % 8);
            }
        }
        w.section(Sec::Cover, &cover)?;

        // simplified street polylines for reverse geocoding
        let mut geom_off: Vec<u64> = Vec::new();
        w.begin(Sec::GeomData)?;
        for (i, d) in drafts.iter().enumerate() {
            if d.lines.is_empty() {
                continue;
            }
            let at = w.len();
            if at > u32::MAX as u64 {
                break;
            }
            geom_off.push((i as u64) << 32 | at);
            buf.clear();
            put(d.lines.len() as u64, &mut buf);
            let (ex, ey) = (unit(d.x), unit(d.y));
            for line in &d.lines {
                put(line.len() as u64, &mut buf);
                let (mut px, mut py) = (ex, ey);
                for &(ux, uy) in line {
                    put_signed((ux - px) as i64, &mut buf);
                    put_signed((uy - py) as i64, &mut buf);
                    (px, py) = (ux, uy);
                }
            }
            w.write(&buf)?;
        }
        w.end();
        w.section_u64(Sec::GeomOff, &geom_off)?;

        // translated display names (de, fr, it) when different from the primary name
        let mut lnames: Vec<u64> = Vec::new();
        for (i, d) in drafts.iter().enumerate() {
            let main_sid = sid[d.names[0] as usize];
            for &(code, s) in &d.lang_names {
                let ls = sid[s as usize];
                if ls != NONE && ls != main_sid && ls < (1 << 28) && (1..=15).contains(&code) {
                    lnames.push((i as u64) << 32 | ((code as u64) << 28) | ls as u64);
                }
            }
        }
        lnames.sort_unstable();
        lnames.dedup();
        w.section_u64(Sec::LangNames, &lnames)?;

        // compact per-shard word Bloom filter (~1.25 bytes/word) for World::guess() routing without faulting in
        // irrelevant shards' dictionaries under tight RAM caps
        let bloom_bytes = if n_words == 0 { 0 } else { (((n_words * 10 + 63) / 64) * 8).max(8) };
        let mut bloom = vec![0u8; bloom_bytes];
        if bloom_bytes > 0 {
            let bits = (bloom_bytes as u64) * 8;
            let mut set_word = |tag: u8, bytes: &[u8]| {
                let (h1, h2) = format::bloom_hashes(tag, bytes);
                let b1 = ((h1 as u128 * bits as u128) >> 64) as usize;
                let b2 = ((h2 as u128 * bits as u128) >> 64) as usize;
                bloom[b1 >> 3] |= 1 << (b1 & 7);
                bloom[b2 >> 3] |= 1 << (b2 & 7);
            };
            for wd in &dict {
                set_word(0, wd.as_bytes());
                if let Some(p3) = format::prefix3(wd) {
                    set_word(1, p3.as_bytes());
                }
            }
        }
        w.section(Sec::WordBloom, &bloom)?;

        let bytes = w.finish()?;
        std::fs::rename(&tmp, out)?;
        self.stats.entries = n as u64;
        self.stats.house_numbers = house_numbers;
        self.stats.words = n_words as u64;
        self.stats.postings = post.len() as u64;
        self.stats.bytes = bytes;
        Ok(self.stats)
    }
}

/// The extent of some points (west, north, east, south) and the one nearest their middle.
fn spread(points: impl Iterator<Item = (i32, i32)> + Clone) -> Option<([i32; 4], i32, i32)> {
    let mut xs: Vec<i32> = points.clone().map(|p| p.0).collect();
    let mut ys: Vec<i32> = points.clone().map(|p| p.1).collect();
    if xs.is_empty() {
        return None;
    }
    xs.sort_unstable();
    ys.sort_unstable();
    let (mx, my) = (xs[xs.len() / 2], ys[ys.len() / 2]);
    let best = points.min_by_key(|p| (p.0 - mx).abs() as i64 + (p.1 - my).abs() as i64)?;
    Some(([xs[0], *ys.last().unwrap(), *xs.last().unwrap(), ys[0]], best.0, best.1))
}
