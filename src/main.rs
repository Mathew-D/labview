mod actions;
mod auth;
mod collector;
mod egui_app;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::SystemTime;
use tokio::sync::RwLock;

#[derive(Clone, Default)]
pub struct MachineState {
    pub jpeg: Option<Arc<Vec<u8>>>,
    pub user: Option<String>,
    pub idle_hint: Option<bool>,
    pub updated: Option<SystemTime>,
    pub last_error: Option<String>,
    /// machine was unreachable (off/asleep/network) vs other errors
    pub unreachable: bool,
    /// windows the user excluded from screen capture (KDE "Hide from Screencast")
    pub hidden_windows: u32,
}

pub type SharedState = Arc<RwLock<HashMap<String, MachineState>>>;

fn main() {
    // `labview --install-icon` (via labview.sh) writes the icon + desktop
    // entry and exits — used by install.sh, no display needed
    if std::env::args().any(|a| a == "--install-icon") {
        install_icon_files();
        return;
    }
    install_icon_files();
    let hosts: Vec<String> = (1..=32).map(|i| format!("lab{i:02}.bhs.local")).collect();

    let sweep_secs: u64 = std::env::var("LABVIEW_SWEEP_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);

    let state: SharedState = Arc::new(RwLock::new(HashMap::new()));

    let sweep_secs = Arc::new(AtomicU64::new(sweep_secs));
    let auth: auth::SharedAuth = Arc::new(std::sync::Mutex::new(auth::AuthShared::default()));

    {
        let state = state.clone();
        let hosts = hosts.clone();
        let sweep_secs = sweep_secs.clone();
        let auth = auth.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            rt.block_on(collector::run_loop(hosts, state, sweep_secs, auth));
        });
    }

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([800.0, 500.0])
            .with_app_id("labview")
            .with_icon(app_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "LabView",
        options,
        Box::new(|cc| Ok(Box::new(egui_app::LabViewApp::new(state, sweep_secs, auth, cc)))),
    )
    .expect("eframe failed");
}

/// Render the icon at `size`x`size` — dark tile with a 4x2 grid of
/// "screens", two center ones highlighted cyan.
fn icon_rgba(size: usize) -> Vec<u8> {
    let (w, h) = (size, size);
    let mut rgba = vec![0u8; w * h * 4];

    let set = |rgba: &mut [u8], x: usize, y: usize, c: [u8; 4]| {
        if x < w && y < h {
            let i = (y * w + x) * 4;
            rgba[i..i + 4].copy_from_slice(&c);
        }
    };
    let fill = |rgba: &mut [u8], x0: usize, y0: usize, x1: usize, y1: usize, c: [u8; 4]| {
        for y in y0..y1 {
            for x in x0..x1 {
                set(rgba, x, y, c);
            }
        }
    };

    // background
    fill(&mut rgba, 0, 0, w, h, [24, 24, 30, 255]);
    // screen grid: 4 cols x 2 rows inside an 8px margin, 4px gaps
    let (mx, my, gap) = (8usize, 10usize, 4usize);
    let cw = (w - 2 * mx - 3 * gap) / 4;
    let ch = (h - 2 * my - gap) / 2;
    for r in 0..2 {
        for c in 0..4 {
            let x0 = mx + c * (cw + gap);
            let y0 = my + r * (ch + gap);
            let col = if r == 0 && (c == 1 || c == 2) {
                [127, 212, 255, 255] // highlighted "active" screens
            } else {
                [52, 56, 66, 255]
            };
            fill(&mut rgba, x0, y0, x0 + cw, y0 + ch, col);
        }
    }
    rgba
}

fn app_icon() -> eframe::egui::IconData {
    let rgba = icon_rgba(64);
    eframe::egui::IconData {
        rgba,
        width: 64,
        height: 64,
    }
}

/// On Wayland the taskbar icon comes from the .desktop file matched by
/// app_id, not the window icon — so install a PNG + desktop entry once.
/// Skipped for nix builds: the package ships its own .desktop + icon.
fn install_icon_files() {
    // running from the nix store -> the flake package provides these
    if std::env::current_exe()
        .map(|e| e.starts_with("/nix/store/"))
        .unwrap_or(false)
    {
        return;
    }
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let home = std::path::PathBuf::from(home);

    let png_path = home.join(".local/share/pixmaps/labview.png");
    if let Some(dir) = png_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Some(img) = image::RgbaImage::from_raw(128, 128, icon_rgba(128)) {
        let _ = img.save(&png_path);
    }

    let desktop_path = home.join(".local/share/applications/labview.desktop");
    if let Some(dir) = desktop_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // prefer the labview.sh wrapper sitting next to the binary so the
    // desktop entry works both in the repo and in a copied bundle
    let launcher = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("labview.sh")))
        .filter(|p| p.exists())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| concat!(env!("CARGO_MANIFEST_DIR"), "/labview.sh").to_string());
    let _ = std::fs::write(
        &desktop_path,
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=LabView\n\
             Comment=Lab machine screen monitor\n\
             Exec={launcher}\n\
             Icon={}\n\
             Terminal=false\n\
             Categories=Utility;\n\
             StartupWMClass=labview\n",
            png_path.display()
        ),
    );
}
