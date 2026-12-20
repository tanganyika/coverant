//! MCP (Model Context Protocol) server: `coverant --mcp` reads JSON-RPC 2.0 messages, one per
//! line, on stdin and writes the replies on stdout, with no window. It only reads the saved
//! sites, antennas and links, afresh for each call, so it can run beside the program.
//! Nothing else may be written to stdout; diagnostics go to stderr.

use crate::link::LinkResult;
use crate::model::{self, Library};
use crate::stations::{self, Entry, Margins, Options, Path, Rig, RigPatch, r1};
use crate::terrain::Terrain;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::io::{BufRead, Write};

const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Coverant predicts VHF/UHF radio paths with Longley-Rice over real terrain. These tools only \
read the user's saved sites, antennas and links; they change nothing. Margin is the predicted signal over what the \
receiver needs for the mode: 0 dB is borderline, and 10 to 20 dB in hand is wanted as predictions are medians that \
leave out trees, buildings and local noise. A site is given by its saved name or as a locator, OS grid reference or \
'lat, lon'. Always tell the user which equipment was assumed for each end (the 'source' fields say where it came from), \
since the other stations' equipment is a guess.";

/// Nothing is kept between calls: the saved data may change, and the terrain takes a lot of
/// memory but comes back from the disk cache in well under a second.
struct Server;

pub fn run() -> std::io::Result<()> {
    let srv = Server;
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(Value::Array(batch)) => {
                let r: Vec<Value> = batch.iter().filter_map(|m| srv.handle(m)).collect();
                if r.is_empty() { None } else { Some(Value::Array(r)) }
            }
            Ok(msg) => srv.handle(&msg),
            Err(e) => Some(error(Value::Null, -32700, &format!("Parse error: {e}"))),
        };
        if let Some(r) = reply {
            serde_json::to_writer(&mut out, &r)?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
    }
    Ok(())
}

fn error(id: Value, code: i64, msg: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } })
}

/// An optional argument; null counts as missing.
fn arg<T: DeserializeOwned>(a: &Value, key: &str) -> Result<Option<T>, String> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|e| format!("'{key}' isn't right: {e}")),
    }
}

fn need(a: &Value, key: &str) -> Result<String, String> {
    arg(a, key)?.ok_or_else(|| format!("Missing '{key}'."))
}

fn rig(base: Rig, a: &Value, key: &str, lib: &Library) -> Result<Rig, String> {
    base.patched(&arg::<RigPatch>(a, key)?.unwrap_or_default(), lib).map_err(|e| format!("{key}: {e}"))
}

fn link_json(r: &LinkResult) -> Value {
    let dir = |d: &crate::link::Direction| json!({ "eirp_dbm": r1(d.eirp_dbm), "signal_dbm": r1(d.signal_dbm), "needed_dbm": r1(d.required_dbm), "margin_db": r1(d.margin_db) });
    json!({
        "distance_km": r1(r.dist_m / 1000.0),
        "bearing_deg": r1(r.bearing_ab),
        "bearing_back_deg": r1(r.bearing_ba),
        "line_of_sight": r.line_of_sight(),
        "worst_clearance_pct_of_fresnel": (r.worst_clearance * 100.0).round(),
        "worst_clearance_at_km": r1(r.worst_at_m / 1000.0),
        "path_loss_db": r1(r.loss_db),
        "over_free_space_db": r1(r.loss_db - r.free_space_db),
        "longley_rice_region": stations::region(r),
        "a_to_b": dir(&r.ab),
        "b_to_a": dir(&r.ba),
        "chance": stations::chance(Margins::of(r).worse()),
        "warning": stations::blocked_but_los(r).then_some("The terrain blocks the path but Longley-Rice treats it as line of sight, so the margin may be optimistic."),
    })
}

impl Server {
    /// One JSON-RPC message; None for notifications.
    fn handle(&self, msg: &Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return Some(error(id.unwrap_or(Value::Null), -32600, "Invalid request"));
        };
        let id = id?;
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let result = match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
                let version = if PROTOCOL_VERSIONS.contains(&asked) { asked } else { PROTOCOL_VERSIONS[0] };
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "coverant", "title": "Coverant", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS,
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let r = match name {
                    "list_library" => Some(list_library()),
                    "check_stations" => Some(self.check_stations(&args)),
                    "check_link" => Some(self.check_link(&args)),
                    "calculate_saved_links" => Some(self.saved_links()),
                    _ => None,
                };
                match r {
                    Some(Ok(v)) => Ok(json!({
                        "content": [{ "type": "text", "text": serde_json::to_string(&v).unwrap_or_default() }],
                        "structuredContent": v,
                        "isError": false,
                    })),
                    Some(Err(e)) => Ok(json!({ "content": [{ "type": "text", "text": e }], "isError": true })),
                    None => Err((-32602, format!("Unknown tool: {name}"))),
                }
            }
            _ => Err((-32601, format!("Method not found: {method}"))),
        };
        Some(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err((code, m)) => error(id, code, &m),
        })
    }

    fn check_stations(&self, a: &Value) -> Result<Value, String> {
        let (lib, set) = (model::read_library(), model::load_settings());
        let list: Vec<Entry> = match (arg::<String>(a, "file")?, arg::<Vec<Entry>>(a, "stations")?) {
            (Some(f), None) => stations::parse_csv(&std::fs::read_to_string(&f).map_err(|e| format!("Can't read {f}: {e}"))?)?,
            (None, Some(s)) => s,
            _ => return Err("Give either 'file' or 'stations'.".into()),
        };
        let mut o = Options::new(&lib, &set.station_list, stations::place(&lib, &need(a, "from")?)?);
        o.my_fm = rig(o.my_fm, a, "my_fm", &lib)?;
        o.my_ssb = rig(o.my_ssb, a, "my_ssb", &lib)?;
        o.theirs = rig(o.theirs, a, "their_station", &lib)?;
        o.extra_loss_db = arg(a, "extra_loss_db")?.unwrap_or(o.extra_loss_db);
        let (good, bad) = stations::check(&list, &lib, &o, &set.model, &Terrain::new(set.model.terrain_zoom))?;
        Ok(json!({
            "from": o.from.name,
            "assumed": { "my_fm": o.my_fm, "my_ssb": o.my_ssb, "their_station": o.theirs, "their_low_power_station": o.low_power, "extra_loss_db": o.extra_loss_db },
            "stations": good,
            "not_checked": bad,
            "note": "Sorted best first. 'high_ground' is on the highest ground in the locator square, 'typical_spot' the middle of 25 spots across it. 'chance' goes by the worse direction of 'high_ground'.",
        }))
    }

    fn check_link(&self, a: &Value) -> Result<Value, String> {
        let (lib, set) = (model::read_library(), model::load_settings());
        let (from, to) = (stations::place(&lib, &need(a, "from")?)?, stations::place(&lib, &need(a, "to")?)?);
        let mode = stations::mode_key(&arg::<String>(a, "mode")?.unwrap_or_default())?;
        let horizontal = stations::is_horizontal(mode);
        let freq_mhz = arg(a, "freq_mhz")?.unwrap_or(if horizontal { 144.3 } else { 145.0 });
        if !(20.0..=20_000.0).contains(&freq_mhz) {
            return Err("freq_mhz must be from 20 to 20000.".into());
        }
        let ra = rig(Rig::of_site(&lib, &set.station_list, &from.id, horizontal), a, "from_station", &lib)?;
        let rb = rig(Rig::of_site(&lib, &set.station_list, &to.id, horizontal), a, "to_station", &lib)?;
        let p = Path { mode, freq_mhz, model: &set.model, terrain: &Terrain::new(set.model.terrain_zoom), extra_loss_db: arg(a, "extra_loss_db")?.unwrap_or(0.0) };
        let r = p.compute(&from, &ra, &to, &rb)?;
        Ok(json!({ "from": from.name, "to": to.name, "mode": mode, "freq_mhz": freq_mhz, "from_station": ra, "to_station": rb, "result": link_json(&r) }))
    }

    fn saved_links(&self) -> Result<Value, String> {
        let (lib, set) = (model::read_library(), model::load_settings());
        let terrain = &Terrain::new(set.model.terrain_zoom);
        let one = |l: &model::LinkDef| -> Result<Value, String> {
            let end = |e: &model::LinkEnd| -> Result<crate::link::End, String> {
                let site = lib.site(&e.site_id).ok_or("one end has no site")?.clone();
                let ant = lib.antenna(&e.antenna_id).ok_or("one end has no antenna")?;
                Ok(crate::link::End { site, st: l.station(e, ant), required_dbm: l.required_dbm() })
            };
            let (a, b) = (end(&l.a)?, end(&l.b)?);
            let r = crate::link::compute(&a, &b, &set.model, terrain)?;
            Ok(json!({ "name": l.name, "a": a.site.name, "b": b.site.name, "mode": l.mode, "freq_mhz": l.freq_mhz, "result": link_json(&r) }))
        };
        let all: Vec<Value> = lib.links.iter().map(|l| one(l).unwrap_or_else(|e| json!({ "name": l.name, "error": e }))).collect();
        Ok(json!({ "links": all, "note": "A link's name is free text; 'a' and 'b' are the sites it really joins." }))
    }
}

fn list_library() -> Result<Value, String> {
    let (lib, set) = (model::read_library(), model::load_settings().station_list);
    let site = |id: &str| lib.site(id).map(|s| s.name.clone());
    Ok(json!({
        "sites": lib.sites.iter().map(|s| {
            let d = crate::coords::describe(s.lat, s.lon);
            json!({ "name": s.name, "lat": s.lat, "lon": s.lon, "locator": d.locator, "os_grid": d.osgrid, "notes": s.notes,
                "fm_station": Rig::of_site(&lib, &set, &s.id, false), "ssb_station": Rig::of_site(&lib, &set, &s.id, true) })
        }).collect::<Vec<_>>(),
        "antennas": lib.antennas.iter().map(|a| json!({ "name": a.name, "gain_dbi": a.gain_dbi, "directional": a.directional, "v_beamwidth": a.v_beamwidth })).collect::<Vec<_>>(),
        "links": lib.links.iter().map(|l| json!({ "name": l.name, "a": site(&l.a.site_id), "b": site(&l.b.site_id), "mode": l.mode, "freq_mhz": l.freq_mhz })).collect::<Vec<_>>(),
    }))
}

fn tools() -> Value {
    let ro = json!({ "readOnlyHint": true, "openWorldHint": false });
    // terrain tiles that aren't cached yet are downloaded
    let net = json!({ "readOnlyHint": true, "openWorldHint": true });
    let rig = |what: &str| json!({ "type": "object", "additionalProperties": false, "description": what, "properties": {
        "antenna": { "type": "string", "description": "Name, or part of it, of an antenna from list_library." },
        "gain_dbi": { "type": "number", "description": "Instead of the antenna's own gain." },
        "height_m": { "type": "number", "minimum": 0.5, "maximum": 1000 },
        "power_w": { "type": "number", "exclusiveMinimum": 0, "maximum": 10000 },
        "feeder_loss_db": { "type": "number" },
    } });
    let extra = json!({ "type": "number", "description": "dB taken off every margin for trees, buildings or local noise; default 0." });
    json!([
        {
            "name": "list_library",
            "description": "Lists the saved sites (with the equipment each uses for FM and for SSB), antennas and links.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": ro,
        },
        {
            "name": "check_stations",
            "description": "Ranks a list of stations, such as the 145 Alive net's CSV file, by how likely the user's site is to work them. A locator only gives a square of a few km, so each station is tried on the highest ground in its square and at 25 spots across it. Beams are taken as aimed at the other end; SSB, CW and FT8 as horizontal, FM and digital voice as vertical. Uncached terrain is downloaded, so a first run with distant stations is slower.",
            "inputSchema": { "type": "object", "properties": {
                "from": { "type": "string", "description": "The user's site: a saved name, locator, OS grid reference or 'lat, lon'." },
                "file": { "type": "string", "description": "Absolute path of a CSV file with Callsign and Grid Square columns, and optionally Frequency (MHz), Mode and Location." },
                "stations": { "type": "array", "description": "The list itself, instead of a file.", "items": { "type": "object", "properties": {
                    "callsign": { "type": "string" }, "locator": { "type": "string", "description": "At least 6 characters." },
                    "mode": { "type": "string" }, "frequency": { "type": "string", "description": "MHz" }, "location": { "type": "string" },
                }, "required": ["callsign", "locator"] } },
                "my_fm": rig("Changes to the user's FM station. Default: what was set for the site on the Stations tab, or else its saved links, or else its plots."),
                "my_ssb": rig("Changes to the user's SSB/CW/FT8 station. Default: the same, for horizontal polarisation."),
                "their_station": rig("Changes to the assumed other station. Default: what is set on the Stations tab, at first 25 W, 4.5 dBi at 5 m, 1 dB feeder loss."),
                "extra_loss_db": extra,
            }, "required": ["from"] },
            "annotations": net,
        },
        {
            "name": "check_link",
            "description": "Predicts one path between two places: distance, bearings, terrain clearance, path loss, and the signal and margin both ways.",
            "inputSchema": { "type": "object", "properties": {
                "from": { "type": "string", "description": "A saved site name, locator, OS grid reference or 'lat, lon'." },
                "to": { "type": "string", "description": "The same." },
                "mode": { "type": "string", "enum": ["fm", "fm_good", "dv", "ssb", "cw", "ft8"], "description": "Default fm." },
                "freq_mhz": { "type": "number", "minimum": 20, "maximum": 20000, "description": "Default 145 for FM and digital voice, 144.3 for the rest." },
                "from_station": rig("Changes to the station at 'from'. Default: what the site uses in its saved links or plots, or else 25 W, 4.5 dBi at 5 m."),
                "to_station": rig("The same for 'to'."),
                "extra_loss_db": extra,
            }, "required": ["from", "to"] },
            "annotations": net,
        },
        {
            "name": "calculate_saved_links",
            "description": "Calculates every link saved on the Links tab, exactly as the program does.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": net,
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaks_the_protocol() {
        let s = Server;
        let ask = |m: Value| s.handle(&m);
        let r = ask(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } })).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert!(ask(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).is_none());
        let r = ask(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).unwrap();
        assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 4);
        let r = ask(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "nope" } })).unwrap();
        assert_eq!(r["error"]["code"], -32602);
        let r = ask(json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "check_stations", "arguments": { "from": "JO02bf" } } })).unwrap();
        assert_eq!(r["result"]["isError"], true);
    }

    #[test]
    fn rejects_misspelt_station_settings() {
        let lib = Library::default();
        assert!(rig(Rig::typical(), &json!({ "my_fm": { "watts": 5 } }), "my_fm", &lib).is_err());
        assert_eq!(rig(Rig::typical(), &json!({ "my_fm": { "power_w": 5 } }), "my_fm", &lib).unwrap().power_w, 5.0);
    }
}
