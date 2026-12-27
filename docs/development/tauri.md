# Desenvolvimento e entrega do app Tauri

## Artefato oficial

O binário oficial é `target/release/draco`, produzido pelo crate `draco-tauri`.
O ID do app é `br.com.dracodb.Draco`. Até a 2.1.7 era `org.lyraos.Draco`; a troca atende ao
Flathub, que exige um ID sob um domínio controlado pelo projeto. O AppStream declara o ID antigo
em `<replaces>`. Os diretórios de dados (`ProjectDirs` em `draco-core/src/store.rs`) e o
`publisher` do instalador Windows não mudaram, então conexões, histórico e a instalação NSIS são
preservados; atalhos fixados no dock pelo `.desktop` antigo precisam ser fixados de novo.

```sh
cargo run -p draco-tauri
cargo build --locked --release -p draco-tauri
```

O frontend é estático e não tem dependências npm de runtime. Os testes podem ser executados
offline depois do checkout:

```sh
(cd frontend && npm run check && npm test)
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## Dependências Linux

Para executar o bundle Tauri, a distribuição precisa fornecer WebKitGTK 4.1, GTK3, OpenSSL,
librsvg e `xdg-desktop-portal` (usado pelos seletores nativos de backup/restauração). Os nomes
variam por distribuição; em Ubuntu 24.04 são `libwebkit2gtk-4.1-0`, `libgtk-3-0`, `libssl3`,
`librsvg2-2` e `xdg-desktop-portal`. O build local precisa também dos pacotes `-dev`
correspondentes às bibliotecas linkadas.

Os canais de distribuição são:

| Artefato | Canal | Status |
|---|---|---|
| Windows x64 NSIS (`.exe`) | GitHub Release | suportado a partir da próxima tag |
| Ubuntu 24.04 x64 (`.deb`) | GitHub Release | suportado a partir da próxima tag |
| Ubuntu 26.04 x64 (`.deb`) | GitHub Release | suportado a partir da próxima tag |
| Fedora 43 x64 (`.rpm`) | GitHub Release | suportado a partir da próxima tag |
| Fedora 44 x64 (`.rpm`) | GitHub Release | suportado a partir da próxima tag |
| Fedora 45 x64 (`.rpm`) | GitHub Release | suportado a partir da próxima tag |
| openSUSE Leap 16.0 x64 (`.rpm`) | GitHub Release | suportado a partir da próxima tag |
| openSUSE Leap 16.1 x64 (`.rpm`) | GitHub Release | suportado a partir da próxima tag |
| openSUSE Leap 16.1 (`.rpm`) | OBS `home:rodrigosbrito:lyra/postgres-draco` | suportado |

O workflow `release.yml` é acionado apenas por uma tag `vX.Y.Z` existente (ou
manualmente apontando para ela), exige que a tag coincida com as versões do
workspace, frontend e Tauri, compila cada RPM dentro da distribuição de destino
e publica os oito pacotes mais um `SHA256SUMS`. O instalador NSIS usa o modo
`currentUser`; a aplicação release usa o subsistema gráfico do Windows e não
abre uma janela de console. Assinatura Authenticode ainda depende da futura
configuração de um certificado no repositório.

Os manifests de desenvolvimento (`Cargo.toml`, `tauri.conf.json` e `frontend/package.json`) podem
estar à frente da última tag publicada. O RPM e a primeira entrada AppStream, porém, sempre
descrevem a mesma tag imutável. O teste `frontend/tests/distribution.test.mjs` impede divergência
entre os metadados publicados. A versão `2.1.4` corrige a identidade da janela no GNOME;
`2.0.4` foi a primeira a publicar os quatro formatos
nativos no GitHub, além do RPM no OBS.

## Site oficial

O site em <https://dracodb.com.br> vive em `site/` e é publicado pelo workflow `Site` (GitHub
Pages). A página em português fica na raiz (`site/index.html`) e a em inglês em `/en/`
(`site/en/index.html`, com caminhos relativos `../` para os assets compartilhados). As duas
trazem `hreflang` recíproco (`x-default` aponta para o inglês), um link visível para o outro
idioma e entram no `sitemap.xml`. Ao mudar o conteúdo de uma, atualize a outra.

Ao publicar, o workflow troca a versão citada nas duas páginas pela release mais recente do
GitHub e falha se essa release não tiver os pacotes linkados; o card de uma distribuição incluída depois dela só aparece quando a release traz o pacote. O job `publish` do
`release.yml` dispara o `Site` ao final, então os links de download acompanham cada tag sem
editar o HTML. O teste `frontend/tests/distribution.test.mjs` garante que as duas páginas partem
da mesma versão e mantêm os `hreflang`.

O README também existe nos dois idiomas: `README.md` em inglês (o padrão do GitHub) e
`README.pt-BR.md` em português; a nota de release de cada versão entra nos dois.

## Notas de versão no AppStream

Cada `<release>` de `data/br.com.dracodb.Draco.metainfo.xml` traz o texto em inglês sem
`xml:lang` (o idioma padrão que GNOME Software, Discover e Flathub exibem) seguido da tradução
com `xml:lang="pt-BR"`. O mesmo vale para `<summary>` e `<description>`. Valide com
`appstreamcli validate --pedantic --no-net` antes da tag.

## Capturas de tela

As capturas em `site/assets/screenshots/` servem ao AppStream (`<screenshots>` em
`data/br.com.dracodb.Draco.metainfo.xml`, por URL estável em `https://dracodb.com.br/assets/…`), ao site
e ao README. Elas são geradas pelo app real via WebDriver:

```sh
cargo build --locked --release -p draco-tauri
DRACO_E2E_APP="$PWD/target/release/draco" DRACO_TEST_CONN_ID=… DRACO_TEST_DB=… DRACO_TEST_USER=… \
  ./scripts/capture-screenshots.sh
```

O script tem os mesmos requisitos e a mesma regra de credenciais do `test-installed-app.sh`. Ele usa
uma configuração XDG temporária (tema claro, interface em inglês, janela de 1600×900), cria o
schema fictício `store` pela própria conexão e o remove no final. Por isso, a role usada precisa
poder criar schemas no banco. Revise as imagens antes de commitar: o nome do banco, o usuário e
o host da conexão aparecem nelas. Ao mudar a interface de forma visível, regenere as capturas;
como as URLs do AppStream apontam para o site, elas passam a valer depois do deploy do `main`.

## Rollback

O rollback suportado é instalar o pacote de uma release Tauri anterior; a configuração XDG e o
credential store são preservados entre versões `2.x`. A decisão de remover o frontend GTK, os
gates que ficaram pendentes e os passos de downgrade por distribuição estão no
[ADR-0003](../architecture/adr-0003-gtk-removal.md).

## Build offline e validação do pacote

O bundle de produção consome `frontend/dist` diretamente e não executa npm. As dependências npm
são apenas de teste, estão fixadas com integridade em `package-lock.json` e são instaladas no CI
com `npm ci --ignore-scripts`. No OBS, `cargo_vendor` gera `vendor.tar.zst`; build e testes usam
`cargo --locked --offline`.

Além dos testes Rust/frontend, o CI valida `.desktop` e AppStream sem rede, monta uma raiz de
instalação temporária, confere binário/ícone/metadados e rejeita bibliotecas dinâmicas ausentes.
Wayland, X11, leitor de tela e conexão PostgreSQL real permanecem no checklist manual porque
dependem de uma sessão desktop e de serviços externos reais.

## Flatpak e Flathub

O manifesto do Flathub é escrito e submetido pelo mantenedor. A política do Flathub proíbe
conteúdo gerado ou assistido por IA no manifesto e proíbe que ferramentas de IA abram ou
automatizem o PR de submissão; por isso o manifesto não fica neste repositório e não deve ser
gerado por agentes. O que o app precisa do sandbox:

- **Rede:** PostgreSQL, túnel SSH (`russh`, em processo) e provedores do Assistente. Um servidor
  compatível com OpenAI em `localhost` (Ollama, LM Studio) também precisa de rede no sandbox.
- **Display:** Wayland, com fallback X11; WebKitGTK 4.1 vem do runtime GNOME.
- **Credenciais:** acesso D-Bus ao Secret Service (`org.freedesktop.secrets`). Sem ele, conectar
  falha ao ler a senha.
- **Arquivos:** os seletores de backup/restauração usam o portal XDG (`rfd` com `xdg-portal`),
  então não é preciso acesso amplo ao filesystem. Chaves SSH em `~/.ssh` exigem acesso de leitura
  a esse diretório ou que o usuário escolha um caminho acessível.
- **Backup/restauração:** `pg_dump`, `pg_restore` e `psql` são procurados no `PATH`; o sandbox não
  enxerga os do host, então o client do PostgreSQL precisa estar no Flatpak (`/app/bin`).
- **Notificações:** o fim de operações longas usa `tauri-plugin-notification` (`notify-rust`, D-Bus
  `org.freedesktop.Notifications`), que precisa de `--talk-name=org.freedesktop.Notifications`.
- **Atualizações:** dentro do Flatpak (`FLATPAK_ID` ou `/.flatpak-info`), `health` devolve
  `updates_managed: true` e as Preferências escondem a checagem de release do GitHub; a central de
  software entrega as atualizações.

A cada release, o mantenedor atualiza a tag e o hash do tarball no manifesto do Flathub depois que
a release do GitHub e o OBS estiverem publicados.

## Debug e logs

Rode a aplicação pelo terminal para preservar o stderr:

```sh
RUST_BACKTRACE=1 cargo run -p draco-tauri
```

O frontend nunca registra senhas, chaves, SQL ou resultados em storage do navegador. Erros de IPC
são envelopes genéricos; diagnósticos detalhados devem ser investigados no processo Rust sem copiar
credenciais para issues ou logs públicos.

## Configurações existentes

O Tauri preserva os arquivos XDG e a camada `draco-core` das versões anteriores. Conexões,
snippets, histórico, preferências e chaves mantêm seus IDs. O usuário deve manter o Secret
Service disponível no primeiro lançamento; nenhuma senha é convertida para TOML ou para
`localStorage`.

Credenciais salvas por versões que usavam `oo7` tinham atributos diferentes dos usados por
`keyring`. No primeiro acesso no Linux, o backend procura a entrada legada diretamente no Secret
Service, copia para o novo namespace, confere a cópia e somente então remove a entrada antiga.
Isso vale para senha PostgreSQL, SSH/jump host e chaves do Assistente; nenhum valor passa pelo
frontend ou pelos logs.
