//! Controle do Maré aberto por outro processo do mesmo computador.
//!
//! `mare --mcp` (ver `mcp.rs`) é iniciado pelo assistente e não tem sessão de torrent própria:
//! ele repassa cada pedido para o Maré que está aberto. A conversa é por TCP em 127.0.0.1,
//! uma linha JSON por pedido e uma por resposta. A porta e uma senha sorteada a cada
//! abertura ficam em `mcp.json`, na pasta de dados do usuário; sem a senha, nada é atendido.

use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
};

use crate::{
    engine::{Action, Engine, EngineEvent, EstadoRede, Remote, Resolution, Resolved, Row, Source, Status, Totals},
    settings::{Settings, data_dir},
};

/// Vários clientes MCP desistem de uma ferramenta em 60 segundos; responde antes disso.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(45);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST: u64 = 256 * 1024;

// ---------------------------------------------------------------- pedidos

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "acao", rename_all = "snake_case")]
pub enum Pedido {
    Listar { filtro: Option<String>, busca: Option<String> },
    VerArquivos { origem: String },
    Adicionar { origem: String, arquivos: Option<Vec<usize>>, pausado: bool },
    Pausar { hash: String },
    Retomar { hash: String },
    Remover { hash: String },
    Limites { download_kbps: Option<u32>, upload_kbps: Option<u32> },
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    senha: String,
    pedido: Pedido,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Resposta {
    Ok(Value),
    Erro(String),
}

#[derive(Serialize, Deserialize)]
struct Endereco {
    porta: u16,
    senha: String,
}

fn endereco_path() -> PathBuf {
    data_dir().join("mcp.json")
}

// ---------------------------------------------------------------- lado do app

/// O que os pedidos precisam saber das preferências da janela.
#[derive(Clone, Default, PartialEq)]
struct Preferencias {
    pasta: PathBuf,
    down_kbps: u32,
    up_kbps: u32,
}

#[derive(Default)]
pub struct Controle {
    prefs: Arc<RwLock<Preferencias>>,
    servidor: Option<(JoinHandle<()>, String)>,
    /// Já tentou ligar e falhou: não insiste a cada quadro.
    falhou: bool,
}

impl Controle {
    /// Liga ou desliga conforme as preferências. Devolve uma mensagem se não deu para ligar.
    pub fn sincronizar(&mut self, engine: &Engine, s: &Settings) -> Option<String> {
        let atual = Preferencias {
            pasta: s.pasta_downloads.clone(),
            down_kbps: s.limite_download_kbps,
            up_kbps: s.limite_upload_kbps,
        };
        if *self.prefs.read().unwrap() != atual {
            *self.prefs.write().unwrap() = atual;
        }

        if !s.mcp_ativo {
            self.parar();
            self.falhou = false;
        } else if self.servidor.is_none() && !self.falhou {
            match self.ligar(engine) {
                Ok(servidor) => self.servidor = Some(servidor),
                Err(e) => {
                    self.falhou = true;
                    return Some(format!("Não deu para ligar o MCP: {e:#}"));
                }
            }
        }
        None
    }

    fn ligar(&self, engine: &Engine) -> anyhow::Result<(JoinHandle<()>, String)> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
        let senha: String = bytes.iter().map(|b| format!("{b:02x}")).collect();

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let porta = listener.local_addr()?.port();
        let _guard = engine.runtime().enter();
        let listener = TcpListener::from_std(listener)?;

        gravar_endereco(&Endereco { porta, senha: senha.clone() })?;
        let tarefa = engine
            .runtime()
            .spawn(servir(listener, senha.clone(), engine.remote(), self.prefs.clone()));
        Ok((tarefa, senha))
    }

    pub fn parar(&mut self) {
        let Some((tarefa, senha)) = self.servidor.take() else { return };
        tarefa.abort();
        // Outra janela do Maré pode ter gravado o endereço dela por cima: só apaga o próprio.
        if ler_endereco().is_ok_and(|e| e.senha == senha) {
            let _ = std::fs::remove_file(endereco_path());
        }
    }
}

fn gravar_endereco(e: &Endereco) -> anyhow::Result<()> {
    let path = endereco_path();
    std::fs::create_dir_all(data_dir())?;
    let _ = std::fs::remove_file(&path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    serde_json::to_writer(opts.open(&path)?, e)?;
    Ok(())
}

fn ler_endereco() -> anyhow::Result<Endereco> {
    Ok(serde_json::from_slice(&std::fs::read(endereco_path())?)?)
}

async fn servir(listener: TcpListener, senha: String, remote: Remote, prefs: Arc<RwLock<Preferencias>>) {
    // As conexões ficam neste conjunto para caírem junto quando o MCP é desligado.
    let mut conexoes = JoinSet::new();
    loop {
        tokio::select! {
            nova = listener.accept() => match nova {
                Ok((stream, _)) => {
                    conexoes.spawn(atender_conexao(stream, senha.clone(), remote.clone(), prefs.clone()));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            },
            Some(_) = conexoes.join_next() => {}
        }
    }
}

async fn atender_conexao(mut stream: TcpStream, senha: String, remote: Remote, prefs: Arc<RwLock<Preferencias>>) {
    let (leitura, mut escrita) = stream.split();
    let mut linha = String::new();
    let mut leitor = BufReader::new(leitura.take(MAX_REQUEST));
    if !matches!(tokio::time::timeout(READ_TIMEOUT, leitor.read_line(&mut linha)).await, Ok(Ok(n)) if n > 0) {
        return;
    }
    // Quem não fala o protocolo ou não tem a senha não recebe nem uma explicação.
    let Ok(env) = serde_json::from_str::<Envelope>(&linha) else { return };
    if env.senha != senha {
        return;
    }
    let resposta = match atender(env.pedido, &remote, &prefs).await {
        Ok(v) => Resposta::Ok(v),
        Err(e) => Resposta::Erro(e),
    };
    if let Ok(mut json) = serde_json::to_vec(&resposta) {
        json.push(b'\n');
        let _ = escrita.write_all(&json).await;
        let _ = escrita.shutdown().await;
    }
}

async fn atender(pedido: Pedido, remote: &Remote, prefs: &RwLock<Preferencias>) -> Result<Value, String> {
    match pedido {
        Pedido::Listar { filtro, busca } => {
            remote.wait_session().await?;
            let (rows, totals) = remote.snapshot();
            let p = prefs.read().unwrap().clone();
            let mut v = listar(&rows, totals, &p, filtro.as_deref(), busca.as_deref());
            if let EstadoRede::Vpn(a) = remote.rede() {
                v["geral"]["vpn"] = json!(a.nome);
            }
            Ok(v)
        }
        Pedido::VerArquivos { origem } => Ok(match resolver(remote, &origem).await? {
            Resolution::Already { name, info_hash } => json!({ "ja_na_lista": true, "nome": name, "hash": info_hash }),
            Resolution::New(r) => json!({
                "nome": r.name,
                "tamanho_bytes": r.files.iter().map(|f| f.len).sum::<u64>(),
                "arquivos": r.files.iter()
                    .map(|f| json!({ "indice": f.index, "caminho": f.path, "tamanho_bytes": f.len }))
                    .collect::<Vec<_>>(),
            }),
        }),
        Pedido::Adicionar { origem, arquivos, pausado } => match resolver(remote, &origem).await? {
            Resolution::Already { name, info_hash } => {
                Ok(json!({ "ja_na_lista": true, "nome": name, "hash": info_hash }))
            }
            Resolution::New(mut r) => {
                if let Some(indices) = arquivos {
                    escolher(&mut r, &indices)?;
                }
                let nome = r.name.clone();
                let pasta = prefs.read().unwrap().pasta.clone();
                // Sem a janela para a pessoa conferir, nunca mexe em arquivos que já existem.
                // A checagem vem antes porque o librqbit só reclamaria depois de pôr o torrent
                // na lista, e ao reabrir o app ele passaria a sobrescrever.
                let saida = r.output_folder(&pasta);
                if let Some(f) = r.files.iter().find(|f| saida.join(&f.path).exists()) {
                    return Err(format!(
                        "Já existe um arquivo com esse nome: {}. Para completar ou conferir esse \
                         arquivo, a pessoa precisa adicionar o torrent pela janela do Maré.",
                        saida.join(&f.path).display()
                    ));
                }
                let hash = remote.add(*r, pasta.clone(), pausado, false).await?;
                Ok(json!({ "adicionado": true, "nome": nome, "hash": hash, "pasta": pasta, "pausado": pausado }))
            }
        },
        Pedido::Pausar { hash } => agir(remote, &hash, Action::Pause).await,
        Pedido::Retomar { hash } => agir(remote, &hash, Action::Resume).await,
        Pedido::Remover { hash } => agir(remote, &hash, Action::Remove).await,
        Pedido::Limites { download_kbps, upload_kbps } => {
            let (down, up) = {
                let mut p = prefs.write().unwrap();
                p.down_kbps = download_kbps.unwrap_or(p.down_kbps);
                p.up_kbps = upload_kbps.unwrap_or(p.up_kbps);
                (p.down_kbps, p.up_kbps)
            };
            remote.apply_limits(down, up);
            remote.send(EngineEvent::LimitsChanged { down_kbps: down, up_kbps: up });
            Ok(json!({ "limite_download_kbps": down, "limite_upload_kbps": up }))
        }
    }
}

async fn resolver(remote: &Remote, origem: &str) -> Result<Resolution, String> {
    let source = Source::parse(origem)
        .ok_or("Isso não é um link magnet, um link http(s), um info-hash nem o caminho de um .torrent que existe.")?;
    remote.resolve(source, RESOLVE_TIMEOUT).await
}

/// Marca só os arquivos pedidos pelo índice.
fn escolher(r: &mut Resolved, indices: &[usize]) -> Result<(), String> {
    if indices.is_empty() {
        return Err("Escolha pelo menos um arquivo.".into());
    }
    if let Some(i) = indices.iter().find(|i| !r.files.iter().any(|f| f.index == **i)) {
        return Err(format!("Não existe arquivo com índice {i} nesse torrent."));
    }
    r.files.iter_mut().for_each(|f| f.selected = indices.contains(&f.index));
    Ok(())
}

async fn agir(remote: &Remote, hash: &str, action: Action) -> Result<Value, String> {
    remote.wait_session().await?;
    let row = remote
        .snapshot()
        .0
        .into_iter()
        .find(|r| r.info_hash.eq_ignore_ascii_case(hash.trim()))
        .ok_or("Não há torrent com esse hash na lista. Use listar_torrents para ver os hashes.")?;
    remote.act(row.id, action).await?;
    let feito = match action {
        Action::Pause => "pausado",
        Action::Resume => "retomado",
        Action::Remove => "tirado da lista; os arquivos continuam na pasta",
    };
    Ok(json!({ "nome": row.name, "hash": row.info_hash, "resultado": feito, "pasta": row.folder }))
}

fn listar(rows: &[Row], t: Totals, p: &Preferencias, filtro: Option<&str>, busca: Option<&str>) -> Value {
    let busca = busca.unwrap_or_default().trim().to_lowercase();
    let torrents: Vec<Value> = rows
        .iter()
        .filter(|r| filtro.is_none_or(|f| f == situacao(r.status)))
        .filter(|r| busca.is_empty() || r.name.to_lowercase().contains(&busca))
        .map(|r| {
            json!({
                "hash": r.info_hash,
                "nome": r.name,
                "situacao": situacao(r.status),
                "erro": r.error,
                "progresso_pct": (r.progress as f64 * 1000.0).round() / 10.0,
                "baixado_bytes": r.done_bytes,
                "tamanho_bytes": r.total_bytes,
                "download_bytes_s": r.down_bps as u64,
                "upload_bytes_s": r.up_bps as u64,
                "enviado_bytes": r.uploaded,
                "falta_segundos": r.eta_secs,
                "pares": r.peers,
                "seeds": r.seeds,
                "pasta": r.folder,
            })
        })
        .collect();
    json!({
        "total_na_lista": rows.len(),
        "torrents": torrents,
        "geral": {
            "download_bytes_s": t.down_bps as u64,
            "upload_bytes_s": t.up_bps as u64,
            "pares": t.peers,
            // 0 = sem limite
            "limite_download_kbps": p.down_kbps,
            "limite_upload_kbps": p.up_kbps,
            "pasta_downloads": p.pasta,
        },
    })
}

fn situacao(s: Status) -> &'static str {
    match s {
        Status::Checking => "verificando",
        Status::Downloading => "baixando",
        Status::Seeding => "semeando",
        Status::Done => "concluido",
        Status::Paused => "pausado",
        Status::Error => "erro",
    }
}

// ---------------------------------------------------------------- lado do `mare --mcp`

const FECHADO: &str = "O Maré está fechado ou com o MCP desligado. Peça para a pessoa abrir o Maré e \
                       marcar, em Configurações, a opção de deixar assistentes controlarem o app.";

/// Manda um pedido para o Maré aberto e espera a resposta.
pub async fn pedir(pedido: Pedido) -> Result<Value, String> {
    let endereco = ler_endereco().map_err(|_| FECHADO.to_string())?;
    let stream = TcpStream::connect(("127.0.0.1", endereco.porta))
        .await
        .map_err(|_| FECHADO.to_string())?;
    conversar(stream, Envelope { senha: endereco.senha, pedido })
        .await
        .map_err(|e| format!("O Maré não respondeu: {e:#}"))?
}

async fn conversar(mut stream: TcpStream, env: Envelope) -> anyhow::Result<Result<Value, String>> {
    let mut json = serde_json::to_vec(&env)?;
    json.push(b'\n');
    stream.write_all(&json).await?;
    let mut resposta = Vec::new();
    stream.read_to_end(&mut resposta).await?;
    let resposta = serde_json::from_slice(&resposta).context("a conexão caiu antes da resposta")?;
    Ok(match resposta {
        Resposta::Ok(v) => Ok(v),
        Resposta::Erro(e) => Err(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn enviar_cru(porta: u16, linha: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", porta)).await.unwrap();
        s.write_all(linha.as_bytes()).await.unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out).await;
        out
    }

    /// Um Maré sem sessão de torrent: basta para testar a porta de entrada.
    fn servidor(rede: EstadoRede) -> (tokio::runtime::Runtime, u16) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = rt.block_on(TcpListener::bind(("127.0.0.1", 0))).unwrap();
        let porta = listener.local_addr().unwrap().port();
        rt.spawn(servir(listener, "certa".into(), Remote::sem_sessao(rede), Default::default()));
        (rt, porta)
    }

    #[test]
    fn sem_a_senha_nao_responde() {
        let (rt, porta) = servidor(EstadoRede::Livre);
        rt.block_on(async {
            let errada = r#"{"senha":"errada","pedido":{"acao":"limites","download_kbps":1,"upload_kbps":1}}"#;
            assert_eq!(enviar_cru(porta, &format!("{errada}\n")).await, "");
            assert_eq!(enviar_cru(porta, "POST / HTTP/1.1\r\n\r\n").await, "");
        });
    }

    #[test]
    fn com_a_senha_responde() {
        let (rt, porta) = servidor(EstadoRede::Livre);
        rt.block_on(async {
            let stream = TcpStream::connect(("127.0.0.1", porta)).await.unwrap();
            let pedido = Pedido::Limites { download_kbps: Some(500), upload_kbps: None };
            let v = conversar(stream, Envelope { senha: "certa".into(), pedido }).await.unwrap().unwrap();
            assert_eq!(v, json!({ "limite_download_kbps": 500, "limite_upload_kbps": 0 }));
        });
    }

    #[test]
    fn sem_a_vpn_avisa_e_nao_adiciona() {
        let (rt, porta) = servidor(EstadoRede::SemVpn("ProtonVPN".into()));
        rt.block_on(async {
            let origem = "a".repeat(40);
            for pedido in [
                Pedido::Listar { filtro: None, busca: None },
                Pedido::Adicionar { origem, arquivos: None, pausado: false },
                Pedido::Retomar { hash: "b".repeat(40) },
            ] {
                let stream = TcpStream::connect(("127.0.0.1", porta)).await.unwrap();
                let r = conversar(stream, Envelope { senha: "certa".into(), pedido }).await.unwrap();
                assert!(r.unwrap_err().contains("VPN"));
            }
        });
    }
}
