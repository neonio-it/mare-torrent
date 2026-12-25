//! Atualização automática pelas versões publicadas no GitHub.
//!
//! De tempos em tempos pergunta qual é a última versão. Se for mais nova, baixa o `Mare.exe`
//! dela, confere o SHA-256 que o GitHub informa e testa se o executável abre neste computador.
//! Só então a versão fica "pronta"; quem decide a hora de trocar é a janela (`app.rs`).
//! Com a VPN exigida, a consulta e o download saem por ela.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use eframe::egui;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, sync::Notify};

use crate::{engine::Remote, instalacao, rede::Saida};

/// `MARE_API_ATUALIZACAO`, ao compilar, aponta para outro servidor. Serve só para testar.
const API: &str = match option_env!("MARE_API_ATUALIZACAO") {
    Some(url) => url,
    None => "https://api.github.com/repos/neonio-it/mare-torrent/releases/latest",
};
const ARQUIVO: &str = "Mare.exe";
const MAX_TAMANHO: u64 = 300 * 1024 * 1024;
const PRIMEIRA: Duration = Duration::from_secs(20);
const INTERVALO: Duration = Duration::from_secs(6 * 3600);
/// Depois de uma falha, que pode ser só a VPN ainda conectando.
const TENTAR_DE_NOVO: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Estado {
    Parado,
    Procurando,
    Baixando(String),
    EmDia,
    Pronta(String),
    Falhou(String),
}

#[derive(Clone)]
pub struct Atualizador {
    estado: Arc<Mutex<Estado>>,
    automatico: Arc<AtomicBool>,
    pedido: Arc<Notify>,
    remote: Remote,
    ctx: egui::Context,
}

impl Atualizador {
    /// Só o Maré instalado se atualiza: uma cópia solta ou recém-compilada fica como está.
    pub fn iniciar(rt: &tokio::runtime::Handle, ctx: egui::Context, remote: Remote, automatico: bool) -> Self {
        let a = Self {
            estado: Arc::new(Mutex::new(Estado::Parado)),
            automatico: Arc::new(AtomicBool::new(automatico)),
            pedido: Default::default(),
            remote,
            ctx,
        };
        if instalacao::instalado() {
            rt.spawn(a.clone().vigiar());
        }
        a
    }

    pub fn estado(&self) -> Estado {
        self.estado.lock().unwrap().clone()
    }

    pub fn definir_automatico(&self, ligado: bool) {
        self.automatico.store(ligado, Ordering::Relaxed);
    }

    pub fn procurar_agora(&self) {
        self.pedido.notify_one();
    }

    pub fn falhou(&self, erro: String) {
        self.mudar(Estado::Falhou(erro));
    }

    fn mudar(&self, e: Estado) {
        *self.estado.lock().unwrap() = e;
        self.ctx.request_repaint();
    }

    async fn vigiar(self) {
        let mut espera = PRIMEIRA;
        loop {
            let pedida = tokio::select! {
                _ = tokio::time::sleep(espera) => false,
                _ = self.pedido.notified() => true,
            };
            espera = INTERVALO;
            let anterior = self.estado();
            // Uma versão pronta continua valendo; só procura outra depois de trocar para ela.
            if matches!(anterior, Estado::Pronta(_)) || !(pedida || self.automatico.load(Ordering::Relaxed)) {
                continue;
            }
            self.mudar(Estado::Procurando);
            let novo = match self.procurar().await {
                Ok(Some(v)) => Estado::Pronta(v),
                Ok(None) => Estado::EmDia,
                Err(e) => Estado::Falhou(format!("{e:#}")),
            };
            if matches!(novo, Estado::Falhou(_)) {
                espera = TENTAR_DE_NOVO;
            }
            self.mudar(novo);
        }
    }

    async fn procurar(&self) -> anyhow::Result<Option<String>> {
        let http = cliente(&self.remote.saida())?;
        let Some(v) = ultima(&http, API).await? else { return Ok(None) };
        if !mais_nova(&v.versao, env!("CARGO_PKG_VERSION")) {
            return Ok(None);
        }
        self.mudar(Estado::Baixando(v.versao.clone()));
        let destino = instalacao::arquivo_novo().context("pasta de instalação não encontrada")?;
        baixar(&http, &v, &destino).await?;
        if let Err(e) = testar(&destino, &v.versao).await {
            let _ = std::fs::remove_file(&destino);
            return Err(e);
        }
        Ok(Some(v.versao))
    }
}

fn cliente(saida: &Saida) -> anyhow::Result<reqwest::Client> {
    Ok(saida
        .internet()
        .map_err(anyhow::Error::msg)?
        .user_agent(concat!("Mare/", env!("CARGO_PKG_VERSION")))
        .https_only(API.starts_with("https://"))
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()?)
}

#[derive(Debug)]
struct Versao {
    versao: String,
    url: String,
    sha256: String,
}

/// A última versão publicada, ou `None` se ainda não há nenhuma.
async fn ultima(http: &reqwest::Client, api: &str) -> anyhow::Result<Option<Versao>> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
        assets: Vec<Asset>,
    }
    #[derive(Deserialize)]
    struct Asset {
        name: String,
        browser_download_url: String,
        digest: Option<String>,
    }
    let r = http.get(api).header("Accept", "application/vnd.github+json").send().await?;
    if r.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let r: Release = serde_json::from_slice(&r.error_for_status()?.bytes().await?)?;
    let versao = r.tag_name.trim_start_matches('v').to_string();
    numeros(&versao).with_context(|| format!("versão estranha: {}", r.tag_name))?;
    let a = r
        .assets
        .into_iter()
        .find(|a| a.name == ARQUIVO)
        .with_context(|| format!("a versão {versao} não tem o arquivo {ARQUIVO}"))?;
    let sha256 = a
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .context("o GitHub não informou o SHA-256 do arquivo")?
        .to_ascii_lowercase();
    Ok(Some(Versao { versao, url: a.browser_download_url, sha256 }))
}

fn numeros(v: &str) -> Option<[u64; 3]> {
    let mut partes = v.split('.').map(|p| p.parse().ok());
    let r = [partes.next()??, partes.next()??, partes.next()??];
    partes.next().is_none().then_some(r)
}

fn mais_nova(outra: &str, atual: &str) -> bool {
    matches!((numeros(outra), numeros(atual)), (Some(o), Some(a)) if o > a)
}

/// Baixa ao lado e só dá o nome final depois de conferir o SHA-256.
async fn baixar(http: &reqwest::Client, v: &Versao, destino: &Path) -> anyhow::Result<()> {
    let parcial = destino.with_extension("parcial");
    let r = async {
        let mut r = http.get(&v.url).send().await?.error_for_status()?;
        let mut arquivo = tokio::fs::File::create(&parcial).await?;
        let mut hash = Sha256::new();
        let mut total = 0u64;
        while let Some(pedaco) = r.chunk().await? {
            total += pedaco.len() as u64;
            if total > MAX_TAMANHO {
                bail!("arquivo grande demais");
            }
            hash.update(&pedaco);
            arquivo.write_all(&pedaco).await?;
        }
        arquivo.sync_all().await?;
        drop(arquivo);
        let obtido: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if obtido != v.sha256 {
            bail!("o arquivo baixado não confere com o SHA-256 publicado");
        }
        tokio::fs::rename(&parcial, destino).await?;
        Ok(())
    }
    .await;
    if r.is_err() {
        let _ = tokio::fs::remove_file(&parcial).await;
    }
    r.context("não deu para baixar a versão nova")
}

/// Abre o executável novo só para ele dizer a versão. Se o Windows bloquear ou ele estiver
/// quebrado, a versão atual continua em uso.
async fn testar(exe: &PathBuf, versao: &str) -> anyhow::Result<()> {
    let saida = tokio::process::Command::new(exe).arg("--versao").kill_on_drop(true).output();
    let saida = tokio::time::timeout(Duration::from_secs(60), saida)
        .await
        .context("a versão nova não respondeu ao teste")?
        .context("a versão nova não abre neste computador")?;
    let dita = String::from_utf8_lossy(&saida.stdout);
    if !saida.status.success() || dita.trim() != versao {
        bail!("a versão nova não passou no teste");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncReadExt, net::TcpListener};

    #[test]
    fn compara_versoes_como_numeros() {
        assert!(mais_nova("0.10.0", "0.9.9"));
        assert!(!mais_nova("0.2.0", "0.2.0"));
        assert!(!mais_nova("0.1.9", "0.2.0"));
        assert!(!mais_nova("1.0", "0.2.0"));
        assert!(!mais_nova("1.0.0-beta", "0.2.0"));
    }

    async fn servidor(corpo: &'static [u8], digest: &str) -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let json = format!(
            r#"{{"tag_name":"v9.0.0","assets":[{{"name":"Mare.exe","browser_download_url":"{base}/exe","digest":"sha256:{digest}"}}]}}"#
        );
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut b = vec![0; 4096];
                let n = s.read(&mut b).await.unwrap();
                let pedido = String::from_utf8_lossy(&b[..n]).into_owned();
                let corpo = if pedido.starts_with("GET /exe") { corpo } else { json.as_bytes() };
                let cab = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", corpo.len());
                let _ = s.write_all(cab.as_bytes()).await;
                let _ = s.write_all(corpo).await;
            }
        });
        base
    }

    #[tokio::test]
    async fn so_aceita_o_arquivo_com_o_hash_publicado() {
        const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let http = reqwest::Client::new();
        let destino = std::env::temp_dir().join(format!("mare-novo-{}.exe", std::process::id()));

        let certo = ultima(&http, &servidor(b"abc", ABC).await).await.unwrap().unwrap();
        assert_eq!(certo.versao, "9.0.0");
        baixar(&http, &certo, &destino).await.unwrap();
        assert_eq!(std::fs::read(&destino).unwrap(), b"abc");
        std::fs::remove_file(&destino).unwrap();

        let trocado = ultima(&http, &servidor(b"abd", ABC).await).await.unwrap().unwrap();
        assert!(baixar(&http, &trocado, &destino).await.is_err());
        assert!(!destino.exists() && !destino.with_extension("parcial").exists());
    }
}
