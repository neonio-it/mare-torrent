//! Busca de torrents nas fontes que a pessoa cadastrou.
//!
//! Tipos de fonte: Torznab (o formato do Jackett e do Prowlarr, que buscam em vários sites),
//! RSS com torrents e sites que o Maré sabe consultar direto (`sites.rs`). Nenhuma vem ligada: é a pessoa que adiciona.
//!
//! Com a VPN exigida, as consultas à internet saem por ela. O Jackett costuma estar neste
//! computador ou na rede local, onde o adaptador da VPN não chega: essas fontes são consultadas
//! direto (ver `rede::Saida`). Pelo mesmo motivo, um `.torrent` que está na própria fonte é
//! baixado aqui; de qualquer outro endereço quem baixa é o motor.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    time::Duration,
};

use reqwest::{Client, ClientBuilder, StatusCode, Url, header::LOCATION, redirect::Policy};
use roxmltree::{Document, Node};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::{
    engine::{Source, magnet_hash},
    rede::Saida,
};

pub mod sites;

/// Vários clientes MCP desistem em 60 segundos; uma fonte lenta não pode segurar as outras.
const TEMPO_BUSCA: Duration = Duration::from_secs(40);
const TEMPO_TESTE: Duration = Duration::from_secs(15);
const MAX_RESPOSTA: usize = 16 * 1024 * 1024;
/// No endereço de um RSS que aceita pesquisa, marca onde entra o texto buscado.
pub const MARCA_BUSCA: &str = "{busca}";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Tipo {
    Torznab,
    Rss,
    InternetArchive,
    LinuxTracker,
}

impl Tipo {
    pub fn nome(self) -> &'static str {
        match self {
            Tipo::Torznab => "Torznab",
            Tipo::Rss => "RSS",
            Tipo::InternetArchive | Tipo::LinuxTracker => "Busca direta",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct Fonte {
    pub nome: String,
    pub tipo: Tipo,
    pub url: String,
    /// Chave da API (Torznab). Fica fora de `url` para nunca aparecer na tela nem no MCP.
    #[serde(default)]
    pub chave: String,
    #[serde(default = "sim")]
    pub ativa: bool,
}

fn sim() -> bool {
    true
}

impl Fonte {
    /// Só o servidor: o resto do endereço de um RSS pode ter uma senha.
    pub fn servidor(&self) -> String {
        match Url::parse(&self.url) {
            Ok(u) => match (u.host_str(), u.port()) {
                (Some(h), Some(p)) => format!("{h}:{p}"),
                (Some(h), None) => h.to_string(),
                _ => String::new(),
            },
            Err(_) => String::new(),
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Resultado {
    pub titulo: String,
    pub fonte: String,
    pub tamanho: Option<u64>,
    pub seeds: Option<u32>,
    pub pares: Option<u32>,
    pub data: Option<String>,
    /// Magnet ou endereço http(s) do `.torrent`. Pode conter a chave da fonte.
    link: String,
    hash: Option<String>,
    da_fonte: bool,
}

impl Resultado {
    pub fn origem(&self) -> Source {
        if e_magnet(&self.link) {
            Source::Magnet(self.link.clone())
        } else if self.da_fonte {
            Source::DaFonte { url: self.link.clone(), titulo: self.titulo.clone() }
        } else {
            Source::Url(self.link.clone())
        }
    }

    /// Identificador curto para o assistente. Vem do conteúdo, e não de um contador, para que
    /// um id antigo nunca aponte para outro torrent.
    pub fn id(&self) -> String {
        let mut h = DefaultHasher::new();
        self.link.hash(&mut h);
        format!("resultado:{:016x}", h.finish())
    }
}

/// Junta o que veio de cada fonte: sem repetidos (fica o com mais seeds) e mais seeds primeiro.
pub fn juntar(todos: impl IntoIterator<Item = Resultado>) -> Vec<Resultado> {
    let mut lista: Vec<Resultado> = Vec::new();
    let mut vistos: HashMap<String, usize> = HashMap::new();
    for r in todos {
        let chave = r.hash.clone().unwrap_or_else(|| r.link.clone());
        match vistos.get(&chave) {
            Some(&i) if r.seeds > lista[i].seeds => lista[i] = r,
            Some(_) => {}
            None => {
                vistos.insert(chave, lista.len());
                lista.push(r);
            }
        }
    }
    lista.sort_by_key(|r| std::cmp::Reverse(r.seeds));
    lista
}

/// Acha um nome que ainda não existe na lista ("Jackett", "Jackett 2"...).
pub fn nome_livre(nome: &str, fontes: &[Fonte]) -> String {
    let existe = |n: &str| fontes.iter().any(|f| f.nome.eq_ignore_ascii_case(n));
    if !existe(nome) {
        return nome.to_string();
    }
    (2..).map(|i| format!("{nome} {i}")).find(|n| !existe(n)).unwrap()
}

// ---------------------------------------------------------------- busca

/// Busca em todas as fontes ao mesmo tempo e entrega a resposta de cada uma quando chega.
pub async fn buscar(
    fontes: Vec<Fonte>,
    termo: String,
    saida: Saida,
    mut chegou: impl FnMut(String, Result<Vec<Resultado>, String>),
) {
    let mut tarefas = JoinSet::new();
    for f in fontes {
        let (termo, saida) = (termo.clone(), saida.clone());
        tarefas.spawn(async move {
            let r = tokio::time::timeout(TEMPO_BUSCA, consultar(&f, &termo, &saida))
                .await
                .unwrap_or_else(|_| Err("Demorou demais para responder.".into()));
            (f.nome, r)
        });
    }
    while let Some(r) = tarefas.join_next().await {
        if let Ok((nome, r)) = r {
            chegou(nome, r);
        }
    }
}

async fn consultar(f: &Fonte, termo: &str, saida: &Saida) -> Result<Vec<Resultado>, String> {
    let cliente = cliente(saida, &endereco(&com_termo(&f.url, termo))?)?;
    if let Some(site) = sites::SITES.iter().find(|s| s.tipo == f.tipo) {
        let Some(url) = (site.montar)(&endereco(&f.url)?, termo) else { return Ok(Vec::new()) };
        let (status, corpo) = pegar(&cliente, url.clone()).await?;
        let mut lista = (site.ler)(&corpo, &f.nome).map_err(|e| explicar(status, e))?;
        let por_pagina = lista.len();
        for n in 2..=site.paginas {
            // Uma página que veio mais curta é a última.
            if por_pagina == 0 || lista.len() < por_pagina * (n as usize - 1) {
                break;
            }
            let mut outra = url.clone();
            outra.query_pairs_mut().append_pair("page", &n.to_string());
            // Se uma página falhar, vale o que já chegou.
            let Ok((_, corpo)) = pegar(&cliente, outra).await else { break };
            lista.extend((site.ler)(&corpo, &f.nome).unwrap_or_default());
        }
        return Ok(lista);
    }
    let modelo = f.url.contains(MARCA_BUSCA);
    let url = match f.tipo {
        Tipo::Torznab => torznab(&endereco(&f.url)?, &f.chave, &[("t", "search"), ("q", termo)]),
        _ => endereco(&com_termo(&f.url, termo))?,
    };
    let base = url.clone();
    let (status, corpo) = pegar(&cliente, url).await?;
    let mut lista = ler_feed(&corpo, f, &base).map_err(|e| explicar(status, e))?.resultados;
    // Um RSS comum traz sempre as novidades: a escolha pelo texto é feita aqui.
    if f.tipo == Tipo::Rss && !modelo {
        let termos: Vec<String> = termo.to_lowercase().split_whitespace().map(str::to_owned).collect();
        lista.retain(|r| {
            let titulo = r.titulo.to_lowercase();
            termos.iter().all(|t| titulo.contains(t))
        });
    }
    Ok(lista)
}

/// Confere um endereço, descobre o tipo e devolve a fonte pronta para salvar.
pub async fn testar(nome: &str, url: &str, chave: &str, saida: &Saida) -> Result<Fonte, String> {
    tokio::time::timeout(TEMPO_TESTE * 2, testar_sem_limite(nome, url, chave, saida))
        .await
        .unwrap_or_else(|_| Err("A fonte demorou demais para responder.".into()))
}

async fn testar_sem_limite(nome: &str, url: &str, chave: &str, saida: &Saida) -> Result<Fonte, String> {
    let texto = url.trim();
    let cliente = cliente(saida, &endereco(&com_termo(texto, "linux"))?)?;
    let fonte = |tipo, url: String, chave: String, titulo: Option<String>| {
        let mut f = Fonte { nome: nome.trim().to_string(), tipo, url, chave, ativa: true };
        if f.nome.is_empty() {
            f.nome = titulo.filter(|t| !t.is_empty()).unwrap_or_else(|| f.servidor());
        }
        f
    };

    if texto.contains(MARCA_BUSCA) {
        let teste = endereco(&com_termo(texto, "linux"))?;
        let (status, corpo) = pegar(&cliente, teste.clone()).await?;
        let f = fonte(Tipo::Rss, texto.to_string(), String::new(), None);
        let feed = ler_feed(&corpo, &f, &teste).map_err(|e| explicar(status, e))?;
        return Ok(fonte(Tipo::Rss, texto.to_string(), String::new(), feed.titulo));
    }

    let original = endereco(texto)?;
    // Qualquer endereço do site serve: a consulta é sempre a mesma.
    if let Some(site) = original.host_str().and_then(sites::pelo_servidor) {
        let f = fonte(site.tipo, site.url.into(), String::new(), Some(site.nome.into()));
        consultar(&f, "linux", saida).await?;
        return Ok(f);
    }
    let (limpa, chave_da_url) = separar_chave(&original);
    let chave = if chave.trim().is_empty() { chave_da_url } else { chave.trim().to_string() };

    // O endereço que o Prowlarr mostra não traz o "/api" do fim.
    let mut com_api = limpa.clone();
    com_api.set_path(&format!("{}/api", limpa.path().trim_end_matches('/')));
    for candidata in [&limpa, &com_api] {
        let (status, corpo) = pegar(&cliente, torznab(candidata, &chave, &[("t", "caps")])).await?;
        match ler_caps(&corpo) {
            Caps::Sim(titulo) => return Ok(fonte(Tipo::Torznab, candidata.to_string(), chave, titulo)),
            Caps::Erro(e) => return Err(e),
            Caps::Nao if status == StatusCode::UNAUTHORIZED => return Err(explicar(status, String::new())),
            Caps::Nao => {}
        }
    }

    let (status, corpo) = pegar(&cliente, original.clone()).await?;
    let f = fonte(Tipo::Rss, original.to_string(), String::new(), None);
    let feed = ler_feed(&corpo, &f, &original).map_err(|e| explicar(status, e))?;
    if feed.itens > 0 && feed.resultados.is_empty() {
        return Err("Esse RSS não tem links de torrent.".into());
    }
    Ok(fonte(Tipo::Rss, original.to_string(), String::new(), feed.titulo))
}

// ---------------------------------------------------------------- .torrent da fonte

/// Segue o link de um resultado que está no servidor da própria fonte. O Jackett e o Prowlarr
/// respondem com o `.torrent` ou com um redirecionamento, muitas vezes para um magnet.
pub async fn abrir(url: &str, titulo: &str, saida: &Saida) -> Result<Source, String> {
    let inicio = endereco(url)?;
    let cliente = montar(saida.para(&inicio)?.redirect(Policy::none()))?;
    let mut atual = inicio.clone();
    for _ in 0..6 {
        let resp = cliente.get(atual.clone()).timeout(TEMPO_TESTE).send().await.map_err(erro_http)?;
        if resp.status().is_redirection() {
            let destino = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
                .ok_or("A fonte respondeu com um redirecionamento sem destino.")?;
            if e_magnet(destino) {
                return Ok(Source::Magnet(destino.to_string()));
            }
            let destino = atual.join(destino).map_err(|_| "A fonte mandou para um endereço inválido.")?;
            let destino = endereco(destino.as_str())?;
            if !mesmo_servidor(&destino, &inicio) {
                return Ok(Source::Url(destino.to_string()));
            }
            atual = destino;
            continue;
        }
        if !resp.status().is_success() {
            return Err(explicar(resp.status(), String::new()));
        }
        let bytes = corpo(resp).await?;
        // Alguns indexadores devolvem o magnet como texto.
        if let Ok(t) = std::str::from_utf8(&bytes)
            && e_magnet(t.trim())
        {
            return Ok(Source::Magnet(t.trim().to_string()));
        }
        return Ok(Source::Bytes { nome: titulo.to_string(), bytes });
    }
    Err("A fonte redirecionou vezes demais.".into())
}

// ---------------------------------------------------------------- http

fn cliente(saida: &Saida, destino: &Url) -> Result<Client, String> {
    montar(saida.para(destino)?)
}

fn montar(cliente: ClientBuilder) -> Result<Client, String> {
    cliente
        .user_agent(librqbit::client_name_and_version())
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(erro_http)
}

async fn pegar(cliente: &Client, url: Url) -> Result<(StatusCode, String), String> {
    let resp = cliente.get(url).send().await.map_err(erro_http)?;
    let status = resp.status();
    let bytes = corpo(resp).await?;
    Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

async fn corpo(mut resp: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut tudo = Vec::new();
    while let Some(parte) = resp.chunk().await.map_err(erro_http)? {
        if tudo.len() + parte.len() > MAX_RESPOSTA {
            return Err("A resposta da fonte é grande demais.".into());
        }
        tudo.extend_from_slice(&parte);
    }
    Ok(tudo)
}

/// Sem o endereço na mensagem: ele pode ter a chave da fonte.
fn erro_http(e: reqwest::Error) -> String {
    if e.is_timeout() {
        "Demorou demais para responder.".into()
    } else if e.is_connect() {
        "Não consegui conectar. Confira o endereço e se o servidor está ligado.".into()
    } else {
        format!("Falha ao acessar a fonte: {}", e.without_url())
    }
}

fn explicar(status: StatusCode, erro: String) -> String {
    match status.as_u16() {
        401 | 403 => "A fonte recusou o acesso. Confira a chave da API.".into(),
        404 => "Esse endereço não existe no servidor da fonte (erro 404).".into(),
        429 => "A fonte pediu para esperar: buscas demais em pouco tempo.".into(),
        s if s >= 400 => format!("A fonte respondeu com erro {s}."),
        _ => erro,
    }
}

fn endereco(texto: &str) -> Result<Url, String> {
    Url::parse(texto.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
        .ok_or_else(|| "O endereço precisa começar com http:// ou https://.".into())
}

fn com_termo(modelo: &str, termo: &str) -> String {
    let mut q = Url::parse("http://x/").unwrap();
    q.query_pairs_mut().append_key_only(termo);
    // "+" só vale como espaço depois do "?"; %20 vale em qualquer parte.
    modelo.replace(MARCA_BUSCA, &q.query().unwrap_or_default().replace('+', "%20"))
}

fn torznab(base: &Url, chave: &str, params: &[(&str, &str)]) -> Url {
    let mut u = base.clone();
    {
        let mut q = u.query_pairs_mut();
        q.extend_pairs(params);
        if !chave.is_empty() {
            q.append_pair("apikey", chave);
        }
    }
    u
}

/// Tira do endereço o que a busca preenche (`t`, `q`) e a chave, que é guardada à parte.
fn separar_chave(url: &Url) -> (Url, String) {
    let mut chave = String::new();
    let mut resto = Vec::new();
    for (k, v) in url.query_pairs() {
        match k.to_ascii_lowercase().as_str() {
            "apikey" => chave = v.into_owned(),
            "t" | "q" => {}
            _ => resto.push((k.into_owned(), v.into_owned())),
        }
    }
    let mut limpa = url.clone();
    limpa.set_query(None);
    limpa.set_fragment(None);
    if !resto.is_empty() {
        limpa.query_pairs_mut().extend_pairs(resto);
    }
    (limpa, chave)
}

fn mesmo_servidor(a: &Url, b: &Url) -> bool {
    a.origin() == b.origin()
}

fn e_magnet(t: &str) -> bool {
    t.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
}

// ---------------------------------------------------------------- xml

enum Caps {
    Sim(Option<String>),
    Erro(String),
    Nao,
}

fn ler_caps(xml: &str) -> Caps {
    let Ok(doc) = Document::parse(xml.trim_start_matches('\u{feff}').trim_start()) else { return Caps::Nao };
    let raiz = doc.root_element();
    match raiz.tag_name().name() {
        "caps" => Caps::Sim(filho(raiz, "server").and_then(|s| s.attribute("title")).map(limpar)),
        "error" => Caps::Erro(erro_torznab(raiz)),
        _ => Caps::Nao,
    }
}

fn erro_torznab(n: Node) -> String {
    match n.attribute("code") {
        // 100 a 199: conta e chave.
        Some(c) if c.len() == 3 && c.starts_with('1') => "A fonte recusou a chave da API.".into(),
        _ => format!("A fonte respondeu: {}", limpar(n.attribute("description").unwrap_or("erro sem descrição"))),
    }
}

struct Feed {
    titulo: Option<String>,
    itens: usize,
    resultados: Vec<Resultado>,
}

fn ler_feed(xml: &str, fonte: &Fonte, base: &Url) -> Result<Feed, String> {
    let nao_e = "A resposta não é um RSS nem uma API Torznab. Confira o endereço.";
    let doc = Document::parse(xml.trim_start_matches('\u{feff}').trim_start()).map_err(|_| nao_e)?;
    let raiz = doc.root_element();
    match raiz.tag_name().name() {
        "rss" | "feed" | "RDF" => {}
        "error" => return Err(erro_torznab(raiz)),
        _ => return Err(nao_e.into()),
    }
    let canal = filho(raiz, "channel").unwrap_or(raiz);
    let itens: Vec<Node> =
        doc.descendants().filter(|n| matches!(n.tag_name().name(), "item" | "entry")).collect();
    Ok(Feed {
        titulo: texto(canal, "title"),
        itens: itens.len(),
        resultados: itens.into_iter().filter_map(|n| ler_item(n, fonte, base)).collect(),
    })
}

fn ler_item(item: Node, fonte: &Fonte, base: &Url) -> Option<Resultado> {
    // <torznab:attr name="seeders" value="10"/>
    let attr = |nome: &str| {
        item.children()
            .filter(|n| n.tag_name().name() == "attr")
            .find(|n| n.attribute("name").is_some_and(|a| a.eq_ignore_ascii_case(nome)))
            .and_then(|n| n.attribute("value"))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let titulo = texto(item, "title")?;
    let hash = attr("infohash").or_else(|| texto(item, "infoHash")).filter(|h| {
        h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit())
    });

    let mut magnet = attr("magneturl").or_else(|| texto(item, "magnetURI"));
    let mut arquivo = None;
    let anexo = item.children().find(|n| {
        n.tag_name().name() == "enclosure"
            || (n.tag_name().name() == "link" && n.attribute("rel") == Some("enclosure"))
    });
    let anexo_url = anexo.and_then(|n| n.attribute("url").or(n.attribute("href"))).map(str::to_owned);
    let anexo_torrent = anexo
        .and_then(|n| n.attribute("type"))
        .is_some_and(|t| t.to_ascii_lowercase().contains("bittorrent"));
    let link = item
        .children()
        .filter(|n| n.tag_name().name() == "link" && n.attribute("rel").is_none_or(|r| r == "alternate"))
        .find_map(|n| n.attribute("href").or(n.text()))
        .map(|t| t.trim().to_owned());
    for (l, com_certeza) in [
        (anexo_url, anexo_torrent || fonte.tipo == Tipo::Torznab),
        (link, fonte.tipo == Tipo::Torznab),
        (texto(item, "guid"), false),
    ] {
        let Some(l) = l else { continue };
        if e_magnet(&l) {
            magnet.get_or_insert(l);
        } else if arquivo.is_none()
            && let Ok(u) = base.join(&l)
            && matches!(u.scheme(), "http" | "https")
            // Num RSS, o link costuma ser a página do torrent, e não o arquivo.
            && (com_certeza || u.path().to_ascii_lowercase().ends_with(".torrent"))
        {
            arquivo = Some(u);
        }
    }
    let magnet = magnet.filter(|m| e_magnet(m) && magnet_hash(m).is_some());
    let hash = hash.or_else(|| magnet.as_deref().and_then(magnet_hash)).map(|h| h.to_ascii_lowercase());
    let da_fonte = arquivo.as_ref().is_some_and(|u| mesmo_servidor(u, base));
    let link = magnet
        .or(arquivo.map(String::from))
        .or_else(|| hash.as_ref().map(|h| format!("magnet:?xt=urn:btih:{h}")))?;

    let numero = |attr_nome: &str, tag: &str| {
        attr(attr_nome).or_else(|| texto(item, tag)).and_then(|v| v.parse::<u32>().ok())
    };
    let seeds = numero("seeders", "seeders");
    // No Torznab, "peers" conta seeds e leechers juntos.
    let pares = numero("leechers", "leechers")
        .or_else(|| attr("peers").and_then(|v| v.parse::<u32>().ok()).map(|p| p.saturating_sub(seeds.unwrap_or(0))));
    let tamanho = texto(item, "size")
        .or_else(|| attr("size"))
        .or_else(|| texto(item, "contentLength"))
        .and_then(|t| ler_tamanho(&t))
        .or_else(|| {
            // Num RSS, o tamanho do anexo pode ser o do próprio .torrent; no Torznab é o do conteúdo.
            anexo
                .filter(|_| fonte.tipo == Tipo::Torznab)
                .and_then(|n| n.attribute("length"))
                .and_then(ler_tamanho)
        });

    Some(Resultado {
        titulo,
        fonte: fonte.nome.clone(),
        tamanho,
        seeds,
        pares,
        data: texto(item, "pubDate").or_else(|| texto(item, "published")).and_then(|d| ler_data(&d)),
        link,
        hash,
        da_fonte,
    })
}

/// Sem diferenciar maiúsculas: cada site escreve de um jeito (`infoHash`, `infohash`).
fn filho<'a, 'i>(n: Node<'a, 'i>, nome: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| c.tag_name().name().eq_ignore_ascii_case(nome))
}

fn texto(n: Node, nome: &str) -> Option<String> {
    filho(n, nome).and_then(|c| c.text()).map(limpar).filter(|t| !t.is_empty())
}

/// Uma linha só, sem caracteres de controle: o texto vem de fora e vai para a tela.
fn limpar(t: &str) -> String {
    t.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// "1500", "1.4 GiB" ou "700 MB", em bytes. Zero quer dizer que a fonte não sabe.
fn ler_tamanho(t: &str) -> Option<u64> {
    let t = t.trim();
    let fim = t.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(t.len());
    let n: f64 = t[..fim].parse().ok()?;
    let vezes = match t[fim..].trim().to_ascii_lowercase().as_str() {
        "" | "b" | "bytes" => 1.0,
        "kb" | "kib" => 1024.0,
        "mb" | "mib" => 1024f64.powi(2),
        "gb" | "gib" => 1024f64.powi(3),
        "tb" | "tib" => 1024f64.powi(4),
        _ => return None,
    };
    Some((n * vezes) as u64).filter(|n| *n > 0)
}

/// "Tue, 22 Dec 2026 10:00:00 +0000", "Dec 22, 2026" ou "2026-12-22T10:00:00Z" viram "22/12/2026".
fn ler_data(t: &str) -> Option<String> {
    const MESES: [&str; 12] =
        ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let (dia, mes, ano) = if let Some(iso) = t.get(..10).filter(|d| d.as_bytes()[4] == b'-') {
        let mut p = iso.split('-').map(|n| n.parse::<u32>().ok());
        let (ano, mes, dia) = (p.next()??, p.next()??, p.next()??);
        (dia, mes, ano)
    } else {
        let mut p = t.split([',', ' ']).filter(|p| !p.is_empty()).skip_while(|p| {
            let p = p.to_ascii_lowercase();
            p.parse::<u32>().is_err() && !MESES.iter().any(|m| p.starts_with(m))
        });
        let (a, b) = (p.next()?, p.next()?);
        // O mês vem antes ou depois do dia.
        let (dia, mes) = if let Ok(dia) = a.parse() { (dia, b) } else { (b.parse().ok()?, a) };
        let mes = mes.to_ascii_lowercase();
        let mes = MESES.iter().position(|m| mes.starts_with(m))? as u32 + 1;
        (dia, mes, p.next()?.parse().ok()?)
    };
    Some(format!("{dia:02}/{mes:02}/{ano}"))
}

#[cfg(test)]
pub mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    const H1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// Um Jackett de mentira: exige a chave "segredo" e imita as respostas de verdade.
    pub async fn servidor() -> String {
        let l = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let b = base.clone();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let base = b.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0; 8192];
                    let n = s.read(&mut buf).await.unwrap();
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let caminho = req.split(' ').nth(1).unwrap_or("/");
                    let (status, extra, corpo) = responder(caminho, &base);
                    let _ = s
                        .write_all(
                            format!(
                                "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{corpo}",
                                corpo.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        base
    }

    fn responder(caminho: &str, base: &str) -> (&'static str, String, String) {
        let u = Url::parse(base).unwrap().join(caminho).unwrap();
        let q: HashMap<String, String> = u.query_pairs().into_owned().collect();
        let ok = "200 OK";
        match u.path() {
            "/1/api" if q.get("apikey").map(String::as_str) != Some("segredo") => {
                (ok, String::new(), r#"<?xml version="1.0"?><error code="100" description="Invalid API Key"/>"#.into())
            }
            "/1/api" if q["t"] == "caps" => {
                (ok, String::new(), r#"<caps><server title="Jackett"/></caps>"#.into())
            }
            "/1/api" => (ok, String::new(), torznab_xml(base, &q["q"])),
            "/dl/magnet" => ("302 Found", format!("Location: magnet:?xt=urn:btih:{H1}&dn=x\r\n"), String::new()),
            "/dl/arquivo" => ("302 Found", "Location: /final.torrent\r\n".into(), String::new()),
            "/dl/fora" => ("302 Found", "Location: http://outro.exemplo/x.torrent\r\n".into(), String::new()),
            "/final.torrent" => (ok, String::new(), "d4:infoe".into()),
            "/rss" => (ok, String::new(), RSS.into()),
            // Como o Academic Torrents: <infohash> em minúsculas e o link é a página do torrent.
            "/academico" => (ok, String::new(), format!("<rss><channel><title>AT</title><item><title>enwiki</title><infohash>{H1}</infohash><guid>https://x.org/details/{H1}</guid><link>https://x.org/details/{H1}</link><size>27131096080</size></item></channel></rss>")),
            "/archive" if q["q"].starts_with("(title:debian OR creator:debian) AND (title:not OR creator:not) AND format:") => {
                (ok, String::new(), ARCHIVE.into())
            }
            "/archive" => (ok, String::new(), r#"{"error":"consulta"}"#.into()),
            "/lt" if u.query() == Some("q=debian+13") => (ok, String::new(), LINUXTRACKER.into()),
            "/lt" if u.query() == Some("q=debian+13&page=2") => {
                (ok, String::new(), LINUXTRACKER.replace("3b7cdf4b", "aaaaaaaa").replace("13.4.0", "13.3.0"))
            }
            "/lt" => (ok, String::new(), "<html><p>Nada encontrado</p></html>".into()),
            "/noticias" => (ok, String::new(), "<rss><channel><item><title>Oi</title><link>http://x/y</link></item></channel></rss>".into()),
            _ => ("404 Not Found", String::new(), "<html>nada".into()),
        }
    }

    fn torznab_xml(base: &str, q: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel><title>Jackett</title>
<item><title>{q} A &amp; B</title><guid>{base}/pagina</guid><link>{base}/dl/magnet?jackett_apikey=segredo&amp;path=1</link>
<size>1500</size><pubDate>Tue, 22 Dec 2026 10:00:00 +0000</pubDate>
<enclosure url="{base}/dl/magnet?jackett_apikey=segredo&amp;path=1" length="1500" type="application/x-bittorrent"/>
<torznab:attr name="seeders" value="3"/><torznab:attr name="peers" value="10"/></item>
<item><title>{q} C</title><link>http://outro.exemplo/c.torrent</link><torznab:attr name="seeders" value="50"/></item>
<item><title>{q} D</title><torznab:attr name="infohash" value="{H1}"/></item>
<item><title>sem link</title></item>
</channel></rss>"#
        )
    }

    const RSS: &str = r#"<rss version="2.0" xmlns:nyaa="http://x/ns"><channel><title>Distros</title>
<item><title>Debian 13 netinst</title><link>/debian.torrent</link><nyaa:size>1.5 GiB</nyaa:size><nyaa:seeders>7</nyaa:seeders></item>
<item><title>Fedora 44</title><link>https://exemplo.org/fedora.torrent</link></item>
</channel></rss>"#;

    // Resposta real do site, com menos itens; o segundo sem título e sem hash.
    const ARCHIVE: &str = r#"{"responseHeader":{"status":0},"response":{"numFound":2,"start":0,"docs":[
{"btih":"b0db278be3dd1ed38794d809a75158cbf479c0b0","identifier":"debian-12-arm64-utm","item_size":2734892455,"publicdate":"2023-10-21T05:40:13Z","title":"Debian 12 (arm64) for UTM"},
{"identifier":"outro_item"}]}}"#;

    // Montada com os seletores do Jackett (a.torrent-name, td.seeds, td.leeches, tamanho na 4ª coluna).
    const LINUXTRACKER: &str = r#"<html><table class="torrent-table"><thead><tr><th>Torrent</th></tr></thead><tbody>
<tr><td><a class="torrent-name" href="/torrents/3b7cdf4b86f5cc771d99cab9709fddffde34cc04/">debian-13.4.0 &amp; <b>source</b></a></td>
<td><a href="/c/1">Debian</a></td><td class="muted-cell">Dec 24, 2026</td><td class="size"> 3.8 GB </td><td class="num seeds">2</td><td class='leeches'>1</td><td>0</td></tr>
<tr><td><a href="/torrents/nao-e-hash/" class="torrent-name">estranho</a></td><td></td><td></td><td></td></tr>
</tbody></table></html>"#;

    async fn tudo(f: Fonte, termo: &str) -> Result<Vec<Resultado>, String> {
        let mut out = None;
        buscar(vec![f], termo.into(), Saida::Livre, |_, r| out = Some(r)).await;
        out.unwrap()
    }

    #[tokio::test]
    async fn cadastra_e_busca_em_torznab() {
        let base = servidor().await;
        // Como o Prowlarr mostra: sem "/api" e com a chave à parte.
        let f = testar("", &format!("{base}/1/"), "segredo", &Saida::Livre).await.unwrap();
        assert_eq!((f.nome.as_str(), f.tipo, f.url.as_str()), ("Jackett", Tipo::Torznab, format!("{base}/1/api").as_str()));
        // Endereço completo colado: a chave sai dele.
        let g = testar("Meu", &format!("{base}/1/api?t=search&apikey=segredo&q=x"), "", &Saida::Livre).await.unwrap();
        assert_eq!((g.url, g.chave.as_str()), (f.url.clone(), "segredo"));

        let r = tudo(f, "maçã & cia").await;
        // O "&" do termo quebraria o XML de teste se não chegasse como veio.
        assert!(r.is_err());
        let r = juntar(tudo(testar("J", &format!("{base}/1"), "segredo", &Saida::Livre).await.unwrap(), "maçã verde").await.unwrap());
        let titulos: Vec<_> = r.iter().map(|r| r.titulo.as_str()).collect();
        assert_eq!(titulos, ["maçã verde C", "maçã verde A & B", "maçã verde D"]);
        let a = &r[1];
        assert_eq!((a.tamanho, a.seeds, a.pares, a.data.as_deref()), (Some(1500), Some(3), Some(7), Some("22/12/2026")));
        // Do próprio servidor: baixa direto. De outro: pelo motor, que respeita a VPN.
        assert!(matches!(a.origem(), Source::DaFonte { .. }));
        assert!(matches!(r[0].origem(), Source::Url(_)));
        assert!(matches!(r[2].origem(), Source::Magnet(_)));
        assert!(!a.id().contains("segredo"));
    }

    #[tokio::test]
    async fn explica_o_que_deu_errado() {
        let base = servidor().await;
        let erro = |url: String, chave: &'static str| async move { testar("x", &url, chave, &Saida::Livre).await.unwrap_err() };
        assert!(erro(format!("{base}/1/api"), "errada").await.contains("chave"));
        assert!(erro(format!("{base}/nada"), "").await.contains("404"));
        assert!(erro(format!("{base}/noticias"), "").await.contains("não tem links de torrent"));
        assert!(erro("ftp://x/y".into(), "").await.contains("http://"));
        let e = erro("http://127.0.0.1:1/api?apikey=segredo".into(), "").await;
        assert!(e.contains("conectar") && !e.contains("segredo"));
    }

    #[tokio::test]
    async fn rss_filtra_pelo_texto() {
        let base = servidor().await;
        let f = testar("", &format!("{base}/rss"), "", &Saida::Livre).await.unwrap();
        assert_eq!((f.nome.as_str(), f.tipo), ("Distros", Tipo::Rss));
        let r = tudo(f.clone(), "NETINST debian").await.unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].seeds, r[0].tamanho), (Some(7), Some(1536 * 1024 * 1024)));
        assert!(tudo(f, "ubuntu").await.unwrap().is_empty());
        // Com {busca}, quem escolhe é o site.
        let f = testar("", &format!("{base}/rss?q={{busca}}"), "", &Saida::Livre).await.unwrap();
        assert_eq!(tudo(f, "ubuntu").await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn busca_no_internet_archive() {
        let url = format!("{}/archive", servidor().await);
        let f = Fonte { nome: "IA".into(), tipo: Tipo::InternetArchive, url, chave: String::new(), ativa: true };
        let r = tudo(f.clone(), "Debian: NOT \"").await.unwrap();
        assert_eq!((r[0].titulo.as_str(), r[0].tamanho), ("Debian 12 (arm64) for UTM", Some(2734892455)));
        assert_eq!((r[0].data.as_deref(), r[1].titulo.as_str()), (Some("21/10/2023"), "outro_item"));
        assert!(matches!(r[0].origem(), Source::Url(u)
            if u == "https://archive.org/download/debian-12-arm64-utm/debian-12-arm64-utm_archive.torrent"));
        assert!(tudo(f.clone(), "outra").await.is_err());
        assert!(tudo(f, "?!").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn busca_no_linuxtracker() {
        let url = format!("{}/lt", servidor().await);
        let f = Fonte { nome: "LT".into(), tipo: Tipo::LinuxTracker, url, chave: String::new(), ativa: true };
        let r = tudo(f.clone(), " debian 13 ").await.unwrap();
        assert_eq!((r.len(), r[1].titulo.as_str()), (2, "debian-13.3.0 & source"));
        assert_eq!((r[0].titulo.as_str(), r[0].seeds, r[0].pares), ("debian-13.4.0 & source", Some(2), Some(1)));
        assert_eq!(r[0].tamanho, ler_tamanho("3.8 GB"));
        assert_eq!(r[0].data.as_deref(), Some("24/12/2026"));
        assert!(matches!(r[0].origem(), Source::Url(u)
            if u == "https://linuxtracker.org/torrents/3b7cdf4b86f5cc771d99cab9709fddffde34cc04/download/"));
        assert!(tudo(f, "nada").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rss_so_com_o_hash() {
        let base = servidor().await;
        let f = testar("", &format!("{base}/academico"), "", &Saida::Livre).await.unwrap();
        let r = tudo(f, "enwiki").await.unwrap();
        assert_eq!(r[0].tamanho, Some(27131096080));
        assert!(matches!(r[0].origem(), Source::Magnet(m) if m.ends_with(H1)));
    }

    #[tokio::test]
    async fn segue_o_link_da_fonte() {
        let base = servidor().await;
        let ir = |c: &'static str| {
            let url = format!("{base}{c}");
            async move { abrir(&url, "t", &Saida::Livre).await }
        };
        assert!(matches!(ir("/dl/magnet").await, Ok(Source::Magnet(_))));
        assert!(matches!(ir("/dl/arquivo").await, Ok(Source::Bytes { bytes, .. }) if bytes == b"d4:infoe"));
        assert!(matches!(ir("/dl/fora").await, Ok(Source::Url(u)) if u == "http://outro.exemplo/x.torrent"));
        assert!(ir("/dl/sumiu").await.is_err());
    }

    #[test]
    fn junta_repetidos_e_ordena() {
        let r = |link: &str, hash: Option<&str>, seeds| Resultado {
            titulo: link.into(),
            fonte: "f".into(),
            tamanho: None,
            seeds,
            pares: None,
            data: None,
            link: link.into(),
            hash: hash.map(Into::into),
            da_fonte: false,
        };
        let j = juntar([r("a", Some("h"), Some(1)), r("b", None, None), r("c", Some("h"), Some(9)), r("d", None, Some(5))]);
        assert_eq!(j.iter().map(|r| r.titulo.as_str()).collect::<Vec<_>>(), ["c", "d", "b"]);
    }

    #[test]
    fn formatos_de_fora() {
        assert_eq!(com_termo("http://x/?q={busca}", "a&b ç"), "http://x/?q=a%26b%20%C3%A7");
        assert_eq!(ler_data("2026-12-02T10:00:00Z").as_deref(), Some("02/12/2026"));
        assert_eq!(ler_data("Tue, 22 Dec 2026 10:00:00 +0000").as_deref(), Some("22/12/2026"));
        assert_eq!(ler_data("Jan 5, 2026").as_deref(), Some("05/01/2026"));
        assert_eq!(ler_data("ontem"), None);
        assert_eq!(ler_data("éééééééé"), None);
        assert_eq!(ler_tamanho("0"), None);
        assert_eq!(ler_tamanho("700 MB"), Some(700 << 20));
        assert_eq!(nome_livre("a", &[]), "a");
    }
}
