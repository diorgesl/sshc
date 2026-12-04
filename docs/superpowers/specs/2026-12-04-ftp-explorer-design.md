# FTP Explorer — design

**Status:** implementado (0.5.0) e evoluído para 0.6.0 em 2026-12-04
**Data:** 2026-12-04
**Contexto:** sshc 0.4.0 — cliente SSH multi-sessão em Rust/egui. Este documento
descreve a primeira versão do navegador de arquivos FTP (FTP puro), reusando o
explorer SFTP.

## 1. Objetivo

Gerenciar arquivos de um servidor **FTP puro** (porta 21, sem TLS) a partir do
Session Manager: o usuário cadastra a sessão, conecta e ganha uma aba de
explorer com duas panes (local e remoto), fila de transferências, conflitos,
edição de configs e as operações que o protocolo permite.

Sucesso = o usuário sobe/baixa config e firmware, confere log e organiza pastas
sem sair do app, sem travar a janela e sem digitar comando. FTP não tem
terminal: a sessão abre direto o explorer.

## 2. Decisões

| Tema | Decisão |
|---|---|
| Protocolo | `Protocol::Ftp`, porta padrão 21, FTP puro (sem TLS). |
| Onde fica | Tipo de sessão próprio no Session Manager; abre a aba de arquivos direto, sem terminal. |
| Conexão | Conexão de controle própria por aba; modo passivo; uma transferência por vez. |
| Credenciais | Diálogo FTP (usuário/senha/anônimo); senha só no Keychain; usuário vazio = anônimo. |
| UI | `FilesTab` (o `SftpTab` renomeado) com backend `RemoteConnection`; capacidades escondem chmod. |
| Arquitetura | Protocolo remoto comum (`RemoteCmd`/`RemoteEvent`); atores SFTP e FTP separados. |
| Persistência | Mesmo `sftp.json`; caminhos de FTP com chave `ftp:`; SFTP não muda. |
| Compatibilidade | `protocol = "ftp"` no TOML; `Store` ganha leitura tolerante; 0.4.0 precisa atualizar. |
| Teste | `TestFtpServer` próprio em `crates/net/tests/ftp_roundtrip.rs`. |
| Fora | FTPS/TLS, TFTP, SCP, modo ativo, retomada, mais de uma conexão de controle. |

## 3. Fora do escopo (v1)

- FTPS explícito (AUTH TLS), FTPS implícito (990), qualquer TLS.
- TFTP, SCP, WebDAV, FXP.
- Modo ativo (PORT/EPRT), proxy, IPv6/EPSV dedicado.
- Retomada (`REST`), rsync, limite de banda, agendamento.
- Mais de uma transferência simultânea ou mais de uma conexão de controle.
- `SITE CHMOD`, criação de links simbólicos, chmod recursivo.
- Codificação não-UTF8 (Latin-1) e nomes inválidos no SO local.
- File promise/drag-out, recortar/mover, favoritos, busca remota, comparação de pastas.
- Comandos de transferência no CLI; `sshc list` só mostra o rótulo `ftp`.
- Migração automática de sessões antigas `Other("FTP")`.

## 4. Arquitetura

### 4.1 Protocolo e sessão

`sshc_core::Protocol` ganha `Ftp`; `default_port` devolve 21. `Session` não ganha
campo novo e continua sem segredo:

~~~rust
pub enum Protocol { Ssh, Telnet, Serial, LocalShell, Ftp, Other(String) }

pub struct Session {
    pub name: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub emulation: String,
    pub auth: Option<String>,
    pub description: Option<String>,
    pub baud: Option<u32>,
}
~~~

TOML de uma sessão FTP:

~~~toml
name = "olt-01"
protocol = "ftp"
host = "10.0.0.10"
port = 21
user = "admin"
emulation = "xterm-256color"
~~~

- `emulation` continua no arquivo por compatibilidade, mas o formulário a esconde
  quando o protocolo é FTP.
- `user` vazio significa acesso anônimo (`anonymous`, senha vazia ou o e-mail
  digitado no diálogo).
- Senha nunca entra no TOML. A chave do Keychain é a mesma do SSH:
  `host:porta:usuário`; no macOS o item é `sshc-session`. Fora do macOS o
  Keychain não existe e a senha é pedida a cada conexão, como no SSH.

### 4.2 Camada remota comum (`crates/net/src/remote.rs`)

O explorer deixa de falar SFTP diretamente. Um protocolo comum cobre as
operações que os dois backends compartilham:

~~~rust
pub enum RemoteKind { File, Dir, Symlink, Other }

pub struct RemoteEntry {
    pub name: String,
    pub path: String,                    // absoluto POSIX
    pub kind: RemoteKind,
    pub size: u64,
    pub modified: Option<u32>,           // segundos Unix
    pub mode: Option<u32>,               // bits de permissão
    pub link_target: Option<String>,
}

pub enum Direction { Download, Upload }
pub enum ConflictPolicy { Ask, Overwrite, Skip }
pub enum ConflictDecision { Overwrite, Rename, Skip }
pub enum JobOutcome { Completed { ignored_links: u64 }, Cancelled, Failed(String) }

pub enum RemoteCmd {
    List { id: u64, path: String },
    Mkdir { id: u64, path: String },
    Rename { id: u64, from: String, to: String },
    Delete { id: u64, paths: Vec<String>, recursive: bool },
    Chmod { id: u64, paths: Vec<String>, mode: u32 },
    Download { job_id: u64, sources: Vec<String>, dest: PathBuf, policy: ConflictPolicy },
    Upload { job_id: u64, sources: Vec<PathBuf>, dest: String, policy: ConflictPolicy },
    ResolveConflict { job_id: u64, decision: ConflictDecision, apply_all: bool },
    Cancel { job_id: u64 },
    Disconnect,
}

pub enum RemoteEvent {
    Listed { id: u64, path: String, result: Result<Vec<RemoteEntry>, String> },
    OpDone { id: u64, result: Result<(), String> },
    JobStarted { id: u64, items_total: u64, bytes_total: Option<u64> },
    JobProgress { id: u64, items_done: u64, bytes_done: u64, bytes_total: Option<u64>, current: String },
    Conflict { id: u64, direction: Direction, source: String, dest: String, source_size: u64, dest_size: u64 },
    JobDone { id: u64, outcome: JobOutcome },
    Closed { reason: String },
}
~~~

`RemoteConnection` embrulha os dois atores:

~~~rust
pub struct RemoteConnection {
    inner: RemoteInner,
    pub caps: RemoteCaps,
    pub note: String,
    pub home: Option<String>,
}

enum RemoteInner { Sftp(SftpConnection), Ftp(FtpConnection) }

impl RemoteConnection {
    pub fn send(&self, cmd: RemoteCmd) -> bool;
    pub fn events(&self) -> &std::sync::mpsc::Receiver<RemoteEvent>;
    pub fn is_closed(&self) -> bool;
}
~~~

`RemoteCaps`:

~~~rust
pub struct RemoteCaps {
    pub chmod: bool,
    pub max_active_jobs: usize,
    pub home_tilde: bool,
    pub mode_column: bool,
    pub symlink_display: bool,
}
~~~

| Capacidade | SFTP | FTP |
|---|---:|---:|
| `chmod` | true | false |
| `max_active_jobs` | 3 | 1 |
| `home_tilde` | true | false |
| `mode_column` | true | true |
| `symlink_display` | true | true |

- `Chmod` existe no protocolo comum; o ator FTP responde `OpDone` com
  "FTP não suporta chmod". A UI esconde a ação por `caps.chmod`.
- O miolo do SFTP não é reescrito. `sftp.rs` passa a usar os tipos comuns e
  mantém aliases para os nomes antigos, então os testes atuais continuam
  compilando:

~~~rust
pub type SftpCmd = RemoteCmd;
pub type SftpEvent = RemoteEvent;
pub type SftpEntry = RemoteEntry;
pub type EntryKind = RemoteKind;
pub use crate::remote::{ConflictDecision, ConflictPolicy, Direction, JobOutcome};
~~~

- `local_dest` e os helpers puros de caminho saem de `sftp.rs` para
  `remote.rs` e são reexportados por `sftp.rs`. O walk local e a fila continuam
  no ator de cada protocolo (o FTP implementa o seu). O que é específico de
  SFTP (`normalize_remote` com `~`, chmod, symlink) fica.
- O protocolo comum é uma fachada, não um trait: a fila de transferência
  continua dentro de cada ator. Isso evita reescrever a fila testada do SFTP;
  o custo é uma segunda implementação no FTP, limitada ao que o protocolo
  permite.

### 4.3 Ator FTP (`crates/net/src/ftp.rs`)

Dependência:

~~~toml
suppaftp = { version = "=6.2.0", default-features = false }
~~~

A 6.2.0 é a última linha compatível com o MSRV 1.75 (a 13.x pede 1.88). Sem
features, não entra TLS.

~~~rust
#[derive(Debug, Clone)]
pub struct FtpCredentials {
    pub user: String,
    pub password: String,
    pub anonymous: bool,
}

pub enum FtpConnectError { Auth(String), Failed(String) }

pub struct FtpConnection {
    commands: std::sync::mpsc::Sender<RemoteCmd>,
    pub events: std::sync::mpsc::Receiver<RemoteEvent>,
    closed: Arc<AtomicBool>,
    pub note: String,
    pub home: Option<String>,
}

pub fn connect(session: &Session, creds: FtpCredentials)
    -> Result<FtpConnection, FtpConnectError>;
~~~

- `connect` sobe uma thread e espera o "pronto" por até **25 s** (mesmo timeout
  do SFTP). O `FtpStream` é bloqueante; não há runtime tokio.
- O worker guarda `session` e `creds` **em memória** para reconectar o canal de
  controle depois de um cancelamento/erro de dados. Nada vai para disco.
- Sequência de conexão:
  1. resolve o host e tenta cada endereço com `TcpStream::connect_timeout` de
     **10 s**;
  2. `FtpStream::connect_with_stream`, timeouts de leitura/escrita de **30 s** no
     controle, `set_passive_nat_workaround(true)` (o PASV devolve o IP do
     controle, que costuma ser o alcançável atrás de NAT);
  3. login: se `anonymous`, usuário `anonymous` e a senha digitada (vazia por
     padrão); senão `user`/`password`;
  4. `TYPE I`; `FEAT` best-effort (MLSD, UTF8, SIZE, MDTM); `OPTS UTF8 ON` se o
     servidor anunciar UTF8 (falha é ignorada); `PWD` (home, ou `/` se falhar);
     `SYST` para a nota;
  5. entrega a conexão com `note` e `home`.
- `530` vira `FtpConnectError::Auth`; DNS, recusa, timeout, `421`/`425`/`426` e
  `550` no login viram `Failed` com a mensagem do servidor.
- Loop do worker: `recv_timeout(500 ms)`. Ocioso há **30 s** → `NOOP`; se falhar,
  emite `Closed` e encerra. `Disconnect` manda `QUIT` e sai.
- `Drop` de `FtpConnection` envia `Disconnect`; a thread é destacada, fechar a
  aba não trava a UI.

### 4.4 Listagem, caminhos e operações

**Listagem.** `List { path }`:

1. caminho vazio → `home`; senão usa o caminho.
2. `cwd(path)` e `pwd()`; o `pwd` resolvido é o caminho devolvido no evento.
3. se `FEAT` anunciou MLSD, `mlsd(None)` e parse com
   `suppaftp::list::File::from_mlsx_line`; se o comando falhar com 500/502,
   marca `has_mlsd = false` e cai para `LIST`.
4. fallback `list(None)`, tentando `from_posix_line` e depois `from_dos_line`.
5. filtra `.`/`..` e entradas `cdir`/`pdir`; monta `RemoteEntry` com
   `join_posix(pwd, name)`, tipo, tamanho, `modified` (Unix), modo
   (`can_read/can_write/can_execute` para dono/grupo/outros) e alvo de symlink.
6. falha de `cwd`/listagem vira `Listed { result: Err(...) }`.

O parser `LIST` do `suppaftp` é a melhor aposta para formatos POSIX/DOS, mas não
há garantia entre servidores. MLSD é preferido; os dois caminhos são testados.

**Caminhos.** O remoto é uma string POSIX absoluta. `normalize_ftp`:

- garante `/` inicial, colapsa `//`, resolve `.` e `..` lexicalmente sem subir
  acima de `/`;
- **não** expande `~` (FTP não tem home simbólico);
- subir nível usa o pai lexical, não `Path::parent` do SO.

`PWD` que voltar relativo é prefixado com `/` para a UI; os comandos usam o
caminho normalizado.

**Operações.**

- `Mkdir` → `MKD`.
- `Rename` → `RNFR`/`RNTO`; destino existente pode ser recusado pelo servidor e
  vira erro visível.
- `Delete` (o `recursive` vem sempre `true` da UI, como no SFTP), para cada
  caminho:
  1. tenta `DELE` primeiro. Isso remove arquivo **e** symlink sem seguir o alvo.
  2. se `DELE` falhar, tenta `cwd(path)`. Se funcionar, é diretório de verdade:
     lista os filhos com MLSD/LIST, apaga em profundidade e `RMD`.
  3. se `cwd` também falhar, devolve o erro original do `DELE`.
  Symlink para diretório nunca é seguido: o `DELE` remove o link na etapa 1.
  Erros parciais voltam em `OpDone` com o primeiro caminho que falhou.
- `Chmod` → `OpDone` "FTP não suporta chmod" (a UI nem oferece).
- `SIZE`/`MDTM` são usados para conflito de upload e para o editor remoto;
  indisponíveis viram `None` e a UI mostra "—"/indeterminado.

### 4.5 Fila, transferências e conflitos

- Uma fila por aba, **uma transferência ativa**. `Download`/`Upload` entram na
  fila; `JobStarted` só é emitido depois do pré-walk.
- Pré-walk de upload: walk recursivo local com `std::fs::read_dir` (como o
  SFTP), nunca segue symlink, conta `ignored_links`, soma itens/bytes. Pré-walk
  de download: listagem remota recursiva com a mesma regra para links.
- Download: chunks de **64 KiB**, grava `<nome>.part` no destino e renomeia no
  fim; erro/cancelamento removem o `.part`.
- Upload: lê o local em chunks de 64 KiB e escreve direto no destino (sem
  temporário remoto na v1).
- `JobProgress` no máximo **10 vezes por segundo por job**, mais um final.
- Diretório de destino existente é mesclado; só **arquivo** gera conflito.
  Tipo incompatível (arquivo onde a origem é pasta, ou vice-versa) é erro do
  job, sem sobrescrever.
- Conflito: antes de cada arquivo, `SIZE` remoto (upload) ou `metadata` local
  (download). No upload, se o `SIZE` falhar, o ator distingue "não existe" de
  "existe uma pasta" com `CWD`/MLSD antes de decidir; tipo incompatível é erro
  do job. `Ask` emite `Conflict` e **espera** `ResolveConflict`; `apply_all`
  fixa a decisão para o resto do job. Rename gera `stem (2).ext`, `stem (3).ext`…
  preservando a extensão, checando existência no destino.
- Cancelamento: `Arc<AtomicBool>` por job, conferido a cada chunk, entre itens e
  durante o pré-walk (o pré-walk drena comandos de controle a cada N entradas).
  O stream de dados usa timeout curto (250 ms) para o loop conseguir drenar
  `Cancel`/`ResolveConflict`/`Disconnect`; outros comandos vão para um
  `VecDeque` local e são processados no fim do job.
- Cancelar/falhar no meio: dropa o stream de dados, tenta finalizar/`ABOR`; se a
  resposta não vier ou o controle ficar sujo, o worker reconecta (login em
  memória) e continua a fila. O job termina `Cancelled`/`Failed`.
- Queda real do controle: `Closed`; jobs ativos e na fila viram **interrompidos**
  na UI. Reconectar não retoma a fila; jobs **falhos** têm "Tentar de novo",
  interrompidos não (igual ao SFTP).
- Listagens pedidas durante uma transferência esperam o job atual terminar (a
  conexão de controle é única); a UI mostra "carregando…".

### 4.6 Ciclo de vida e reconexão

- `Closed { reason }` quando o controle cai sozinho ou o `NOOP` falha.
- A aba mostra banner "conexão encerrada — Reconectar"; jobs ativos viram
  interrompidos.
- Reconectar cria uma nova `FtpConnection` com as credenciais guardadas na aba,
  relista o cwd remoto salvo e, se falhar, cai para o home com aviso.
- Fechar a aba com job ativo pede confirmação; ao fechar, a conexão é descartada
  e os jobs cancelados. Fechar durante o connect descarta o que chegar depois.
- Falha de autenticação na reconexão abre o diálogo FTP de novo.
- Editar/excluir a sessão no Session Manager não mexe numa aba já aberta: ela
  guarda o próprio clone de `Session` e a conexão.

## 5. Interface

### 5.1 Modelo de abas

~~~rust
enum TabBody {
    Terminal(TerminalTab),
    Files(FilesTab),
}

pub struct FilesTab {
    pub kind: FilesKind,                 // Sftp | Ftp
    pub conn: Option<RemoteConnection>,
    pub creds: Option<RemoteCredentials>,
    pub caps: RemoteCaps,
    pub state: ConnState,                // Connecting | Connected | Closed | Failed
    pub local: PaneState<PathBuf>,
    pub remote: PaneState<String>,
    // ocultos, split, foco, jobs, conflitos, clipboard, edição, persistência…
}

pub enum FilesKind { Sftp, Ftp }

pub enum RemoteCredentials {
    Ssh(Credentials),
    Ftp(FtpCredentials),
}
~~~

- `SftpTab`/`SftpAction`/`sftp_view`/`sftp_modals`/`SftpState` viram
  `FilesTab`/`FilesAction`/`files_view`/`files_modals`/`FilesState`.
- `gui/sftp.rs` vira `gui/files.rs` (`git mv`); o estado persistido continua
  `sftp.json` para não perder caminhos existentes.
- `PendingSftp` vira `PendingFiles`:

~~~rust
struct PendingFiles {
    tab_id: u64,
    rx: std::sync::mpsc::Receiver<Result<RemoteConnection, FilesConnectError>>,
}

enum FilesConnectError { Auth(String), Failed(String) }
~~~

- `files_tab_index(path, session, kind)` acha uma aba `Files` do mesmo `kind`,
  pela mesma regra de `tab_index` (path, ou nome+endpoint para quick connect).
- `tab_index` continua olhando só `Terminal`.
- `files_tab_title(name, kind, active)` produz "SFTP · nome" ou "FTP · nome",
  com sufixo `(N)` de jobs ativos.
- Barra de abas, fechar, pump, painel central, status e o guard de atalhos
  passam a casar `TabBody::Files`. `Cmd+F` continua só no terminal.

### 5.2 Abertura e credenciais

- Duplo clique/ENTER/"Conectar" numa sessão `Protocol::Ftp` chama
  `request_ftp_connect(session, path)`; **não** cria terminal.
- Se já existe aba `Files`/`Ftp` da sessão, só ativa; se estiver caída, oferece
  reconectar.
- Sem credenciais em memória:
  - `user` vazio → conecta como anônimo;
  - senha no Keychain → conecta direto;
  - senão cria a aba em `Failed("informe a senha")` e abre o diálogo FTP.
- `FtpAuth`:

~~~rust
struct FtpAuth {
    session: Session,
    path: Option<PathBuf>,
    tab_id: Option<u64>,   // Some = tentar de novo na aba existente
    user: String,
    password: String,
    anonymous: bool,
    save_to_keychain: bool,
    error: Option<String>,
}
~~~

- Validação: usuário obrigatório, exceto anônimo; senha pode ser vazia (FTP
  aceita). "Salvar no Keychain" só grava com usuário não-anônimo e senha não
  vazia; a chave usa o usuário efetivo do diálogo. Se ele diferir do `user` da
  sessão, vale só para esta aba/quick connect — para reaproveitar numa nova
  conexão, salve o usuário na sessão. Falha do Keychain vira aviso, a conexão
  continua.
- Se o usuário do diálogo diferir do `user` da sessão, a aba atualiza seu clone
  de `Session.user` (só em memória) para que a chave de caminhos e a do Keychain
  coincidam; o TOML da sessão não muda.
- Ao confirmar: fecha o diálogo, garante a aba, coloca `Connecting` e sobe o
  connect numa thread (`PendingFiles`). O `FtpCredentials` fica na aba para
  reconectar.
- Sucesso: anexa `RemoteConnection`, `state = Connected`, `note`/`home`,
  `on_connected`, aplica caminhos salvos, mensagem "FTP conectado em …".
- Falha `Auth`: reabre o diálogo com o erro. Falha comum: `Failed(msg)` com a
  mensagem amigável e botão Reconectar.
- Cancelar o diálogo deixa a aba em `Failed("informe a senha")` com o botão
  "Informar senha…".
- Quick connect: mesmo fluxo com `path = None`; a aba é achada por
  nome+endpoint.
- O botão **"Abrir SFTP"** de uma aba SSH continua criando uma aba
  `FilesKind::Sftp` com `RemoteCredentials::Ssh`, sem mudança de comportamento.

### 5.3 Layout

Cabeçalho da aba: nome da sessão, endpoint, badge **FTP**, estado
(conectando/conectado/caiu), aviso pequeno "sem criptografia — a senha trafega
em claro", e os botões Atualizar / Desconectar (ou Reconectar / Informar senha) /
Fechar.

Corpo igual ao explorer SFTP:

- duas panes, local à esquerda, remoto à direita, divisória arrastável
  (0.25–0.75, padrão 0.5);
- breadcrumb clicável, edição do caminho com `/`, subir, home, atualizar, nova
  pasta, filtro por substring;
- colunas Nome, Tamanho, Modificado e Modo (remoto); no FTP a coluna Modo mostra
  o que o servidor informar ou "—";
- "Mostrar ocultos" global da aba; estados "carregando…", pasta vazia, erro com
  "Tentar de novo";
- rodapé com contagem/seleção, última mensagem e painel de transferências.

Diferenças do FTP:

- o campo de caminho remoto **não** aceita `~`; digitar `~` mostra erro inline
  "FTP não expande ~";
- a ação **Permissões…** não aparece (`caps.chmod == false`);
- o cabeçalho não tem nada de terminal (log, busca, seleção de texto).

### 5.4 Navegação, seleção e teclado

Mesmo comportamento do SFTP, com os ajustes de caminho acima. Enter/duplo
clique em arquivo remoto abre **Editar**; pasta navega. Backspace/Cmd+↑ sobe um
nível lexical. Cmd+A, Cmd+C/Cmd+V, Delete/Cmd+⌫, `/`, Tab, setas e foco das
panes são iguais. Atalhos de terminal não existem nessa aba.

### 5.5 Arrastar, soltar e clipboard

Igual ao SFTP: arrastar linhas entre panes enfileira transferência para o cwd da
outra pane (ou pasta sob o ponteiro); arrastar do Finder/Explorer para a pane
remota enfileira upload; soltar sobre pasta usa a pasta como destino. Clipboard
interno por lado ("copie para a outra pane" no mesmo lado) e "Copiar caminho"
como texto. Nada de drag-out/file promise.

### 5.6 Menus e operações

Menu da pane remota: Editar, Baixar para…, Criar pasta, Renomear, Excluir,
Copiar, Copiar caminho, Atualizar. **Sem** Permissões e sem criar link.

Menu da pane local: Abrir, Enviar para o servidor, Criar pasta, Renomear,
Excluir, Copiar, Copiar caminho, Atualizar.

Depois de mkdir/rename/delete/upload, a pane remota é re-listada; download
concluído re-lista a local. Erros vão para o rodapé, sem fechar a aba.

### 5.7 Fila na tela

Mesmo painel colapsável do SFTP: seta, nome, barra de bytes, `i/N`, estado, ×,
"Tentar de novo" (só falhou), "Limpar concluídas". No FTP só há **uma** ativa;
as demais ficam "na fila". Sem `bytes_total`, a barra é indeterminada. O título
da aba ganha `(N)` enquanto houver ativas.

Conflito: o mesmo modal com origem/destino/tamanhos, Sobrescrever / Renomear /
Pular e "aplicar a todos os conflitos deste job", um por vez.

Jobs interrompidos por queda não têm "Tentar de novo"; envie de novo.

### 5.8 Editar arquivo remoto

Igual ao SFTP: duplo clique baixa para
`<temp do SO>/sshc-sftp-edit/<chave>/…` e abre no app padrão; o painel "Em
edição" consulta a cópia local a cada 1 s; o envio é sempre explícito.

- A chave da pasta temp é `files_path_key(session)` com `:` trocado por `_`;
  como a chave de FTP já começa com `ftp:`, ela vira `ftp_...` e não colide com
  SFTP.
- Antes de enviar, o ator confere o remoto com `SIZE` e `MDTM`; se o servidor
  não oferecer um deles, o envio continua, mas o app avisa que não foi possível
  conferir a mudança remota.
- Limite de 20 arquivos e limpeza de 24 h iguais aos do SFTP.

### 5.9 Permissões

No FTP a edição de permissões não existe: `caps.chmod = false` esconde o item e
o atalho. A coluna Modo é somente leitura, com os bits que o servidor mandar
(via `unix.mode` do MLSD ou as permissões do LIST) ou "—". Nenhum `SITE CHMOD` é
enviado na v1.

### 5.10 Persistência

O arquivo continua `app_data_dir()/sftp.json`, mesmo esquema:

~~~json
{
  "hidden": true,
  "split": 0.5,
  "paths": {
    "host:22:user": { "remote": "/var/www", "local": "/Users/x/proj" },
    "ftp:host:21:user": { "remote": "/upload", "local": "/Users/x/fw" }
  }
}
~~~

- `files_path_key(session)`:
  - SFTP: `host:porta:usuário` (igual ao Keychain, como hoje);
  - FTP: `ftp:host:porta:usuário` (não colide com uma sessão SSH no mesmo
    host/porta).
- Carrega no início; ausente/corrompido → defaults.
- Caminho remoto salvo é tentado; se a listagem falhar, cai para o home com
  aviso. Local salvo só é usado se ainda for pasta.
- Grava ao navegar (listagem ok), soltar a divisória e alternar ocultos. Erro de
  escrita vira mensagem no rodapé.
- Filtros e seleção não são persistidos. Nenhuma senha entra no arquivo.

## 6. Compatibilidade e migração

- `Protocol::Ftp` serializa como `protocol = "ftp"`; `default_port` = 21.
- `Protocol` não ganha `Deserialize` tolerante. O que muda é a leitura da store:
  `Store::load_all_report` devolve entradas **e** erros por arquivo; a GUI usa
  essa variante e mostra "N sessões ignoradas — veja o motivo", em vez de
  derrubar a lista inteira. O `load_all` estrito continua para quem quiser falhar.
- **0.4.0:** não conhece `"ftp"`; ao abrir, a store não carrega enquanto houver
  sessão FTP (erro na tela; o arquivo não é apagado). O `sshc sync` continua
  porque varre a pasta por caminho, não por parse. Atualize as outras máquinas
  antes de sincronizar sessões FTP.
- Se compatibilidade com a 0.4.0 for obrigatória, a alternativa é serializar
  `Ftp` como `{ other = "ftp" }`; a 0.4.0 lê como "Outro". Fica feio no TOML e
  não foi escolhido.
- Sessões antigas `Other("FTP")` (importador antigo) continuam "Outro"; o
  usuário pode editar a sessão ou reimportar. Não há migração automática.
- `SecureCRT`: `"FTP"` → `Protocol::Ftp`. Os demais protocolos continuam como
  hoje; `"SFTP"` do SecureCRT não é escopo desta entrega.
- CLI: `protocol_label` devolve `"ftp"`; `sshc list` mostra a sessão. Não há
  comando novo de transferência.
- Sync: sessões FTP sobem/descem como metadado (host, porta, usuário), sem
  senha. O manifesto é por caminho; um cliente antigo não apaga o arquivo que
  não sabe ler.
- O schema de `sftp.json` não muda; chaves de FTP são novas, então não há
  migração de caminhos.

## 7. Erros

| Situação | Comportamento |
|---|---|
| DNS, recusa, timeout de TCP | `Failed` na aba + Reconectar |
| `530` login recusado | `FtpConnectError::Auth`; diálogo FTP com o erro |
| `421` serviço indisponível | `Closed`; jobs ativos interrompidos |
| `425`/`426` conexão de dados | job falha com dica de modo passivo/firewall; controle pode seguir |
| `550` permissão/caminho | erro no rodapé ou no job, sem fechar a aba |
| Timeout de controle | `Closed` e Reconectar |
| Listagem falha | pane com erro + "Tentar de novo" |
| mkdir/rename/delete falha | rodapé com o motivo; lista não muda |
| Item de transferência falha | job `Failed` com o caminho; os seguintes continuam |
| Cancelamento durante conflito | job `Cancelled`; modal some |
| Caminho inválido (`~`, `..` acima da raiz) | erro inline; não navega |
| Keychain recusa gravar | aviso; conexão continua sem salvar |
| Disco cheio no download | job falha; `.part` removido |
| Fechar aba com job ativo | confirmação; jobs cancelados ao fechar |
| Servidor sem MLSD | fallback LIST automático |
| Servidor sem SIZE/MDTM | tamanho/progresso indeterminado; editor avisa |

O app nunca fecha nem entra em pânico por erro de FTP; toda falha vira estado
visível. `is_auth_error` do SSH **não** é usado para FTP.

## 8. Testes e verificação

### 8.1 Integração no crates/net (`tests/ftp_roundtrip.rs`)

`TestFtpServer` em `127.0.0.1:0`, root num `tempfile::TempDir`, no estilo do
`TestSftpServer`:

- controla login (`USER`/`PASS`), `PWD`, `CWD`, `CDUP`, `TYPE`, `FEAT`, `NOOP`,
  `QUIT`, `ABOR`;
- data channel via PASV; `MLSD`, `LIST`, `NLST`, `RETR`, `STOR`, `DELE`, `MKD`,
  `RMD`, `RNFR`/`RNTO`, `SIZE`, `MDTM`;
- modos de falha configuráveis: esconder MLSD do `FEAT`/responder 500, recusar
  login, fechar o controle no meio de uma transferência, atrasar/segurar a
  conexão de dados, limitar conexões;
- fixtures com arquivo de 0 byte, 1 byte, 64 KiB + 1, binário, acentos e
  espaços no nome.

Casos:

- conecta, resolve home, `note` tem boas-vindas/SYST;
- lista via MLSD e via LIST (fallback), com pastas/arquivos/tamanhos;
- navega, cria pasta, renomeia, apaga arquivo e pasta recursiva;
- upload/download de arquivo (bytes idênticos) e de pasta recursiva;
- conflito Ask → Renomear/Overwrite/Skip e `apply_all`;
- cancelamento no meio de um arquivo grande remove o `.part` e o job cancela;
- queda do servidor no meio vira `Closed` + job interrompido;
- login recusado vira `FtpConnectError::Auth`;
- `Chmod` volta "não suportado";
- caminho com `..` não escapa do destino local;
- timeout de controle/`NOOP` vira `Closed`.

### 8.2 Unit tests

- `ftp.rs`: `normalize_ftp` (barras, `.`, `..`, raiz), pai lexical, nome
  numerado, mapa de erros 530/425/550, `has_mlsd` fallback.
- `remote.rs`: caps por backend, `local_dest` compartilhado.
- `core`: `Protocol::Ftp` roundtrip TOML, `default_port` 21, SecureCRT `"FTP"`,
  `Store::load_all_report` com um arquivo inválido + um válido.
- `gui/files.rs`: `files_path_key` (prefixo `ftp:`), título por kind, porta
  padrão do formulário, caps escondendo chmod, `apply_saved_paths` com chave FTP.
- Testes atuais de SFTP e da GUI continuam passando (aliases e `sftp.json`).

### 8.3 Verificação

~~~bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
~~~

Sem harness de UI automatizado: a interação é validada manualmente com um
servidor FTP real (pyftpdlib, Docker com vsftpd ou FileZilla Server noutra
máquina), com checklist no plano. O smoke `SSHC_GUI_SMOKE_OFFLINE=1` cobre o formulário e os
labels sem rede.

## 9. Fatias de entrega

1. **Core e camada comum:** `Protocol::Ftp`/porta 21, `Store::load_all_report`,
   SecureCRT/CLI, `remote.rs`, aliases, `local_dest` movido; SFTP verde.
2. **Ator FTP:** `ftp.rs` (connect/login/list/ops), `TestFtpServer`, testes de
   integração. Sem UI.
3. **Transferências FTP:** fila, progresso, conflito, cancelar, reconectar;
   testes.
4. **GUI base:** renomear `SftpTab` → `FilesTab`, `TabBody::Files`, abrir FTP,
   diálogo FTP, formulário, título, caps. SFTP continua idêntico.
5. **Paridade GUI:** permissões escondidas, caminho sem `~`, editar remoto,
   persistência, fila/título; testes.
6. **Fechamento:** README, fmt/clippy, checklist manual; integração final dos
   fluxos e revisão dos erros.

Cada fatia termina com `cargo test` verde e a anterior utilizável.

## 10. Riscos

| Risco | Mitigação |
|---|---|
| `suppaftp` 6.2.0 é antigo | é a linha compatível com o MSRV; pin `=6.2.0`; sem TLS; upgrade futuro para 13.x se o MSRV subir |
| `LIST` varia por servidor | MLSD primeiro; parsers POSIX/DOS; testes dos dois caminhos; erro claro quando ambos falham |
| Uma conexão de controle só | uma transferência por vez; cancelar/ABOR/reconectar; listagens esperam; documentado |
| Servidores atrás de NAT | `set_passive_nat_workaround(true)`; erro 425/426 com dica |
| Nomes não-UTF8 | v1 assume UTF-8; item falha com mensagem clara em vez de corromper |
| Horário do LIST sem fuso | MLSD (UTC) preferido; LIST é best-effort e pode deslocar a hora |
| FTP em claro | aviso fixo na aba/formulário; senha só no Keychain; documentado |
| 0.4.0 não lê `"ftp"` | documentado; atualizar as máquinas; `Store` tolerante nas versões novas; sync não apaga |
| Renomear 7,4 mil linhas da GUI | `git mv` + mudanças mecânicas guiadas pelo compilador; comportamento SFTP congelado pelos testes |
| Sem retomada | job falho reenvia do zero; interrompido não tem retry |
| `SIZE`/`MDTM` ausentes | progresso indeterminado; editor avisa que não conferiu o remoto |
| Servidor não suporta `ABOR` | drop do stream + reconexão do controle; job cancelado |
| Diretório gigante | listagem e walk no worker; lista virtualizada; sem pré-carregar metadados extras |

## 11. Critérios de aceite

- [ ] Sessão FTP no formulário (porta 21, sem emulação/baud), duplo clique/ENTER
      abre o explorer direto, sem terminal; quick connect funciona.
- [ ] Diálogo FTP com usuário/senha/anônimo; senha no Keychain; reconexão sem
      novo prompt; nenhuma senha em disco.
- [ ] Duas panes, breadcrumb, filtro, ocultos, divisória, estados de
      carregamento/erro; caminho remoto sem `~`.
- [ ] Listagem por MLSD e por LIST (fallback); tamanhos, datas, modo e symlink
      exibidos quando disponíveis.
- [ ] Upload/download de arquivo e pasta, com fila, progresso, cancelar e
      conflito (sobrescrever/renomear/pular/aplicar a todos); 0 byte, binário e
      acentos ok.
- [ ] mkdir, rename, delete recursivo; chmod/links escondidos; erro visível.
- [ ] Editar remoto abre no app do SO, detecta mudança local, envia só com
      confirmação e avisa se o remoto mudou (SIZE/MDTM).
- [ ] Queda vira banner + jobs interrompidos; reconectar volta ao caminho salvo.
- [ ] Caminhos/divisória lembrados; chave FTP separada; SFTP não muda.
- [ ] `cargo test`, clippy e fmt verdes; README atualizado; `Store` tolerante;
      SecureCRT/CLI.
- [ ] Limitações e o custo de compatibilidade com a 0.4.0 documentados.

## 12. Nomes e arquivos

- `crates/core/src/session.rs` — `Protocol::Ftp`, `default_port`.
- `crates/core/src/store.rs` — `load_all_report`/erros por arquivo.
- `crates/core/src/securecrt.rs` — `"FTP"` → `Ftp`.
- `crates/net/src/remote.rs` — tipos comuns, `RemoteConnection`, `local_dest`.
- `crates/net/src/ftp.rs` — ator FTP, credenciais, erros, parser/caminho.
- `crates/net/src/sftp.rs` — aliases e reexportações; comportamento intacto.
- `crates/net/src/lib.rs` — módulos e exports.
- `crates/net/Cargo.toml` — `suppaftp = { version = "=6.2.0", default-features = false }`.
- `crates/net/tests/ftp_roundtrip.rs` — `TestFtpServer` e integração.
- `crates/gui/src/files.rs` — `FilesTab`, view, fila, edição (ex-`sftp.rs`).
- `crates/gui/src/main.rs` — `TabBody`, abertura/autenticação, integração.
- `crates/cli/src/main.rs` — rótulo `ftp`.
- `README.md` — seção FTP, aviso e limitações.
- `docs/superpowers/specs/2026-12-04-ftp-explorer-design.md` — este documento.

## 13. Notas de implementação (2026-12-04)

- O `Store::load_all_report` foi implementado; a GUI mostra o aviso e o CLI
  imprime os arquivos ignorados.
- `FilesTab` guarda `kind`, `caps` e `RemoteCredentials`; o backend é
  `RemoteConnection`.
- O diálogo FTP não guarda o `path` (a aba já o tem); o usuário efetivo do
  diálogo é copiado para o clone de `Session` da aba para casar Keychain e
  caminho salvo, sem alterar o TOML.
- Cancelamento/falha de transferência fecham o stream de dados e reconectam o
  controle; a v1 não envia `ABOR`, para não consumir respostas pendentes.
- A listagem em FTP é feita no ator, então pedir uma listagem durante uma
  transferência espera o job atual.
- O smoke real (`SSHC_GUI_SMOKE=1` + pyftpdlib anônimo) conectou, listou e
  mostrou a aba FTP; a suíte cobre o servidor próprio.

### 13.1 Evolução 0.6.0

- **Retomada:** downloads mantêm o `.part` em queda/erro e continuam com
  `REST`; uploads gravam `<destino>.part` no servidor, retomam pelo tamanho do
  temporário e só então fazem `RNFR`/`RNTO`. Cancelamento explícito remove o
  `.part` local e tenta remover o remoto.
- **Retry:** jobs `Interrupted` ganharam **Retomar** na fila; o retry usa
  `Overwrite` para não repetir conflitos de arquivos já concluídos. O `.part`
  sobrevive à reconexão e é a fonte do offset.
- **Segunda conexão:** o ator abre uma conexão de controle auxiliar para
  `List`/`Mkdir`/`Rename`/`Delete`/`Chmod`; se o servidor recusar, cai para a
  principal com aviso na nota. A transferência continua uma por vez.
- **Testes:** o `TestFtpServer` aprendeu `REST`, `REST STREAM`, `STOR` com
  offset, queda no meio de RETR/STOR e recusa da segunda conexão. Cobertura
  nova: retomada de download/upload, listagem durante transferência e fallback
  sem a segunda sessão.
- **Limites mantidos:** sem FTPS/TLS, modo ativo, IPv6/EPSV dedicado, ABOR ou
  codificação não-UTF8. Servidor sem `REST` reinicia; servidor sem rename deixa
  o `.part` remoto. O retry não pula arquivos já concluídos; usa Overwrite.
