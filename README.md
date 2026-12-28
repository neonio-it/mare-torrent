# Maré

Cliente de torrent leve para Windows, todo em Rust e open source.

Mantido por **Jhonatan Vicentini** ([@JhonatanVicentini](https://github.com/JhonatanVicentini)).

- Motor: [`librqbit`](https://crates.io/crates/librqbit) (DHT, magnet, retomada, escolha de arquivos)
- Janela: [`egui`/`eframe`](https://crates.io/crates/eframe) com OpenGL (`glow`)
- Um único `Mare.exe` (~17 MB), que se instala e se atualiza sozinho

## O que ele faz

- Adicionar por link magnet, link `https://…/arquivo.torrent`, arquivo `.torrent`,
  arrastando o arquivo para a janela ou colando com **Ctrl+V**
- Percebe um magnet copiado quando você volta para a janela e oferece adicionar
- Antes de baixar, mostra a lista de arquivos para marcar só o que quiser e escolher a pasta
- Lista com progresso, velocidade, tempo restante, pares e seeds
- Pausar, retomar, abrir a pasta (duplo clique no cartão também abre), remover com ou sem apagar os arquivos
- Menu do botão direito em cada download
- Busca de torrents nas fontes que você cadastrar (Internet Archive, LinuxTracker, RSS, Jackett ou Prowlarr)
- Filtros (baixando, semeando, concluídos, pausados, com erro) e busca por nome
- Baixa direto do site quando o torrent permite (webseed), como nos do Internet Archive
- Limite de velocidade de download e upload
- VPN obrigatória (opcional): torrents, busca e atualização só usam o adaptador da VPN e param se ela cair
- Aviso do Windows quando um download termina
- Tema escuro, claro ou igual ao Windows
- Assistentes de IA, como o Claude, podem controlar o app por MCP (desligado de fábrica)
- Instalado, abre com o Windows, continua rodando com a janela fechada e se atualiza sozinho
- Ao reabrir, tudo continua de onde parou

Use o Maré para baixar o que você tem direito de baixar: distribuições Linux, conteúdo
em domínio público ou com licença livre, seus próprios arquivos.

## Buscar torrents

O Maré começa sem fontes: ele procura só onde você mandar. Em **Buscar torrents → Fontes**,
cole o endereço, clique em **Adicionar fonte** e o Maré confere se ela responde e descobre o tipo.

| Fonte | O que colar |
| --- | --- |
| [Internet Archive](https://archive.org) | Nada: clique em **+ Internet Archive**. A busca é direta, por título e autor |
| [LinuxTracker](https://linuxtracker.org) | Nada: clique em **+ LinuxTracker** |
| [Jackett](https://github.com/Jackett/Jackett) | O link de **Copy Torznab Feed** e a **API Key** |
| [Prowlarr](https://github.com/Prowlarr/Prowlarr) | O **Torznab Url** do indexador e a chave de Settings → General |
| RSS com torrents | O endereço do RSS. O Maré filtra as novidades pelo texto buscado |
| RSS que aceita pesquisa | O endereço com `{busca}` no lugar do texto: `https://site/rss?q={busca}` |

A busca consulta todas as fontes ligadas ao mesmo tempo, junta os repetidos e mostra primeiro o que
tem mais seeds. As chaves ficam em `%APPDATA%\Mare\config.json`, sem criptografia.

## Usar com VPN

O Maré não traz uma VPN: ele usa a que você já tem (WireGuard, OpenVPN ou o app do provedor).

1. Conecte a VPN.
2. Em **Configurações → VPN**, escolha o adaptador dela.

A partir daí, tudo que o Maré manda para a internet sai só por esse adaptador: conexões com os pares,
DHT, trackers, download direto de sites, busca, atualização e a resolução de nomes (DNS). Se a VPN
cair, o motor para, e volta sozinho quando ela reconectar. Se ela já estiver desligada quando o Maré
abrir, nada sai até ela conectar.

- Sem VPN escolhida, o rodapé avisa **Sem VPN**; clicar nele abre a escolha da VPN.
- O rodapé mostra se a VPN esconde mesmo o seu IP. Para isso o Maré pergunta o IP à Cloudflare, por
  dentro da VPN, a cada 10 minutos, e à Amazon, pela rede normal, ao conectar ou se o IP da VPN mudar.
- Os nomes são resolvidos por DNS sobre HTTPS (Cloudflare e, se ela falhar, Google), por dentro da
  VPN. O DNS do Windows não é usado.
- Só fontes de busca neste computador ou na rede local, como o Jackett, são consultadas fora da VPN.
  O próprio Jackett consulta os sites pela rede dele, e o Maré não controla isso.
- Usa só IPv4 e desliga o UPnP e a busca de pares na rede local.
- A identidade na DHT é sorteada a cada conexão, e a porta também, se você não tiver trocado a 6891.
- Para receber conexões de fora ao semear, a VPN precisa oferecer redirecionamento de porta. Escolha
  em **Configurações → Rede** a porta que ela der.

O que o Maré não resolve: o serviço de VPN sabe o seu IP real; quem viu você num torrent sem VPN pode
reconhecer o mesmo torrent depois, com ela; e a lista de torrents fica neste computador sem criptografia.

## Baixar

As versões prontas ficam em [Releases](https://github.com/neonio-it/mare-torrent/releases).

### Instalar

Abra o `Mare.exe` baixado e clique em **Configurações → Instalar neste computador**, ou rode
`Mare.exe --instalar`. Não pede administrador. O Maré:

- fica em `%LOCALAPPDATA%\Programs\Mare\Mare.exe`, sempre nesse caminho, com atalho no menu Iniciar;
- abre junto com o Windows, sem mostrar a janela;
- continua rodando quando você fecha a janela, no ícone perto do relógio (botão direito → **Sair** encerra);
- usa a mesma `%APPDATA%\Mare` de antes: torrents, fontes e configurações continuam.

Na primeira abertura o firewall do Windows pergunta uma vez se o Maré pode usar a rede. Para
desinstalar, use Configurações do Windows → Aplicativos instalados. Seus dados e downloads ficam.

### Atualização automática

Só o Maré instalado se atualiza. A cada 6 horas ele pergunta ao GitHub qual é a última versão,
baixa o `Mare.exe`, confere o SHA-256 informado pelo GitHub e testa se ele abre. A troca acontece
com a janela fechada; com ela aberta, aparece o botão **Atualizar agora**. Os torrents param por
alguns segundos e continuam de onde estavam. Dá para desligar em Configurações → Programa.

Com uma VPN escolhida no Maré, essa consulta e o download saem por ela, e esperam se ela não tiver internet.

### Publicar uma versão

Aumente `version` no `Cargo.toml` (e no `Cargo.lock`, com um `cargo check`) e faça o merge na main.
O GitHub Actions testa, compila e publica a Release, e os Marés instalados a pegam em até 6 horas.
Esse executável não é assinado; veja [Smart App Control](#smart-app-control).

## Controlar por um assistente (MCP)

O Maré tem um servidor [MCP](https://modelcontextprotocol.io), para pedir coisas como "adiciona
esse magnet pausado" ou "o que está baixando?" a um assistente que rode no mesmo computador.

1. Em **Configurações → Assistentes de IA (MCP)**, marque a opção e clique em
   **Copiar configuração do MCP**.
2. Cole no assistente. No Claude Desktop: Configurações → Desenvolvedor → Editar configuração.
   Se o arquivo já tiver `mcpServers`, acrescente só a parte `"mare"`. No Claude Code:
   `claude mcp add mare -- "C:\caminho\Mare.exe" --mcp`
3. Reinicie o assistente e deixe o Maré aberto.

| Ferramenta | O que faz |
| --- | --- |
| `listar_torrents` | Lista com situação, progresso e velocidade, mais o resumo geral |
| `ver_arquivos` | Mostra os arquivos de um torrent sem baixar |
| `adicionar_torrent` | Adiciona por magnet, link, info-hash ou arquivo `.torrent`, na pasta padrão |
| `pausar_torrent` | Pausa |
| `retomar_torrent` | Retoma; se já terminou, volta a semear |
| `remover_da_lista` | Tira da lista e mantém os arquivos |
| `definir_limites` | Muda os limites de velocidade |
| `buscar_torrents` | Busca nas fontes cadastradas; o resultado serve para `adicionar_torrent` |
| `listar_fontes` | Mostra as fontes, sem as chaves |
| `adicionar_fonte` | Confere e cadastra uma fonte |
| `remover_fonte` | Tira uma fonte |

O assistente não apaga nem sobrescreve arquivos e não escolhe outra pasta. O `Mare.exe --mcp` que ele
inicia só repassa os pedidos para o Maré aberto, por uma conexão que não sai do computador
(`127.0.0.1`) e exige uma senha nova a cada abertura, guardada em `%APPDATA%\Mare\mcp.json`.

## Compilar

Precisa do [Rust](https://rustup.rs) (versão estável) com o toolchain MSVC.

```powershell
cargo build --release
```

O executável sai em `target\release\mare.exe`.

### Compilar e assinar

```powershell
.\scripts\compilar-e-assinar.ps1
```

Compila, copia para `dist\Mare.exe` e assina com o certificado da Certum. Veja
[docs/ASSINATURA.md](docs/ASSINATURA.md).

### Smart App Control

Com o Smart App Control do Windows ligado, programas sem assinatura digital que o Windows
não conhece são bloqueados ("Uma política de Controle de Aplicativo bloqueou este
arquivo"). As versões publicadas automaticamente em Releases ainda não são assinadas, então
com ele ligado o Maré não abre. O script acima gera um executável assinado.

## Onde ficam os dados

- Configurações: `%APPDATA%\Mare\config.json`
- Lista de torrents e progresso salvo: `%APPDATA%\Mare\sessao\`

Para começar do zero, feche o app e apague a pasta `%APPDATA%\Mare`.

A variável de ambiente `MARE_DATA_DIR` troca essa pasta (útil para testar ou usar o app
de forma portátil, num pendrive).

## Código

| Arquivo | O que tem |
| --- | --- |
| `src/main.rs` | Opções da linha de comando e abertura da janela |
| `src/app.rs` | Toda a interface: barras, lista, diálogos, avisos |
| `src/app/tela_busca.rs` | Tela de busca e diálogo das fontes |
| `src/busca.rs` | Consulta as fontes (Torznab, RSS e sites diretos) e lê as respostas |
| `src/busca/sites.rs` | Sites que o Maré consulta direto |
| `src/engine.rs` | Ponte com o librqbit (runtime tokio, comandos, estado dos torrents) |
| `src/mcp.rs` | Servidor MCP (`mare --mcp`), iniciado pelo assistente |
| `src/controle.rs` | Recebe no app aberto os pedidos que vêm do MCP |
| `src/instalacao.rs` | Instala, troca de versão, registra no Windows e desinstala |
| `src/atualizacao.rs` | Procura, baixa e confere a versão nova |
| `src/instancia.rs` | Garante um Maré aberto por vez e passa pedidos para ele |
| `src/bandeja.rs` | Ícone perto do relógio |
| `src/icone.rs` | O ícone do Maré, desenhado em código |
| `src/rede.rs` | Por onde saem busca e atualização, DNS por dentro da VPN e conferência do IP |
| `src/vpn.rs` | Lista os adaptadores de rede e diz se o da VPN está no ar |
| `src/theme.rs` | Paleta de cores, estilo e fontes (Segoe UI) |
| `src/widgets.rs` | Peças visuais: barra de progresso, selos, botões, logotipo |
| `src/settings.rs` | Preferências salvas em JSON |
| `src/util.rs` | Formatação de tamanhos, velocidades e tempos |
| `vendor/` | Cópias do librqbit com um ajuste para a VPN no Windows ([detalhes](vendor/README.md)) |
| `scripts/compilar-e-assinar.ps1` | Compila e assina o executável |

## Licença e autoria

[MIT](LICENSE). Projeto criado e mantido por Jhonatan Vicentini
([@JhonatanVicentini](https://github.com/JhonatanVicentini)).
