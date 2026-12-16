use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use eframe::egui;
//change
use crate::actions;
use crate::auth::{self, AuthMode, SharedAuth};
use crate::{MachineState, SharedState};

enum PendingAction {
    Single { host: String, action: String },
    All { action: String },
}

pub struct LabViewApp {
    state: SharedState,
    /// host -> (screenshot timestamp secs, texture)
    textures: HashMap<String, (u64, egui::TextureHandle)>,
    cols: usize,
    /// last successfully-read snapshot; reused when the lock is contended
    /// so the grid doesn't blank for a frame during collector writes
    snapshot: Vec<(String, MachineState)>,
    zoom_host: Option<String>,
    status_msg: String,
    sweep_secs: Arc<AtomicU64>,
    pending: Option<PendingAction>,
    auth: SharedAuth,
    login_open: bool,
    login_dismissed: bool,
    login_user: String,
    login_pass: String,
    hide_logged_out: bool,
    hide_off: bool,
    log_open: bool,
    /// host -> last seen hidden-window count (only updated on good polls)
    hidden_log_prev: HashMap<String, i32>,
}

fn settings_path() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".config/labview/settings"))
}

fn load_settings() -> (usize, u64, bool, bool) {
    let (mut cols, mut sweep, mut hide, mut hide_off) = (6usize, 30u64, false, false);
    if let Some(p) = settings_path() {
        if let Ok(s) = std::fs::read_to_string(p) {
            for line in s.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    match k {
                        "cols" => cols = v.parse().unwrap_or(cols),
                        "sweep" => sweep = v.parse().unwrap_or(sweep),
                        "hide" => hide = v == "1",
                        "off" => hide_off = v == "1",
                        _ => {}
                    }
                }
            }
        }
    }
    (cols, sweep, hide, hide_off)
}

fn hidden_log_path() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".config/labview/hidden.log"))
}

/// "YYYY-MM-DD HH:MM:SS" local time, no chrono dependency
fn timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    // civil-from-days (Howard Hinnant's algorithm)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        tod / 3600,
        (tod / 60) % 60,
        tod % 60
    )
}

fn log_hidden_event(host: &str, user: Option<&str>, event: &str, windows: u32) {
    let Some(p) = hidden_log_path() else { return };
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let host = host.strip_suffix(".bhs.local").unwrap_or(host);
    let user = user.unwrap_or("-");
    let line = if event == "STARTED" {
        format!(
            "{} {} {} HIDING STARTED windows={}\n",
            timestamp(),
            host,
            user,
            windows
        )
    } else {
        format!("{} {} {} HIDING STOPPED\n", timestamp(), host, user)
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        let _ = f.write_all(line.as_bytes());
    }
}

fn save_settings(cols: usize, sweep: u64, hide: bool, hide_off: bool) {
    if let Some(p) = settings_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(
            p,
            format!(
                "cols={cols}\nsweep={sweep}\nhide={}\noff={}\n",
                hide as u8, hide_off as u8
            ),
        );
    }
}

impl LabViewApp {
    pub fn new(
        state: SharedState,
        sweep_secs: Arc<AtomicU64>,
        auth: SharedAuth,
        _cc: &eframe::CreationContext<'_>,
    ) -> Self {
        let (cols, saved_sweep, hide, hide_off) = load_settings();
        // env var / CLI takes precedence over saved setting
        if std::env::var("LABVIEW_SWEEP_SECS").is_err() {
            sweep_secs.store(saved_sweep.max(5), Ordering::Relaxed);
        }
        Self {
            state,
            textures: HashMap::new(),
            cols,
            snapshot: Vec::new(),
            zoom_host: None,
            status_msg: String::new(),
            sweep_secs,
            pending: None,
            auth,
            login_open: false,
            login_dismissed: false,
            login_user: String::new(),
            login_pass: String::new(),
            hide_logged_out: hide,
            hide_off: hide_off,
            log_open: false,
            hidden_log_prev: HashMap::new(),
        }
    }

    /// Log hide-from-screencast transitions to ~/.config/labview/hidden.log.
    /// Only fires on 0->N / N->0 changes between successful polls; hosts with
    /// errors are skipped so an offline machine doesn't log a false STOPPED.
    fn check_hidden_transitions(&mut self, snapshot: &[(String, MachineState)]) {
        for (host, m) in snapshot {
            if m.last_error.is_some() {
                continue;
            }
            let cur = m.hidden_windows as i32;
            let prev = self.hidden_log_prev.get(host).copied().unwrap_or(0);
            if cur != prev {
                if cur > 0 && prev == 0 {
                    log_hidden_event(host, m.user.as_deref(), "STARTED", cur as u32);
                } else if cur == 0 && prev > 0 {
                    log_hidden_event(host, m.user.as_deref(), "STOPPED", 0);
                }
                self.hidden_log_prev.insert(host.clone(), cur);
            }
        }
    }

    fn texture_for(&mut self, ctx: &egui::Context, host: &str, m: &MachineState) {
        let Some(jpeg) = &m.jpeg else { return };
        let ts = m
            .updated
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if self
            .textures
            .get(host)
            .is_some_and(|(old_ts, _)| *old_ts == ts)
        {
            return;
        }
        let Ok(img) = image::load_from_memory(jpeg) else {
            return;
        };
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let ci = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw());
        let tex = ctx.load_texture(format!("{host}-{ts}"), ci, egui::TextureOptions::LINEAR);
        self.textures.insert(host.to_string(), (ts, tex));
    }

    fn cell(&mut self, ui: &mut egui::Ui, host: &str, m: &MachineState, tile_w: f32) {
        let img_h = tile_w * 0.6;
        let meta_h = 30.0;
        let size = egui::vec2(tile_w, img_h + meta_h);

        // only show the texture if the latest poll actually has an
        // image — otherwise a stale texture would linger after logout
        let tex_id = if m.jpeg.is_some() {
            self.textures.get(host).map(|(_, t)| t.id())
        } else {
            None
        };

        let inner =
            ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.set_min_width(tile_w);
                if let Some(tex) = tex_id {
                    let sized = egui::load::SizedTexture::new(tex, egui::vec2(tile_w, img_h));
                    ui.add(egui::Image::new(sized).corner_radius(4.0));
                } else {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(tile_w, img_h), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, 4.0, egui::Color32::from_rgb(18, 18, 20));
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        if m.user.is_some() && m.last_error.is_some() {
                            "unavailable"
                        } else if m.user.is_some() {
                            "loading…"
                        } else {
                            "logged out"
                        },
                        egui::FontId::proportional(12.0),
                        egui::Color32::GRAY,
                    );
                }

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.label(
                        egui::RichText::new(host.trim_end_matches(".bhs.local"))
                            .strong()
                            .size(12.0),
                    );
                    if let Some(user) = &m.user {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(user)
                                    .color(egui::Color32::from_rgb(127, 212, 255))
                                    .size(12.0),
                            )
                            .truncate(),
                        );
                    }
                    if m.idle_hint == Some(true) {
                        ui.label(
                            egui::RichText::new("AFK")
                                .color(egui::Color32::from_rgb(255, 160, 0))
                                .size(12.0),
                        );
                    }
                    if m.hidden_windows > 0 {
                        ui.label(
                            egui::RichText::new(format!("{} hidden", m.hidden_windows))
                                .color(egui::Color32::from_rgb(255, 110, 110))
                                .size(12.0),
                        );
                    }
                });
                if let Some(err) = &m.last_error {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(err)
                                .color(egui::Color32::from_rgb(224, 136, 136))
                                .size(10.0),
                        )
                        .truncate(),
                    );
                }
            });

        // the layout response only senses hover; add an explicit click-sensing
        // response so context_menu (right-click) and clicked() both work
        let resp = ui.interact(
            inner.response.rect,
            ui.scope_id().with("cell").with(host),
            egui::Sense::click(),
        );

        resp.context_menu(|ui| {
            let user_label = m
                .user
                .as_ref()
                .map(|u| format!("Log out {u}"))
                .unwrap_or_else(|| "Log out (no user)".to_string());
            if ui
                .add_enabled(m.user.is_some(), egui::Button::new(&user_label))
                .clicked()
            {
                self.pending = Some(PendingAction::Single {
                    host: host.to_string(),
                    action: "logout".to_string(),
                });
                ui.close();
            }
            if ui
                .add(egui::Button::new(
                    egui::RichText::new("Reboot machine")
                        .color(egui::Color32::from_rgb(255, 136, 136)),
                ))
                .clicked()
            {
                self.pending = Some(PendingAction::Single {
                    host: host.to_string(),
                    action: "reboot".to_string(),
                });
                ui.close();
            }
            if ui
                .add(egui::Button::new(
                    egui::RichText::new("Shut down machine")
                        .color(egui::Color32::from_rgb(255, 136, 136)),
                ))
                .clicked()
            {
                self.pending = Some(PendingAction::Single {
                    host: host.to_string(),
                    action: "shutdown".to_string(),
                });
                ui.close();
            }
        });

        if resp.clicked() {
            self.zoom_host = Some(host.to_string());
        }

        // hover preview: show the screenshot in a tooltip near the tile
        if let Some(tex) = tex_id {
            resp.on_hover_ui(|ui| {
                ui.add(egui::Image::new(egui::load::SizedTexture::new(
                    tex,
                    egui::vec2(640.0, 360.0),
                )));
            });
        }
    }
}

impl eframe::App for LabViewApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // keep the UI live so collector updates show without needing input
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
        if let Ok(guard) = self.state.try_read() {
            self.snapshot = guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        }
        let snapshot = self.snapshot.clone();
        self.check_hidden_transitions(&snapshot);

        // collector flagged an ssh auth failure -> offer password login
        if auth::take_failed(&self.auth) && !self.login_dismissed {
            self.login_open = true;
        }

        // preload/update textures; evict when a host has no current image
        for (host, m) in &snapshot {
            if m.jpeg.is_none() {
                self.textures.remove(host);
            } else {
                self.texture_for(&ctx, host, m);
            }
        }

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Lab Screens");
                ui.weak(format!("v{}", env!("CARGO_PKG_VERSION")));
                ui.separator();
                egui::ComboBox::from_id_salt("cols")
                    .selected_text(format!("{} cols", self.cols))
                    .show_ui(ui, |ui| {
                        for c in [4usize, 6, 8] {
                            if ui
                                .selectable_value(&mut self.cols, c, format!("{c} cols"))
                                .changed()
                            {
                                save_settings(
                                    self.cols,
                                    self.sweep_secs.load(Ordering::Relaxed),
                                    self.hide_logged_out,
                                    self.hide_off,
                                );
                            }
                        }
                    });
                let cur = self.sweep_secs.load(Ordering::Relaxed);
                egui::ComboBox::from_id_salt("sweep")
                    .selected_text(format!("sweep {cur}s"))
                    .show_ui(ui, |ui| {
                        for s in [15u64, 30, 60, 120, 300] {
                            if ui
                                .selectable_label(cur == s, format!("{s}s"))
                                .clicked()
                            {
                                self.sweep_secs.store(s, Ordering::Relaxed);
                                save_settings(self.cols, s, self.hide_logged_out, self.hide_off);
                            }
                        }
                    });
                if ui
                    .checkbox(&mut self.hide_logged_out, "hide logged out")
                    .changed()
                {
                    save_settings(
                        self.cols,
                        self.sweep_secs.load(Ordering::Relaxed),
                        self.hide_logged_out,
                        self.hide_off,
                    );
                }
                if ui
                    .checkbox(&mut self.hide_off, "hide off")
                    .changed()
                {
                    save_settings(
                        self.cols,
                        self.sweep_secs.load(Ordering::Relaxed),
                        self.hide_logged_out,
                        self.hide_off,
                    );
                }
                ui.separator();
                match auth::mode(&self.auth) {
                    AuthMode::Key => {
                        ui.label(
                            egui::RichText::new("ssh: key")
                                .color(egui::Color32::GRAY)
                                .size(11.0),
                        );
                    }
                    AuthMode::Password { user, .. } => {
                        ui.label(
                            egui::RichText::new(format!("ssh: {user}"))
                                .color(egui::Color32::from_rgb(127, 212, 255))
                                .size(11.0),
                        );
                    }
                }
                if ui.button("SSH login…").clicked() {
                    self.login_open = true;
                    self.login_dismissed = false;
                }
                if ui.button("hidden log").clicked() {
                    self.log_open = true;
                }
                if ui
                    .add(egui::Button::new(
                        egui::RichText::new("Reboot all").color(egui::Color32::from_rgb(255, 200, 120)),
                    ))
                    .clicked()
                {
                    self.pending = Some(PendingAction::All {
                        action: "reboot".to_string(),
                    });
                }
                if ui
                    .add(egui::Button::new(
                        egui::RichText::new("Shut down all")
                            .color(egui::Color32::from_rgb(255, 136, 136)),
                    ))
                    .clicked()
                {
                    self.pending = Some(PendingAction::All {
                        action: "shutdown".to_string(),
                    });
                }
                if !self.status_msg.is_empty() {
                    ui.separator();
                    ui.label(
                        egui::RichText::new(&self.status_msg)
                            .color(egui::Color32::YELLOW)
                            .size(12.0),
                    );
                }
            });
        });

        // hide machines that polled fine but have no logged-in session,
        // and/or machines that are off/unreachable
        let mut hosts: Vec<String> = snapshot
            .iter()
            .filter(|(_, m)| {
                !(self.hide_logged_out && m.user.is_none() && m.last_error.is_none())
                    && !(self.hide_off && m.unreachable)
            })
            .map(|(h, _)| h.clone())
            .collect();
        hosts.sort();
        let map: HashMap<String, MachineState> = snapshot.into_iter().collect();

        egui::CentralPanel::default().show(ui, |ui| {
            // measure at panel level: inside a ScrollArea, available_width can
            // report content width instead of the visible viewport width
            let panel_w = ui.available_width();
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(16, 8))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let avail_w = panel_w - 48.0;
                            let cols = self.cols.max(1) as f32;
                            // egui's horizontal layout already inserts item_spacing
                            // (8px) between children — don't add manual spacing
                            let tile_w = ((avail_w - 8.0 * (cols - 1.0)) / cols).max(100.0);
                            for row in hosts.chunks(self.cols.max(1)) {
                                ui.horizontal(|ui| {
                                    for host in row {
                                        if let Some(m) = map.get(host) {
                                            self.cell(ui, host, m, tile_w);
                                        }
                                    }
                                });
                            }
                        });
                });
        });

        if let Some(host) = self.zoom_host.clone() {
            let mut open = true;
            egui::Window::new(format!("{host} (esc to close)"))
                .open(&mut open)
                .default_size([900.0, 560.0])
                .show(&ctx, |ui| {
                    if let Some((_, tex)) = self.textures.get(&host) {
                        let size = ui.available_size();
                        let aspect = size.x / size.y;
                        let mut s = size;
                        // fit 16:10 image inside available space
                        if aspect > 1.6 {
                            s.y = s.x / 1.6;
                        } else {
                            s.x = s.y * 1.6;
                        }
                        ui.add(egui::Image::new(egui::load::SizedTexture::new(tex.id(), s)));
                    } else {
                        ui.label("no image");
                    }
                });
            if !open || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.zoom_host = None;
            }
        }

        let mut confirmed = false;
        let mut cancelled = false;
        if let Some(pending) = &self.pending {
            let (title, detail) = match pending {
                PendingAction::Single { host, action } => (
                    format!("Confirm {action}"),
                    format!("{action} on {host}?"),
                ),
                PendingAction::All { action } => (
                    format!("Confirm {action} all"),
                    format!("{action} ALL 32 lab machines?"),
                ),
            };
            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label(detail);
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Yes").clicked() {
                            confirmed = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancelled = true;
                        }
                    });
                });
        }
        if self.login_open {
            let mut connect = false;
            let mut cancel = false;
            egui::Window::new("SSH login")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label("Key auth failed — enter lab machine credentials:");
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("user");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.login_user)
                                .desired_width(160.0),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("pass");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.login_pass)
                                .password(true)
                                .desired_width(160.0),
                        );
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        connect = ui.button("Connect").clicked();
                        cancel = ui.button("Cancel").clicked();
                    });
                });
            if connect {
                let user = self.login_user.trim().to_string();
                if user.is_empty() || self.login_pass.is_empty() {
                    self.status_msg = "enter both user and password".to_string();
                } else {
                    auth::set_mode(
                        &self.auth,
                        AuthMode::Password {
                            user,
                            pass: self.login_pass.clone(),
                        },
                    );
                    self.login_open = false;
                    self.status_msg = "password auth enabled".to_string();
                }
            } else if cancel {
                self.login_open = false;
                self.login_dismissed = true;
            }
        }

        if confirmed {
            if let Some(pending) = self.pending.take() {
                let mode = auth::mode(&self.auth);
                match pending {
                    PendingAction::Single { host, action } => {
                        self.status_msg = format!("{action} {host}…");
                        actions::run(host, action, mode);
                    }
                    PendingAction::All { action } => {
                        self.status_msg = format!("{action} all machines…");
                        for i in 1..=32 {
                            actions::run(format!("lab{i:02}.bhs.local"), action.clone(), mode.clone());
                        }
                    }
                }
            }
        } else if cancelled {
            self.pending = None;
        }

        if self.log_open {
            let mut open = true;
            egui::Window::new("Hidden windows log")
                .default_size([520.0, 360.0])
                .open(&mut open)
                .show(&ctx, |ui| {
                    let text = hidden_log_path()
                        .and_then(|p| std::fs::read_to_string(p).ok())
                        .unwrap_or_default();
                    if text.is_empty() {
                        ui.label("No hide-from-screencast events logged yet.");
                    } else {
                        egui::ScrollArea::vertical()
                            .stick_to_bottom(true)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(text).monospace(),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Extend),
                                );
                            });
                    }
                    ui.add_space(4.0);
                    ui.weak(format!("{}", hidden_log_path().map(|p| p.display().to_string()).unwrap_or_default()));
                });
            self.log_open = open;
        }
    }
}
