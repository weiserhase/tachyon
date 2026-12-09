//! Source: a Photon JSON dump (Nominatim's view of OpenStreetMap, one object per line, sorted by country).
//!
//! The dump is read as a stream and never held in memory: every object becomes a `Place` and is handed on.
//! Of the dozens of translated names an object carries only the ones asked for are kept.
use crate::build::{Kind, Place};
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::sync::OnceLock;

/// Languages whose `name:xx` is indexed besides the local name and the English one.
pub static NAME_LANGS: OnceLock<Vec<String>> = OnceLock::new();

pub enum Event {
    /// when the data was exported
    Header(String),
    /// country code -> names by language ("name", "en", ...)
    Countries(BTreeMap<String, BTreeMap<String, String>>),
    Place(Place),
}

// which keys of a map are kept, decided without copying the key
struct KeySeed(fn(&str) -> u8);
impl<'de> DeserializeSeed<'de> for KeySeed {
    type Value = u8;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<u8, D::Error> {
        struct V(fn(&str) -> u8);
        impl Visitor<'_> for V {
            type Value = u8;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a key")
            }
            fn visit_str<E>(self, v: &str) -> Result<u8, E> {
                Ok((self.0)(v))
            }
        }
        d.deserialize_str(V(self.0))
    }
}
fn picked<'de, A: MapAccess<'de>>(mut map: A, slot: fn(&str) -> u8) -> Result<Vec<(u8, String)>, A::Error> {
    let mut out = Vec::new();
    while let Some(k) = map.next_key_seed(KeySeed(slot))? {
        if k == 0 {
            map.next_value::<IgnoredAny>()?;
        } else if let Text::S(s) = map.next_value::<Text>()? {
            out.push((k, s));
        }
    }
    Ok(out)
}
/// A string, or anything else skipped (not `untagged`, which buffers the value first).
enum Text {
    S(String),
    Other,
}
impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Text, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Text;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any value")
            }
            fn visit_str<E>(self, v: &str) -> Result<Text, E> {
                Ok(Text::S(v.to_string()))
            }
            fn visit_string<E>(self, v: String) -> Result<Text, E> {
                Ok(Text::S(v))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Text, E> {
                Ok(Text::Other)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Text, E> {
                Ok(Text::Other)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Text, E> {
                Ok(Text::Other)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Text, E> {
                Ok(Text::Other)
            }
            fn visit_unit<E>(self) -> Result<Text, E> {
                Ok(Text::Other)
            }
            fn visit_none<E>(self) -> Result<Text, E> {
                Ok(Text::Other)
            }
            fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> Result<Text, D::Error> {
                Text::deserialize(d)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut s: A) -> Result<Text, A::Error> {
                while s.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Text::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Text, A::Error> {
                while m.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Text::Other)
            }
        }
        d.deserialize_any(V)
    }
}

const NAME: u8 = 1;
const NAME_EN: u8 = 2;
const NAME_DE: u8 = 3;
const NAME_FR: u8 = 4;
const NAME_IT: u8 = 5;
const NAME_OTHER: u8 = 6;
fn name_slot(k: &str) -> u8 {
    match k {
        "name" => NAME,
        "name:en" => NAME_EN,
        "name:de" => NAME_DE,
        "name:fr" => NAME_FR,
        "name:it" => NAME_IT,
        "alt_name" | "old_name" | "loc_name" | "short_name" | "official_name" | "int_name" | "reg_name" => NAME_OTHER,
        _ => {
            if let Some(l) = k.strip_prefix("name:") {
                if l.ends_with("-Latn") || l.ends_with("_rm") || NAME_LANGS.get().is_some_and(|v| v.iter().any(|x| x == l)) {
                    return NAME_OTHER;
                }
            }
            0
        }
    }
}
const STREET: u8 = 1;
const CITY: u8 = 2;
const COUNTY: u8 = 3;
const STATE: u8 = 4;
const SUBURB: u8 = 5;
const DISTRICT: u8 = 6;
const NEIGHBOURHOOD: u8 = 7;
const QUARTER: u8 = 8;
fn addr_slot(k: &str) -> u8 {
    match k {
        "street" => STREET,
        "city" => CITY,
        "county" => COUNTY,
        "state" => STATE,
        "suburb" => SUBURB,
        "district" => DISTRICT,
        "neighbourhood" => NEIGHBOURHOOD,
        "quarter" => QUARTER,
        _ => 0,
    }
}

#[derive(Default)]
struct Names(Vec<(u8, String)>);
impl<'de> Deserialize<'de> for Names {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Names, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Names;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("names")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Names, A::Error> {
                picked(map, name_slot).map(Names)
            }
        }
        d.deserialize_map(V)
    }
}
#[derive(Default)]
struct Address(Vec<(u8, String)>);
impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Address, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Address;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an address")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Address, A::Error> {
                picked(map, addr_slot).map(Address)
            }
        }
        d.deserialize_map(V)
    }
}
impl Address {
    fn take(&mut self, slot: u8) -> String {
        self.0.iter_mut().find(|x| x.0 == slot).map(|x| std::mem::take(&mut x.1)).unwrap_or_default()
    }
    fn get(&self, slot: u8) -> String {
        self.0.iter().find(|x| x.0 == slot).map(|x| x.1.clone()).unwrap_or_default()
    }
}

/// LineString / MultiLineString coordinates from a Photon dump's `geometry`; Points and Polygons are skipped
/// without allocating.
#[derive(Default)]
struct LineGeom(Vec<Vec<[f64; 2]>>);
impl<'de> Deserialize<'de> for LineGeom {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<LineGeom, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LineGeom;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a GeoJSON geometry")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<LineGeom, A::Error> {
                let mut kind = 0u8; // 1 = LineString, 2 = MultiLineString
                let mut lines = Vec::new();
                while let Some(k) = map.next_key::<&str>()? {
                    if k == "type" {
                        let t: &str = map.next_value()?;
                        kind = match t {
                            "LineString" => 1,
                            "MultiLineString" => 2,
                            _ => 0,
                        };
                    } else if k == "coordinates" && kind == 1 {
                        if let Ok(pts) = map.next_value::<Vec<[f64; 2]>>() {
                            if pts.len() >= 2 {
                                lines.push(pts);
                            }
                        }
                    } else if k == "coordinates" && kind == 2 {
                        if let Ok(multi) = map.next_value::<Vec<Vec<[f64; 2]>>>() {
                            for pts in multi {
                                if pts.len() >= 2 {
                                    lines.push(pts);
                                }
                            }
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(LineGeom(lines))
            }
        }
        d.deserialize_map(V)
    }
}

/// Douglas-Peucker simplification of a polyline in 1e-5 degree units (`tol_sq` in squared units; 15^2 ≈ 15 m).
fn simplify(pts: &[(i32, i32)], tol_sq: f64, max_pts: usize) -> Vec<(i32, i32)> {
    if pts.len() <= 2 {
        return pts.to_vec();
    }
    let mut keep = vec![false; pts.len()];
    keep[0] = true;
    keep[pts.len() - 1] = true;
    let mut stack = vec![(0usize, pts.len() - 1)];
    while let Some((a, b)) = stack.pop() {
        if b <= a + 1 {
            continue;
        }
        let (ax, ay) = (pts[a].0 as f64, pts[a].1 as f64);
        let (dx, dy) = (pts[b].0 as f64 - ax, pts[b].1 as f64 - ay);
        let len_sq = dx * dx + dy * dy;
        let (mut best_i, mut best_d) = (0usize, -1.0f64);
        for (i, &(px, py)) in pts.iter().enumerate().take(b).skip(a + 1) {
            let d = if len_sq == 0.0 {
                (px as f64 - ax).hypot(py as f64 - ay).powi(2)
            } else {
                let t = (((px as f64 - ax) * dx + (py as f64 - ay) * dy) / len_sq).clamp(0.0, 1.0);
                let (cx, cy) = (ax + t * dx, ay + t * dy);
                let (ex, ey) = (px as f64 - cx, py as f64 - cy);
                ex * ex + ey * ey
            };
            if d > best_d {
                (best_i, best_d) = (i, d);
            }
        }
        if best_d > tol_sq {
            keep[best_i] = true;
            stack.push((a, best_i));
            stack.push((best_i, b));
        }
    }
    let mut out: Vec<(i32, i32)> = pts.iter().enumerate().filter(|&(i, _)| keep[i]).map(|(_, &p)| p).collect();
    if out.len() > max_pts {
        let step = (out.len() - 1) as f64 / (max_pts - 1) as f64;
        out = (0..max_pts).map(|k| out[(k as f64 * step).round() as usize]).collect();
    }
    out
}

/// `extra` metadata from a Photon dump: only `population` and `wikidata` are read; everything else is skipped.
#[derive(Default)]
struct Extra {
    population: u64,
    wikidata: bool,
}
impl<'de> Deserialize<'de> for Extra {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Extra, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Extra;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("extra")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Extra, A::Error> {
                let mut ex = Extra::default();
                while let Some(k) = map.next_key::<&str>()? {
                    if k == "population" {
                        if let Text::S(s) = map.next_value::<Text>()? {
                            if let Ok(n) = s.trim().replace([',', ' ', '.'], "").parse::<u64>() {
                                ex.population = n;
                            }
                        }
                    } else if k == "wikidata" {
                        if let Text::S(s) = map.next_value::<Text>()? {
                            ex.wikidata = !s.trim().is_empty();
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(ex)
            }
        }
        d.deserialize_map(V)
    }
}

#[derive(Deserialize)]
struct RawPlace {
    object_type: Option<String>,
    object_id: Option<u64>,
    osm_key: String,
    osm_value: String,
    address_type: Option<String>,
    importance: Option<f64>,
    #[serde(default)]
    name: Names,
    housenumber: Option<String>,
    #[serde(default)]
    address: Address,
    postcode: Option<String>,
    country_code: Option<String>,
    centroid: Option<[f64; 2]>,
    bbox: Option<[f64; 4]>,
    #[serde(default)]
    geometry: Option<LineGeom>,
    #[serde(default)]
    extra: Extra,
}
/// One place or a list, read in one pass (not `untagged`, which buffers the whole object first).
enum OneOrMany {
    Many(Vec<RawPlace>),
    One(Box<RawPlace>),
}
impl<'de> Deserialize<'de> for OneOrMany {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<OneOrMany, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OneOrMany;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a place or a list of places")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut s: A) -> Result<OneOrMany, A::Error> {
                let mut v = Vec::with_capacity(s.size_hint().unwrap_or(0));
                while let Some(p) = s.next_element()? {
                    v.push(p);
                }
                Ok(OneOrMany::Many(v))
            }
            fn visit_map<A: MapAccess<'de>>(self, m: A) -> Result<OneOrMany, A::Error> {
                RawPlace::deserialize(serde::de::value::MapAccessDeserializer::new(m)).map(|p| OneOrMany::One(Box::new(p)))
            }
        }
        d.deserialize_any(V)
    }
}
#[derive(Deserialize)]
struct PlaceLine {
    content: OneOrMany,
}

const PLACE_VALUES: [&str; 17] = [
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
    "country",
    "state",
    "county",
];

fn place(mut p: RawPlace) -> Option<Place> {
    let [lon, lat] = p.centroid?;
    let mut names: Vec<String> = Vec::new();
    let mut name_en = String::new();
    let mut lang_names: Vec<(u8, String)> = Vec::new();
    // the local name first, then every other name
    p.name.0.sort_by_key(|x| x.0);
    for (slot, v) in p.name.0 {
        if slot == NAME_EN {
            name_en = v.clone();
        } else if let Some(code) = match slot {
            NAME_DE => Some(1u8),
            NAME_FR => Some(2u8),
            NAME_IT => Some(3u8),
            _ => None,
        } {
            let trimmed = v.trim();
            if !trimmed.is_empty() && !lang_names.iter().any(|x| x.0 == code) {
                lang_names.push((code, trimmed.to_string()));
            }
        }
        // keep a semicolon-joined primary name whole as display name (as Photon does), and index its parts too
        if slot == NAME && v.contains(';') {
            let full = v.trim();
            if !full.is_empty() && !names.iter().any(|n| n == full) && names.len() < 12 {
                names.push(full.to_string());
            }
        }
        for v in v.split(';') {
            let v = v.trim();
            if !v.is_empty() && !names.iter().any(|n| n == v) && names.len() < 12 {
                names.push(v.to_string());
            }
        }
    }
    let atype = p.address_type.unwrap_or_default();
    let mut street = p.address.take(STREET);
    let housenumber_set = p.housenumber.as_deref().is_some_and(|h| !h.is_empty());
    if street.is_empty() && housenumber_set {
        // an address without a street (blocks in Japan, small villages): its number belongs to its quarter
        street = p.address.get(QUARTER);
        if street.is_empty() {
            street = p.address.get(NEIGHBOURHOOD);
        }
    }
    let mut housenumber = p.housenumber.unwrap_or_default();
    // a Japanese block address: the export's "street" is the block's number and the house number the house in
    // it; the area (quarter, neighbourhood: "元町1丁目") is what people name, so it becomes the street and the
    // number "block-house" ("1368-19")
    if p.country_code.as_deref() == Some("jp") && !housenumber.is_empty() && !street.is_empty() && street.bytes().all(|b| b.is_ascii_digit()) {
        let mut area = p.address.get(NEIGHBOURHOOD);
        if area.is_empty() {
            area = p.address.get(QUARTER);
        }
        if !area.is_empty() {
            housenumber = format!("{street}-{housenumber}");
            street = area;
        }
    }
    let kind = if names.is_empty() {
        if housenumber.is_empty() || street.is_empty() {
            return None;
        }
        Kind::House
    } else if p.osm_key == "highway" && atype == "street" {
        Kind::Street
    } else if (p.osm_key == "place" && PLACE_VALUES.contains(&p.osm_value.as_str()))
        || (p.osm_key == "boundary" && p.osm_value == "administrative")
    {
        Kind::Place
    } else {
        Kind::Poi
    };
    let mut city = p.address.take(CITY);
    if kind == Kind::Place && names.first().is_some_and(|n| n.eq_ignore_ascii_case(&city)) {
        city.clear(); // a town is not "in" itself
    }
    let mut district = p.address.take(SUBURB);
    if district.is_empty() {
        district = p.address.take(DISTRICT);
    }
    let lines: Vec<Vec<(i32, i32)>> = if kind == Kind::Street {
        p.geometry
            .map(|g| {
                g.0.into_iter()
                    .take(8)
                    .map(|pts| {
                        let u: Vec<(i32, i32)> = pts.into_iter().map(|[x, y]| ((x * 1e5).round() as i32, (y * 1e5).round() as i32)).collect();
                        simplify(&u, 225.0, 32)
                    })
                    .filter(|l| l.len() >= 2)
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Some(Place {
        kind,
        key: p.osm_key,
        value: p.osm_value,
        names,
        name_en,
        housenumber,
        street,
        postcode: p.postcode.unwrap_or_default(),
        city,
        district,
        county: p.address.take(COUNTY),
        state: p.address.take(STATE),
        cc: p.country_code.unwrap_or_default(),
        locality: {
            let l = p.address.take(NEIGHBOURHOOD);
            if l.is_empty() { p.address.take(QUARTER) } else { l }
        },
        lon,
        lat,
        bbox: p.bbox,
        importance: {
            let mut imp = p.importance.unwrap_or(0.05) as f32;
            // gentle build-time tie-breaker from population and wikidata (0 bytes in shard)
            if kind == Kind::Place {
                if p.extra.population > 0 {
                    imp = imp.max(0.05 + 0.015 * (p.extra.population as f32).ln_1p().min(16.0));
                }
                if p.extra.wikidata {
                    imp = imp.max(0.11);
                }
            }
            imp
        },
        osm_type: p.object_type.as_deref().and_then(|t| t.bytes().next()).unwrap_or(b'N'),
        osm_id: p.object_id.unwrap_or(0),
        atype,
        lang_names,
        lines,
        keys: None,
    })
}

fn ready(mut p: Place) -> Event {
    let cc = if p.cc.is_empty() { "xx" } else { p.cc.as_str() };
    p.precompute_keys(crate::text::country_langs(cc));
    Event::Place(p)
}

fn parse_line(line: &[u8], out: &mut Vec<Event>) -> bool {
    let head = &line[..line.len().min(40)];
    if find(head, b"\"Place\"") {
        match serde_json::from_slice::<PlaceLine>(line) {
            Ok(PlaceLine { content: OneOrMany::Many(v) }) => out.extend(v.into_iter().filter_map(place).map(ready)),
            Ok(PlaceLine { content: OneOrMany::One(p) }) => out.extend(place(*p).map(ready)),
            Err(_) => return false,
        }
    } else if find(head, b"NominatimDumpFile") {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) {
            out.push(Event::Header(v["content"]["data_timestamp"].as_str().unwrap_or("").chars().take(10).collect()));
        }
    } else if find(head, b"CountryInfo") {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) else { return false };
        let mut all = BTreeMap::new();
        for c in v["content"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            let mut names = BTreeMap::new();
            for (k, n) in c["name"].as_object().into_iter().flatten() {
                let lang = k.strip_prefix("name:").unwrap_or(k);
                let wanted = matches!(lang, "name" | "en" | "de" | "fr") || NAME_LANGS.get().is_some_and(|v| v.iter().any(|x| x == lang));
                if let (true, Some(n)) = (wanted, n.as_str()) {
                    names.insert(lang.to_string(), n.to_string());
                }
            }
            if let Some(cc) = c["country_code"].as_str() {
                all.insert(cc.to_string(), names);
            }
        }
        out.push(Event::Countries(all));
    }
    true
}

/// Reads a dump as a stream: one thread reads lines, `threads` of them parse, and `each` gets every object in
/// the dump's order. A line that cannot be read is counted and skipped. Returns (lines, unreadable lines).
pub fn read(input: impl Read + Send, threads: usize, mut each: impl FnMut(Event)) -> std::io::Result<(u64, u64)> {
    use std::sync::mpsc::sync_channel;
    use std::sync::{Arc, Condvar, Mutex};
    const BATCH: usize = 4 << 20;
    let threads = threads.max(1);
    let max_in_flight = (threads * 4) as u64;
    let window = Arc::new((Mutex::new(0u64), Condvar::new()));
    let (to_parse, parse_rx) = sync_channel::<(u64, Vec<u8>)>(threads * 2);
    let parse_rx = Arc::new(Mutex::new(parse_rx));
    let (to_main, main_rx) = sync_channel::<(u64, Vec<Event>, u64, u64)>(threads * 2);
    std::thread::scope(|sc| {
        // whole lines, a few megabytes at a time, bounded by in-flight window so `waiting` cannot grow unbounded
        let reader_window = window.clone();
        let reader = sc.spawn(move || -> std::io::Result<()> {
            let mut rd = BufReader::with_capacity(1 << 22, input);
            let mut seq = 0u64;
            loop {
                {
                    let (mu, cv) = &*reader_window;
                    let mut emitted = mu.lock().unwrap();
                    while seq.saturating_sub(*emitted) >= max_in_flight {
                        emitted = cv.wait(emitted).unwrap();
                    }
                }
                let mut batch: Vec<u8> = Vec::with_capacity(BATCH + (1 << 16));
                while batch.len() < BATCH {
                    if rd.read_until(b'\n', &mut batch)? == 0 {
                        break;
                    }
                }
                if batch.is_empty() {
                    return Ok(());
                }
                if to_parse.send((seq, batch)).is_err() {
                    return Ok(());
                }
                seq += 1;
            }
        });
        for _ in 0..threads {
            let rx = parse_rx.clone();
            let tx = to_main.clone();
            sc.spawn(move || loop {
                let next = rx.lock().unwrap().recv();
                let Ok((seq, batch)) = next else { return };
                let mut out = Vec::new();
                let (mut lines, mut bad) = (0u64, 0u64);
                for line in batch.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                    lines += 1;
                    if !parse_line(line, &mut out) {
                        bad += 1;
                    }
                }
                if tx.send((seq, out, lines, bad)).is_err() {
                    return;
                }
            });
        }
        drop(to_main);
        let mut waiting: BTreeMap<u64, Vec<Event>> = BTreeMap::new();
        let (mut next, mut lines, mut bad) = (0u64, 0u64, 0u64);
        for (seq, events, l, b) in main_rx {
            lines += l;
            bad += b;
            waiting.insert(seq, events);
            let mut advanced = false;
            while let Some(events) = waiting.remove(&next) {
                events.into_iter().for_each(&mut each);
                next += 1;
                advanced = true;
            }
            if advanced {
                let (mu, cv) = &*window;
                *mu.lock().unwrap() = next;
                cv.notify_all();
            }
        }
        reader.join().expect("the reading thread")?;
        Ok((lines, bad))
    })
}

fn find(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}
