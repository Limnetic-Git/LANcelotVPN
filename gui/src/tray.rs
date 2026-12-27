use crate::icon;
use eframe::egui;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use lancelot_client::engine::Phase;

#[derive(Clone, Copy)]
pub enum Action {
    Open,
    Toggle,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    toggle: MenuItem,
    actions: Receiver<Action>,
    shown: Option<(Phase, bool, String)>,
}

impl Tray {
    /// Must be called from the thread running the window event loop.
    pub fn new(ctx: &egui::Context) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let open = MenuItem::new("Open", true, None);
        let toggle = MenuItem::new("Connect", true, None);
        let quit = MenuItem::new("Quit", true, None);
        let menu = Menu::new();
        menu.append_items(&[&open, &toggle, &quit])?;

        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(tray_image(Phase::Off)?)
            .with_tooltip("LANcelot")
            .build()?;

        let (tx, actions) = mpsc::channel();
        let ids = [
            (open.id().clone(), Action::Open),
            (toggle.id().clone(), Action::Toggle),
            (quit.id().clone(), Action::Quit),
        ];
        let (menu_tx, menu_ctx) = (tx.clone(), ctx.clone());
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if let Some((_, action)) = ids.iter().find(|(id, _)| *id == event.id) {
                let _ = menu_tx.send(*action);
                menu_ctx.request_repaint();
            }
        })));
        let ctx = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = tx.send(Action::Open);
                ctx.request_repaint();
            }
        }));

        Ok(Self {
            icon,
            toggle,
            actions,
            shown: None,
        })
    }

    pub fn next_action(&self) -> Option<Action> {
        self.actions.try_recv().ok()
    }

    pub fn update(&mut self, phase: Phase, enabled: bool, tooltip: String) {
        let new = Some((phase, enabled, tooltip));
        if self.shown == new {
            return;
        }
        self.shown = new;
        let Some((_, _, tooltip)) = &self.shown else {
            return;
        };
        if let Ok(image) = tray_image(phase) {
            let _ = self.icon.set_icon(Some(image));
        }
        let _ = self.icon.set_tooltip(Some(tooltip));
        self.toggle.set_text(if enabled {
            "Disconnect"
        } else {
            "Connect"
        });
    }
}

fn tray_image(phase: Phase) -> Result<Icon, tray_icon::BadIcon> {
    Icon::from_rgba(icon::rgba(phase), icon::SIZE, icon::SIZE)
}
