//! Sites que o Maré consulta direto, sem Jackett. Só entram sites de conteúdo de distribuição
//! livre que não proíbem, no `robots.txt`, a consulta por programas.

use reqwest::Url;
use serde_json::Value;

use super::{Resultado, Tipo, ler_data, ler_tamanho, limpar};

pub struct Site {
    pub tipo: Tipo,
    pub nome: &'static str,
    pub descricao: &'static str,
    pub url: &'static str,
    /// Quantas páginas ler no máximo; a página N é pedida com `&page=N`.
    pub paginas: u8,
    /// Endereço da consulta. `None` se o texto não tem nada que dê para buscar.
    pub montar: fn(&Url, &str) -> Option<Url>,
    pub ler: fn(&str, &str) -> Result<Vec<Resultado>, String>,
}

pub const SITES: [Site; 2] = [
    Site {
        tipo: Tipo::InternetArchive,
        nome: "Internet Archive",
        descricao: "Livros, filmes, shows e programas antigos",
        url: "https://archive.org/advancedsearch.php",
        paginas: 1,
        montar: url_archive,
        ler: ler_archive,
    },
    Site {
        tipo: Tipo::LinuxTracker,
        nome: "LinuxTracker",
        descricao: "Distribuições Linux",
        url: "https://linuxtracker.org/torrents/",
        paginas: 4,
        montar: url_linuxtracker,
        ler: ler_linuxtracker,
    },
];

/// O endereço principal do site. Um subdomínio, como o do RSS do LinuxTracker, é outra coisa.
pub fn pelo_servidor(servidor: &str) -> Option<&'static Site> {
    let servidor = servidor.strip_prefix("www.").unwrap_or(servidor);
    SITES.iter().find(|s| Url::parse(s.url).is_ok_and(|u| u.host_str() == Some(servidor)))
}

// ---------------------------------------------------------------- Internet Archive

const MAX_ARCHIVE: &str = "100";

/// Cada palavra precisa estar no título ou no autor. A busca no texto completo traz itens que
/// só citam a palavra em algum canto. `None` se não sobrou nenhuma palavra.
fn url_archive(base: &Url, termo: &str) -> Option<Url> {
    // Só letras e números, em minúsculas: o resto (e AND, OR, NOT) tem significado na consulta.
    let palavras: Vec<String> = termo
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|p| !p.is_empty())
        .take(12)
        .map(|p| format!("(title:{p} OR creator:{p})"))
        .collect();
    if palavras.is_empty() {
        return None;
    }
    let consulta = format!(
        "{} AND format:\"Archive BitTorrent\" AND NOT access-restricted-item:true",
        palavras.join(" AND ")
    );
    let mut u = base.clone();
    u.query_pairs_mut().extend_pairs([
        ("q", consulta.as_str()),
        ("fl[]", "identifier,title,btih,item_size,publicdate"),
        ("sort[]", "downloads desc"),
        ("rows", MAX_ARCHIVE),
        ("output", "json"),
    ]);
    Some(u)
}

fn ler_archive(json: &str, fonte: &str) -> Result<Vec<Resultado>, String> {
    let v: Value = serde_json::from_str(json).map_err(|_| "O Internet Archive não respondeu como esperado.")?;
    let docs = v["response"]["docs"].as_array().ok_or("O Internet Archive não aceitou a busca.")?;
    Ok(docs
        .iter()
        .filter_map(|d| {
            let id = d["identifier"].as_str()?;
            let mut link = Url::parse("https://archive.org/download").unwrap();
            link.path_segments_mut().unwrap().extend([id, &format!("{id}_archive.torrent")]);
            Some(Resultado {
                titulo: d["title"].as_str().map(limpar).filter(|t| !t.is_empty()).unwrap_or_else(|| id.into()),
                fonte: fonte.to_string(),
                tamanho: d["item_size"].as_u64(),
                seeds: None,
                pares: None,
                data: d["publicdate"].as_str().and_then(ler_data),
                link: link.into(),
                hash: d["btih"].as_str().map(str::to_ascii_lowercase),
                // Não é servidor local: o motor baixa o .torrent, pela VPN se ela for exigida.
                da_fonte: false,
            })
        })
        .collect())
}

// ---------------------------------------------------------------- LinuxTracker

fn url_linuxtracker(base: &Url, termo: &str) -> Option<Url> {
    let termo = termo.trim();
    if termo.is_empty() {
        return None;
    }
    let mut u = base.clone();
    u.query_pairs_mut().append_pair("q", termo);
    Some(u)
}

/// O site não tem API: lê a tabela da página, com uma linha por torrent.
fn ler_linuxtracker(html: &str, fonte: &str) -> Result<Vec<Resultado>, String> {
    if !html.to_ascii_lowercase().contains("<html") {
        return Err("O LinuxTracker não respondeu como esperado.".into());
    }
    Ok(html
        .split("<tr")
        .skip(1)
        .filter_map(|linha| {
            let nome = linha.split("<a").skip(1).find(|a| tem_classe(a, "torrent-name"))?;
            let hash = atributo(nome, "href")?
                .split('/')
                .find(|p| p.len() == 40 && p.bytes().all(|b| b.is_ascii_hexdigit()))?
                .to_ascii_lowercase();
            let colunas: Vec<&str> = linha.split("<td").skip(1).collect();
            let numero = |classe: &str| {
                colunas.iter().find(|c| tem_classe(c, classe)).and_then(|c| conteudo(c, "</td").parse().ok())
            };
            Some(Resultado {
                titulo: conteudo(nome, "</a"),
                fonte: fonte.to_string(),
                tamanho: colunas.get(3).and_then(|c| ler_tamanho(&conteudo(c, "</td"))),
                seeds: numero("seeds"),
                pares: numero("leeches"),
                data: colunas.iter().filter(|c| tem_classe(c, "muted-cell")).find_map(|c| ler_data(&conteudo(c, "</td"))),
                // O magnet do site não traz o tracker; o .torrent traz.
                link: format!("https://linuxtracker.org/torrents/{hash}/download/"),
                hash: Some(hash),
                da_fonte: false,
            })
        })
        .filter(|r| !r.titulo.is_empty())
        .collect())
}

/// Valor de um atributo da etiqueta em que `t` começa (já sem o `<nome`).
fn atributo<'a>(t: &'a str, nome: &str) -> Option<&'a str> {
    let etiqueta = &t[..t.find('>')?];
    let valor = etiqueta.split_once(&format!(" {nome}="))?.1;
    let aspas = valor.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    valor[1..].split(aspas).next()
}

fn tem_classe(t: &str, classe: &str) -> bool {
    atributo(t, "class").is_some_and(|c| c.split_whitespace().any(|c| c == classe))
}

/// Texto da etiqueta em que `t` começa, até `fim`, sem as etiquetas de dentro.
fn conteudo(t: &str, fim: &str) -> String {
    let dentro = t.split_once('>').map_or("", |(_, r)| r).split(fim).next().unwrap_or_default();
    let mut texto = String::new();
    for (i, parte) in dentro.split('<').enumerate() {
        texto.push_str(if i == 0 { parte } else { parte.split_once('>').map_or("", |(_, r)| r) });
    }
    for (de, para) in [("&nbsp;", " "), ("&quot;", "\""), ("&#39;", "'"), ("&#x27;", "'"), ("&lt;", "<"), ("&gt;", ">"), ("&amp;", "&")] {
        texto = texto.replace(de, para);
    }
    limpar(&texto)
}
