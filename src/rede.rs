//! Por onde saem as conexões do Maré que não são de torrent (busca, atualização, conferência do
//! IP) e quem descobre o endereço dos sites quando a VPN é exigida.
//!
//! Com a VPN exigida, a regra é a mesma do motor: sai pelo adaptador dela ou não sai. O DNS do
//! Windows não serve, porque pode perguntar por fora da VPN; os nomes são resolvidos por
//! DNS sobre HTTPS, por dentro dela (`Dns`).

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use reqwest::{Client, ClientBuilder, Url, redirect::Policy};
use serde_json::Value;
use tokio::{sync::Semaphore, task::JoinSet};

use crate::vpn::{self, Adaptador};

pub const SEM_VPN: &str = "A VPN escolhida não está conectada. Conecte a VPN e tente de novo.";

// ---------------------------------------------------------------- saída

/// Por onde uma conexão nova deve sair agora.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Saida {
    /// Nenhuma VPN exigida.
    Livre,
    Vpn(Adaptador),
    /// A VPN exigida não está no ar.
    SemVpn,
}

impl Saida {
    pub fn atual(exigida: Option<&str>) -> Self {
        match exigida {
            None => Saida::Livre,
            Some(nome) => vpn::encontrar(nome).map_or(Saida::SemVpn, Saida::Vpn),
        }
    }

    /// Base de um cliente HTTP para a internet.
    pub fn internet(&self) -> Result<ClientBuilder, String> {
        match self {
            Saida::Livre => Ok(Client::builder()),
            Saida::Vpn(a) => Ok(preso(a).dns_resolver(Dns::novo(a).map_err(|e| e.to_string())?)),
            Saida::SemVpn => Err(SEM_VPN.into()),
        }
    }

    /// Base de um cliente HTTP para `destino`. O adaptador da VPN não alcança este computador nem
    /// a rede local, onde o Jackett costuma estar: esses vão direto, mas sem poder ser
    /// redirecionados para a internet.
    pub fn para(&self, destino: &Url) -> Result<ClientBuilder, String> {
        if *self == Saida::Livre || !local(destino) {
            return self.internet();
        }
        Ok(Client::builder().no_proxy().redirect(Policy::custom(|t| {
            if t.previous().len() >= 10 {
                t.error("redirecionamentos demais")
            } else if local(t.url()) {
                t.follow()
            } else {
                t.error("a fonte local mandou para a internet, fora da VPN")
            }
        })))
    }
}

/// Cliente preso ao adaptador. O proxy do Windows fica de fora: ele está em outra rede.
fn preso(a: &Adaptador) -> ClientBuilder {
    let b = Client::builder().no_proxy();
    #[cfg(windows)]
    return b.local_address(IpAddr::V4(a.ip));
    #[cfg(not(windows))]
    return b.interface(&a.nome);
}

/// Este computador ou a rede local, decidido só pelo endereço: resolver o nome já seria vazar.
fn local(u: &Url) -> bool {
    let Some(host) = u.host_str() else { return false };
    let host = host.trim_start_matches('[').trim_end_matches(']').trim_end_matches('.');
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            // 100.64.0.0/10 é a rede interna do Tailscale.
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || (a == 100 && b & 0xc0 == 64)
        }
        Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
        Err(_) => {
            !host.contains('.')
                || [".localhost", ".local", ".lan", ".internal", ".home.arpa"].iter().any(|s| host.ends_with(s))
        }
    }
}

// ---------------------------------------------------------------- DNS

struct Servidor {
    nome: &'static str,
    ip: Ipv4Addr,
    caminho: &'static str,
}

/// O segundo só é usado se o primeiro não responder.
const SERVIDORES: [Servidor; 2] = [
    Servidor { nome: "cloudflare-dns.com", ip: Ipv4Addr::new(1, 1, 1, 1), caminho: "/dns-query" },
    Servidor { nome: "dns.google", ip: Ipv4Addr::new(8, 8, 8, 8), caminho: "/resolve" },
];

/// Um torrent pergunta pelos mesmos trackers várias vezes.
const VALIDADE: Duration = Duration::from_secs(10 * 60);

type Guardados = Mutex<HashMap<String, (Instant, Vec<IpAddr>)>>;

/// Resolve nomes por DNS sobre HTTPS, preso ao adaptador da VPN. Só IPv4, como o resto do Maré
/// com VPN. Se não der, é erro: nunca pergunta ao Windows.
#[derive(Clone)]
pub struct Dns {
    http: Client,
    guardados: Arc<Guardados>,
    vagas: Arc<Semaphore>,
}

impl Dns {
    pub fn novo(a: &Adaptador) -> reqwest::Result<Self> {
        let mut b = preso(a).timeout(Duration::from_secs(6)).https_only(true).redirect(Policy::none());
        for s in &SERVIDORES {
            b = b.resolve(s.nome, SocketAddr::from((s.ip, 443)));
        }
        Ok(Self { http: b.build()?, guardados: Default::default(), vagas: Arc::new(Semaphore::new(8)) })
    }

    async fn resolver(&self, nome: &str) -> io::Result<Vec<IpAddr>> {
        let nome = nome.trim_end_matches('.').to_ascii_lowercase();
        let guardado = || {
            let g = self.guardados.lock().unwrap();
            g.get(&nome).filter(|(quando, _)| quando.elapsed() < VALIDADE).map(|(_, ips)| ips.clone())
        };
        if let Some(ips) = guardado() {
            return Ok(ips);
        }
        let _vaga = self.vagas.acquire().await.map_err(io::Error::other)?;
        // Outro pedido pode ter trazido a resposta enquanto este esperava.
        if let Some(ips) = guardado() {
            return Ok(ips);
        }
        let mut erro = String::new();
        for s in &SERVIDORES {
            match self.perguntar(s, &nome).await {
                Ok(ips) if ips.is_empty() => {
                    return Err(io::Error::new(io::ErrorKind::NotFound, format!("dns: {nome} não existe")));
                }
                Ok(ips) => {
                    self.guardados.lock().unwrap().insert(nome, (Instant::now(), ips.clone()));
                    return Ok(ips);
                }
                Err(e) => erro = e,
            }
        }
        Err(io::Error::other(format!("dns pela VPN não respondeu: {erro}")))
    }

    async fn perguntar(&self, s: &Servidor, nome: &str) -> Result<Vec<IpAddr>, String> {
        let mut url = Url::parse(&format!("https://{}{}", s.nome, s.caminho)).unwrap();
        url.query_pairs_mut().extend_pairs([("name", nome), ("type", "A")]);
        let r = self.http.get(url).header("Accept", "application/dns-json").send().await;
        let r = r.and_then(|r| r.error_for_status()).map_err(|e| e.to_string())?;
        ler_dns(&r.bytes().await.map_err(|e| e.to_string())?)
    }
}

/// Vazio quer dizer que o nome não existe ou não tem IPv4.
fn ler_dns(json: &[u8]) -> Result<Vec<IpAddr>, String> {
    let v: Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    match v["Status"].as_u64() {
        Some(0) => {}
        Some(3) => return Ok(Vec::new()),
        outro => return Err(format!("resposta de DNS com erro ({outro:?})")),
    }
    let respostas = v["Answer"].as_array().map(Vec::as_slice).unwrap_or_default();
    Ok(respostas
        .iter()
        .filter(|r| r["type"] == 1)
        .filter_map(|r| r["data"].as_str()?.parse::<Ipv4Addr>().ok())
        .map(IpAddr::V4)
        .collect())
}

/// Para o motor de torrent: trackers, DHT e download direto de sites.
impl librqbit::HostResolver for Dns {
    fn resolve(&self, host: String) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send>> {
        let dns = self.clone();
        Box::pin(async move { dns.resolver(&host).await })
    }
}

/// Para os clientes HTTP de `Saida`.
impl reqwest::dns::Resolve for Dns {
    fn resolve(&self, nome: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let dns = self.clone();
        Box::pin(async move {
            let ips = dns.resolver(nome.as_str()).await?;
            Ok(Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0))) as reqwest::dns::Addrs)
        })
    }
}

// ---------------------------------------------------------------- IP visível

/// O que a internet vê pela VPN escolhida.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpVisivel {
    Conferindo,
    /// Diferente do IP da rede normal.
    Escondido(Ipv4Addr),
    /// O mesmo da rede normal: o adaptador escolhido não esconde nada.
    Exposto(Ipv4Addr),
    /// A VPN tem internet, mas não deu para ver o IP da rede normal e comparar. É comum: muitas
    /// VPNs bloqueiam o que tenta sair por fora delas.
    SemComparacao(Ipv4Addr),
    /// O adaptador está no ar, mas não leva à internet.
    SemInternet,
}

/// Um serviço diferente para cada lado, para nenhum dos dois receber o IP real e o da VPN.
const VER_PELA_VPN: &str = "https://www.cloudflare.com/cdn-cgi/trace";
const VER_POR_FORA: &str = "https://checkip.amazonaws.com/";
const ESPERA_IP: Duration = Duration::from_secs(12);
const RECONFERIR: Duration = Duration::from_secs(10 * 60);

/// Confere o IP enquanto a VPN estiver no ar, chamando `mudou` a cada novidade.
pub async fn vigiar_ip(a: Adaptador, mudou: impl Fn(IpVisivel)) {
    let mut atual = IpVisivel::Conferindo;
    let mut espera = Duration::from_secs(15);
    loop {
        let pela_vpn = ip_pela_vpn(&a).await;
        let novo = match (pela_vpn, atual) {
            (None, _) => IpVisivel::SemInternet,
            // Mesmo IP de antes: não precisa perguntar de novo por fora da VPN.
            (Some(ip), IpVisivel::Escondido(i) | IpVisivel::Exposto(i) | IpVisivel::SemComparacao(i)) if i == ip => atual,
            (Some(ip), _) => comparar(ip, &ips_por_fora(&a).await),
        };
        if novo != atual {
            atual = novo;
            mudou(novo);
        }
        // A VPN pode ter acabado de subir: insiste antes, e cada vez menos.
        espera = if novo == IpVisivel::SemInternet { (espera * 2).min(RECONFERIR) } else { RECONFERIR };
        tokio::time::sleep(espera).await;
        if novo != IpVisivel::SemInternet {
            espera = Duration::from_secs(15);
        }
    }
}

fn comparar(pela_vpn: Ipv4Addr, por_fora: &[Ipv4Addr]) -> IpVisivel {
    if por_fora.contains(&pela_vpn) {
        IpVisivel::Exposto(pela_vpn)
    } else if por_fora.is_empty() {
        IpVisivel::SemComparacao(pela_vpn)
    } else {
        IpVisivel::Escondido(pela_vpn)
    }
}

async fn ip_pela_vpn(a: &Adaptador) -> Option<Ipv4Addr> {
    let cliente = Saida::Vpn(a.clone()).internet().ok()?;
    let texto = ler_texto(cliente, VER_PELA_VPN).await?;
    texto.lines().find_map(|l| l.strip_prefix("ip="))?.trim().parse().ok()
}

/// O IP de cada rede que não é a VPN. O DNS aqui é o do Windows: a consulta já é por fora.
async fn ips_por_fora(vpn: &Adaptador) -> Vec<Ipv4Addr> {
    let mut tarefas = JoinSet::new();
    for a in vpn::listar().into_iter().filter(|a| a.nome != vpn.nome && !a.parece_vpn()) {
        tarefas.spawn(async move { ler_texto(preso(&a), VER_POR_FORA).await?.trim().parse().ok() });
    }
    tarefas.join_all().await.into_iter().flatten().collect()
}

async fn ler_texto(cliente: ClientBuilder, url: &str) -> Option<String> {
    let r = cliente.timeout(ESPERA_IP).build().ok()?.get(url).send().await.ok()?;
    r.error_for_status().ok()?.text().await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separa_rede_local_de_internet() {
        let l = |u: &str| local(&Url::parse(u).unwrap());
        for u in [
            "http://localhost:9117/x", "http://127.0.0.1:9117", "http://192.168.0.5", "http://100.100.1.2",
            "http://[::1]:80", "http://[fd00::1]", "http://nas:9696", "http://casa.local", "http://pc.lan./x",
        ] {
            assert!(l(u), "{u}");
        }
        for u in [
            "https://archive.org", "http://8.8.8.8", "http://100.128.0.1", "http://localhost.exemplo.com",
            "http://192.168.0.1.exemplo.com", "http://[2001:db8::1]",
        ] {
            assert!(!l(u), "{u}");
        }
    }

    #[test]
    fn sem_a_vpn_so_a_rede_local_responde() {
        let s = Saida::atual(Some("nao-existe"));
        assert_eq!(s, Saida::SemVpn);
        assert_eq!(s.para(&Url::parse("https://archive.org").unwrap()).err().as_deref(), Some(SEM_VPN));
        assert!(s.internet().is_err());
        assert!(s.para(&Url::parse("http://localhost:9117").unwrap()).is_ok());
    }

    /// Um Jackett local não pode levar a busca para fora da VPN por um redirecionamento.
    #[tokio::test]
    async fn fonte_local_nao_redireciona_para_a_internet() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", l.local_addr().unwrap())).unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let _ = s.read(&mut [0; 2048]).await;
                let r = "HTTP/1.1 302 Found\r\nLocation: http://203.0.113.1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = s.write_all(r.as_bytes()).await;
            }
        });
        let e = Saida::SemVpn.para(&url).unwrap().build().unwrap().get(url).send().await.unwrap_err();
        assert!(e.is_redirect(), "{e:?}");
    }

    /// Preso a outro adaptador, nem o site nem a pergunta de DNS saem por onde não devem.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn preso_ao_adaptador_nao_alcanca_outra_interface() {
        let Some(a) = vpn::listar().into_iter().next() else { return };
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        let c = Saida::Vpn(a).internet().unwrap().timeout(Duration::from_secs(2)).build().unwrap();
        let (r, chegou) = tokio::join!(c.get(url).send(), tokio::time::timeout(Duration::from_secs(3), l.accept()));
        assert!(r.is_err() && chegou.is_err());
    }

    /// Usa a internet de verdade: `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore = "precisa de internet"]
    async fn dns_e_ip_pela_internet() {
        let a = vpn::listar().into_iter().find(|a| !a.parece_vpn()).unwrap();
        let dns = Dns::novo(&a).unwrap();
        for s in &SERVIDORES {
            assert!(!dns.perguntar(s, "archive.org").await.unwrap().is_empty(), "{}", s.nome);
            assert!(dns.perguntar(s, "nao-existe.invalid").await.unwrap().is_empty(), "{}", s.nome);
        }
        let c = Saida::Vpn(a.clone()).internet().unwrap().build().unwrap();
        assert!(c.get("https://archive.org/robots.txt").send().await.unwrap().status().is_success());
        // Os dois serviços concordam quando os dois saem pela mesma rede.
        let por_fora = ler_texto(preso(&a), VER_POR_FORA).await.unwrap();
        assert_eq!(ip_pela_vpn(&a).await.unwrap().to_string(), por_fora.trim());
    }

    #[test]
    fn le_a_resposta_do_dns() {
        let json = br#"{"Status":0,"Answer":[{"name":"a.b","type":5,"TTL":9,"data":"c.d."},{"name":"c.d","type":1,"TTL":9,"data":"192.0.2.7"}]}"#;
        assert_eq!(ler_dns(json).unwrap(), [IpAddr::from([192, 0, 2, 7])]);
        assert!(ler_dns(br#"{"Status":3}"#).unwrap().is_empty());
        assert!(ler_dns(br#"{"Status":2}"#).is_err());
        assert!(ler_dns(b"<html>").is_err());
    }

    #[test]
    fn compara_o_ip_da_vpn_com_o_da_rede() {
        let (vpn, casa) = (Ipv4Addr::new(203, 0, 113, 9), Ipv4Addr::new(198, 51, 100, 4));
        assert_eq!(comparar(vpn, &[casa]), IpVisivel::Escondido(vpn));
        assert_eq!(comparar(casa, &[casa]), IpVisivel::Exposto(casa));
        assert_eq!(comparar(vpn, &[]), IpVisivel::SemComparacao(vpn));
    }
}
