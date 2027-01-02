# Dependências com ajuste local

Cópias do crates.io (licença Apache-2.0, veja [LICENSE-APACHE](LICENSE-APACHE)), usadas no
lugar das originais por `[patch.crates-io]` no `Cargo.toml` da raiz.

O `librqbit` sabe prender todo o tráfego a um adaptador de rede (`bind_device_name`), mas só
no Linux e no macOS. No Windows a opção devolve erro. O Maré precisa dela para a VPN. Ele também
não baixa direto de sites (webseed), e os torrents do Internet Archive dependem disso.

| Pacote | Versão | O que mudou |
| --- | --- | --- |
| `librqbit-dualstack-sockets` | 0.7.0 | `BindDevice` funciona no Windows: usa o IPv4 do adaptador e `IP_UNICAST_IF`. IPv6 é recusado em vez de sair por fora. `BindDevice` pode levar um resolvedor de nomes próprio (`HostResolver`), porque o DNS do sistema não respeita o adaptador. Arquivos: `bind_device.rs`, `socket.rs`, `connect.rs` e testes |
| `librqbit` | 9.1.0 | No Windows, as consultas HTTP aos trackers também saem pelo IPv4 do adaptador (`session.rs`). Opção `bind_device_resolver` para resolver nomes por dentro do adaptador, e sem o proxy do sistema quando há adaptador. Sem os exemplos e a interface web. Baixa também dos sites que o torrent indica em `url-list` (webseed, BEP 19), pelo mesmo cliente HTTP dos trackers: `torrent_state/live/webseed.rs`, mais as ligações em `live/mod.rs` e `torrent_state/mod.rs`, marcadas com "Maré". Esses sites não levam à rede local, nem por redirecionamento ou DNS. Os trackers HTTP usam o mesmo cliente e a mesma regra (`session.rs`), e a troca de pares não leva endereços da rede local para fora dela (`live/mod.rs`). Só aceita nomes de arquivo válidos no Windows e confere tamanhos e número de arquivos (`torrent_state/mod.rs`), limita o tamanho do `.torrent` baixado por link (`session.rs`) e marca os arquivos novos como vindos da internet (`storage/filesystem/fs.rs`) |
| `librqbit-dht` | 9.1.0 | Os endereços iniciais da DHT são resolvidos pelo `HostResolver` do adaptador (`dht.rs`). Sem o exemplo |
| `librqbit-tracker-comms` | 9.1.0 | Os trackers UDP são resolvidos pelo `HostResolver` do adaptador (`tracker_comms.rs`, `tracker_comms_udp.rs`). A resposta dos trackers HTTP tem limite de tamanho |

Quando o projeto original tiver suporte ao Windows, dá para apagar esta pasta e o
`[patch.crates-io]`.

Para atualizar o `librqbit`, copie a versão nova por cima e reaplique as mudanças. O
histórico do Git tem as cópias originais num commit e as mudanças no seguinte.
