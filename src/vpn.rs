//! Adaptadores de rede: qual deles é o da VPN e se ele está no ar.
//!
//! O Maré não conecta a VPN; isso é trabalho do app do provedor (ou do WireGuard/OpenVPN).
//! Aqui só se descobre o adaptador que ela cria, para o motor prender o tráfego nele.

use std::net::{IpAddr, Ipv4Addr};

use network_interface::{NetworkInterface, NetworkInterfaceConfig};

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Adaptador {
    pub nome: String,
    pub indice: u32,
    pub ip: Ipv4Addr,
}

impl Adaptador {
    /// Palpite pelo nome, só para mostrar os prováveis primeiro na lista.
    pub fn parece_vpn(&self) -> bool {
        const PISTAS: [&str; 16] = [
            "vpn", "wireguard", "nordlynx", "proton", "mullvad", "tailscale", "warp", "surfshark",
            "windscribe", "wintun", "openvpn", "tap-", "airvpn", "expressvpn", "wg", "tun",
        ];
        let nome = self.nome.to_lowercase();
        PISTAS.iter().any(|p| nome.contains(p))
    }
}

/// Adaptadores no ar agora, com os que parecem VPN primeiro.
pub fn listar() -> Vec<Adaptador> {
    let mut lista: Vec<_> = NetworkInterface::show()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|nic| {
            let ip = nic.addr.iter().find_map(|a| match a.ip() {
                IpAddr::V4(ip) if ip_utilizavel(ip) => Some(ip),
                _ => None,
            })?;
            Some(Adaptador { nome: nic.name, indice: nic.index, ip })
        })
        .collect();
    lista.sort_by_key(|a| (!a.parece_vpn(), a.nome.to_lowercase()));
    lista
}

pub fn encontrar(nome: &str) -> Option<Adaptador> {
    listar().into_iter().find(|a| a.nome == nome)
}

/// Um adaptador desconectado some da lista ou fica com um endereço 169.254.x.x.
fn ip_utilizavel(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignora_enderecos_sem_conexao() {
        assert!(ip_utilizavel(Ipv4Addr::new(10, 8, 0, 2)));
        assert!(!ip_utilizavel(Ipv4Addr::new(169, 254, 10, 1)));
        assert!(!ip_utilizavel(Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn reconhece_nomes_de_vpn() {
        let a = |nome: &str| Adaptador { nome: nome.into(), indice: 1, ip: Ipv4Addr::new(10, 0, 0, 2) };
        assert!(a("ProtonVPN").parece_vpn());
        assert!(a("NordLynx").parece_vpn());
        assert!(!a("Ethernet").parece_vpn());
        assert!(!a("Wi-Fi").parece_vpn());
    }
}
