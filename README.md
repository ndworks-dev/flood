<div align="center">

<img src="ui/icon.png" alt="Flood" width="112" height="112">

# Flood

**Um gerenciador de downloads leve e direto para Windows: torrents e links.**

[![Build](https://github.com/ndworks-dev/flood/actions/workflows/release.yml/badge.svg)](https://github.com/ndworks-dev/flood/actions/workflows/release.yml)
![Plataforma](https://img.shields.io/badge/plataforma-Windows%20x64-0078d4)
![Status](https://img.shields.io/badge/status-beta-orange)
[![Licença](https://img.shields.io/badge/licen%C3%A7a-GPL--3.0-blue)](LICENSE)

**Baixa arquivos .torrent, links magnet e links http/https comuns, estes em
várias conexões ao mesmo tempo. Feito em Rust e Slint, sobre o
[librqbit](https://github.com/ikatson/rqbit).**

[Instalar](#instalar) · [Uso](#uso) · [Atualizações](#atualizações) · [Compilar](#compilar) ·
[Releases](https://github.com/ndworks-dev/flood/releases) · [Apoie](#apoie)

</div>

O Flood faz o básico de um gerenciador de downloads sem pesar: escolher a pasta
e os arquivos de cada torrent, baixar links comuns em várias conexões com pausa
e retomada, limitar a velocidade, oferecer os links que você copia e abrir
arquivos .torrent e links magnet direto do navegador ou do Explorer.

**Beta.** Windows 10 ou 11, x64. Não precisa de administrador. O app aparece em
português quando o Windows está em português e em inglês nos demais idiomas; dá
para fixar um dos dois em **Configurações**.

## Instalar

No PowerShell:

```powershell
irm https://ndworks.dev/flood/install.ps1 | iex
```

O script baixa a última release, confere o SHA-256, instala em
`%LOCALAPPDATA%\Programs\Flood`, cria um atalho no menu Iniciar, registra o app
em **Configurações > Aplicativos** e abre o Flood. O mesmo comando atualiza uma
instalação existente.

Para instalar uma versão específica ou desinstalar:

```powershell
& ([scriptblock]::Create((irm https://ndworks.dev/flood/install.ps1))) -Version 0.2.0
& ([scriptblock]::Create((irm https://ndworks.dev/flood/install.ps1))) -Uninstall
```

A desinstalação também pode ser feita por **Configurações > Aplicativos**. Ela
remove as associações de arquivo, mas mantém as configurações, a lista de
torrents e tudo o que foi baixado.

[![Baixar Flood](https://img.shields.io/badge/Baixar-Flood-2ba8c4?style=for-the-badge)](https://ndworks.dev/flood/download)

Prefere sem instalar? Baixe o `Flood-X.Y.Z-windows-x64.zip` da última release,
extraia e rode o `flood.exe`.

## Uso

### Adicionar downloads

- **Adicionar .torrent** abre um ou mais arquivos.
- **Link** aceita vários links de uma vez, um por linha: magnet ou http/https.
- Arrastar arquivos .torrent para a janela também adiciona.
- Ao copiar um link de arquivo (.zip, .exe, .iso, vídeo…) ou um magnet em
  qualquer lugar, o Flood mostra uma notificação do Windows; clicar nela baixa
  o link. Dá para desligar em **Configurações > Downloads**.

Com **Perguntar ao adicionar** ligado (o padrão), cada download abre um diálogo
para escolher a pasta de destino, os arquivos que serão baixados (nos torrents)
e se ele começa pausado. Desligado, o download começa na pasta padrão com todos
os arquivos.

### Links http/https

O Flood pergunta ao servidor o nome e o tamanho do arquivo antes de começar. Se
o link aponta para um .torrent, ele vira um torrent. Nos demais, o arquivo é
dividido em partes baixadas ao mesmo tempo, 4 conexões por padrão (de 1 a 32 em
**Configurações > Downloads**), e uma conexão que termina
antes pega metade do maior pedaço que falta. Enquanto baixa, o arquivo se chama
`nome.part` e ganha o nome certo quando termina.

Pausar, fechar o Flood ou perder a conexão não perde o que já veio: o download
continua de onde parou. Servidores que não aceitam continuar downloads usam uma
conexão só e recomeçam do zero ao retomar.

Clicar num torrent abre os detalhes: tamanho, peers, quanto foi baixado e
enviado, a razão de compartilhamento e a lista de arquivos, onde dá para marcar
e desmarcar arquivos a qualquer momento.

### Limites de velocidade

O ícone de velocímetro ao lado das velocidades, na barra lateral, mostra o
limite atual e abre um atalho para definir ou remover o limite. Os mesmos
limites ficam em **Configurações > Limites de velocidade**. Eles valem para
todos os downloads juntos.

### Abrir .torrent e magnet: com o Flood

Em **Configurações > Integração com o Windows**, **Associar ao Flood** faz o
Windows abrir arquivos .torrent e links magnet no Flood. Se outro app já estava
escolhido, o Windows pede para confirmar em **Apps padrão**, e o Flood abre essa
tela já na página dele. Com o Flood aberto, novos arquivos e links vão para a
mesma janela.

### Configurações

- **Pasta padrão** de downloads.
- **Minimizar para a bandeja** (ligado por padrão): ao minimizar, a janela sai
  da barra de tarefas e fica no ícone da bandeja, que tem **Abrir o Flood** e
  **Sair**. O Flood lembra o tamanho, a posição e o estado da janela, inclusive
  se ela estava na bandeja ao sair pelo menu do ícone.
- **Iniciar com o Windows**: ao entrar no Windows, o Flood abre direto na
  bandeja e retoma os downloads.
- **Peers por torrent**: o máximo de conexões simultâneas em cada torrent (200
  por padrão). Vale ao reabrir o app.
- **Idioma**: **Sistema** segue o idioma de exibição do Windows; **Português**
  e **English** fixam um dos dois. A troca vale na hora.

## Atualizações

O app procura uma versão nova no GitHub ao abrir e a cada 6 horas. Quando há uma,
**Configurações** ganha um aviso e o botão **Atualizar e reiniciar**. O Flood
baixa o pacote da release, confere o SHA-256, troca o executável e abre de novo.
Os downloads continuam de onde pararam.

## Privacidade

O Flood não envia telemetria. Além do próprio BitTorrent (peers, trackers, DHT e
UPnP no roteador) e dos links que você adiciona, o único acesso à rede é a
checagem de atualização no GitHub, que não manda nenhum dado seu. A área de
transferência é lida só no seu computador, para oferecer links. As
configurações e o estado dos downloads ficam em `%LOCALAPPDATA%\Flood`.

## Compilar

Instale o Rust (toolchain MSVC) e, na raiz do repositório:

```powershell
cargo test              # testes
cargo build --release   # target\release\flood.exe
```

A interface usa renderização por software, então não precisa de GPU nem de
WebView2. Só uma instância roda por vez: com o Flood aberto, rodar outro
`flood.exe` entrega os argumentos para a janela que já existe e sai.

## Tradução

Cada texto está escrito nos dois idiomas no próprio lugar onde é usado:
`L.t("Pausar", "Pause")` nos arquivos `.slint` e `tr!("Pausar", "Pause")` no
Rust. `src/i18n.rs` decide o idioma (a escolha em Configurações ou o idioma do
Windows) e o Rust repassa a escolha para a interface.

## Arquitetura

```
src/main.rs      ponto de entrada, sessão BitTorrent e ligação com a interface
src/app.rs       o estado do app e tudo o que a janela faz
src/assoc.rs     associação de .torrent e magnet: no registro do usuário
src/instance.rs  instância única, por um named pipe
src/http.rs      downloads http/https em várias conexões, com retomada
src/window.rs    posição da janela, ícone da bandeja e área de transferência
src/update.rs    checagem e instalação de atualizações
src/i18n.rs      o idioma do app e a macro tr!
src/settings.rs  as configurações, em JSON
ui/app.slint     a interface
ui/widgets.slint componentes da interface
scripts/         versão das releases e o script de instalação
```

## Releases

O `.github/workflows/release.yml` compila, roda o lint e os testes em todo push
e pull request. Quando um push no `main` tem commits que justificam uma release,
ele cria a tag `vX.Y.Z` e publica uma release no GitHub com:

- `Flood-X.Y.Z-windows-x64.zip`: o `flood.exe` e os textos das licenças
- `install.ps1`: o script de instalação
- `SHA256SUMS.txt`

A versão vem dos [Conventional Commits](https://www.conventionalcommits.org/)
desde a última tag (`scripts/release-version.sh`):

| Commits desde a última release | Próxima versão |
|---|---|
| uma mudança incompatível (`feat!:` ou rodapé `BREAKING CHANGE:`) | major; minor enquanto abaixo de 1.0 |
| pelo menos um `feat` | minor |
| `fix` ou `perf` | patch |
| só `docs`, `chore`, `ci`, `refactor`, `test`, `build` | sem release |

A primeira release usa a versão do `Cargo.toml`. Para pular para uma versão
específica, aumente a versão no `Cargo.toml`, porque uma versão manual maior
sempre vence. O CI grava a versão da release no executável, e o `Cargo.toml` em
si não muda com as releases. Não crie tags `v*` nem releases à mão.

O `scripts/install.ps1` é o que os usuários rodam com `irm | iex`. Ele precisa
continuar funcionando no Windows PowerShell 5.1, nunca pode chamar `exit` (isso
fecharia o shell do usuário) e precisa conferir o checksum antes de instalar.

## Apoie

O Flood é gratuito. Se ele te ajudou, você pode apoiar o desenvolvimento no
Ko-fi.

[![Me pague um café no Ko-fi](https://img.shields.io/badge/Ko--fi-apoiar-ff5e5b?logo=ko-fi&logoColor=white)](https://ko-fi.com/nickolasdeluca)

## Licença

GPL-3.0-or-later (veja `LICENSE`). A interface usa o Slint sob a GPLv3, e o
motor BitTorrent é o librqbit, sob a licença Apache-2.0.

As fontes IBM Plex são distribuídas sob a SIL Open Font License
(`ui\fonts\LICENSE.txt`).
