# Dependências com ajuste local

Cópias do crates.io (licença Apache-2.0, veja [LICENSE-APACHE](LICENSE-APACHE)), usadas no
lugar das originais por `[patch.crates-io]` no `Cargo.toml` da raiz.

O `librqbit` sabe prender todo o tráfego a um adaptador de rede (`bind_device_name`), mas só
no Linux e no macOS. No Windows a opção devolve erro. O Maré precisa dela para a VPN. Ele também
não baixa direto de sites (webseed), e os torrents do Internet Archive dependem disso.

| Pacote | Versão | O que mudou |
| --- | --- | --- |
| `librqbit-dualstack-sockets` | 0.7.0 | `BindDevice` funciona no Windows: usa o IPv4 do adaptador e `IP_UNICAST_IF`. IPv6 é recusado em vez de sair por fora. Arquivos: `bind_device.rs`, `socket.rs`, `connect.rs` e testes |
| `librqbit` | 9.1.0 | No Windows, as consultas HTTP aos trackers também saem pelo IPv4 do adaptador (`session.rs`). Sem os exemplos e a interface web. Baixa também dos sites que o torrent indica em `url-list` (webseed, BEP 19), pelo mesmo cliente HTTP dos trackers: `torrent_state/live/webseed.rs`, mais as ligações em `live/mod.rs` e `torrent_state/mod.rs`, marcadas com "Maré" |

Quando o projeto original tiver suporte ao Windows, dá para apagar esta pasta e o
`[patch.crates-io]`.

Para atualizar o `librqbit`, copie a versão nova por cima e reaplique as mudanças. O
histórico do Git tem as cópias originais num commit e as mudanças no seguinte.
