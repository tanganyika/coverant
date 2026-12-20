//! The Stations tab: which stations in a list (a net's CSV) can the selected site work?

use super::*;
use crate::model::ListRig;
use crate::stations::{self, Entry, Options, Problem, Report};

type Checked = Result<(Vec<Report>, Vec<Problem>), String>;

#[derive(Default)]
pub struct ListState {
    file: String,
    entries: Vec<Entry>,
    /// the inputs the results were worked out from, and the results
    result: Option<(String, Checked)>,
    job: Option<(String, Rx<Checked>)>,
    /// the chosen station, by its place in the results
    sel: Option<usize>,
    scroll: bool,
    /// zoom the map to the next results
    fit: bool,
}

impl ListState {
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }
    /// Choose a station from the map.
    pub fn select(&mut self, i: usize) {
        self.sel = Some(i);
        self.scroll = true;
    }
    fn reports(&self) -> &[Report] {
        match &self.result {
            Some((_, Ok((r, _)))) => r,
            _ => &[],
        }
    }
}

fn colour(margin: f64) -> [u8; 3] {
    match margin {
        m if m >= 20.0 => [21, 128, 61],
        m if m >= 12.0 => [101, 163, 13],
        m if m >= 0.0 => [217, 119, 6],
        m if m >= -10.0 => [185, 28, 28],
        _ => [120, 120, 130],
    }
}

/// Cut to `n` characters, so a long place name can't push the margin off the row.
fn shorten(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.into() } else { s.chars().take(n - 1).chain(['…']).collect() }
}

fn in_reach(r: &Report) -> bool {
    r.high_ground.worse() >= -10.0
}

impl App {
    fn list_inputs(&self) -> Option<(Options, String)> {
        let site = self.lib.sites.get(self.selected?)?.clone();
        let set = &self.settings.station_list;
        let o = Options::new(&self.lib, set, site);
        // the list itself clears the results when it changes; the saved sites matter as pins
        let pins: Vec<_> = self.lib.sites.iter().map(|s| (&s.name, s.lat, s.lon, s.ground_m)).collect();
        let fp = format!("{} {:?} {:?} {:?} {:?} {} {pins:?} {:?}", o.from.id, o.my_fm, o.my_ssb, o.theirs, o.low_power, o.extra_loss_db, self.settings.model);
        Some((o, fp))
    }

    fn start_list(&mut self) {
        if self.list.job.is_some() || self.list.entries.is_empty() {
            return;
        }
        let Some((o, fp)) = self.list_inputs() else { return };
        let (list, lib, m) = (self.list.entries.clone(), self.lib.clone(), self.settings.model.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            // its own terrain, so the memory is freed at the end
            let _ = tx.send(stations::check(&list, &lib, &o, &m, &Terrain::new(m.terrain_zoom)));
        });
        self.list.job = Some((fp, rx));
    }

    pub(super) fn poll_list(&mut self, ctx: &egui::Context) {
        if let Some((fp, rx)) = &self.list.job {
            match rx.try_recv() {
                Ok(r) => {
                    // keep the same station chosen when the order changes
                    let key = self.list.sel.and_then(|i| self.list.reports().get(i)).map(|r| (r.callsign.clone(), r.locator.clone()));
                    self.list.result = Some((fp.clone(), r));
                    self.list.job = None;
                    self.list.sel = key.and_then(|k| self.list.reports().iter().position(|r| r.callsign == k.0 && r.locator == k.1));
                    if std::mem::take(&mut self.list.fit) {
                        self.fit_list();
                    }
                    let n = self.list.reports().iter().filter(|r| r.high_ground.worse() >= 0.0).count();
                    self.status = format!("{} checked: {n} with margin in hand.", plural(self.list.reports().len(), "station"));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(100)),
                Err(_) => {
                    self.list.job = None;
                    self.error = Some("The station check stopped unexpectedly.".into());
                }
            }
            return;
        }
        // keep the results up to date as things are edited
        if self.tab != Tab::Stations || ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        if let (Some((old, _)), Some((_, fp))) = (&self.list.result, self.list_inputs()) {
            if *old != fp {
                self.start_list();
            }
        }
    }

    fn fit_list(&mut self) {
        let mut pts: Vec<(f64, f64)> = self.list.reports().iter().filter(|r| in_reach(r)).map(|r| (r.high_ground_lat, r.high_ground_lon)).collect();
        if pts.is_empty() {
            pts = self.list.reports().iter().map(|r| (r.high_ground_lat, r.high_ground_lon)).collect();
        }
        if let Some(s) = self.selected.and_then(|i| self.lib.sites.get(i)) {
            pts.push((s.lat, s.lon));
        }
        let mid = |v: &mut dyn Iterator<Item = f64>| {
            let (lo, hi) = v.fold((f64::MAX, f64::MIN), |(a, b), x| (a.min(x), b.max(x)));
            (lo + hi) / 2.0
        };
        let (lat, lon) = (mid(&mut pts.iter().map(|p| p.0)), mid(&mut pts.iter().map(|p| p.1)));
        let far = pts.iter().map(|p| terrain::distance_bearing(lat, lon, p.0, p.1).0).fold(0.0, f64::max);
        self.fit_plot(lat, lon, (far / 1000.0 * 1.1).max(5.0));
    }

    fn open_list(&mut self, path: &std::path::Path) {
        let text = std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| format!("Can't read {}: {e}", path.display()));
        match text.and_then(|t| stations::parse_csv(&t)) {
            Ok(e) if e.is_empty() => self.error = Some("That file has no stations in it.".into()),
            Ok(entries) => {
                let file = path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
                self.status = format!("Read {} from {file}.", plural(entries.len(), "station"));
                // a check still running is for the old list: dropping it leaves its answer unread
                self.list = ListState { file, entries, fit: true, ..Default::default() };
                self.start_list();
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// For automated tests: open a station list and check it.
    pub fn list_on_start(&mut self, path: &std::path::Path) {
        self.open_list(path);
    }

    pub(super) fn stations_tab(&mut self, ui: &mut egui::Ui) {
        let mut open = false;
        ui.horizontal(|ui| {
            ui.heading("Stations");
            self.help_button(ui, "Stations");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(egui::Button::new(RichText::new("Open list…").color(Color32::WHITE)).fill(crate::theme::ACCENT)).clicked() {
                    open = true;
                }
            });
        });
        if open {
            if let Some(p) = rfd::FileDialog::new().set_title("Open a station list").add_filter("CSV", &["csv", "CSV"]).add_filter("All files", &["*"]).pick_file() {
                self.open_list(&p);
            }
        }
        if self.lib.sites.is_empty() {
            ui.label(RichText::new("Add your own site on the Sites tab first. Then open a list of stations here to see which of them you might work.").weak());
            return;
        }
        if self.list.entries.is_empty() {
            ui.label(RichText::new("Who can I work? Open a CSV list of stations, such as a net's, with Callsign and Grid Square columns. Each is checked over the terrain from your site.").weak());
        } else {
            ui.label(RichText::new(format!("{} · {}", self.list.file, plural(self.list.entries.len(), "station"))).weak());
        }
        ui.add_space(4.0);

        let was = self.selected;
        card(ui, "From", |ui| {
            let sites = &self.lib.sites;
            let cur = self.selected.and_then(|i| sites.get(i)).map_or("Choose…", |s| s.name.as_str());
            egui::ComboBox::from_id_salt("list_from").selected_text(cur).width(240.0).show_ui(ui, |ui| {
                for (i, s) in sites.iter().enumerate() {
                    // two sites may share a name
                    ui.push_id(i, |ui| ui.selectable_value(&mut self.selected, Some(i), &s.name));
                }
            });
            let Some(id) = self.selected.and_then(|i| sites.get(i)).map(|s| s.id.clone()) else { return };
            self.own_rig(ui, &id, false);
            ui.separator();
            self.own_rig(ui, &id, true);
        });
        if was != self.selected {
            self.follow_site();
        }

        egui::CollapsingHeader::new("The other stations (a guess)").show(ui, |ui| {
            let s = &mut self.settings.station_list;
            egui::Grid::new("list_theirs").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                ui.label("Antenna");
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut s.their_gain_dbi).speed(0.1).range(-20.0..=30.0).suffix(" dBi"));
                    ui.label("at");
                    ui.add(egui::DragValue::new(&mut s.their_height_m).speed(0.25).range(0.5..=100.0).suffix(" m"));
                });
                ui.end_row();
                ui.label("Power · feeder loss");
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut s.their_power_w).speed(0.5).range(0.01..=2000.0).suffix(" W"));
                    ui.add(egui::DragValue::new(&mut s.their_feeder_loss_db).speed(0.1).range(0.0..=30.0).suffix(" dB"));
                });
                ui.end_row();
                ui.label("Extra loss");
                ui.add(egui::DragValue::new(&mut s.extra_loss_db).speed(0.25).range(0.0..=60.0).suffix(" dB"))
                    .on_hover_text("Taken off every margin, for trees, buildings and local noise");
                ui.end_row();
            });
        });
        ui.add_space(6.0);

        if self.list.busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Fetching terrain and working it out…");
            });
        } else if self.list.result.is_none() && !self.list.entries.is_empty() {
            if ui.button("▶ Check the stations").clicked() {
                self.list.fit = true;
                self.start_list();
            }
        }
        let (good, bad) = match &self.list.result {
            None => return,
            Some((_, Err(e))) => {
                ui.label(RichText::new(e).color(Color32::from_rgb(185, 28, 28)));
                return;
            }
            Some((_, Ok((g, b)))) => (g, b),
        };
        let far = good.iter().filter(|r| !in_reach(r)).count();
        let hide = &mut self.settings.station_list.hide_out_of_reach;
        ui.horizontal(|ui| {
            ui.add_enabled(far > 0, egui::Checkbox::new(hide, format!("Hide {far} out of reach")));
        });
        ui.label(RichText::new("Margin in the worse direction, if they are on the highest ground in their locator square.").small().weak());
        let mut click = None;
        for (i, r) in good.iter().enumerate() {
            if *hide && !in_reach(r) {
                continue;
            }
            let m = r.high_ground.worse();
            let sel = self.list.sel == Some(i);
            let title = if r.location.is_empty() { r.callsign.clone() } else { shorten(&format!("{} · {}", r.callsign, r.location), 32) };
            let sub = format!("{} · {:.0} km · {:.0}° · {}", r.chance, r.distance_km, r.bearing_deg, r.mode);
            let resp = list_row_with(ui, ("station", i), sel, Some(colour(m)), &title, &sub, |ui| {
                ui.label(RichText::new(format!("{m:+.0} dB")).monospace());
            });
            if sel && std::mem::take(&mut self.list.scroll) {
                resp.scroll_to_me(Some(egui::Align::Center));
            }
            if resp.clicked() {
                click = Some(if sel { None } else { Some(i) });
            }
            if sel {
                station_card(ui, r);
            }
        }
        for p in bad {
            ui.label(RichText::new(format!("{} {} wasn't checked: {}", p.callsign, p.locator, p.error)).small().color(Color32::from_rgb(217, 119, 6)));
        }
        if let Some(s) = click {
            self.list.sel = s;
        }
    }

    /// The site's equipment for one polarisation. A change is kept in the settings for next time.
    fn own_rig(&mut self, ui: &mut egui::Ui, site_id: &str, horizontal: bool) {
        let (mut e, source) = stations::own_end(&self.lib, &self.settings.station_list, site_id, horizontal);
        let before = e.clone();
        let rigs = &mut self.settings.station_list.rigs;
        let set = rigs.iter().any(|r| r.horizontal == horizontal && r.end.site_id == site_id);
        let mut reset = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new(if horizontal { "My SSB, CW and FT8 (horizontal)" } else { "My FM and digital (vertical)" }).strong());
            if set {
                reset = ui.small_button("↺").on_hover_text("Go back to what your saved links and plots use").clicked();
            }
        });
        egui::ComboBox::from_id_salt(("list_ant", horizontal))
            .selected_text(self.lib.antenna(&e.antenna_id).map_or("4.5 dBi (assumed)", |a| a.name.as_str()))
            .width(240.0)
            .show_ui(ui, |ui| {
                for a in &self.lib.antennas {
                    ui.selectable_value(&mut e.antenna_id, a.id.clone(), &a.name);
                }
            });
        ui.horizontal(|ui| {
            ui.add(egui::DragValue::new(&mut e.power_w).speed(0.5).range(0.01..=10000.0).suffix(" W")).on_hover_text("Power");
            ui.add(egui::DragValue::new(&mut e.height_m).speed(0.25).range(0.5..=1000.0).suffix(" m up")).on_hover_text("Antenna height above ground");
            ui.add(egui::DragValue::new(&mut e.feeder_loss_db).speed(0.1).range(0.0..=30.0).suffix(" dB feeder"));
        });
        if !set {
            ui.label(RichText::new(format!("From: {source}")).small().weak());
        }
        if reset || e != before {
            rigs.retain(|r| r.horizontal != horizontal || r.end.site_id != site_id);
        }
        if !reset && e != before {
            rigs.push(ListRig { horizontal, end: LinkEnd { site_id: site_id.into(), ..e } });
        }
    }

    /// The stations on the map; the rectangles take clicks.
    pub(super) fn draw_list(&self, painter: &egui::Painter, proj: &Projection) -> Vec<(usize, egui::Rect)> {
        let home = self.selected.and_then(|i| self.lib.sites.get(i)).map(|s| proj.to_screen(s.lat, s.lon));
        let mut out = vec![];
        // the best last, so they are on top, and the chosen one above all
        let mut order: Vec<usize> = (0..self.list.reports().len()).rev().filter(|&i| Some(i) != self.list.sel).collect();
        order.extend(self.list.sel);
        for i in order {
            let Some(r) = self.list.reports().get(i) else { continue };
            let sel = self.list.sel == Some(i);
            if self.settings.station_list.hide_out_of_reach && !in_reach(r) && !sel {
                continue;
            }
            let m = r.high_ground.worse();
            let c = colour(m);
            let c = Color32::from_rgb(c[0], c[1], c[2]);
            let p = proj.to_screen(r.high_ground_lat, r.high_ground_lon);
            if sel && let Some(h) = home {
                painter.line_segment([h, p], egui::Stroke::new(3.0, c));
            }
            let size = if sel { 9.0 } else { 7.0 };
            painter.circle(p, size, c, egui::Stroke::new(2.0, Color32::WHITE));
            let mut rect = egui::Rect::from_center_size(p, Vec2::splat(size * 2.0 + 4.0));
            if in_reach(r) || sel {
                let g = painter.layout_no_wrap(format!("{} {m:+.0}", r.callsign), egui::FontId::proportional(12.0), crate::theme::ink());
                let lr = egui::Rect::from_min_size(p + Vec2::new(size + 4.0, -g.size().y / 2.0 - 1.5), g.size() + Vec2::new(8.0, 3.0));
                painter.rect_filled(lr, 4.0, crate::theme::label_bg());
                painter.galley(lr.min + Vec2::new(4.0, 1.5), g, crate::theme::ink());
                rect = rect.union(lr);
            }
            out.push((i, rect));
        }
        out
    }
}

/// Everything known about the chosen station.
fn station_card(ui: &mut egui::Ui, r: &Report) {
    card(ui, &format!("{} · {}", r.callsign, r.locator), |ui| {
        if !r.location.is_empty() {
            ui.label(&r.location);
        }
        egui::Grid::new("station_margins").num_columns(3).spacing([12.0, 3.0]).show(ui, |ui| {
            for h in ["If they are", "You hear", "They hear"] {
                ui.label(RichText::new(h).small().weak());
            }
            ui.end_row();
            let mut row = |k: String, m: &stations::Margins| {
                ui.label(k);
                ui.label(RichText::new(format!("{:+.0} dB", m.you_hear_them_db)).monospace());
                ui.label(RichText::new(format!("{:+.0} dB", m.they_hear_you_db)).monospace());
                ui.end_row();
            };
            row(format!("on the high ground ({:.0} m)", r.high_ground_m), &r.high_ground);
            row("there with 5 W".into(), &r.high_ground_low_power);
            if let Some(t) = &r.typical_spot {
                row("at a middling spot".into(), t);
            }
            if let Some(s) = &r.saved_site {
                row(format!("at {}", s.name), &s.margins);
            }
        });
        ui.label(RichText::new(format!("{:.3} MHz · {} · worst clearance {:.0} % of F1", r.freq_mhz, r.region, r.clearance_pct)).small().weak());
        for n in &r.notes {
            ui.label(RichText::new(format!("Note: {n}.")).small().color(Color32::from_rgb(217, 119, 6)));
        }
    });
}
