#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod backend;
mod icon;
#[cfg(target_os = "windows")]
mod single_instance;
#[cfg(target_os = "windows")]
mod tray;

use backend::{Backend, Snapshot};
use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Margin, RichText, Stroke, TextStyle,
};
use lancelot_client::engine::{Phase, Status};
use lancelot_client::service::{Reply, Request, DEFAULT_SERVER};
use std::time::Instant;

const CARD_BORDER: Color32 = Color32::from_rgb(58, 43, 88);
const ACCENT: Color32 = Color32::from_rgb(124, 58, 237);
const ACCENT_HOVER: Color32 = Color32::from_rgb(139, 92, 246);
const INPUT_BG: Color32 = Color32::from_rgb(14, 12, 22);
const TEXT_MUTED: Color32 = Color32::from_rgb(156, 146, 180);

fn card_bg() -> Color32 {
    Color32::from_rgba_unmultiplied(20, 16, 32, 215)
}

struct App {
    backend: Backend,
    server: String,
    room: String,
    password: String,
    /// Fields have already been populated with saved settings
    loaded: bool,
    copied_until: Option<Instant>,
    copied_cmd_until: Option<Instant>,
    #[cfg(target_os = "windows")]
    tray: tray::Tray,
    #[cfg(target_os = "windows")]
    single: single_instance::SingleInstance,
    #[cfg(target_os = "windows")]
    quitting: bool,
}

impl App {
    fn connect_request(&self) -> Request {
        Request::Connect {
            server: self.server.clone(),
            room: self.room.clone(),
            password: (!self.password.is_empty()).then(|| self.password.clone()),
        }
    }

    fn load_saved(&mut self, reply: &Reply) {
        if !self.loaded {
            self.loaded = true;
            self.server = if reply.server.is_empty() {
                DEFAULT_SERVER.to_owned()
            } else {
                reply.server.clone()
            };
            self.room = reply.room.clone();
        }
    }

    fn form(&mut self, ui: &mut egui::Ui, reply: &Reply) {
        card_frame().show(ui, |ui| {
            ui.add_enabled_ui(!reply.enabled, |ui| {
                field(ui, "Server", &mut self.server, DEFAULT_SERVER, false);
                field(ui, "Room", &mut self.room, "room name", false);
                let saved = reply.has_password && self.room.trim() == reply.room;
                let hint = if saved { "saved" } else { "enter password" };
                field(ui, "Password", &mut self.password, hint, true);
            });
            ui.add_space(6.0);

            let (label, fill) = if reply.enabled {
                ("Disconnect", Color32::from_rgb(76, 38, 66))
            } else {
                ("Connect", ACCENT)
            };
            let btn = egui::Button::new(RichText::new(label).strong().color(Color32::WHITE))
                .fill(fill)
                .corner_radius(CornerRadius::same(8));
            let size = egui::vec2(ui.available_width(), 36.0);
            if ui.add_sized(size, btn).clicked() {
                if reply.enabled {
                    self.backend.send(Request::Disconnect);
                } else {
                    self.backend.send(self.connect_request());
                    self.password.clear();
                }
            }
        });
    }

    fn status_card(&mut self, ui: &mut egui::Ui, status: &Status) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                let [r, g, b] = icon::color(status.phase);
                let dot_color = Color32::from_rgb(r, g, b);
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 5.0, dot_color);
                ui.label(
                    RichText::new(phase_text(status.phase))
                        .size(18.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new("LANcelot").size(12.0).color(TEXT_MUTED));
                });
            });

            if let Some(ip) = status.ip {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Your IP").color(TEXT_MUTED));
                    ui.monospace(RichText::new(ip.to_string()).color(Color32::WHITE).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let copied = self.copied_until.is_some_and(|t| t > Instant::now());
                        let text = if copied { "Copied" } else { "Copy" };
                        if ui.small_button(text).clicked() {
                            ui.ctx().copy_text(ip.to_string());
                            self.copied_until =
                                Some(Instant::now() + std::time::Duration::from_secs(2));
                        }
                    });
                });
            }
        });
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(card_bg())
        .stroke(Stroke::new(1.0, CARD_BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(14))
}

fn draw_background_gradient(ui: &egui::Ui) {
    let rect = ui.max_rect();
    let mut mesh = egui::Mesh::default();
    let top_left = Color32::from_rgb(9, 9, 14);
    let top_right = Color32::from_rgb(17, 13, 28);
    let bottom_left = Color32::from_rgb(20, 14, 34);
    let bottom_right = Color32::from_rgb(34, 20, 56);

    mesh.colored_vertex(rect.left_top(), top_left);
    mesh.colored_vertex(rect.right_top(), top_right);
    mesh.colored_vertex(rect.right_bottom(), bottom_right);
    mesh.colored_vertex(rect.left_bottom(), bottom_left);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ui.painter().add(egui::Shape::mesh(mesh));
}

fn configure_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = Color32::from_rgb(11, 10, 18);
    style.visuals.extreme_bg_color = INPUT_BG;
    style.visuals.selection.bg_fill = ACCENT;
    style.visuals.selection.stroke = Stroke::new(1.0, ACCENT_HOVER);
    style.visuals.widgets.noninteractive.bg_fill = card_bg();
    style.visuals.widgets.noninteractive.fg_stroke =
        Stroke::new(1.0, Color32::from_rgb(225, 220, 240));
    style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(38, 30, 58);
    style.visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(38, 30, 58);
    style.visuals.widgets.inactive.corner_radius = CornerRadius::same(7);
    style.visuals.widgets.hovered.bg_fill = ACCENT_HOVER;
    style.visuals.widgets.hovered.weak_bg_fill = ACCENT_HOVER;
    style.visuals.widgets.hovered.corner_radius = CornerRadius::same(7);
    style.visuals.widgets.active.bg_fill = ACCENT;
    style.visuals.widgets.active.corner_radius = CornerRadius::same(7);

    style
        .text_styles
        .insert(TextStyle::Body, FontId::new(14.5, FontFamily::Proportional));
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(14.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(13.5, FontFamily::Monospace),
    );
    ctx.set_style_of(egui::Theme::Dark, style);
}

fn field(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str, password: bool) {
    let label = ui.label(RichText::new(label).size(12.5).color(TEXT_MUTED));
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .password(password)
            .margin(Margin::symmetric(10, 7))
            .desired_width(f32::INFINITY),
    )
    .labelled_by(label.id);
    ui.add_space(4.0);
}

fn phase_text(phase: Phase) -> &'static str {
    match phase {
        Phase::Off => "Disconnected",
        Phase::Connecting => "Connecting...",
        Phase::Connected => "Connected",
    }
}

fn show_peers(ui: &mut egui::Ui, status: &Status) {
    card_frame().show(ui, |ui| {
        ui.label(
            RichText::new(format!("Peers online ({})", status.peers.len()))
                .strong()
                .color(Color32::WHITE),
        );
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if status.peers.is_empty() {
                    ui.label(RichText::new("No one else here yet").color(TEXT_MUTED));
                    return;
                }
                for peer in &status.peers {
                    ui.horizontal(|ui| {
                        ui.monospace(RichText::new(peer.ip.to_string()).color(Color32::WHITE));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (badge, color) = if peer.direct {
                                ("P2P", Color32::from_rgb(80, 210, 125))
                            } else {
                                ("relayed", TEXT_MUTED)
                            };
                            ui.label(RichText::new(badge).size(12.5).color(color));
                        });
                    });
                }
            });
    });
}

impl eframe::App for App {
    /// Called even when the window is hidden, so the tray is handled here.
    #[cfg(target_os = "windows")]
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        use egui::ViewportCommand;

        let reply = match self.backend.latest() {
            Snapshot::Ready(reply) => {
                self.load_saved(&reply);
                reply
            }
            _ => Reply::default(),
        };
        let mut tooltip = format!("LANcelot: {}", phase_text(reply.status.phase));
        if let Some(ip) = reply.status.ip {
            tooltip.push_str(&format!("\n{ip}"));
        }
        self.tray.update(reply.status.phase, reply.enabled, tooltip);

        let mut open = self.single.take_show_request();
        while let Some(action) = self.tray.next_action() {
            match action {
                tray::Action::Open => open = true,
                tray::Action::Toggle if reply.enabled => self.backend.send(Request::Disconnect),
                // Nothing to connect to without saved settings: show the form
                tray::Action::Toggle if !reply.has_password => open = true,
                tray::Action::Toggle => self.backend.send(Request::Connect {
                    server: reply.server.clone(),
                    room: reply.room.clone(),
                    password: None,
                }),
                tray::Action::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
        if open {
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }

        if !self.quitting && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let latest = self.backend.latest();
        let panel =
            egui::CentralPanel::default().frame(egui::Frame::NONE.inner_margin(Margin::same(16)));
        panel.show(ui, |ui| {
            draw_background_gradient(ui);
            match latest {
                Snapshot::Loading => {
                    ui.centered_and_justified(|ui| ui.spinner());
                }
                Snapshot::SettingUp => {
                    card_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Setting up LANcelot service...")
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                        });
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("Confirm the system password prompt if shown.")
                                .color(TEXT_MUTED),
                        );
                    });
                }
                Snapshot::Unavailable { message, command } => {
                    card_frame().show(ui, |ui| {
                        ui.colored_label(ui.visuals().error_fg_color, message);
                        #[cfg(target_os = "linux")]
                        if command.is_some() {
                            ui.add_space(8.0);
                            let btn = egui::Button::new(
                                RichText::new("Install & Start Service")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(ACCENT)
                            .corner_radius(CornerRadius::same(8));
                            if ui
                                .add_sized(egui::vec2(ui.available_width(), 34.0), btn)
                                .clicked()
                            {
                                self.backend.setup();
                            }
                        }
                        if let Some(cmd) = command {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new("Or run in terminal:")
                                    .size(12.5)
                                    .color(TEXT_MUTED),
                            );
                            let mut cmd_view = cmd.as_str();
                            ui.add(
                                egui::TextEdit::singleline(&mut cmd_view)
                                    .desired_width(f32::INFINITY),
                            );
                            ui.add_space(4.0);
                            let copied = self.copied_cmd_until.is_some_and(|t| t > Instant::now());
                            let text = if copied { "Copied" } else { "Copy command" };
                            if ui.small_button(text).clicked() {
                                ui.ctx().copy_text(cmd);
                                self.copied_cmd_until =
                                    Some(Instant::now() + std::time::Duration::from_secs(2));
                            }
                        }
                    });
                }
                Snapshot::Ready(reply) => {
                    self.load_saved(&reply);
                    self.status_card(ui, &reply.status);
                    for error in [&reply.error, &reply.status.error].into_iter().flatten() {
                        ui.add_space(4.0);
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                    ui.add_space(8.0);
                    self.form(ui, &reply);
                    ui.add_space(8.0);
                    show_peers(ui, &reply.status);
                }
            }
        });
    }
}

fn main() -> eframe::Result {
    if std::env::var_os("LANCELOT_ASKPASS").is_some() {
        return run_askpass();
    }

    #[cfg(target_os = "windows")]
    let Some(single) = single_instance::SingleInstance::acquire() else {
        return Ok(());
    };

    let window_icon = egui::IconData {
        rgba: icon::rgba(Phase::Connected),
        width: icon::SIZE,
        height: icon::SIZE,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("lancelot")
            .with_icon(window_icon)
            .with_inner_size([360.0, 520.0])
            .with_min_inner_size([320.0, 440.0]),
        ..Default::default()
    };
    eframe::run_native(
        "LANcelot",
        options,
        Box::new(|cc| {
            configure_style(&cc.egui_ctx);
            #[cfg(target_os = "windows")]
            single.spawn_listener(cc.egui_ctx.clone());
            Ok(Box::new(App {
                backend: Backend::start(cc.egui_ctx.clone()),
                server: DEFAULT_SERVER.to_owned(),
                room: String::new(),
                password: String::new(),
                loaded: false,
                copied_until: None,
                copied_cmd_until: None,
                #[cfg(target_os = "windows")]
                tray: tray::Tray::new(&cc.egui_ctx)?,
                #[cfg(target_os = "windows")]
                single,
                #[cfg(target_os = "windows")]
                quitting: false,
            }))
        }),
    )
}

/// Password dialog used by `sudo -A` when no Polkit agent is available.
fn run_askpass() -> eframe::Result {
    use std::io::Write;

    struct Askpass {
        password: String,
        error: Option<String>,
    }

    impl eframe::App for Askpass {
        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.label(
                    RichText::new("LANcelot needs administrator rights")
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Enter your password to install and start the service:")
                        .color(TEXT_MUTED),
                );
                ui.add_space(6.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.password)
                        .password(true)
                        .hint_text("password")
                        .desired_width(f32::INFINITY),
                );
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("OK").clicked() || enter {
                        if self.password.is_empty() {
                            self.error = Some("Password cannot be empty".into());
                        } else {
                            println!("{}", self.password);
                            let _ = std::io::stdout().flush();
                            std::process::exit(0);
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        std::process::exit(1);
                    }
                });
                if let Some(e) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
            });
        }
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("lancelot-askpass")
            .with_inner_size([380.0, 180.0])
            .with_resizable(false)
            .with_always_on_top(),
        ..Default::default()
    };
    let _ = eframe::run_native(
        "LANcelot — Administrator password",
        options,
        Box::new(|cc| {
            configure_style(&cc.egui_ctx);
            Ok(Box::new(Askpass {
                password: String::new(),
                error: None,
            }))
        }),
    );
    std::process::exit(1);
}
