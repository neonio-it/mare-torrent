//! Um Maré aberto por vez, em cada pasta de dados.
//!
//! Quem abre primeiro segura uma trava (`mare.lock`). Quem abre depois entrega o seu pedido
//! (mostrar a janela, abrir um torrent) para o que já está aberto e sai. A conversa é por TCP em
//! 127.0.0.1, com porta e senha sorteadas a cada abertura e gravadas em `instancia.json`.

use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use eframe::egui;
use serde::{Deserialize, Serialize};

const ESPERA: Duration = Duration::from_secs(5);
const MAX_PEDIDO: u64 = 64 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Aviso {
    /// Mostra a janela e, se vier algo, abre esse torrent.
    Abrir(Option<String>),
    Sair,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    senha: String,
    aviso: Aviso,
}

#[derive(Serialize, Deserialize)]
struct Endereco {
    porta: u16,
    senha: String,
}

/// A trava da pasta de dados. Vale enquanto existir; o sistema solta se o processo morrer.
pub struct Instancia {
    _trava: File,
    escuta: TcpListener,
    senha: String,
}

impl Instancia {
    /// `None` quando já há um Maré aberto e ele não saiu dentro de `espera`.
    pub fn unica(pasta: &Path, espera: Duration) -> anyhow::Result<Option<Self>> {
        std::fs::create_dir_all(pasta)?;
        let trava = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(pasta.join("mare.lock"))?;
        let limite = Instant::now() + espera;
        loop {
            match trava.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < limite => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }

        let escuta = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
        let senha: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        gravar(&endereco(pasta), &Endereco { porta: escuta.local_addr()?.port(), senha: senha.clone() })?;
        Ok(Some(Self { _trava: trava, escuta, senha }))
    }

    /// Começa a atender. Cada aviso acorda a janela, mesmo escondida.
    pub fn atender(&self, ctx: egui::Context) -> anyhow::Result<mpsc::Receiver<Aviso>> {
        let escuta = self.escuta.try_clone()?;
        let senha = self.senha.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("mare-instancia".into()).spawn(move || {
            for conexao in escuta.incoming() {
                let Ok(conexao) = conexao else {
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                };
                if let Some(aviso) = receber(conexao, &senha) {
                    if tx.send(aviso).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            }
        })?;
        Ok(rx)
    }
}

/// Entrega um aviso ao Maré que está aberto.
pub fn avisar(pasta: &Path, aviso: Aviso) -> anyhow::Result<()> {
    // Se ele acabou de abrir, o endereço gravado ainda pode ser o da vez passada: insiste um pouco.
    let limite = Instant::now() + ESPERA;
    loop {
        let r = (|| {
            let e: Endereco = serde_json::from_slice(&std::fs::read(endereco(pasta))?)?;
            entregar(e.porta, serde_json::to_vec(&Envelope { senha: e.senha, aviso: aviso.clone() })?)
        })();
        match r {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() >= limite => return Err(e.context("o Maré que está aberto não respondeu")),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn entregar(porta: u16, mut linha: Vec<u8>) -> anyhow::Result<()> {
    let mut s = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, porta).into(), Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    linha.push(b'\n');
    s.write_all(&linha)?;
    let mut ok = [0u8; 2];
    s.read_exact(&mut ok).context("sem confirmação")?;
    if &ok != b"ok" {
        bail!("resposta inesperada");
    }
    Ok(())
}

fn receber(mut s: TcpStream, senha: &str) -> Option<Aviso> {
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut linha = String::new();
    BufReader::new((&s).take(MAX_PEDIDO)).read_line(&mut linha).ok()?;
    let env: Envelope = serde_json::from_str(&linha).ok()?;
    if env.senha != senha {
        return None;
    }
    let _ = s.write_all(b"ok");
    Some(env.aviso)
}

fn endereco(pasta: &Path) -> PathBuf {
    pasta.join("instancia.json")
}

fn gravar(path: &Path, e: &Endereco) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(path);
    let mut opts = File::options();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    serde_json::to_writer(opts.open(path)?, e)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pasta(nome: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("mare-instancia-{nome}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn a_segunda_entrega_o_pedido_para_a_primeira() {
        let p = pasta("segunda");
        let primeira = Instancia::unica(&p, Duration::ZERO).unwrap().unwrap();
        let rx = primeira.atender(egui::Context::default()).unwrap();
        assert!(Instancia::unica(&p, Duration::ZERO).unwrap().is_none());

        let magnet = Aviso::Abrir(Some("magnet:?xt=urn:btih:x".into()));
        avisar(&p, magnet).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Aviso::Abrir(Some("magnet:?xt=urn:btih:x".into()))
        );
    }

    #[test]
    fn sem_a_senha_ignora() {
        let p = pasta("senha");
        let i = Instancia::unica(&p, Duration::ZERO).unwrap().unwrap();
        let rx = i.atender(egui::Context::default()).unwrap();
        let porta = i.escuta.local_addr().unwrap().port();
        assert!(entregar(porta, br#"{"senha":"errada","aviso":"sair"}"#.to_vec()).is_err());
        assert!(rx.try_recv().is_err());
    }

    /// É assim que a versão nova espera a antiga sair depois de uma atualização.
    #[test]
    fn espera_a_anterior_sair() {
        let p = pasta("espera");
        let antiga = Instancia::unica(&p, Duration::ZERO).unwrap().unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(antiga);
        });
        assert!(Instancia::unica(&p, Duration::from_secs(5)).unwrap().is_some());
    }
}
