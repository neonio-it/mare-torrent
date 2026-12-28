//! Controle do Maré aberto por outro processo do mesmo computador.
//!
//! `mare --mcp` (ver `mcp.rs`) é iniciado pelo assistente e não tem sessão de torrent própria:
//! ele repassa cada pedido para o Maré que está aberto. A conversa é por TCP em 127.0.0.1,
//! uma linha JSON por pedido e uma por resposta. A porta e uma senha sorteada a cada
//! abertura ficam em `mcp.json`, na pasta de dados do usuário; sem a senha, nada é atendido.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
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
    busca::{self, Fonte},
    engine::{Action, Engine, EngineEvent, EstadoRede, Remote, Resolution, Resolved, Row, Source, Status, Totals},
    rede::IpVisivel,
    settings::{Settings, data_dir},
};

/// Vários clientes MCP desistem de uma ferramenta em 60 segundos; responde antes disso.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(45);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST: u64 = 256 * 1024;
const MAX_ACHADOS: usize = 1000;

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
    Buscar { termo: String, limite: usize },
    ListarFontes,
    AdicionarFonte { nome: String, url: String, chave: String },
    RemoverFonte { nome: String },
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
    fontes: Vec<Fonte>,
}

/// O que os pedidos compartilham enquanto o MCP está ligado.
#[derive(Clone, Default)]
struct Estado {
    prefs: Arc<RwLock<Preferencias>>,
    /// Últimos resultados de busca, pelo id. O link fica só aqui porque pode ter a chave da fonte.
    achados: Arc<Mutex<VecDeque<(String, Source)>>>,
}

#[derive(Default)]
pub struct Controle {
    estado: Estado,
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
            fontes: s.fontes.clone(),
        };
        if *self.estado.prefs.read().unwrap() != atual {
            *self.estado.prefs.write().unwrap() = atual;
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
            .spawn(servir(listener, senha.clone(), engine.remote(), self.estado.clone()));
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

async fn servir(listener: TcpListener, senha: String, remote: Remote, estado: Estado) {
    // As conexões ficam neste conjunto para caírem junto quando o MCP é desligado.
    let mut conexoes = JoinSet::new();
    loop {
        tokio::select! {
            nova = listener.accept() => match nova {
                Ok((stream, _)) => {
                    conexoes.spawn(atender_conexao(stream, senha.clone(), remote.clone(), estado.clone()));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            },
            Some(_) = conexoes.join_next() => {}
        }
    }
}

async fn atender_conexao(mut stream: TcpStream, senha: String, remote: Remote, estado: Estado) {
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
    let resposta = match atender(env.pedido, &remote, &estado).await {
        Ok(v) => Resposta::Ok(v),
        Err(e) => Resposta::Erro(e),
    };
    if let Ok(mut json) = serde_json::to_vec(&resposta) {
        json.push(b'\n');
        let _ = escrita.write_all(&json).await;
        let _ = escrita.shutdown().await;
    }
}

async fn atender(pedido: Pedido, remote: &Remote, estado: &Estado) -> Result<Value, String> {
    let prefs = &estado.prefs;
    match pedido {
        Pedido::Listar { filtro, busca } => {
            remote.wait_session().await?;
            let (rows, totals) = remote.snapshot();
            let p = prefs.read().unwrap().clone();
            let mut v = listar(&rows, totals, &p, filtro.as_deref(), busca.as_deref());
            if let EstadoRede::Vpn(a) = remote.rede() {
                v["geral"]["vpn"] = json!(a.nome);
                // Sem o IP: o assistente não precisa dele.
                v["geral"]["vpn_situacao"] = json!(match remote.ip_visivel() {
                    IpVisivel::Conferindo => "conferindo",
                    IpVisivel::Escondido(_) => "ip_escondido",
                    IpVisivel::Exposto(_) => "ip_exposto",
                    IpVisivel::SemComparacao(_) => "nao_deu_para_comparar",
                    IpVisivel::SemInternet => "vpn_sem_internet",
                });
            }
            Ok(v)
        }
        Pedido::VerArquivos { origem } => Ok(match resolver(remote, estado, &origem).await? {
            Resolution::Already { name, info_hash } => json!({ "ja_na_lista": true, "nome": name, "hash": info_hash }),
            Resolution::New(r) => json!({
                "nome": r.name,
                "tamanho_bytes": r.files.iter().map(|f| f.len).sum::<u64>(),
                "arquivos": r.files.iter()
                    .map(|f| json!({ "indice": f.index, "caminho": f.path, "tamanho_bytes": f.len }))
                    .collect::<Vec<_>>(),
            }),
        }),
        Pedido::Adicionar { origem, arquivos, pausado } => match resolver(remote, estado, &origem).await? {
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
        Pedido::Buscar { termo, limite } => buscar(remote, estado, termo, limite).await,
        Pedido::ListarFontes => {
            let p = prefs.read().unwrap();
            Ok(json!({ "fontes": p.fontes.iter().map(fonte_json).collect::<Vec<_>>() }))
        }
        Pedido::AdicionarFonte { nome, url, chave } => {
            let mut fonte = busca::testar(&nome, &url, &chave, &remote.saida()).await?;
            {
                let mut p = prefs.write().unwrap();
                if let Some(f) = p.fontes.iter().find(|f| f.url == fonte.url) {
                    return Err(format!("Esse endereço já está cadastrado, com o nome “{}”.", f.nome));
                }
                fonte.nome = busca::nome_livre(&fonte.nome, &p.fontes);
                p.fontes.push(fonte.clone());
            }
            let v = fonte_json(&fonte);
            remote.send(EngineEvent::FonteAdicionada(fonte));
            Ok(json!({ "adicionada": v }))
        }
        Pedido::RemoverFonte { nome } => {
            let fonte = {
                let mut p = prefs.write().unwrap();
                let i = p
                    .fontes
                    .iter()
                    .position(|f| f.nome.eq_ignore_ascii_case(nome.trim()))
                    .ok_or("Não há fonte com esse nome. Use listar_fontes para ver os nomes.")?;
                p.fontes.remove(i)
            };
            let v = json!({ "removida": fonte.nome });
            remote.send(EngineEvent::FonteRemovida(fonte));
            Ok(v)
        }
    }
}

/// Sem a chave e sem o endereço completo, que pode conter uma senha.
fn fonte_json(f: &Fonte) -> Value {
    json!({ "nome": f.nome, "tipo": f.tipo, "servidor": f.servidor(), "ativa": f.ativa })
}

async fn buscar(remote: &Remote, estado: &Estado, termo: String, limite: usize) -> Result<Value, String> {
    let termo = termo.trim().to_string();
    if termo.is_empty() {
        return Err("Diga o que buscar.".into());
    }
    let fontes: Vec<Fonte> =
        estado.prefs.read().unwrap().fontes.iter().filter(|f| f.ativa).cloned().collect();
    if fontes.is_empty() {
        return Err("Não há fonte de busca ativa no Maré. A pessoa pode cadastrar uma em Buscar torrents → \
                    Fontes, ou passar o endereço para você usar em adicionar_fonte."
            .into());
    }
    let mut todos = Vec::new();
    let mut falhas = Vec::new();
    busca::buscar(fontes, termo, remote.saida(), |fonte, r| match r {
        Ok(lista) => todos.extend(lista),
        Err(erro) => falhas.push(json!({ "fonte": fonte, "erro": erro })),
    })
    .await;

    let lista = busca::juntar(todos);
    let mostrados = &lista[..lista.len().min(limite)];
    {
        let mut achados = estado.achados.lock().unwrap();
        for r in mostrados {
            let id = r.id();
            achados.retain(|(outro, _)| *outro != id);
            achados.push_back((id, r.origem()));
        }
        let sobra = achados.len().saturating_sub(MAX_ACHADOS);
        achados.drain(..sobra);
    }
    Ok(json!({
        "total_encontrado": lista.len(),
        "resultados": mostrados.iter().map(|r| json!({
            "origem": r.id(),
            "titulo": r.titulo,
            "fonte": r.fonte,
            "tamanho_bytes": r.tamanho,
            "seeds": r.seeds,
            "baixando": r.pares,
            "publicado": r.data,
        })).collect::<Vec<_>>(),
        "fontes_com_erro": falhas,
    }))
}

async fn resolver(remote: &Remote, estado: &Estado, origem: &str) -> Result<Resolution, String> {
    if origem.trim().starts_with("resultado:") {
        let source = estado
            .achados
            .lock()
            .unwrap()
            .iter()
            .find(|(id, _)| id == origem.trim())
            .map(|(_, s)| s.clone())
            .ok_or("Esse resultado não está mais guardado. Faça a busca de novo.")?;
        return remote.resolve(source, RESOLVE_TIMEOUT).await;
    }
    // Só de conferir se o arquivo existe, o Windows já se identificaria para o outro computador.
    // Quem escolhe o endereço aqui é o assistente, que pode ter sido enganado por um texto.
    if caminho_de_rede(origem) {
        return Err("Por segurança, o assistente não abre arquivos de outro computador da rede. A pessoa pode \
                    adicionar esse .torrent pela janela do Maré."
            .into());
    }
    let source = Source::parse(origem)
        .ok_or("Isso não é um id de resultado de busca, um link magnet, um link http(s), um info-hash nem o caminho de um .torrent que existe.")?;
    remote.resolve(source, RESOLVE_TIMEOUT).await
}

/// `\\\\servidor\\pasta`, com qualquer mistura de barras. Ignora as mesmas bordas que `Source::parse`.
fn caminho_de_rede(origem: &str) -> bool {
    let barra = |c| matches!(c, '/' | '\\');
    let mut c = origem.trim_start_matches(|c: char| c.is_whitespace() || c == '"').chars();
    c.next().is_some_and(barra) && c.next().is_some_and(barra)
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
                "aviso": aviso(r),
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

/// Explica um download que não anda, em vez de só dizer "baixando".
fn aviso(r: &Row) -> Option<&'static str> {
    (r.status == Status::Downloading && r.peers == 0 && r.down_bps < 1.0).then_some(if r.do_site {
        "Nenhum par agora; tentando baixar direto do site."
    } else {
        "Nenhum par agora: pode não haver ninguém compartilhando."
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
    fn assistente_nao_abre_caminho_de_rede() {
        for c in [r"\\servidor\a.torrent", "//servidor/a.torrent", r#" "\/servidor\a.torrent""#, r"\\?\UNC\s\a.torrent"] {
            assert!(caminho_de_rede(c), "{c}");
        }
        for c in [r"C:\a.torrent", "/tmp/a.torrent", "https://a.b/c.torrent", "magnet:?xt=urn:btih:a", ""] {
            assert!(!caminho_de_rede(c), "{c}");
        }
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
    fn cadastra_busca_e_nao_mostra_a_chave() {
        // Sem a VPN, a busca ainda alcança uma fonte neste computador; o torrent não.
        let (rt, porta) = servidor(EstadoRede::SemVpn("ProtonVPN".into()));
        rt.block_on(async {
            let pedir = |pedido| async move {
                let stream = TcpStream::connect(("127.0.0.1", porta)).await.unwrap();
                conversar(stream, Envelope { senha: "certa".into(), pedido }).await.unwrap()
            };
            let buscar = || Pedido::Buscar { termo: "debian".into(), limite: 2 };
            assert!(pedir(buscar()).await.unwrap_err().contains("fonte"));

            let url = format!("{}/1", busca::tests::servidor().await);
            let nova = || Pedido::AdicionarFonte { nome: "J".into(), url: url.clone(), chave: "segredo".into() };
            pedir(nova()).await.unwrap();
            assert!(pedir(nova()).await.unwrap_err().contains("já está"));

            let v = pedir(buscar()).await.unwrap();
            assert_eq!(v["total_encontrado"], 3);
            assert_eq!(v["resultados"].as_array().unwrap().len(), 2);
            let fontes = pedir(Pedido::ListarFontes).await.unwrap();
            assert!(!format!("{v}{fontes}").contains("segredo"));

            // O id é reconhecido (para na VPN, não em "faça a busca de novo").
            let ver = |origem: &str| Pedido::VerArquivos { origem: origem.into() };
            assert!(pedir(ver(v["resultados"][1]["origem"].as_str().unwrap())).await.unwrap_err().contains("VPN"));
            assert!(pedir(ver("resultado:0")).await.unwrap_err().contains("busca de novo"));

            pedir(Pedido::RemoverFonte { nome: "j".into() }).await.unwrap();
            assert!(pedir(buscar()).await.is_err());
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
