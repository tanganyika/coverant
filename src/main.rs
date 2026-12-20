// no console window behind the program on Windows
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod coords;
mod coverage;
mod help;
mod itm;
mod horizon;
mod link;
mod map;
mod mcp;
mod model;
mod stations;
mod terrain;
mod transfer;
mod theme;

use std::path::PathBuf;

/// Windows gives a windowed program no terminal, so what it prints is lost. Use the one it was
/// started from, unless the output is already going to a file or another program.
#[cfg(windows)]
mod console {
    use std::ffi::c_void;
    const STD_OUTPUT: u32 = -11i32 as u32;
    const STD_ERROR: u32 = -12i32 as u32;
    const PARENT: u32 = u32::MAX;
    const READ_WRITE: u32 = 0xC000_0000;
    const SHARE_READ_WRITE: u32 = 3;
    const OPEN_EXISTING: u32 = 3;
    const INVALID: *mut c_void = -1isize as *mut c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
        fn AttachConsole(process: u32) -> i32;
        fn CreateFileW(name: *const u16, access: u32, share: u32, security: *const c_void, how: u32, flags: u32, template: *const c_void) -> *mut c_void;
    }
    pub fn attach() {
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        // SAFETY: plain Win32 calls; `name` ends in a zero and outlives them
        unsafe {
            let lost = [STD_OUTPUT, STD_ERROR].map(|w| (w, GetStdHandle(w))).into_iter().filter(|(_, h)| h.is_null() || *h == INVALID).map(|(w, _)| w);
            let lost: Vec<u32> = lost.collect();
            if lost.is_empty() || AttachConsole(PARENT) == 0 {
                return;
            }
            let con = CreateFileW(name.as_ptr(), READ_WRITE, SHARE_READ_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null());
            if con != INVALID {
                for w in lost {
                    SetStdHandle(w, con);
                }
            }
        }
    }
}

/// The starting window size; COVERANT_WINDOW=WxH sets another (for screenshots).
fn window_size() -> [f32; 2] {
    std::env::var("COVERANT_WINDOW")
        .ok()
        .and_then(|v| v.split_once('x').and_then(|(w, h)| Some([w.parse().ok()?, h.parse().ok()?])))
        .unwrap_or([1360.0, 860.0])
}

fn main() -> eframe::Result<()> {
    // what is written for the terminal it was started from, if any
    #[cfg(windows)]
    if std::env::args().nth(1).is_some_and(|a| ["--check-stations", "--mcp", "--help", "-h"].contains(&a.as_str())) {
        console::attach();
    }
    // these two work without a window
    if std::env::args().nth(1).as_deref() == Some("--mcp") {
        if let Err(e) = mcp::run() {
            eprintln!("coverant --mcp: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("--check-stations") {
        if let Err(e) = stations::command(&std::env::args().skip(2).collect::<Vec<_>>()) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let mut args = std::env::args().skip(1);
    let mut shot = None;
    let mut tab = None;
    let mut plot = false;
    let mut save = false;
    let mut popup: Option<(f64, f64)> = None;
    let mut select: Option<usize> = None;
    let mut link: Option<usize> = None;
    let mut hz = false;
    let mut help: Option<usize> = None;
    let mut import: Option<PathBuf> = None;
    let mut restore: Option<PathBuf> = None;
    let mut accept = false;
    let mut list: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--screenshot" => shot = args.next().map(PathBuf::from),
            "--tab" => tab = args.next().and_then(|t| app::Tab::from_name(&t)),
            "--plot" => plot = true,
            "--horizon" => hz = true,
            "--help-page" => help = args.next().and_then(|v| v.parse().ok()),
            "--link" => link = args.next().and_then(|v| v.parse().ok()),
            "--select" => select = args.next().and_then(|v| v.parse().ok()),
            "--save" => save = true,
            "--accept" => accept = true,
            "--stations" => list = args.next().map(PathBuf::from),
            "--import" => import = args.next().map(PathBuf::from),
            "--restore" => restore = args.next().map(PathBuf::from),
            "--popup" => popup = args.next().and_then(|v| v.split_once(',').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))),
            "--help" | "-h" => {
                println!("coverant [--tab sites|antenna|coverage] [--plot] [--screenshot out.png]");
                println!("coverant --check-stations list.csv --from SITE [--json]   who in the list can SITE work?");
                println!("coverant --mcp                                            MCP server for AI assistants");
                return Ok(());
            }
            _ => {}
        }
    }
    install_panic_hook();
    // wgpu (DirectX 12 / Vulkan / Metal / OpenGL) by default; plain OpenGL (glow) when wgpu
    // can't start, e.g. old graphics drivers, virtual machines, remote desktop.
    let forced = std::env::var("COVERANT_RENDERER").ok().map(|r| r.to_ascii_lowercase());
    // A graphics driver can crash the whole process while wgpu starts (seen: Intel's Vulkan
    // driver igvk64.dll, 0xC0000005), which no error return catches. A marker file is written
    // before wgpu starts and removed once the window is up; if it is still there, the last
    // wgpu start crashed, so use OpenGL. COVERANT_RENDERER=wgpu tries wgpu again.
    let marker_path = log_path().with_file_name("wgpu-starting");
    let crashed_before = forced.is_none() && marker_path.exists();
    if crashed_before {
        log_error("the last start with wgpu crashed; starting with OpenGL (set COVERANT_RENDERER=wgpu to try wgpu again)");
    }
    let glow = forced.as_deref() == Some("glow") || crashed_before;
    // On Windows use DirectX 12 only: it works on every Windows 10/11 GPU, while old Vulkan
    // drivers (Intel especially) crash. WGPU_BACKEND still overrides this.
    #[cfg(windows)]
    if std::env::var_os("WGPU_BACKEND").is_none() {
        // SAFETY: still single-threaded, nothing else reads the environment yet
        unsafe { std::env::set_var("WGPU_BACKEND", "dx12") };
    }
    // only a wgpu start owns the marker; an OpenGL start must leave it in place
    let marker = if glow { None } else { Some(marker_path) };
    if let Some(m) = &marker {
        if let Some(dir) = m.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(m, "wgpu start in progress; if this file stays, wgpu crashed\n");
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size(window_size())
            .with_min_inner_size([800.0, 560.0])
            .with_title("Coverant")
            .with_app_id("coverant")
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/coverant.png")).unwrap_or_default()),
        renderer: if glow { eframe::Renderer::Glow } else { eframe::Renderer::Wgpu },
        ..Default::default()
    };
    let r = eframe::run_native(
        "Coverant",
        options,
        Box::new(move |cc| {
            // the renderer is up (adapter, device and surface made), so wgpu didn't crash
            if let Some(m) = &marker {
                let _ = std::fs::remove_file(m);
            }
            let mut a = app::App::new(cc, tab, shot.clone());
            if let Some(p) = &import {
                a.open_import(p);
            }
            if let Some(p) = &restore {
                a.open_restore(p);
            }
            if accept {
                a.accept_dialog();
            }
            if let Some(p) = help {
                a.help_at(p);
            }
            if let Some(p) = &list {
                a.list_on_start(p);
            }
            if hz {
                a.horizon_on_start();
            }
            if let Some(i) = link {
                a.calculate_link(i);
            }
            if let Some(i) = select {
                a.select_plot(i);
            }
            if save {
                a.save_on_start();
            }
            if plot {
                a.plot_on_start();
            }
            if let Some((lat, lon)) = popup {
                a.popup_at(lat, lon);
            }
            Ok(Box::new(a))
        }),
    );
    // a clean error return isn't a crash: the OpenGL retry below handles it
    if !glow {
        let _ = std::fs::remove_file(log_path().with_file_name("wgpu-starting"));
    }
    let Err(e) = r else { return Ok(()) };
    if !glow {
        log_error(&format!("wgpu renderer failed, retrying with OpenGL: {e}"));
        // winit allows one event loop per process, so try OpenGL in a fresh one
        if let Ok(exe) = std::env::current_exe() {
            if let Ok(status) = std::process::Command::new(exe).args(std::env::args_os().skip(1)).env("COVERANT_RENDERER", "glow").status() {
                // 0 = closed normally, 1 = start_failed already said why, 101 = the panic hook did;
                // anything else is a crash (e.g. 0xC0000005 in a graphics driver) nobody reported
                match status.code() {
                    Some(0 | 1 | 101) => {}
                    code => {
                        let code = code.map_or("a signal".to_string(), |c| format!("code {c} (0x{:08X})", c as u32));
                        let msg = format!("Coverant crashed while starting with OpenGL: it exited with {code}.");
                        log_error(&msg);
                        error_box(&format!("{msg}\n\nDetails are in {}", log_path().display()));
                    }
                }
                std::process::exit(status.code().unwrap_or(1));
            }
        }
    }
    start_failed(&e);
    Err(e)
}

/// The program couldn't open its window: say why, as on Windows there is no console to see it.
fn start_failed(e: &eframe::Error) {
    let msg = format!(
        "Coverant couldn't open its window:\n\n{e}\n\nThis usually means the graphics driver doesn't support \
         OpenGL 2 or newer (or DirectX 12 / Vulkan). Updating the graphics driver normally fixes it; \
         in a virtual machine, turn on 3D acceleration."
    );
    log_error(&msg);
    error_box(&msg);
}

/// Where start-up failures and panics are written: startup-error.txt in the cache folder
/// (%LOCALAPPDATA%\coverant, ~/.cache/coverant, ~/Library/Caches/coverant).
fn log_path() -> PathBuf {
    terrain::cache_root().join("startup-error.txt")
}

/// Print `msg` and append it to the log with the version, time, renderer and OS, so a user
/// can send the file. The log is cut back when it passes 256 KB.
fn log_error(msg: &str) {
    eprintln!("{msg}");
    let path = log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::metadata(&path).map(|m| m.len() > 256 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let renderer = std::env::var("COVERANT_RENDERER").unwrap_or_else(|_| "wgpu".into());
    let entry = format!(
        "=== coverant {} | unix time {secs} | renderer {renderer} | {} {} ===\n{msg}\n\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(entry.as_bytes());
    }
}

fn error_box(msg: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Coverant")
        .set_description(msg)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// A panic would otherwise end the program without a word on Windows (no console), so log it
/// with a backtrace, and on the main thread say so in a message box. Panics on worker threads
/// are only logged.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed").to_string();
        let what = info.payload().downcast_ref::<&str>().map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".into());
        let place = info.location().map(|l| format!(" at {}:{}", l.file(), l.line())).unwrap_or_default();
        let backtrace = std::backtrace::Backtrace::force_capture();
        log_error(&format!("panic on thread '{name}'{place}: {what}\n\nbacktrace:\n{backtrace}"));
        if name == "main" && std::env::var_os("COVERANT_NO_ERROR_BOX").is_none() {
            error_box(&format!(
                "Coverant stopped because of an internal error:\n\n{what}{place}\n\n\
                 Details were saved to {}. Please send that file with your report.",
                log_path().display()
            ));
        }
    }));
}
