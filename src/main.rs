// Sem janela de console na versão final.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod atualizacao;
mod bandeja;
mod busca;
mod controle;
mod engine;
mod icone;
mod instalacao;
mod instancia;
mod mcp;
mod rede;
mod settings;
mod theme;
mod util;
mod vpn;
mod widgets;

use std::time::Duration;

use eframe::egui;
use instancia::{Aviso, Instancia};

/// Quanto esperar o Maré anterior fechar, ao atualizar, instalar ou desinstalar.
const ESPERA_FECHAR: Duration = Duration::from_secs(30);

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let tem = |opcao: &str| args.iter().any(|a| a == opcao);
    match args.first().map(String::as_str) {
        // Sem janela, conversa com um assistente de IA pela entrada e saída padrão.
        Some("--mcp") => {
            if let Err(e) = mcp::run() {
                eprintln!("Maré MCP: {e:#}");
                std::process::exit(1);
            }
            return Ok(());
        }
        // A atualização usa isto para saber se o executável novo abre.
        Some("--versao") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--instalar") => return terminar(instalar(), "instalar"),
        Some(instalacao::DESINSTALAR) => return terminar(desinstalar(), "desinstalar"),
        _ => {}
    }

    // Um .torrent ou magnet passado na linha de comando (ex.: "Abrir com" no Explorer).
    // Com o caminho completo, porque a pasta de trabalho muda logo abaixo.
    let pedido = args.iter().find(|a| !a.starts_with("--")).map(|p| {
        std::path::absolute(p).ok().filter(|a| a.is_file()).map_or_else(|| p.clone(), |a| a.to_string_lossy().into_owned())
    });
    let escondido = tem(instalacao::SEGUNDO_PLANO);
    let espera = if tem(instalacao::AGUARDAR) { ESPERA_FECHAR } else { Duration::ZERO };

    let instancia = match Instancia::unica(&settings::data_dir(), espera) {
        Ok(Some(i)) => Some(i),
        // Já está aberto: ao iniciar com o Windows não há o que fazer; senão, mostra a janela dele.
        Ok(None) if escondido => return Ok(()),
        Ok(None) => {
            let r = instancia::avisar(&settings::data_dir(), Aviso::Abrir(pedido));
            return terminar(r, "abrir");
        }
        // Sem a trava ainda dá para usar o app, como antes de ela existir.
        Err(e) => {
            eprintln!("Maré: {e:#}");
            None
        }
    };
    instalacao::arrumar();
    instalacao::sair_da_pasta();

    let (rgba, lado) = icone::rgba(64);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Maré")
            .with_app_id("mare-torrent")
            .with_inner_size([1060.0, 690.0])
            .with_min_inner_size([780.0, 480.0])
            .with_drag_and_drop(true)
            .with_icon(egui::IconData { rgba, width: lado, height: lado }),
        centered: true,
        ..Default::default()
    };

    let initial = pedido.and_then(|a| engine::Source::parse(&a));
    eframe::run_native(
        "Maré",
        options,
        Box::new(move |cc| Ok(Box::new(app::MareApp::new(cc, initial, instancia, escondido)))),
    )
}

/// Instala este executável e abre o Maré instalado no lugar do que estiver aberto.
fn instalar() -> anyhow::Result<()> {
    let _trava = fechar_o_aberto()?;
    instalacao::instalar()?;
    instalacao::abrir_instalado(false)
}

fn desinstalar() -> anyhow::Result<()> {
    let sim = rfd::MessageDialog::new()
        .set_title("Maré")
        .set_description("Desinstalar o Maré? A lista de torrents, as configurações e os arquivos baixados ficam no computador.")
        .set_buttons(rfd::MessageButtons::YesNo)
        .show();
    if sim != rfd::MessageDialogResult::Yes {
        return Ok(());
    }
    let _trava = fechar_o_aberto()?;
    instalacao::desinstalar()
}

fn fechar_o_aberto() -> anyhow::Result<Instancia> {
    let pasta = settings::data_dir();
    if let Some(i) = Instancia::unica(&pasta, Duration::ZERO)? {
        return Ok(i);
    }
    instancia::avisar(&pasta, Aviso::Sair)?;
    Instancia::unica(&pasta, ESPERA_FECHAR)?.ok_or_else(|| anyhow::anyhow!("o Maré que está aberto não fechou"))
}

/// Sem console no Windows, um erro aqui só aparece numa caixa de mensagem.
fn terminar(r: anyhow::Result<()>, acao: &str) -> eframe::Result {
    if let Err(e) = r {
        rfd::MessageDialog::new()
            .set_title("Maré")
            .set_level(rfd::MessageLevel::Error)
            .set_description(format!("Não deu para {acao} o Maré: {e:#}"))
            .show();
        std::process::exit(1);
    }
    Ok(())
}
