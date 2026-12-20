//! Terrain heights from the AWS Terrain Tiles (Mapzen's "Terrarium" PNG tiles,
//! built from SRTM, EU-DEM, national LIDAR and others), downloaded once into a
//! cache folder. Also the Web-Mercator and great-circle helpers the map and the
//! coverage plot share.

use rayon::prelude::*;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const TILE: f64 = 256.0;
pub const EARTH_R: f64 = 6371008.8;
const URL: &str = "https://s3.amazonaws.com/elevation-tiles-prod/terrarium";
pub const ATTRIBUTION: &str = "Elevation: Terrain Tiles (Mapzen/Tilezen on AWS Open Data) from SRTM, EU-DEM, \
     GMTED2010, ETOPO1 and national datasets.";

// ------------------------------------------------------------------ web mercator

/// Global Web-Mercator pixel coordinates at a zoom level.
pub fn lonlat_to_px(lon: f64, lat: f64, zoom: f64) -> (f64, f64) {
    let n = TILE * 2f64.powf(zoom);
    let lat = lat.clamp(-85.0511, 85.0511);
    let x = (lon + 180.0) / 360.0 * n;
    let s = lat.to_radians().sin();
    let y = (0.5 - ((1.0 + s) / (1.0 - s)).ln() / (4.0 * std::f64::consts::PI)) * n;
    (x, y)
}

pub fn px_to_lonlat(x: f64, y: f64, zoom: f64) -> (f64, f64) {
    let n = TILE * 2f64.powf(zoom);
    let lon = x / n * 360.0 - 180.0;
    let lat = (std::f64::consts::PI * (1.0 - 2.0 * y / n)).sinh().atan().to_degrees();
    (lon, lat)
}

/// Ground size of one pixel (m) at a latitude and zoom.
pub fn metres_per_px(lat: f64, zoom: f64) -> f64 {
    2.0 * std::f64::consts::PI * EARTH_R * lat.to_radians().cos() / (TILE * 2f64.powf(zoom))
}

// ------------------------------------------------------------------ great circle

pub fn destination(lat: f64, lon: f64, bearing_deg: f64, dist_m: f64) -> (f64, f64) {
    let (p1, l1, b) = (lat.to_radians(), lon.to_radians(), bearing_deg.to_radians());
    let d = dist_m / EARTH_R;
    let p2 = (p1.sin() * d.cos() + p1.cos() * d.sin() * b.cos()).asin();
    let l2 = l1 + (b.sin() * d.sin() * p1.cos()).atan2(d.cos() - p1.sin() * p2.sin());
    (p2.to_degrees(), (l2.to_degrees() + 540.0).rem_euclid(360.0) - 180.0)
}

/// Great-circle distance (m) and initial bearing (degrees true).
pub fn distance_bearing(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> (f64, f64) {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dl = (lon2 - lon1).to_radians();
    let dp = p2 - p1;
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    let d = 2.0 * EARTH_R * a.min(1.0).sqrt().asin();
    let y = dl.sin() * p2.cos();
    let x = p1.cos() * p2.sin() - p1.sin() * p2.cos() * dl.cos();
    (d, (y.atan2(x).to_degrees() + 360.0).rem_euclid(360.0))
}

// ------------------------------------------------------------------ downloads

/// How many tiles are downloaded at once.
const DOWNLOADS: usize = 8;

pub fn http_get(url: &str) -> Result<Vec<u8>, String> {
    // one agent, so connections are used again; the timeouts stop a stalled one hanging for ever
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder()
            .timeout_connect(Some(std::time::Duration::from_secs(5)))
            .timeout_global(Some(std::time::Duration::from_secs(20)))
            .max_idle_connections_per_host(DOWNLOADS)
            .build()
            .into()
    });
    let get = || -> Result<Vec<u8>, ureq::Error> {
        let mut r = AGENT.get(url).header("User-Agent", concat!("coverant/", env!("CARGO_PKG_VERSION"), " (amateur radio coverage planner)")).call()?;
        r.body_mut().with_config().limit(8 << 20).read_to_vec()
    };
    let mut tries = 1;
    loop {
        match get() {
            Ok(b) => return Ok(b),
            // a lost or slow connection is worth another go; an answer like "not found" isn't
            Err(ureq::Error::Timeout(_) | ureq::Error::Io(_) | ureq::Error::ConnectionFailed) if tries < 3 => tries += 1,
            Err(e) => return Err(format!("Could not download {url}: {e}")),
        }
    }
}

/// The program's cache folder (terrain and map tiles). `COVERANT_CACHE_DIR` overrides it.
pub fn cache_root() -> PathBuf {
    if let Some(d) = std::env::var_os("COVERANT_CACHE_DIR") {
        return PathBuf::from(d);
    }
    let base = dirs::cache_dir().unwrap_or_else(std::env::temp_dir);
    crate::model::adopt_old_folder(&base.join("radio-sites"), base.join("coverant"))
}

// ------------------------------------------------------------------ elevation

/// Heights of one 256 × 256 tile (m above sea level; sea and below-sea land are 0).
type Heights = Vec<f32>;

pub struct Terrain {
    pub zoom: u32,
    tiles: Mutex<HashMap<(u32, u32), std::sync::Arc<Heights>>>,
}

impl Terrain {
    pub fn new(zoom: u32) -> Self {
        Terrain { zoom, tiles: Mutex::new(HashMap::new()) }
    }

    fn path(&self, x: u32, y: u32) -> PathBuf {
        tile_path(self.zoom, x, y)
    }

    fn load(&self, x: u32, y: u32) -> Result<(std::sync::Arc<Heights>, bool), String> {
        if let Some(t) = self.tiles.lock().unwrap().get(&(x, y)) {
            return Ok((t.clone(), false));
        }
        let path = self.path(x, y);
        let (bytes, downloaded) = match std::fs::read(&path) {
            Ok(b) => (b, false),
            Err(_) => {
                let url = format!("{URL}/{}/{x}/{y}.png", self.zoom);
                let b = http_get(&url)?;
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                // a name of its own: two paths worked out at once may both want this tile
                static PART: AtomicUsize = AtomicUsize::new(0);
                let tmp = path.with_extension(format!("part{}-{}", std::process::id(), PART.fetch_add(1, Ordering::Relaxed)));
                if std::fs::write(&tmp, &b).is_ok() {
                    let _ = std::fs::rename(&tmp, &path);
                }
                (b, true)
            }
        };
        let img = image::load_from_memory(&bytes).map_err(|e| format!("Bad elevation tile {x}/{y}: {e}"))?.to_rgb8();
        let h: Heights = img
            .pixels()
            .map(|p| (p[0] as f32 * 256.0 + p[1] as f32 + p[2] as f32 / 256.0 - 32768.0).max(0.0))
            .collect();
        let h = std::sync::Arc::new(h);
        let mut map = self.tiles.lock().unwrap();
        if map.len() > 2000 {
            map.clear();
        }
        map.insert((x, y), h.clone());
        Ok((h, downloaded))
    }

    /// Fetch every tile covering a box, in parallel, then stitch them into a grid.
    /// `progress(done, total)` is called as tiles arrive.
    pub fn grid(&self, lat_min: f64, lon_min: f64, lat_max: f64, lon_max: f64, progress: &(dyn Fn(usize, usize) + Sync)) -> Result<Grid, String> {
        let z = self.zoom as f64;
        let (xa, ya) = lonlat_to_px(lon_min, lat_max, z);
        let (xb, yb) = lonlat_to_px(lon_max, lat_min, z);
        let (tx0, tx1) = ((xa / TILE).floor() as u32, (xb / TILE).floor() as u32);
        let (ty0, ty1) = ((ya / TILE).floor() as u32, (yb / TILE).floor() as u32);
        let (ntx, nty) = ((tx1 - tx0 + 1) as usize, (ty1 - ty0 + 1) as usize);
        let jobs: Vec<(u32, u32)> = (ty0..=ty1).flat_map(|ty| (tx0..=tx1).map(move |tx| (tx, ty))).collect();
        let done = AtomicUsize::new(0);
        let total = jobs.len();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(DOWNLOADS).build().map_err(|e| e.to_string())?;
        let loaded: Vec<Result<((u32, u32), std::sync::Arc<Heights>), String>> = pool.install(|| {
            jobs.par_iter()
                .map(|&(tx, ty)| {
                    let r = self.load(tx, ty).map(|(h, _)| ((tx, ty), h));
                    progress(done.fetch_add(1, Ordering::Relaxed) + 1, total);
                    r
                })
                .collect()
        });
        let w = ntx * 256;
        let h = nty * 256;
        let mut data = vec![0f32; w * h];
        for r in loaded {
            let ((tx, ty), t) = r?;
            let (ox, oy) = (((tx - tx0) * 256) as usize, ((ty - ty0) * 256) as usize);
            for row in 0..256 {
                data[(oy + row) * w + ox..(oy + row) * w + ox + 256].copy_from_slice(&t[row * 256..row * 256 + 256]);
            }
        }
        Ok(Grid { data, w, h, x0: tx0 as f64 * TILE, y0: ty0 as f64 * TILE, zoom: z })
    }

    /// The tiles `grid` needs for a box.
    pub fn box_tiles(&self, lat_min: f64, lon_min: f64, lat_max: f64, lon_max: f64) -> Vec<(u32, u32)> {
        let (xa, ya) = lonlat_to_px(lon_min, lat_max, self.zoom as f64);
        let (xb, yb) = lonlat_to_px(lon_max, lat_min, self.zoom as f64);
        let t = |v: f64| (v / TILE).floor() as u32;
        (t(ya)..=t(yb)).flat_map(|ty| (t(xa)..=t(xb)).map(move |tx| (tx, ty))).collect()
    }

    pub fn grid_around(&self, lat: f64, lon: f64, radius_m: f64, progress: &(dyn Fn(usize, usize) + Sync)) -> Result<Grid, String> {
        let dlat = (radius_m / EARTH_R).to_degrees() * 1.02 + 0.002;
        let dlon = dlat / lat.to_radians().cos().max(0.01);
        self.grid(lat - dlat, lon - dlon, lat + dlat, lon + dlon, progress)
    }

    /// Read tiles into memory, downloading what is missing. Anything that will need many tiles
    /// should ask for them all here first, so that each is fetched once and no more than
    /// DOWNLOADS at a time.
    pub fn fetch(&self, mut tiles: Vec<(u32, u32)>) -> Result<(), String> {
        tiles.sort_unstable();
        tiles.dedup();
        {
            let have = self.tiles.lock().unwrap();
            tiles.retain(|t| !have.contains_key(t));
        }
        if tiles.is_empty() {
            return Ok(());
        }
        let pool = rayon::ThreadPoolBuilder::new().num_threads(DOWNLOADS).build().map_err(|e| e.to_string())?;
        pool.install(|| tiles.par_iter().try_for_each(|&(x, y)| self.load(x, y).map(|_| ())))
    }

    /// Global pixel positions (less half a pixel) every `step` metres along a bearing.
    fn line(&self, lat: f64, lon: f64, bearing: f64, step: f64, n: usize) -> Vec<(f64, f64)> {
        (0..=n)
            .map(|k| {
                let (la, lo) = destination(lat, lon, bearing, k as f64 * step);
                let (x, y) = lonlat_to_px(lo, la, self.zoom as f64);
                (x - 0.5, y - 0.5)
            })
            .collect()
    }

    /// The tiles `profile` needs.
    pub fn profile_tiles(&self, lat: f64, lon: f64, bearing: f64, step: f64, n: usize) -> Vec<(u32, u32)> {
        line_tiles(&self.line(lat, lon, bearing, step, n))
    }

    /// Heights every `step` metres along a bearing, from the start out to `n` steps. The same
    /// as `Grid::radial`, but only the tiles the line crosses are fetched.
    pub fn profile(&self, lat: f64, lon: f64, bearing: f64, step: f64, n: usize) -> Result<Vec<f64>, String> {
        let pts = self.line(lat, lon, bearing, step, n);
        let need = line_tiles(&pts);
        self.fetch(need.clone())?;
        let tiles: HashMap<(u32, u32), std::sync::Arc<Heights>> =
            need.iter().map(|&(x, y)| self.load(x, y).map(|(h, _)| ((x, y), h))).collect::<Result<_, String>>()?;
        let at = |c: u32, r: u32| tiles[&(c / 256, r / 256)][((r % 256) * 256 + c % 256) as usize];
        Ok(pts
            .iter()
            .map(|&(x, y)| {
                let (c, r) = (x.floor() as u32, y.floor() as u32);
                let (fx, fy) = ((x - x.floor()) as f32, (y - y.floor()) as f32);
                let top = at(c, r) * (1.0 - fx) + at(c + 1, r) * fx;
                let bot = at(c, r + 1) * (1.0 - fx) + at(c + 1, r + 1) * fx;
                (top * (1.0 - fy) + bot * fy) as f64
            })
            .collect())
    }

    /// Height of one point (m above sea level).
    pub fn height_at(&self, lat: f64, lon: f64) -> Result<f64, String> {
        Ok(self.grid_around(lat, lon, 60.0, &|_, _| {})?.sample(lat, lon))
    }

    pub fn resolution_m(&self, lat: f64) -> f64 {
        metres_per_px(lat, self.zoom as f64)
    }
}

/// The tiles holding the four pixels around each point.
fn line_tiles(pts: &[(f64, f64)]) -> Vec<(u32, u32)> {
    let mut need: Vec<(u32, u32)> = pts
        .iter()
        .flat_map(|&(x, y)| {
            let (c, r) = (x.floor() as u32, y.floor() as u32);
            [(c / 256, r / 256), ((c + 1) / 256, r / 256), (c / 256, (r + 1) / 256), ((c + 1) / 256, (r + 1) / 256)]
        })
        .collect();
    need.sort_unstable();
    need.dedup();
    need
}

fn tile_path(z: u32, x: u32, y: u32) -> PathBuf {
    cache_root().join("terrarium").join(z.to_string()).join(x.to_string()).join(format!("{y}.png"))
}

/// The terrain tiles covering a circle around a point.
pub fn tiles_around(lat: f64, lon: f64, radius_m: f64, zoom: u32) -> Vec<(u32, u32)> {
    let dlat = (radius_m / EARTH_R).to_degrees() * 1.02 + 0.002;
    let dlon = dlat / lat.to_radians().cos().max(0.01);
    let z = zoom as f64;
    let (xa, ya) = lonlat_to_px(lon - dlon, (lat + dlat).min(85.0), z);
    let (xb, yb) = lonlat_to_px(lon + dlon, (lat - dlat).max(-85.0), z);
    let n = 1u32 << zoom;
    let (tx0, tx1) = ((xa / TILE).floor().max(0.0) as u32, ((xb / TILE).floor() as u32).min(n - 1));
    let (ty0, ty1) = ((ya / TILE).floor().max(0.0) as u32, ((yb / TILE).floor() as u32).min(n - 1));
    (ty0..=ty1).flat_map(|ty| (tx0..=tx1).map(move |tx| (tx, ty))).collect()
}

/// Make sure the terrain tiles around a point are on disk (nothing is decoded).
/// Returns (tiles downloaded, tiles in the area).
pub fn cache_area(lat: f64, lon: f64, radius_m: f64, zoom: u32, done: &AtomicUsize, stop: &std::sync::atomic::AtomicBool) -> Result<(usize, usize), String> {
    let tiles = tiles_around(lat, lon, radius_m, zoom);
    let total = tiles.len();
    let fetched = AtomicUsize::new(0);
    let err = Mutex::new(None);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(DOWNLOADS).build().map_err(|e| e.to_string())?;
    pool.install(|| {
        tiles.par_iter().for_each(|&(x, y)| {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let path = tile_path(zoom, x, y);
            if !path.exists() {
                match http_get(&format!("{URL}/{zoom}/{x}/{y}.png")) {
                    Ok(b) => {
                        if let Some(dir) = path.parent() {
                            let _ = std::fs::create_dir_all(dir);
                        }
                        let tmp = path.with_extension("part");
                        if std::fs::write(&tmp, &b).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
                            fetched.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(e) => *err.lock().unwrap() = Some(e),
                }
            }
            done.fetch_add(1, Ordering::Relaxed);
        });
    });
    if let Some(e) = err.into_inner().unwrap() {
        return Err(e);
    }
    Ok((fetched.into_inner(), total))
}

/// Delete cached terrain around removed sites, at every zoom level, except tiles that
/// still lie in the area of a site being kept. Each area is (lat, lon, radius m).
/// Returns how many tiles were deleted.
pub fn cleanup(removed: &[(f64, f64, f64)], kept: &[(f64, f64, f64)]) -> usize {
    let mut n = 0;
    for zoom in 8..=14u32 {
        if !cache_root().join("terrarium").join(zoom.to_string()).is_dir() {
            continue;
        }
        let keep: std::collections::HashSet<(u32, u32)> = kept.iter().flat_map(|&(la, lo, r)| tiles_around(la, lo, r, zoom)).collect();
        for &(la, lo, r) in removed {
            for t in tiles_around(la, lo, r, zoom) {
                if !keep.contains(&t) && std::fs::remove_file(tile_path(zoom, t.0, t.1)).is_ok() {
                    n += 1;
                }
            }
        }
    }
    n
}

/// Stitched heights with bilinear sampling by latitude and longitude.
pub struct Grid {
    data: Vec<f32>,
    w: usize,
    h: usize,
    x0: f64,
    y0: f64,
    zoom: f64,
}

impl Grid {
    pub fn sample(&self, lat: f64, lon: f64) -> f64 {
        let (x, y) = lonlat_to_px(lon, lat, self.zoom);
        let x = (x - self.x0 - 0.5).clamp(0.0, self.w as f64 - 1.001);
        let y = (y - self.y0 - 0.5).clamp(0.0, self.h as f64 - 1.001);
        let (ix, iy) = (x.floor() as usize, y.floor() as usize);
        let (fx, fy) = ((x - ix as f64) as f32, (y - iy as f64) as f32);
        let a = |r: usize, c: usize| self.data[r * self.w + c];
        let top = a(iy, ix) * (1.0 - fx) + a(iy, ix + 1) * fx;
        let bot = a(iy + 1, ix) * (1.0 - fx) + a(iy + 1, ix + 1) * fx;
        (top * (1.0 - fy) + bot * fy) as f64
    }

    /// Heights every `step` metres along a bearing, from the site out to `n` steps.
    pub fn radial(&self, lat: f64, lon: f64, bearing: f64, step: f64, n: usize) -> Vec<f64> {
        (0..=n)
            .map(|k| {
                let (la, lo) = destination(lat, lon, bearing, k as f64 * step);
                self.sample(la, lo)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_matches_the_grid() {
        let t = Terrain::new(11);
        let (lat, lon) = (52.2, 0.12);
        // made-up hills in memory, so nothing is downloaded
        for (x, y) in tiles_around(lat, lon, 45_000.0, 11) {
            let h: Heights = (0..256 * 256).map(|i| ((x * 256 + i % 256) as f32 * 0.07).sin() * 90.0 + ((y * 256 + i / 256) as f32 * 0.05).cos() * 90.0 + 180.0).collect();
            t.tiles.lock().unwrap().insert((x, y), std::sync::Arc::new(h));
        }
        let g = t.grid_around(lat, lon, 31_000.0, &|_, _| {}).unwrap();
        for brg in [0.0, 47.0, 133.0, 270.0] {
            let (a, b) = (g.radial(lat, lon, brg, 36.0, 800), t.profile(lat, lon, brg, 36.0, 800).unwrap());
            assert_eq!(a.len(), b.len());
            assert!(a.iter().zip(&b).all(|(p, q)| (p - q).abs() < 0.01));
        }
    }

    #[test]
    fn cleanup_keeps_tiles_other_sites_use() {
        let dir = std::env::temp_dir().join(format!("rs-cleanup-{}", std::process::id()));
        // SAFETY: the only test that touches the environment
        unsafe { std::env::set_var("COVERANT_CACHE_DIR", &dir) };
        let a = (52.33, -0.18, 20_000.0); // deleted
        let b = (52.50, 0.10, 20_000.0); // kept, overlapping a
        let c = (51.50, -1.50, 5_000.0); // unrelated cache
        for &(la, lo, r) in &[a, b, c] {
            for (x, y) in tiles_around(la, lo, r, 11) {
                let p = tile_path(11, x, y);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, b"x").unwrap();
            }
        }
        let ta = tiles_around(a.0, a.1, a.2, 11);
        let tb: std::collections::HashSet<_> = tiles_around(b.0, b.1, b.2, 11).into_iter().collect();
        let only_a = ta.iter().filter(|t| !tb.contains(t)).count();
        assert!(only_a > 0 && only_a < ta.len(), "the areas should overlap partly");
        let n = cleanup(&[a], &[b]);
        assert_eq!(n, only_a);
        for t in &tb {
            assert!(tile_path(11, t.0, t.1).exists());
        }
        for t in tiles_around(c.0, c.1, c.2, 11) {
            assert!(tile_path(11, t.0, t.1).exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
