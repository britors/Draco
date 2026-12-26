# Threat model da aplicação Tauri

## Fronteira de confiança

O frontend é conteúdo não confiável. Ele pode solicitar somente os comandos Rust registrados no
`invoke_handler`; não recebe acesso direto a `draco-core`, ao `ConnectionManager`, ao Secret
Service, ao filesystem ou a processos do sistema.

O backend Rust é o único componente autorizado a usar credenciais. Senhas de PostgreSQL/SSH e
chaves de provedores de IA entram apenas como argumentos transitórios ou são lidas do Secret
Service. Elas não aparecem em DTOs, respostas de comando, eventos, logs, histórico do frontend,
`localStorage` ou `sessionStorage`.

No upgrade do antigo backend `oo7`, uma ponte Linux consulta somente os atributos legados
conhecidos, copia o segredo dentro do próprio processo Rust, verifica a nova entrada e apaga a
antiga depois da confirmação. A migração não serializa nem registra o valor e não aceita atributos
arbitrários enviados pelo frontend.

## Capabilities e CSP

A única janela é `main` e sua capability concede apenas cinco controles explícitos da própria
janela (fechar, minimizar, maximizar, alternar maximização e iniciar drag). Não há plugins de
filesystem, dialog, shell, process, HTTP ou URL remota habilitados. Os seletores nativos de arquivo
são abertos por comandos Rust estreitos usando `rfd`; não concedem uma API de arquivo à
webview. Os arquivos `.sql` do editor (`src-tauri/src/sql_files.rs`) chegam a ela só com o nome e um
número: salvar de novo só alcança um arquivo que o usuário já escolheu no diálogo, e nunca por cima
de uma alteração feita por outro programa. A execução de
backup usa somente os binários fixos `pg_dump`, `pg_restore` e `psql`, iniciados pelo backend sem
shell intermediário.

O plugin oficial `tauri-plugin-notification` é registrado só para uso pelo Rust: a capability não
concede nenhuma permissão `notification:*`, então a webview não envia notificações nem texto
arbitrário a elas. O comando `operation_finished` aceita apenas um tipo de operação
(`query`/`script`/`explain`/`backup`/`restore`), um resultado (`succeeded`/`failed`/`cancelled`), a
duração e o idioma; o backend descarta operações com menos de 10 s, com a janela `main` em foco ou
com a preferência desligada, e monta o texto a partir de um catálogo fixo em
`draco-app::notifications`. SQL, resultados, nomes de conexão e caminhos não chegam à notificação.

A CSP permite apenas assets locais e o canal IPC interno:

| Diretiva | Política | Motivo |
|---|---|---|
| `default-src` | `'self'` | bloquear origens externas por padrão |
| `script-src` | `'self'` | nenhum script inline ou remoto |
| `style-src` / `font-src` | `'self'` | design system somente local |
| `img-src` | `'self' data:` | logos locais e imagens efêmeras sem rede |
| `connect-src` | `'self' ipc: http://ipc.localhost` | IPC Tauri; APIs externas usam o backend |
| `object-src` / `base-uri` / `frame-ancestors` | `none` | reduzir vetores de embed, base URL e framing |
| `form-action` | `none` | nenhum formulário pode navegar ou enviar conteúdo fora da bridge local |

Não há `unsafe-eval`, wildcard remoto, iframe ou `dangerouslySetInnerHTML`.

## Arquivos e processos

Backup e restauração aceitam somente caminhos absolutos sem componente `..` escolhidos nos
seletores nativos. Ao selecionar, o backend registra uma autorização vinculada à finalidade
backup/restore, válida por dez minutos e consumida uma única vez; chamar `run_backup`/`run_restore`
com um caminho forjado ou reutilizado falha antes de consultar a conexão. Restore exige arquivo
regular existente e rejeita symlink; backup exige diretório pai existente e também rejeita um
destino que já seja symlink. O backend não expõe leitura/escrita genérica de arquivos. Argumentos
de PostgreSQL são passados diretamente a `std::process::Command`, nunca por shell; a política de
processos é uma allowlist interna dos três binários oficiais.

A importação de conexões lê apenas os arquivos do libpq (`PGSERVICEFILE`/`~/.pg_service.conf` e
`PGPASSFILE`/`~/.pgpass`) ou um arquivo escolhido no seletor nativo, sempre no backend, até 1 MiB e
como texto UTF-8; o caminho escolhido não volta para a webview. As senhas lidas ficam na memória do
`Application` entre a pré-visualização e a importação (no máximo 10 minutos ou até o diálogo
fechar), nunca são serializadas para a UI e só são gravadas no Secret Service depois que a conexão
passa no teste obrigatório. Uma URL `postgres://` colada é analisada no backend; o campo da URL é
do tipo senha e é limpo assim que a análise termina, e erros de análise nunca ecoam a URL.
A importação de CSV/JSON para tabela segue a mesma regra: o caminho só é aceito depois do seletor
nativo (`choose_table_import_file`), com autorização própria (`Import`) que exige arquivo regular
sem symlink, pode ser relida pela pré-visualização e é consumida pela importação. O arquivo é lido
no backend até 128 MiB e precisa ser UTF-8. Os valores nunca são interpolados em SQL: seguem como
dados de `COPY … FROM STDIN` em formato texto, com identificadores citados e colunas validadas
contra a tabela reconsultada.

O cancelamento usa um canal interno associado a um ID de operação e não transforma o ID ou os
argumentos em comando executável.

`stdout` e `stderr` dos três clientes PostgreSQL são direcionados para `/dev/null`: scripts `psql`
podem imprimir valores e mensagens do servidor podem ecoar dados. A UI recebe somente estado de
sucesso/cancelamento e exit code, nunca a saída bruta, SQL, resultado ou caminho. Ausência do
binário vira uma mensagem allowlisted sem revelar a resolução de `PATH`.

## TLS e SSH

- `ssl` sozinho criptografa, mas aceita qualquer certificado: não protege contra um intermediário
  ativo. Conexões salvas antes da opção continuam assim.
- `ssl_verify` exige certificado válido, emitido para o host configurado e assinado por uma CA do
  sistema ou do arquivo `ssl_ca_path`, que substitui as do sistema. O certificado precisa de SAN; o
  CN é ignorado. Arquivo de CA ilegível ou vazio é erro, nunca volta para o modo sem verificação.
  Um servidor que responde não ter TLS também é erro nesse modo; a conexão nunca segue em texto puro.
- Pelo túnel SSH, o certificado é conferido com o host do PostgreSQL, não com `127.0.0.1`.
- `pg_dump`, `pg_restore` e `psql` recebem `verify-full` e a mesma CA. Sem arquivo de CA, usam
  `sslrootcert=system`, que exige libpq 16 ou mais novo; versões anteriores falham.
- A chave do servidor SSH é conferida em `~/.ssh/known_hosts` (confiança no primeiro uso, recusa se
  mudar). Certificados de host SSH são recusados.

## Ambiente e modo somente leitura

Cada conexão pode declarar o ambiente (`development`, `staging` ou `production`) e o modo somente
leitura (`read_only`). Os dois são metadados TOML, não segredos.

Em modo somente leitura a garantia vem do PostgreSQL: toda sessão do pool abre com
`-c default_transaction_read_only=on`, e o pool recicla conexões com
`RESET default_transaction_read_only`, de modo que um `SET ... = off` dentro de uma sessão não
sobrevive à devolução ao pool. `pg_dump`, `pg_restore` e `psql` recebem a mesma opção por
`PGOPTIONS`. Além disso, `draco-app` recusa (`connection_read_only`) os comandos de escrita do
próprio Draco (DDL visual, edição de linhas, manutenção, roles, jobs, extensões, sequences,
restauração) e SQL do editor que tente reabilitar escrita (`READ WRITE`, `SET`/`RESET`/`set_config`
de `*transaction_read_only`). Mudar o flag de uma conexão ativa fecha a sessão para que a próxima
conexão aplique o novo valor.

Isso não é uma fronteira de segurança contra um usuário determinado: quem controla o SQL pode
procurar outras formas de escrever. Para impedir escrita de fato, use uma role PostgreSQL sem
privilégios de escrita; o modo somente leitura protege contra erro operacional.

Em produção, o frontend pede o nome da conexão antes de qualquer comando de escrita e antes de SQL
em que uma heurística local (`sql-write-detect.js`) encontra uma palavra de escrita fora de
literais e comentários. A heurística só serve para pedir confirmação; nunca libera nada.

## Assistente de IA e saída de rede

O Assistente fala com Anthropic, OpenAI e Gemini em URLs fixas e com um provedor
"compatível com OpenAI" cujo destino é escolhido pelo usuário (Ollama, LM Studio, vLLM ou um
gateway). Para esse destino configurável:

- A URL base só é aceita como `https://`, ou como `http://` quando o host é `localhost` ou um IP de
  loopback, sem usuário, senha, query ou fragmento. A regra vale ao salvar
  (`save_assistant_settings`) e de novo antes de cada requisição, então um `ai-settings.toml`
  editado à mão não contorna a validação.
- Redirecionamentos não são seguidos, para que o servidor não reenvie a requisição, e a chave, a
  um host que o usuário não escolheu; um 3xx vira erro HTTP comum.
- A chave é opcional e fica no Secret Service (serviço `draco-ai`, conta `openai_compatible`);
  sem chave salva, a requisição sai sem cabeçalho `Authorization`. A URL base fica no TOML porque
  não é segredo.
- O tool loop e o limite diário são os mesmos dos outros provedores: só ferramentas de inspeção
  read-only, nunca DDL/DML. O `run_select` usa um cursor em transação `READ ONLY` e lê no máximo 51
  linhas; funções com efeito fora do banco continuam limitadas só pelos privilégios da role. O custo estimado não é calculado para esse provedor.

O schema, amostras de até 50 linhas e o SQL revisado chegam a qualquer provedor escolhido; com um
servidor local, esses dados não saem da máquina.

## Erros e payloads

Payloads vazios, IDs de operação duplicados, compressão fora de `0..=9` e caminhos relativos ou
com traversal são rejeitados antes de alcançar o driver. Erros de driver, Secret Service,
filesystem e provedores de IA são convertidos em envelopes genéricos no IPC; mensagens de
validação não ecoam caminhos privados.

## Checklist antes de habilitar o frontend

- [x] capability restrita à janela `main`, sem plugins de filesystem/processo/dialog;
- [x] CSP local, sem `unsafe-eval` e sem recursos remotos;
- [x] segredos ausentes dos DTOs e respostas de erro redigidas;
- [x] backup/restauração sem shell e com allowlist de executáveis;
- [x] caminhos absolutos sem traversal;
- [x] caminho autorizado por picker nativo, escopo backup/restore, TTL e consumo único;
- [x] testes negativos para payloads malformados e vazamento de erro;
- [ ] validar o artefato empacotado em cada distribuição Linux antes de torná-lo padrão.
