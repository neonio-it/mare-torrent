//! Ícone perto do relógio, para o Maré continuar rodando com a janela fechada.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Comando {
    Abrir,
    Sair,
}

#[cfg(windows)]
pub use windows_::Bandeja;

#[cfg(windows)]
mod windows_ {
    use std::sync::mpsc;

    use eframe::egui;
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    };

    use super::Comando;

    pub struct Bandeja {
        _icone: TrayIcon,
        rx: mpsc::Receiver<Comando>,
    }

    impl Bandeja {
        /// Precisa ser chamada na thread da janela.
        pub fn criar(ctx: &egui::Context) -> anyhow::Result<Self> {
            let abrir = MenuItem::new("Abrir o Maré", true, None);
            let sair = MenuItem::new("Sair", true, None);
            let menu = Menu::with_items(&[&abrir, &PredefinedMenuItem::separator(), &sair])?;
            let (rgba, lado) = crate::icone::rgba(32);
            let icone = TrayIconBuilder::new()
                .with_tooltip("Maré")
                .with_icon(Icon::from_rgba(rgba, lado, lado)?)
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .build()?;

            let (tx, rx) = mpsc::channel();
            let avisar = {
                let ctx = ctx.clone();
                move |c| {
                    let _ = tx.send(c);
                    ctx.request_repaint();
                }
            };
            let (id_abrir, id_sair) = (abrir.id().clone(), sair.id().clone());
            let do_menu = avisar.clone();
            MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
                if e.id == id_abrir {
                    do_menu(Comando::Abrir);
                } else if e.id == id_sair {
                    do_menu(Comando::Sair);
                }
            })));
            TrayIconEvent::set_event_handler(Some(move |e| {
                if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                    avisar(Comando::Abrir);
                }
            }));
            Ok(Self { _icone: icone, rx })
        }

        pub fn comandos(&self) -> Vec<Comando> {
            self.rx.try_iter().collect()
        }
    }
}

/// Fora do Windows não há ícone, e fechar a janela encerra o app.
#[cfg(not(windows))]
pub struct Bandeja;

#[cfg(not(windows))]
impl Bandeja {
    pub fn criar(_: &eframe::egui::Context) -> anyhow::Result<Self> {
        anyhow::bail!("sem ícone fora do Windows")
    }

    pub fn comandos(&self) -> Vec<Comando> {
        Vec::new()
    }
}
