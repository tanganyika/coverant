//! Which stations in a list can one of my sites work? The list is a net's CSV (callsign,
//! mode, locator, place). A locator only gives a square of a few km, so each station is tried
//! on the square's highest ground (where a hilltop station will be) and at spots all over it.

use crate::coords;
use crate::link::{self, End, LinkResult};
use crate::model::{self, Antenna, AntennaDef, Library, LinkEnd, MODES, ModelSettings, Site, Station, StationListSettings};
use crate::terrain::Terrain;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// One line of the list.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    pub callsign: String,
    /// MHz; empty = the usual calling area for the mode on 2 m
    pub frequency: String,
    /// empty = FM
    pub mode: String,
    pub locator: String,
    pub location: String,
}

/// Split CSV text into rows of fields; quoted fields may hold commas, quotes and new lines.
fn csv_rows(text: &str) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut f, mut quoted) = (vec![], vec![], String::new(), false);
    let mut it = text.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' if quoted && it.peek() == Some(&'"') => {
                it.next();
                f.push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => row.push(std::mem::take(&mut f)),
            '\r' if !quoted => {}
            '\n' if !quoted => {
                row.push(std::mem::take(&mut f));
                rows.push(std::mem::take(&mut row));
            }
            c => f.push(c),
        }
    }
    row.push(f);
    rows.push(row);
    rows.retain(|r| r.iter().any(|f| !f.trim().is_empty()));
    rows
}

/// Read a station list. The first row names the columns; a callsign and a locator are needed.
pub fn parse_csv(text: &str) -> Result<Vec<Entry>, String> {
    let rows = csv_rows(text);
    let head: Vec<String> = rows.first().ok_or("The station list is empty.")?.iter().map(|h| h.trim().to_lowercase()).collect();
    let col = |names: &[&str]| head.iter().position(|h| names.contains(&h.as_str()));
    let call = col(&["callsign", "call sign", "call", "station"]).ok_or("The station list has no Callsign column.")?;
    let grid = col(&["grid square", "gridsquare", "grid", "locator", "maidenhead", "qth locator"]).ok_or("The station list has no Grid Square (or Locator) column.")?;
    let (freq, mode, loc) = (col(&["frequency", "freq", "mhz"]), col(&["mode"]), col(&["location", "qth", "place", "name"]));
    let get = |r: &[String], i: Option<usize>| i.and_then(|i| r.get(i)).map(|s| s.trim().to_string()).unwrap_or_default();
    Ok(rows[1..]
        .iter()
        .map(|r| Entry { callsign: get(r, Some(call)), frequency: get(r, freq), mode: get(r, mode), locator: get(r, Some(grid)), location: get(r, loc) })
        .collect())
}

/// The key in MODES for a mode as people write it.
pub fn mode_key(s: &str) -> Result<&'static str, String> {
    Ok(match s.trim().to_lowercase().as_str() {
        "" | "fm" | "nfm" => "fm",
        "fm_good" => "fm_good",
        "ssb" | "usb" | "lsb" => "ssb",
        "cw" => "cw",
        "ft8" => "ft8",
        "dv" | "dmr" | "c4fm" | "fusion" | "d-star" | "dstar" => "dv",
        o => return Err(format!("Unknown mode '{o}'; use FM, SSB, CW, FT8 or DV.")),
    })
}

/// SSB, CW and FT8 stations use horizontal antennas on VHF and UHF; FM and digital voice vertical.
pub fn is_horizontal(mode: &str) -> bool {
    matches!(mode, "ssb" | "cw" | "ft8")
}

fn freq_mhz(s: &str, mode: &str) -> Result<f64, String> {
    let t = s.trim().to_lowercase();
    let t = t.trim_end_matches("mhz").trim();
    if t.is_empty() {
        return Ok(if is_horizontal(mode) { 144.3 } else { 145.0 });
    }
    let f: f64 = t.parse().map_err(|_| format!("Can't read the frequency '{s}'."))?;
    // Longley-Rice is good from 20 MHz to 20 GHz
    if (20.0..=20_000.0).contains(&f) { Ok(f) } else { Err(format!("The frequency '{s}' should be in MHz, from 20 to 20000.")) }
}

/// A radio, feeder and antenna, without a place.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Rig {
    pub antenna: String,
    pub gain_dbi: f64,
    pub directional: bool,
    pub h_beamwidth: f64,
    /// 0 = ignore the vertical pattern
    pub v_beamwidth: f64,
    pub height_m: f64,
    pub power_w: f64,
    pub feeder_loss_db: f64,
    /// where these figures came from
    pub source: String,
}

/// Changes to a rig; what is missing stays as it was.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigPatch {
    /// the name (or part of it) of an antenna in the library
    pub antenna: Option<String>,
    pub gain_dbi: Option<f64>,
    pub height_m: Option<f64>,
    pub power_w: Option<f64>,
    pub feeder_loss_db: Option<f64>,
}

impl Rig {
    fn new(a: &AntennaDef, height_m: f64, power_w: f64, feeder_loss_db: f64, source: String) -> Rig {
        Rig { antenna: a.name.clone(), gain_dbi: a.gain_dbi, directional: a.directional, h_beamwidth: a.h_beamwidth, v_beamwidth: a.v_beamwidth, height_m, power_w, feeder_loss_db, source }
    }
    /// What the other station probably has: a small collinear or beam on a short mast.
    pub fn typical() -> Rig {
        Rig::new(&AntennaDef { name: "4.5 dBi".into(), ..Default::default() }, 5.0, 25.0, 1.0, "assumed".into())
    }
    /// A station with a hand portable or small set and a simple antenna.
    pub fn low_power() -> Rig {
        Rig::new(&AntennaDef { name: "2.15 dBi".into(), gain_dbi: 2.15, v_beamwidth: 78.0, ..Default::default() }, 2.0, 5.0, 1.0, "assumed".into())
    }
    /// The guess at the other stations.
    pub fn theirs(set: &StationListSettings) -> Rig {
        Rig {
            antenna: format!("{} dBi", set.their_gain_dbi),
            gain_dbi: set.their_gain_dbi,
            height_m: set.their_height_m,
            power_w: set.their_power_w,
            feeder_loss_db: set.their_feeder_loss_db,
            ..Rig::typical()
        }
    }
    fn of_end(lib: &Library, e: &LinkEnd, source: String) -> Rig {
        match lib.antenna(&e.antenna_id) {
            Some(a) => Rig::new(a, e.height_m, e.power_w, e.feeder_loss_db, source),
            None => Rig { height_m: e.height_m, power_w: e.power_w, feeder_loss_db: e.feeder_loss_db, source, ..Rig::typical() },
        }
    }
    /// What a site uses for this polarisation; see `own_end`.
    pub fn of_site(lib: &Library, set: &StationListSettings, site_id: &str, horizontal: bool) -> Rig {
        let (e, source) = own_end(lib, set, site_id, horizontal);
        Rig::of_end(lib, &e, source)
    }
    pub fn patched(mut self, p: &RigPatch, lib: &Library) -> Result<Rig, String> {
        if let Some(n) = &p.antenna {
            let a = by_name(&lib.antennas, n, |a| &a.name).map_err(|e| format!("Antenna {e}"))?;
            self = Rig::new(a, self.height_m, self.power_w, self.feeder_loss_db, self.source);
        }
        if let Some(g) = p.gain_dbi {
            self.gain_dbi = g;
            self.antenna = format!("{g} dBi");
        }
        self.height_m = p.height_m.unwrap_or(self.height_m);
        self.power_w = p.power_w.unwrap_or(self.power_w);
        self.feeder_loss_db = p.feeder_loss_db.unwrap_or(self.feeder_loss_db);
        if !(self.power_w > 0.0 && self.power_w <= 10_000.0) {
            return Err("power_w must be above 0 and at most 10000.".into());
        }
        if !(0.5..=1000.0).contains(&self.height_m) {
            return Err("height_m must be from 0.5 to 1000.".into());
        }
        if p.antenna.is_some() || p.gain_dbi.is_some() || p.height_m.is_some() || p.power_w.is_some() || p.feeder_loss_db.is_some() {
            self.source += ", changed as asked";
        }
        Ok(self)
    }
    fn station(&self, freq_mhz: f64, vertical: bool) -> Station {
        Station {
            freq_mhz,
            power_w: self.power_w,
            feeder_loss_db: self.feeder_loss_db,
            vertical,
            antenna: Antenna {
                gain_dbi: self.gain_dbi,
                height_m: self.height_m,
                directional: self.directional,
                h_beamwidth: self.h_beamwidth,
                v_beamwidth: self.v_beamwidth,
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

/// What a site uses for this polarisation, and where that came from: what was set on the
/// Stations tab, or else its last saved link, or else its last plot, or else whatever it uses
/// for the other polarisation.
pub fn own_end(lib: &Library, set: &StationListSettings, site_id: &str, horizontal: bool) -> (LinkEnd, String) {
    let known = |id: &str| lib.antenna(id).is_some();
    if !site_id.is_empty() {
        if let Some(r) = set.rigs.iter().find(|r| r.horizontal == horizontal && r.end.site_id == site_id && (r.end.antenna_id.is_empty() || known(&r.end.antenna_id))) {
            return (r.end.clone(), "set on the Stations tab".into());
        }
        for vertical in [!horizontal, horizontal] {
            let note = if vertical == horizontal { ", saved for the other polarisation" } else { "" };
            let links = lib.links.iter().rev().filter(|l| l.vertical == vertical);
            if let Some((l, e)) = links.flat_map(|l| [(l, &l.a), (l, &l.b)]).find(|(_, e)| e.site_id == site_id && known(&e.antenna_id)) {
                return (e.clone(), format!("saved link '{}'{note}", l.name));
            }
            if let Some(p) = lib.plots.iter().rev().find(|p| p.vertical == vertical && p.site_id == site_id && known(&p.antenna_id)) {
                let e = LinkEnd { site_id: site_id.into(), antenna_id: p.antenna_id.clone(), height_m: p.height_m, power_w: p.power_w, feeder_loss_db: p.feeder_loss_db };
                return (e, format!("saved plot '{}'{note}", p.name));
            }
        }
    }
    let t = Rig::typical();
    let e = LinkEnd { site_id: site_id.into(), antenna_id: String::new(), height_m: t.height_m, power_w: t.power_w, feeder_loss_db: t.feeder_loss_db };
    (e, "assumed: nothing is saved for this place".into())
}

/// Find by name: the exact name first, then the only one containing the text.
fn by_name<'a, T>(all: &'a [T], text: &str, name: impl Fn(&T) -> &String) -> Result<&'a T, String> {
    let t = text.trim().to_lowercase();
    if let Some(x) = all.iter().find(|x| name(x).to_lowercase() == t) {
        return Ok(x);
    }
    let some: Vec<&T> = all.iter().filter(|x| !t.is_empty() && name(x).to_lowercase().contains(&t)).collect();
    match some[..] {
        [x] => Ok(x),
        [] => Err(format!("'{text}' isn't saved. There are: {}.", all.iter().map(|x| name(x).as_str()).collect::<Vec<_>>().join(", "))),
        _ => Err(format!("'{text}' could be any of: {}.", some.iter().map(|x| name(x).as_str()).collect::<Vec<_>>().join(", "))),
    }
}

/// A saved site by name, or any location the Sites tab can read.
pub fn place(lib: &Library, text: &str) -> Result<Site, String> {
    match by_name(&lib.sites, text, |s| &s.name) {
        Ok(s) => Ok(s.clone()),
        Err(e) => match coords::parse_location(text) {
            Ok((lat, lon, _)) => Ok(Site { id: String::new(), name: text.trim().into(), ..site_at(lat, lon) }),
            Err(_) => Err(format!("Site {e} Or give a locator, grid reference or lat, lon.")),
        },
    }
}

fn site_at(lat: f64, lon: f64) -> Site {
    Site { lat, lon, ground_m: None, ..Default::default() }
}

/// One path in one mode, and what the receivers need.
pub struct Path<'a> {
    pub mode: &'static str,
    pub freq_mhz: f64,
    pub model: &'a ModelSettings,
    pub terrain: &'a Terrain,
    /// taken off every margin: trees, buildings, local noise
    pub extra_loss_db: f64,
}

impl Path<'_> {
    pub fn compute(&self, a: &Site, ra: &Rig, b: &Site, rb: &Rig) -> Result<LinkResult, String> {
        let m = MODES.iter().find(|m| m.key == self.mode).ok_or("unknown mode")?;
        let required_dbm = model::required_dbm(m.bandwidth_hz, model::PlotDef::default().noise_figure_db, m.snr_db) + self.extra_loss_db;
        let end = |s: &Site, r: &Rig| End { site: s.clone(), st: r.station(self.freq_mhz, !is_horizontal(self.mode)), required_dbm };
        link::compute(&end(a, ra), &end(b, rb), self.model, self.terrain)
    }
}

/// What to assume when checking a list.
pub struct Options {
    pub from: Site,
    pub my_fm: Rig,
    pub my_ssb: Rig,
    pub theirs: Rig,
    pub low_power: Rig,
    pub extra_loss_db: f64,
}

impl Options {
    pub fn new(lib: &Library, set: &StationListSettings, from: Site) -> Options {
        Options {
            my_fm: Rig::of_site(lib, set, &from.id, false),
            my_ssb: Rig::of_site(lib, set, &from.id, true),
            theirs: Rig::theirs(set),
            low_power: Rig::low_power(),
            extra_loss_db: set.extra_loss_db,
            from,
        }
    }
}

/// Margins over what each receiver needs (dB).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Margins {
    pub you_hear_them_db: f64,
    pub they_hear_you_db: f64,
}

impl Margins {
    pub fn of(r: &LinkResult) -> Margins {
        Margins { you_hear_them_db: r1(r.ba.margin_db), they_hear_you_db: r1(r.ab.margin_db) }
    }
    pub fn worse(&self) -> f64 {
        self.you_hear_them_db.min(self.they_hear_you_db)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SavedPin {
    pub name: String,
    pub margins: Margins,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub callsign: String,
    pub mode: String,
    pub freq_mhz: f64,
    pub locator: String,
    pub location: String,
    /// from the worse direction at the highest ground in the square
    pub chance: &'static str,
    pub distance_km: f64,
    pub bearing_deg: f64,
    pub high_ground_lat: f64,
    pub high_ground_lon: f64,
    pub high_ground_m: f64,
    pub high_ground: Margins,
    /// the same spot with the low-power station
    pub high_ground_low_power: Margins,
    /// the middle result of 25 spots across the square
    pub typical_spot: Option<Margins>,
    /// a saved site in the same square
    pub saved_site: Option<SavedPin>,
    pub region: &'static str,
    /// % of the first Fresnel zone; below 0 the terrain blocks the path
    pub clearance_pct: f64,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Problem {
    pub callsign: String,
    pub locator: String,
    pub error: String,
}

pub fn r1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

pub fn region(r: &LinkResult) -> &'static str {
    match r.mode {
        crate::itm::Mode::LineOfSight => "line of sight",
        crate::itm::Mode::Diffraction => "diffraction",
        crate::itm::Mode::Troposcatter => "troposcatter",
    }
}

/// Longley-Rice can miss a hill on a short path and call it line of sight.
pub fn blocked_but_los(r: &LinkResult) -> bool {
    r.worst_clearance < 0.0 && r.mode == crate::itm::Mode::LineOfSight
}

/// A margin in words. The steps allow for the error of a Longley-Rice prediction.
pub fn chance(margin_db: f64) -> &'static str {
    match margin_db {
        m if m >= 30.0 => "very likely",
        m if m >= 20.0 => "likely",
        m if m >= 12.0 => "good",
        m if m >= 5.0 => "fair",
        m if m >= 0.0 => "marginal",
        m if m >= -10.0 => "needs a lift",
        _ => "out of reach",
    }
}

/// A station's locator square and the spots in it to try.
struct Square {
    mode: &'static str,
    freq_mhz: f64,
    lat: f64,
    lon: f64,
    dlat: f64,
    dlon: f64,
    /// the highest ground and 25 spots on land, once the terrain is there
    top: (f64, f64, f64),
    spots: Vec<Site>,
}

impl Square {
    fn new(e: &Entry) -> Result<Square, String> {
        let mode = mode_key(&e.mode)?;
        let loc = e.locator.trim();
        let (lat, lon) = coords::from_maidenhead(loc).ok_or_else(|| format!("'{loc}' isn't a Maidenhead locator."))?;
        let (dlat, dlon) = match loc.len() {
            6 => (1.0 / 24.0, 1.0 / 12.0),
            8 => (1.0 / 240.0, 1.0 / 120.0),
            10 => (1.0 / 5760.0, 1.0 / 2880.0),
            _ => return Err(format!("'{loc}' covers too large an area; it needs at least 6 characters.")),
        };
        Ok(Square { mode, freq_mhz: freq_mhz(&e.frequency, mode)?, lat, lon, dlat, dlon, top: (lat, lon, f64::MIN), spots: vec![] })
    }
    /// The square with a little to spare, as (south, west, north, east).
    fn bounds(&self) -> (f64, f64, f64, f64) {
        (self.lat - self.dlat * 0.6, self.lon - self.dlon * 0.6, self.lat + self.dlat * 0.6, self.lon + self.dlon * 0.6)
    }
    fn at(&self, fy: f64, fx: f64) -> (f64, f64) {
        (self.lat + self.dlat * (fy - 0.5), self.lon + self.dlon * (fx - 0.5))
    }
    fn find_spots(&mut self, terrain: &Terrain) -> Result<(), String> {
        let (s, w, n, e) = self.bounds();
        let grid = terrain.grid(s, w, n, e, &|_, _| {})?;
        for i in 0..=80 {
            for j in 0..=80 {
                let (la, lo) = self.at(i as f64 / 80.0, j as f64 / 80.0);
                let h = grid.sample(la, lo);
                if h > self.top.2 {
                    self.top = (la, lo, h);
                }
            }
        }
        for i in 0..25 {
            let (la, lo) = self.at(((i / 5) as f64 + 0.5) / 5.0, ((i % 5) as f64 + 0.5) / 5.0);
            // skip the sea
            if grid.sample(la, lo) > 0.5 {
                self.spots.push(site_at(la, lo));
            }
        }
        Ok(())
    }
    /// A saved site in the square, the last one if there are several.
    fn saved<'a>(&self, lib: &'a Library) -> Option<&'a Site> {
        let inside = |s: &&Site| (s.lat - self.lat).abs() <= self.dlat / 2.0 + 1e-6 && (s.lon - self.lon).abs() <= self.dlon / 2.0 + 1e-6;
        lib.sites.iter().rfind(inside)
    }
}

fn check_one(e: &Entry, sq: &Square, lib: &Library, o: &Options, m: &ModelSettings, terrain: &Terrain) -> Result<Report, String> {
    let mode = sq.mode;
    let p = Path { mode, freq_mhz: sq.freq_mhz, model: m, terrain, extra_loss_db: o.extra_loss_db };
    let mine = if is_horizontal(mode) { &o.my_ssb } else { &o.my_fm };
    let (best, top) = ((sq.top.0, sq.top.1), sq.top.2);
    let hill = site_at(best.0, best.1);
    let r = p.compute(&o.from, mine, &hill, &o.theirs)?;
    let low = p.compute(&o.from, mine, &hill, &o.low_power)?;

    let mut all: Vec<Margins> = vec![];
    for s in &sq.spots {
        all.push(Margins::of(&p.compute(&o.from, mine, s, &o.theirs)?));
    }
    all.sort_by(|a, b| a.worse().total_cmp(&b.worse()));
    let typical_spot = (!all.is_empty()).then(|| all[all.len() / 2].clone());

    let saved_site = sq.saved(lib).and_then(|s| p.compute(&o.from, mine, s, &o.theirs).ok().map(|r| SavedPin { name: s.name.clone(), margins: Margins::of(&r) }));

    let best_m = Margins::of(&r);
    let mut notes = vec![];
    if typical_spot.as_ref().is_some_and(|t| best_m.worse() >= 0.0 && best_m.worse() - t.worse() >= 15.0) {
        notes.push("depends heavily on their exact spot".to_string());
    }
    if blocked_but_los(&r) {
        notes.push("the terrain blocks the path but Longley-Rice treats it as line of sight, so the margin may be optimistic".into());
    }
    Ok(Report {
        callsign: e.callsign.clone(),
        mode: if e.mode.trim().is_empty() { "FM".into() } else { e.mode.clone() },
        freq_mhz: p.freq_mhz,
        locator: e.locator.clone(),
        location: e.location.clone(),
        chance: chance(best_m.worse()),
        distance_km: r1(r.dist_m / 1000.0),
        bearing_deg: r.bearing_ab.round() % 360.0,
        high_ground_lat: (best.0 * 1e5).round() / 1e5,
        high_ground_lon: (best.1 * 1e5).round() / 1e5,
        high_ground_m: top.round(),
        high_ground: best_m,
        high_ground_low_power: Margins::of(&low),
        typical_spot,
        saved_site,
        region: region(&r),
        clearance_pct: (r.worst_clearance * 100.0).round(),
        notes,
    })
}

/// Check every station, the best first, and list the ones that couldn't be checked.
pub fn check(list: &[Entry], lib: &Library, o: &Options, m: &ModelSettings, terrain: &Terrain) -> Result<(Vec<Report>, Vec<Problem>), String> {
    let mut squares: Vec<Result<Square, String>> = list.iter().map(Square::new).collect();
    // Get the terrain first, each tile once. A tile that fails here is tried again below, where
    // the station that needs it is reported; with no connection at all that fails at once.
    let boxes = squares.iter().flatten().flat_map(|s| {
        let (south, west, north, east) = s.bounds();
        terrain.box_tiles(south, west, north, east)
    });
    let _ = terrain.fetch(boxes.collect());
    for s in &mut squares {
        if let Ok(q) = s
            && let Err(e) = q.find_spots(terrain)
        {
            *s = Err(e);
        }
    }
    let paths = squares.iter().flatten().flat_map(|q| {
        let top = site_at(q.top.0, q.top.1);
        q.spots.iter().chain([&top]).chain(q.saved(lib)).flat_map(|s| link::tiles(&o.from, s, terrain)).collect::<Vec<_>>()
    });
    let _ = terrain.fetch(paths.collect());

    let all: Vec<_> = list
        .par_iter()
        .zip(&squares)
        .map(|(e, q)| (e, q.as_ref().map_err(String::clone).and_then(|q| check_one(e, q, lib, o, m, terrain))))
        .collect();
    let (mut good, mut bad) = (vec![], vec![]);
    for (e, r) in all {
        match r {
            Ok(r) => good.push(r),
            Err(error) => bad.push(Problem { callsign: e.callsign.clone(), locator: e.locator.clone(), error }),
        }
    }
    good.sort_by(|a, b| b.high_ground.worse().total_cmp(&a.high_ground.worse()));
    Ok((good, bad))
}

/// `coverant --check-stations list.csv --from SITE [--json]`
pub fn command(args: &[String]) -> Result<(), String> {
    use std::io::Write;
    let mut out = std::io::stdout();
    const USAGE: &str = "Usage: coverant --check-stations list.csv --from SITE [--json]";
    let (mut file, mut from, mut json) = (None, None, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--from" => from = it.next(),
            "--json" => json = true,
            _ if file.is_none() && !a.starts_with("--") => file = Some(a),
            _ => return Err(format!("Unexpected '{a}'.\n{USAGE}")),
        }
    }
    let (Some(file), Some(from)) = (file, from) else { return Err(USAGE.into()) };
    let list = parse_csv(&std::fs::read_to_string(file).map_err(|e| format!("Can't read {file}: {e}"))?)?;
    let (lib, set) = (model::read_library(), model::load_settings());
    let o = Options::new(&lib, &set.station_list, place(&lib, from)?);
    let (good, bad) = check(&list, &lib, &o, &set.model, &Terrain::new(set.model.terrain_zoom))?;
    if json {
        let _ = writeln!(out, "{}", serde_json::to_string_pretty(&serde_json::json!({ "stations": good, "problems": bad })).unwrap());
        return Ok(());
    }
    for (what, r) in [("FM", &o.my_fm), ("SSB", &o.my_ssb)] {
        let _ = writeln!(out, "{what} from {}: {} W, {} ({} dBi) at {} m [{}]", o.from.name, r.power_w, r.antenna, r.gain_dbi, r.height_m, r.source);
    }
    let t = &o.theirs;
    let _ = writeln!(out, "Them, a guess: {} W, {} dBi at {} m, {} dB feeder loss", t.power_w, t.gain_dbi, t.height_m, t.feeder_loss_db);
    if o.extra_loss_db != 0.0 {
        let _ = writeln!(out, "Extra loss allowed: {} dB", o.extra_loss_db);
    }
    let _ = writeln!(out, "\n{:<10} {:<4} {:<8} {:>5} {:>4}  {:>6} {:>6} {:>6}  {:<12} Location", "Callsign", "Mode", "Locator", "km", "deg", "high", "5 W", "middle", "Chance");
    for r in &good {
        let t = r.typical_spot.as_ref().map_or("-".into(), |t| format!("{:+.0}", t.worse()));
        let _ = writeln!(
            out,
            "{:<10} {:<4} {:<8} {:>5.0} {:>4.0}  {:>+6.0} {:>+6.0} {:>6}  {:<12} {}",
            r.callsign, r.mode, r.locator, r.distance_km, r.bearing_deg, r.high_ground.worse(), r.high_ground_low_power.worse(), t, r.chance, r.location
        );
    }
    let _ = writeln!(out, "\nMargins in dB, worse direction: on the highest ground in the square, the same with a 5 W station, and the middle of 25 spots.");
    for p in &bad {
        let _ = writeln!(out, "Not checked: {} {}: {}", p.callsign, p.locator, p.error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LinkDef, ListRig, PlotDef};

    #[test]
    fn reads_a_net_list() {
        let l = parse_csv("\u{feff}Callsign,Frequency,Mode,\"Grid Square\",Location\r\nM0AAA,,FM,IO83xx,\"High Hill, Somewhere\"\r\n\r\nM0BBB/P,144.295,SSB,IO84aa,\"The \"\"Horse\"\"\"\r\n").unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].callsign.as_str(), l[0].locator.as_str(), l[0].location.as_str()), ("M0AAA", "IO83xx", "High Hill, Somewhere"));
        assert_eq!((l[1].frequency.as_str(), l[1].location.as_str()), ("144.295", "The \"Horse\""));
        assert!(parse_csv("Callsign,Mode\nM0AAA,FM").is_err());
        assert!(parse_csv("").is_err());
    }

    #[test]
    fn modes_and_frequencies() {
        assert_eq!(mode_key(" usb").unwrap(), "ssb");
        assert_eq!(mode_key("").unwrap(), "fm");
        assert!(mode_key("AM?").is_err());
        assert_eq!(freq_mhz("", "ssb").unwrap(), 144.3);
        assert_eq!(freq_mhz("145.375 MHz", "fm").unwrap(), 145.375);
        assert!(freq_mhz("145375", "fm").is_err());
    }

    #[test]
    fn a_site_uses_its_own_equipment() {
        let ant = |id: &str, g: f64| AntennaDef { id: id.into(), name: format!("ant {id}"), gain_dbi: g, ..Default::default() };
        let lib = Library {
            sites: vec![Site { id: "h".into(), name: "Home".into(), ..Default::default() }],
            antennas: vec![ant("v", 7.0), ant("z", 11.0)],
            plots: vec![PlotDef { site_id: "h".into(), antenna_id: "z".into(), vertical: false, power_w: 40.0, ..Default::default() }],
            links: vec![LinkDef { b: LinkEnd { site_id: "h".into(), antenna_id: "v".into(), power_w: 70.0, ..Default::default() }, ..Default::default() }],
        };
        let mut set = StationListSettings::default();
        let (fm, ssb) = (Rig::of_site(&lib, &set, "h", false), Rig::of_site(&lib, &set, "h", true));
        assert_eq!((fm.gain_dbi, fm.power_w), (7.0, 70.0));
        assert_eq!((ssb.gain_dbi, ssb.power_w), (11.0, 40.0));
        assert!(Rig::of_site(&lib, &set, "", false).source.starts_with("assumed"));
        // what is set on the tab wins, for its own polarisation only
        set.rigs.push(ListRig { horizontal: true, end: LinkEnd { site_id: "h".into(), antenna_id: "v".into(), power_w: 400.0, ..Default::default() } });
        assert_eq!(Rig::of_site(&lib, &set, "h", true).power_w, 400.0);
        assert_eq!(Rig::of_site(&lib, &set, "h", false).power_w, 70.0);
        // unless its antenna has gone
        set.rigs[0].end.antenna_id = "gone".into();
        assert_eq!(Rig::of_site(&lib, &set, "h", true).power_w, 40.0);
        assert_eq!(Rig::theirs(&set), Rig::typical());
        let p = RigPatch { antenna: Some("ant z".into()), power_w: Some(5.0), ..Default::default() };
        let r = fm.clone().patched(&p, &lib).unwrap();
        assert_eq!((r.gain_dbi, r.power_w, r.height_m), (11.0, 5.0, fm.height_m));
        assert!(fm.clone().patched(&RigPatch { antenna: Some("ant".into()), ..Default::default() }, &lib).is_err());
        assert!(fm.patched(&RigPatch { power_w: Some(0.0), ..Default::default() }, &lib).is_err());
        assert_eq!(place(&lib, "home").unwrap().id, "h");
        assert!((place(&lib, "JO02bf").unwrap().lat - 52.229).abs() < 0.01);
    }
}
