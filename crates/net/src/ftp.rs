//! Ator FTP: thread própria com o cliente bloqueante suppaftp.
//!
//! Mesmo contrato do ator SFTP: a UI manda RemoteCmd e recebe RemoteEvent.
//! Há uma única conexão de controle por aba, então as transferências são
//! serializadas; o resto (listagem, ops, conflito) compartilha o mesmo canal.

use crate::remote::{
    ConflictDecision, ConflictPolicy, Direction, JobOutcome, RemoteCmd, RemoteEntry, RemoteEvent,
    RemoteKind,
};
use sshc_core::Session;
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use suppaftp::list::{File as FtpFile, PosixPexQuery};
use suppaftp::types::FileType;
use suppaftp::{FtpError, FtpStream, Status};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
const TCP_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const DATA_POLL: Duration = Duration::from_millis(250);
const IDLE_POLL: Duration = Duration::from_millis(500);
const NOOP_INTERVAL: Duration = Duration::from_secs(30);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const CHUNK_SIZE: usize = 64 * 1024;

/// Credenciais de uma conexão FTP. A senha só vive em memória.
#[derive(Debug, Clone)]
pub struct FtpCredentials {
    pub user: String,
    pub password: String,
    pub anonymous: bool,
}

/// Erro de conexão/login. A GUI separa para abrir o diálogo de senha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FtpConnectError {
    Auth(String),
    Failed(String),
}

impl FtpConnectError {
    pub fn message(&self) -> &str {
        match self {
            Self::Auth(message) | Self::Failed(message) => message,
        }
    }
}

/// Conexão FTP em segundo plano.
pub struct FtpConnection {
    commands: Sender<RemoteCmd>,
    /// Conexão auxiliar para List/ops enquanto a principal transfere.
    browse: Option<Sender<RemoteCmd>>,
    pub events: Receiver<RemoteEvent>,
    closed: Arc<AtomicBool>,
    pub note: String,
    pub home: Option<String>,
}

fn is_browse_command(command: &RemoteCmd) -> bool {
    matches!(
        command,
        RemoteCmd::List { .. }
            | RemoteCmd::Mkdir { .. }
            | RemoteCmd::Rename { .. }
            | RemoteCmd::Delete { .. }
            | RemoteCmd::Chmod { .. }
    )
}

impl FtpConnection {
    pub fn send(&self, command: RemoteCmd) -> bool {
        if is_browse_command(&command) {
            if let Some(browse) = &self.browse {
                if browse.send(command.clone()).is_ok() {
                    return true;
                }
            }
        }
        self.commands.send(command).is_ok()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

impl Drop for FtpConnection {
    fn drop(&mut self) {
        let _ = self.commands.send(RemoteCmd::Disconnect);
        if let Some(browse) = &self.browse {
            let _ = browse.send(RemoteCmd::Disconnect);
        }
    }
}

#[derive(Debug)]
enum JobError {
    Cancelled,
    Failed(String),
    Disconnected(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlannedKind {
    Directory,
    File,
}

#[derive(Debug, Clone)]
struct PlannedItem {
    kind: PlannedKind,
    remote: String,
    local: PathBuf,
    size: u64,
}

#[derive(Debug, Default)]
struct Planned {
    items: Vec<PlannedItem>,
    bytes_total: u64,
    ignored_links: u64,
}

#[derive(Debug, Clone)]
struct RemoteStat {
    kind: RemoteKind,
    size: u64,
}

#[derive(Debug, Clone)]
enum JobSource {
    Remote(String),
    Local(PathBuf),
}

#[derive(Debug, Clone)]
enum JobDest {
    Local(PathBuf),
    Remote(String),
}

struct Job {
    id: u64,
    direction: Direction,
    sources: Vec<JobSource>,
    dest: JobDest,
    policy: ConflictPolicy,
    cancel: Arc<AtomicBool>,
}

struct Hints {
    note: String,
    home: Option<String>,
    has_mlsd: bool,
    has_rest: bool,
}

struct ReadyInfo {
    note: String,
    home: Option<String>,
    browse: Option<Sender<RemoteCmd>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerRole {
    Main,
    Browse,
}

struct Worker {
    role: WorkerRole,
    session: Session,
    creds: FtpCredentials,
    ftp: FtpStream,
    hints: Hints,
    commands: Receiver<RemoteCmd>,
    events: Sender<RemoteEvent>,
    closed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    deferred: VecDeque<RemoteCmd>,
    queue: VecDeque<Job>,
    last_noop: Instant,
    needs_reconnect: bool,
}

/// Abre a conexão e espera login, PWD e FEAT ficarem prontos.
pub fn connect(session: &Session, creds: FtpCredentials) -> Result<FtpConnection, FtpConnectError> {
    let session = session.clone();
    let endpoint = format!("{}:{}", session.host, session.port);
    let (command_tx, command_rx) = channel::<RemoteCmd>();
    let (event_tx, event_rx) = channel::<RemoteEvent>();
    let (ready_tx, ready_rx) = channel::<Result<ReadyInfo, FtpConnectError>>();
    let closed = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let closed_thread = closed.clone();
    let stop_thread = stop.clone();
    thread::spawn(move || {
        let (main_ftp, main_hints) = match open_ftp(&session, &creds) {
            Ok(opened) => opened,
            Err(error) => {
                let _ = ready_tx.send(Err(error));
                closed_thread.store(true, Ordering::Relaxed);
                return;
            }
        };
        // A segunda conexão é opcional: se o servidor limitar sessões, o
        // explorer continua com a principal e as listagens esperam o job.
        let browse = open_ftp(&session, &creds).ok();
        let (browse_tx, browse_rx) = if browse.is_some() {
            let (tx, rx) = channel::<RemoteCmd>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let note = if browse.is_some() {
            main_hints.note.clone()
        } else {
            format!(
                "{} · uma conexão (servidor recusou a segunda)",
                main_hints.note
            )
        };
        let info = ReadyInfo {
            note,
            home: main_hints.home.clone(),
            browse: browse_tx,
        };
        if ready_tx.send(Ok(info)).is_err() {
            closed_thread.store(true, Ordering::Relaxed);
            return;
        }

        if let (Some((browse_ftp, browse_hints)), Some(browse_commands)) = (browse, browse_rx) {
            let browse_closed = Arc::new(AtomicBool::new(false));
            let browse_stop = Arc::new(AtomicBool::new(false));
            let browse_events = event_tx.clone();
            let browse_session = session.clone();
            let browse_creds = creds.clone();
            thread::spawn(move || {
                let worker = Worker {
                    role: WorkerRole::Browse,
                    session: browse_session,
                    creds: browse_creds,
                    ftp: browse_ftp,
                    hints: browse_hints,
                    commands: browse_commands,
                    events: browse_events,
                    closed: browse_closed,
                    stop: browse_stop,
                    deferred: VecDeque::new(),
                    queue: VecDeque::new(),
                    last_noop: Instant::now(),
                    needs_reconnect: false,
                };
                worker.run();
            });
        }

        let worker = Worker {
            role: WorkerRole::Main,
            session,
            creds,
            ftp: main_ftp,
            hints: main_hints,
            commands: command_rx,
            events: event_tx,
            closed: closed_thread,
            stop: stop_thread,
            deferred: VecDeque::new(),
            queue: VecDeque::new(),
            last_noop: Instant::now(),
            needs_reconnect: false,
        };
        worker.run();
    });

    match ready_rx.recv_timeout(CONNECT_TIMEOUT) {
        Ok(Ok(info)) => Ok(FtpConnection {
            commands: command_tx,
            browse: info.browse,
            events: event_rx,
            closed,
            note: info.note,
            home: info.home,
        }),
        Ok(Err(error)) => {
            closed.store(true, Ordering::Relaxed);
            Err(error)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            closed.store(true, Ordering::Relaxed);
            Err(FtpConnectError::Failed(format!(
                "tempo esgotado conectando em {endpoint}"
            )))
        }
    }
}

fn open_ftp(
    session: &Session,
    creds: &FtpCredentials,
) -> Result<(FtpStream, Hints), FtpConnectError> {
    let stream = open_tcp(&session.host, session.port)?;
    let mut ftp = FtpStream::connect_with_stream(stream)
        .map_err(|error| connect_error("abrindo a conexão", error))?;
    let _ = ftp.get_ref().set_read_timeout(Some(IO_TIMEOUT));
    let _ = ftp.get_ref().set_write_timeout(Some(IO_TIMEOUT));
    ftp.set_passive_nat_workaround(true);

    let welcome = ftp
        .get_welcome_msg()
        .map(clean_note)
        .filter(|note| !note.is_empty());

    let user = if creds.anonymous || creds.user.trim().is_empty() {
        "anonymous".to_string()
    } else {
        creds.user.clone()
    };
    ftp.login(user.as_str(), creds.password.as_str())
        .map_err(|error| connect_error("autenticando", error))?;

    let _ = ftp.transfer_type(FileType::Binary);

    let features = ftp.feat().unwrap_or_default();
    let has = |name: &str| features.keys().any(|key| key.eq_ignore_ascii_case(name));
    let has_mlsd = has("MLSD");
    let has_utf8 = has("UTF8");
    let has_rest = has("REST");
    if has_utf8 {
        let _ = ftp.opts("UTF8", Some("ON"));
    }

    let home = ftp
        .pwd()
        .ok()
        .and_then(|path| normalize_ftp(&path))
        .or_else(|| Some("/".to_string()));

    let syst = ftp
        .custom_command("SYST", &[Status::System, Status::Name])
        .ok()
        .and_then(|response| response.as_string().ok())
        .map(|body| clean_note(&body))
        .filter(|body| !body.is_empty());

    let note = match (welcome, syst) {
        (Some(welcome), Some(syst)) => format!("{welcome} · {syst}"),
        (Some(welcome), None) => welcome,
        (None, Some(syst)) => syst,
        (None, None) => format!("FTP em {}:{}", session.host, session.port),
    };

    Ok((
        ftp,
        Hints {
            note,
            home,
            has_mlsd,
            has_rest,
        },
    ))
}

fn open_tcp(host: &str, port: u16) -> Result<TcpStream, FtpConnectError> {
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|error| FtpConnectError::Failed(format!("resolvendo {host}:{port}: {error}")))?;
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, TCP_TIMEOUT) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                return Ok(stream);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(FtpConnectError::Failed(format!(
        "conectando em {host}:{port}: {}",
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "nenhum endereço".to_string())
    )))
}

fn connect_error(context: &str, error: FtpError) -> FtpConnectError {
    let message = format!("{context}: {}", friendly_error(&error));
    if is_auth_error(&error) {
        FtpConnectError::Auth(message)
    } else {
        FtpConnectError::Failed(message)
    }
}

impl Worker {
    fn run(mut self) {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
            if self.needs_reconnect && !self.reconnect() {
                break;
            }
            if let Some(command) = self.deferred.pop_front() {
                self.dispatch(command);
                continue;
            }
            if let Some(job) = self.queue.pop_front() {
                self.run_job(job);
                continue;
            }
            match self.commands.recv_timeout(IDLE_POLL) {
                Ok(command) => self.dispatch(command),
                Err(RecvTimeoutError::Timeout) => self.idle(),
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.closed.store(true, Ordering::Relaxed);
        let _ = self.ftp.quit();
    }

    fn idle(&mut self) {
        if self.last_noop.elapsed() < NOOP_INTERVAL {
            return;
        }
        match self.ftp.noop() {
            Ok(()) => self.last_noop = Instant::now(),
            Err(error) => {
                let reason = format!("conexão FTP caiu: {}", friendly_error(&error));
                self.connection_lost(reason);
            }
        }
    }

    fn reconnect(&mut self) -> bool {
        match open_ftp(&self.session, &self.creds) {
            Ok((ftp, hints)) => {
                self.ftp = ftp;
                self.hints = hints;
                self.last_noop = Instant::now();
                self.needs_reconnect = false;
                true
            }
            Err(error) => {
                let reason = format!("reconectando: {}", error.message());
                self.connection_lost(reason);
                false
            }
        }
    }

    fn connection_lost(&mut self, reason: String) {
        if self.role == WorkerRole::Main {
            let _ = self.events.send(RemoteEvent::Closed { reason });
        }
        self.stop.store(true, Ordering::Relaxed);
        self.closed.store(true, Ordering::Relaxed);
        self.needs_reconnect = false;
    }

    fn emit(&self, event: RemoteEvent) {
        let _ = self.events.send(event);
    }

    fn dispatch(&mut self, command: RemoteCmd) {
        if self.role == WorkerRole::Browse
            && !matches!(
                &command,
                RemoteCmd::List { .. }
                    | RemoteCmd::Mkdir { .. }
                    | RemoteCmd::Rename { .. }
                    | RemoteCmd::Delete { .. }
                    | RemoteCmd::Chmod { .. }
                    | RemoteCmd::Disconnect
            )
        {
            return;
        }
        match command {
            RemoteCmd::List { id, path } => self.handle_list(id, path),
            RemoteCmd::Mkdir { id, path } => {
                let result = normalize_ftp(&path)
                    .ok_or_else(|| JobError::Failed(format!("caminho remoto inválido: {path}")))
                    .and_then(|path| {
                        self.ftp
                            .mkdir(&path)
                            .map_err(|error| ftp_job_error("criando pasta", error))
                    });
                self.finish_op(id, result);
            }
            RemoteCmd::Rename { id, from, to } => {
                let result = (|| {
                    let from = normalize_ftp(&from).ok_or_else(|| {
                        JobError::Failed(format!("caminho remoto inválido: {from}"))
                    })?;
                    let to = normalize_ftp(&to).ok_or_else(|| {
                        JobError::Failed(format!("caminho remoto inválido: {to}"))
                    })?;
                    self.ftp
                        .rename(&from, &to)
                        .map_err(|error| ftp_job_error("renomeando", error))
                })();
                self.finish_op(id, result);
            }
            RemoteCmd::Delete {
                id,
                paths,
                recursive: _,
            } => {
                let mut result = Ok(());
                for path in paths {
                    if let Err(error) = self.delete_path(&path) {
                        result = Err(error);
                        break;
                    }
                }
                self.finish_op(id, result);
            }
            RemoteCmd::Chmod { id, .. } => {
                self.finish_op(
                    id,
                    Err(JobError::Failed("FTP não suporta chmod".to_string())),
                );
            }
            RemoteCmd::Download {
                job_id,
                sources,
                dest,
                policy,
            } => {
                self.queue.push_back(Job {
                    id: job_id,
                    direction: Direction::Download,
                    sources: sources.into_iter().map(JobSource::Remote).collect(),
                    dest: JobDest::Local(dest),
                    policy,
                    cancel: Arc::new(AtomicBool::new(false)),
                });
            }
            RemoteCmd::Upload {
                job_id,
                sources,
                dest,
                policy,
            } => {
                self.queue.push_back(Job {
                    id: job_id,
                    direction: Direction::Upload,
                    sources: sources.into_iter().map(JobSource::Local).collect(),
                    dest: JobDest::Remote(dest),
                    policy,
                    cancel: Arc::new(AtomicBool::new(false)),
                });
            }
            RemoteCmd::ResolveConflict { .. } => {}
            RemoteCmd::Cancel { job_id } => {
                if let Some(position) = self.queue.iter().position(|job| job.id == job_id) {
                    self.queue.remove(position);
                    self.emit(RemoteEvent::JobDone {
                        id: job_id,
                        outcome: JobOutcome::Cancelled,
                    });
                }
            }
            RemoteCmd::Disconnect => {
                self.stop.store(true, Ordering::Relaxed);
            }
        }
    }

    fn handle_list(&mut self, id: u64, requested: String) {
        let path = if requested.trim().is_empty() {
            self.hints.home.clone().unwrap_or_else(|| "/".to_string())
        } else {
            requested
        };
        match self.list_remote(&path) {
            Ok((resolved, entries)) => {
                self.emit(RemoteEvent::Listed {
                    id,
                    path: resolved,
                    result: Ok(entries),
                });
            }
            Err(JobError::Disconnected(reason)) => {
                self.emit(RemoteEvent::Listed {
                    id,
                    path,
                    result: Err(reason.clone()),
                });
                self.connection_lost(reason);
            }
            Err(JobError::Failed(message)) => {
                self.emit(RemoteEvent::Listed {
                    id,
                    path,
                    result: Err(message),
                });
            }
            Err(JobError::Cancelled) => {}
        }
    }

    fn finish_op(&mut self, id: u64, result: Result<(), JobError>) {
        match result {
            Ok(()) => self.emit(RemoteEvent::OpDone { id, result: Ok(()) }),
            Err(JobError::Failed(message)) => self.emit(RemoteEvent::OpDone {
                id,
                result: Err(message),
            }),
            Err(JobError::Cancelled) => self.emit(RemoteEvent::OpDone {
                id,
                result: Err("cancelado".to_string()),
            }),
            Err(JobError::Disconnected(reason)) => {
                self.emit(RemoteEvent::OpDone {
                    id,
                    result: Err(reason.clone()),
                });
                self.connection_lost(reason);
            }
        }
    }

    fn list_remote(&mut self, requested: &str) -> Result<(String, Vec<RemoteEntry>), JobError> {
        let path = normalize_ftp(requested)
            .ok_or_else(|| JobError::Failed(format!("caminho remoto inválido: {requested}")))?;
        let mut use_mlsd = self.hints.has_mlsd;
        let ftp = &mut self.ftp;
        ftp.cwd(&path)
            .map_err(|error| ftp_job_error("entrando na pasta", error))?;
        let base = ftp
            .pwd()
            .ok()
            .and_then(|value| normalize_ftp(&value))
            .unwrap_or_else(|| path.clone());
        let lines = if use_mlsd {
            match ftp.mlsd(None) {
                Ok(lines) => lines,
                Err(error) if is_unsupported(&error) => {
                    use_mlsd = false;
                    ftp.list(None)
                        .map_err(|error| ftp_job_error("listando", error))?
                }
                Err(error) => return Err(ftp_job_error("listando", error)),
            }
        } else {
            ftp.list(None)
                .map_err(|error| ftp_job_error("listando", error))?
        };
        if !use_mlsd {
            self.hints.has_mlsd = false;
        }

        let mut entries = Vec::new();
        for line in lines {
            let Some(file) = parse_ftp_file(&line, use_mlsd) else {
                continue;
            };
            let name = file.name().to_string();
            if name == "." || name == ".." {
                continue;
            }
            entries.push(entry_from_file(&base, &file, &name));
        }
        Ok((base, entries))
    }

    fn stat_remote(&mut self, requested: &str) -> Result<Option<RemoteStat>, JobError> {
        let path = normalize_ftp(requested)
            .ok_or_else(|| JobError::Failed(format!("caminho remoto inválido: {requested}")))?;
        if self.hints.has_mlsd {
            if let Ok(line) = self.ftp.mlst(Some(&path)) {
                if let Ok(file) = FtpFile::from_mlsx_line(&line) {
                    return Ok(Some(stat_from_file(&file)));
                }
            }
        }

        match self.ftp.size(&path) {
            Ok(size) => {
                return Ok(Some(RemoteStat {
                    kind: RemoteKind::File,
                    size: size as u64,
                }));
            }
            Err(error) if is_disconnect(&error) => {
                return Err(ftp_job_error("consultando", error));
            }
            Err(_) => {}
        }

        let previous = self.ftp.pwd().ok();
        if self.ftp.cwd(&path).is_ok() {
            if let Some(previous) = previous {
                let _ = self.ftp.cwd(previous);
            }
            return Ok(Some(RemoteStat {
                kind: RemoteKind::Dir,
                size: 0,
            }));
        }
        Ok(None)
    }

    fn delete_path(&mut self, requested: &str) -> Result<(), JobError> {
        let path = normalize_ftp(requested)
            .ok_or_else(|| JobError::Failed(format!("caminho remoto inválido: {requested}")))?;
        match self.ftp.rm(&path) {
            Ok(()) => Ok(()),
            Err(error) if is_disconnect(&error) => Err(ftp_job_error("excluindo", error)),
            Err(error) => {
                let previous = self.ftp.pwd().ok();
                if self.ftp.cwd(&path).is_err() {
                    if let Some(previous) = previous {
                        let _ = self.ftp.cwd(previous);
                    }
                    return Err(ftp_job_error("excluindo", error));
                }
                if let Some(previous) = previous {
                    let _ = self.ftp.cwd(previous);
                }
                let (_base, entries) = self.list_remote(&path)?;
                for entry in entries {
                    self.delete_path(&entry.path)?;
                }
                self.ftp
                    .rmdir(&path)
                    .map_err(|error| ftp_job_error("removendo pasta", error))
            }
        }
    }

    fn ensure_remote_dir(&mut self, requested: &str) -> Result<(), JobError> {
        let path = normalize_ftp(requested)
            .ok_or_else(|| JobError::Failed(format!("caminho remoto inválido: {requested}")))?;
        if path == "/" {
            return Ok(());
        }
        if self.remote_dir_exists(&path)? {
            return Ok(());
        }
        if let Some(parent) = parent_ftp(&path) {
            self.ensure_remote_dir(&parent)?;
        }
        match self.ftp.mkdir(&path) {
            Ok(()) => Ok(()),
            Err(error) => {
                if self.remote_dir_exists(&path)? {
                    Ok(())
                } else {
                    Err(ftp_job_error("criando pasta", error))
                }
            }
        }
    }

    fn remote_dir_exists(&mut self, path: &str) -> Result<bool, JobError> {
        let previous = self.ftp.pwd().ok();
        let exists = self.ftp.cwd(path).is_ok();
        if let Some(previous) = previous {
            let _ = self.ftp.cwd(previous);
        }
        Ok(exists)
    }

    fn plan_download(&mut self, job: &Job) -> Result<Planned, JobError> {
        let JobDest::Local(dest_root) = &job.dest else {
            return Err(JobError::Failed("download sem destino local".to_string()));
        };
        let mut plan = Planned::default();
        let mut seen = HashSet::new();
        for source in &job.sources {
            let JobSource::Remote(remote) = source else {
                return Err(JobError::Failed("download com origem local".to_string()));
            };
            if is_root(remote) {
                return Err(JobError::Failed("não é possível baixar a raiz".to_string()));
            }
            let name = remote_file_name(remote)
                .ok_or_else(|| JobError::Failed(format!("caminho remoto inválido: {remote}")))?
                .to_string();
            let stat = self.stat_remote(remote)?.ok_or_else(|| {
                JobError::Failed(format!("caminho remoto não encontrado: {remote}"))
            })?;
            self.plan_download_entry(
                remote, &name, dest_root, stat.kind, stat.size, &mut plan, &mut seen, true,
            )?;
        }
        Ok(plan)
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_download_entry(
        &mut self,
        remote: &str,
        rel: &str,
        dest_root: &Path,
        kind: RemoteKind,
        size: u64,
        plan: &mut Planned,
        seen: &mut HashSet<PathBuf>,
        selected: bool,
    ) -> Result<(), JobError> {
        let local = crate::remote::local_dest(dest_root, rel)
            .map_err(|error| JobError::Failed(format!("destino inválido: {error:#}")))?;
        match kind {
            RemoteKind::Dir => {
                plan.items.push(PlannedItem {
                    kind: PlannedKind::Directory,
                    remote: remote.to_string(),
                    local,
                    size: 0,
                });
                let (_base, entries) = self.list_remote(remote)?;
                for entry in entries {
                    let child_rel = format!("{rel}/{}", entry.name);
                    match entry.kind {
                        RemoteKind::Dir => self.plan_download_entry(
                            &entry.path,
                            &child_rel,
                            dest_root,
                            entry.kind,
                            entry.size,
                            plan,
                            seen,
                            false,
                        )?,
                        RemoteKind::File => {
                            let child_local = crate::remote::local_dest(dest_root, &child_rel)
                                .map_err(|error| {
                                    JobError::Failed(format!("destino inválido: {error:#}"))
                                })?;
                            if !seen.insert(child_local.clone()) {
                                return Err(JobError::Failed(format!(
                                    "dois itens para o mesmo destino: {}",
                                    child_local.display()
                                )));
                            }
                            plan.bytes_total += entry.size;
                            plan.items.push(PlannedItem {
                                kind: PlannedKind::File,
                                remote: entry.path,
                                local: child_local,
                                size: entry.size,
                            });
                        }
                        RemoteKind::Symlink | RemoteKind::Other => {
                            plan.ignored_links += 1;
                        }
                    }
                }
                Ok(())
            }
            RemoteKind::File => {
                if !seen.insert(local.clone()) {
                    return Err(JobError::Failed(format!(
                        "dois itens para o mesmo destino: {}",
                        local.display()
                    )));
                }
                plan.bytes_total += size;
                plan.items.push(PlannedItem {
                    kind: PlannedKind::File,
                    remote: remote.to_string(),
                    local,
                    size,
                });
                Ok(())
            }
            RemoteKind::Symlink => {
                if selected {
                    match self.ftp.size(remote) {
                        Ok(size) => {
                            if !seen.insert(local.clone()) {
                                return Err(JobError::Failed(format!(
                                    "dois itens para o mesmo destino: {}",
                                    local.display()
                                )));
                            }
                            plan.bytes_total += size as u64;
                            plan.items.push(PlannedItem {
                                kind: PlannedKind::File,
                                remote: remote.to_string(),
                                local,
                                size: size as u64,
                            });
                        }
                        Err(_) => plan.ignored_links += 1,
                    }
                } else {
                    plan.ignored_links += 1;
                }
                Ok(())
            }
            RemoteKind::Other => {
                plan.ignored_links += 1;
                Ok(())
            }
        }
    }

    fn plan_upload(&mut self, job: &Job) -> Result<Planned, JobError> {
        let JobDest::Remote(dest) = &job.dest else {
            return Err(JobError::Failed("upload sem destino remoto".to_string()));
        };
        let dest = normalize_ftp(dest)
            .ok_or_else(|| JobError::Failed(format!("caminho remoto inválido: {dest}")))?;
        let mut plan = Planned::default();
        let mut seen = HashSet::new();
        for source in &job.sources {
            let JobSource::Local(path) = source else {
                return Err(JobError::Failed("upload com origem remota".to_string()));
            };
            self.plan_local(path, &dest, &mut plan, &mut seen, true)?;
        }
        Ok(plan)
    }

    fn plan_local(
        &mut self,
        path: &Path,
        remote_parent: &str,
        plan: &mut Planned,
        seen: &mut HashSet<String>,
        selected: bool,
    ) -> Result<(), JobError> {
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| JobError::Failed(format!("lendo {}: {error}", path.display())))?;
        if metadata.file_type().is_symlink() {
            if !selected {
                plan.ignored_links += 1;
                return Ok(());
            }
            let target = fs::metadata(path).map_err(|error| {
                JobError::Failed(format!("seguindo link {}: {error}", path.display()))
            })?;
            if !target.is_file() {
                return Err(JobError::Failed(format!(
                    "link simbólico para pasta não é suportado: {}",
                    path.display()
                )));
            }
            return self.push_local_file(path, remote_parent, target.len(), plan, seen);
        }
        if metadata.is_dir() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    JobError::Failed(format!("nome de pasta inválido: {}", path.display()))
                })?;
            let remote = join_ftp(remote_parent, name);
            plan.items.push(PlannedItem {
                kind: PlannedKind::Directory,
                remote: remote.clone(),
                local: path.to_path_buf(),
                size: 0,
            });
            let mut children = Vec::new();
            for entry in fs::read_dir(path).map_err(|error| {
                JobError::Failed(format!("listando {}: {error}", path.display()))
            })? {
                let entry = entry.map_err(|error| {
                    JobError::Failed(format!("listando {}: {error}", path.display()))
                })?;
                children.push(entry.path());
            }
            children.sort();
            for child in children {
                self.plan_local(&child, &remote, plan, seen, false)?;
            }
            return Ok(());
        }
        if metadata.is_file() {
            return self.push_local_file(path, remote_parent, metadata.len(), plan, seen);
        }
        plan.ignored_links += 1;
        Ok(())
    }

    fn push_local_file(
        &mut self,
        path: &Path,
        remote_parent: &str,
        size: u64,
        plan: &mut Planned,
        seen: &mut HashSet<String>,
    ) -> Result<(), JobError> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| JobError::Failed(format!("nome inválido: {}", path.display())))?;
        let remote = join_ftp(remote_parent, name);
        if !seen.insert(remote.clone()) {
            return Err(JobError::Failed(format!(
                "dois itens para o mesmo destino remoto: {remote}"
            )));
        }
        plan.bytes_total += size;
        plan.items.push(PlannedItem {
            kind: PlannedKind::File,
            remote,
            local: path.to_path_buf(),
            size,
        });
        Ok(())
    }

    fn run_job(&mut self, job: Job) {
        let plan = match job.direction {
            Direction::Download => self.plan_download(&job),
            Direction::Upload => self.plan_upload(&job),
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(JobError::Cancelled) => {
                self.emit(RemoteEvent::JobDone {
                    id: job.id,
                    outcome: JobOutcome::Cancelled,
                });
                return;
            }
            Err(JobError::Failed(message)) => {
                self.emit(RemoteEvent::JobDone {
                    id: job.id,
                    outcome: JobOutcome::Failed(message),
                });
                return;
            }
            Err(JobError::Disconnected(reason)) => {
                self.connection_lost(reason);
                return;
            }
        };

        let items_total = plan.items.len() as u64;
        self.emit(RemoteEvent::JobStarted {
            id: job.id,
            items_total,
            bytes_total: Some(plan.bytes_total),
        });
        let mut progress = Progress::new(&self.events, job.id, plan.bytes_total);
        let mut apply_all: Option<ConflictDecision> = None;

        for item in &plan.items {
            if self.stop.load(Ordering::Relaxed) || job.cancel.load(Ordering::Relaxed) {
                self.emit(RemoteEvent::JobDone {
                    id: job.id,
                    outcome: JobOutcome::Cancelled,
                });
                return;
            }
            let result = match (job.direction, item.kind) {
                (Direction::Download, PlannedKind::Directory) => fs::create_dir_all(&item.local)
                    .map_err(|error| {
                        JobError::Failed(format!("criando {}: {error}", item.local.display()))
                    }),
                (Direction::Upload, PlannedKind::Directory) => self.ensure_remote_dir(&item.remote),
                (Direction::Download, PlannedKind::File) => {
                    let mut dest = item.local.clone();
                    if dest.exists() {
                        match self.conflict_decision(
                            &job,
                            Direction::Download,
                            &item.remote,
                            &dest.display().to_string(),
                            item.size,
                            fs::metadata(&dest).map(|meta| meta.len()).unwrap_or(0),
                            &mut apply_all,
                        ) {
                            Ok(ConflictDecision::Skip) => {
                                progress.item_done();
                                continue;
                            }
                            Ok(ConflictDecision::Rename) => dest = numbered_local(&dest),
                            Ok(ConflictDecision::Overwrite) => {}
                            Err(error) => {
                                self.finish_job_error(&job, error);
                                return;
                            }
                        }
                    }
                    self.download_file(&job, &item.remote, &dest, item.size, &mut progress)
                }
                (Direction::Upload, PlannedKind::File) => {
                    let stat = match self.stat_remote(&item.remote) {
                        Ok(stat) => stat,
                        Err(error) => {
                            self.finish_job_error(&job, error);
                            return;
                        }
                    };
                    let mut dest = item.remote.clone();
                    match stat {
                        None => {}
                        Some(stat) if stat.kind == RemoteKind::File => {
                            let local_size = fs::metadata(&item.local)
                                .map(|meta| meta.len())
                                .unwrap_or(0);
                            match self.conflict_decision(
                                &job,
                                Direction::Upload,
                                &item.local.display().to_string(),
                                &dest,
                                local_size,
                                stat.size,
                                &mut apply_all,
                            ) {
                                Ok(ConflictDecision::Skip) => {
                                    progress.item_done();
                                    continue;
                                }
                                Ok(ConflictDecision::Rename) => match self.numbered_remote(&dest) {
                                    Ok(numbered) => dest = numbered,
                                    Err(error) => {
                                        self.finish_job_error(&job, error);
                                        return;
                                    }
                                },
                                Ok(ConflictDecision::Overwrite) => {}
                                Err(error) => {
                                    self.finish_job_error(&job, error);
                                    return;
                                }
                            }
                        }
                        Some(stat) if stat.kind == RemoteKind::Dir => {
                            self.finish_job_error(
                                &job,
                                JobError::Failed(format!("o destino {} é uma pasta", item.remote)),
                            );
                            return;
                        }
                        Some(_) => {
                            self.finish_job_error(
                                &job,
                                JobError::Failed(format!(
                                    "o destino {} é um link simbólico; remova antes",
                                    item.remote
                                )),
                            );
                            return;
                        }
                    }
                    self.upload_file(&job, &item.local, &dest, &mut progress)
                }
            };
            if let Err(error) = result {
                self.finish_job_error(&job, error);
                return;
            }
            if item.kind == PlannedKind::Directory {
                progress.item_done();
            }
        }

        progress.finish(items_total, plan.bytes_total, "");
        self.emit(RemoteEvent::JobDone {
            id: job.id,
            outcome: JobOutcome::Completed {
                ignored_links: plan.ignored_links,
            },
        });
    }

    fn finish_job_error(&mut self, job: &Job, error: JobError) {
        match error {
            JobError::Cancelled => self.emit(RemoteEvent::JobDone {
                id: job.id,
                outcome: JobOutcome::Cancelled,
            }),
            JobError::Failed(message) => {
                // Um erro de dados pode ter deixado o controle vivo. Só
                // anuncia Failed se o NOOP confirmar que a sessão responde;
                // caso contrário a aba precisa ver Closed.
                match self.ftp.noop() {
                    Ok(()) => {
                        self.emit(RemoteEvent::JobDone {
                            id: job.id,
                            outcome: JobOutcome::Failed(message),
                        });
                        self.needs_reconnect = true;
                    }
                    Err(error) => {
                        let reason = format!("{message}; controle FTP: {}", friendly_error(&error));
                        self.connection_lost(reason);
                    }
                }
            }
            JobError::Disconnected(reason) => {
                self.connection_lost(reason);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn conflict_decision(
        &mut self,
        job: &Job,
        direction: Direction,
        source: &str,
        dest: &str,
        source_size: u64,
        dest_size: u64,
        apply_all: &mut Option<ConflictDecision>,
    ) -> Result<ConflictDecision, JobError> {
        match job.policy {
            ConflictPolicy::Overwrite => Ok(ConflictDecision::Overwrite),
            ConflictPolicy::Skip => Ok(ConflictDecision::Skip),
            ConflictPolicy::Ask => self.conflict(
                job,
                direction,
                source,
                dest,
                source_size,
                dest_size,
                apply_all,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn conflict(
        &mut self,
        job: &Job,
        direction: Direction,
        source: &str,
        dest: &str,
        source_size: u64,
        dest_size: u64,
        apply_all: &mut Option<ConflictDecision>,
    ) -> Result<ConflictDecision, JobError> {
        if let Some(decision) = *apply_all {
            return Ok(decision);
        }
        self.emit(RemoteEvent::Conflict {
            id: job.id,
            direction,
            source: source.to_string(),
            dest: dest.to_string(),
            source_size,
            dest_size,
        });
        loop {
            if job.cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
                return Err(JobError::Cancelled);
            }
            match self.commands.recv_timeout(DATA_POLL) {
                Ok(RemoteCmd::ResolveConflict {
                    job_id,
                    decision,
                    apply_all: all,
                }) if job_id == job.id => {
                    if all {
                        *apply_all = Some(decision);
                    }
                    return Ok(decision);
                }
                Ok(RemoteCmd::Cancel { job_id }) if job_id == job.id => {
                    job.cancel.store(true, Ordering::Relaxed);
                    return Err(JobError::Cancelled);
                }
                Ok(RemoteCmd::Disconnect) => {
                    self.stop.store(true, Ordering::Relaxed);
                    return Err(JobError::Cancelled);
                }
                Ok(other) => self.deferred.push_back(other),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(JobError::Disconnected("canal da UI caiu".to_string()));
                }
            }
        }
    }

    fn drain_control(&mut self, job: &Job) -> Result<(), JobError> {
        loop {
            match self.commands.try_recv() {
                Ok(RemoteCmd::Cancel { job_id }) if job_id == job.id => {
                    job.cancel.store(true, Ordering::Relaxed);
                }
                Ok(RemoteCmd::Disconnect) => {
                    self.stop.store(true, Ordering::Relaxed);
                }
                Ok(other) => self.deferred.push_back(other),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(JobError::Disconnected("canal da UI caiu".to_string()));
                }
            }
        }
        if job.cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
            self.needs_reconnect = true;
            return Err(JobError::Cancelled);
        }
        Ok(())
    }

    fn download_file(
        &mut self,
        job: &Job,
        remote: &str,
        local: &Path,
        size: u64,
        progress: &mut Progress,
    ) -> Result<(), JobError> {
        let part = part_path(local);
        let mut offset = local_part_len(&part);
        if offset > size {
            let _ = fs::remove_file(&part);
            offset = 0;
        }
        if offset > 0 && size > 0 {
            if self.hints.has_rest {
                match self.ftp.resume_transfer(offset as usize) {
                    Ok(()) => {}
                    Err(error) if is_unsupported(&error) => {
                        self.hints.has_rest = false;
                        let _ = fs::remove_file(&part);
                        offset = 0;
                    }
                    Err(error) => {
                        return Err(ftp_job_error("retomando download", error));
                    }
                }
            } else {
                let _ = fs::remove_file(&part);
                offset = 0;
            }
        }

        let mut guard = PartGuard::new(part.clone());
        let mut output = OpenOptions::new()
            .create(true)
            .write(true)
            .append(offset > 0)
            .truncate(offset == 0)
            .open(&part)
            .map_err(|error| JobError::Failed(format!("criando {}: {error}", part.display())))?;
        progress.seed(offset);
        if size > 0 && offset == size {
            drop(output);
            if let Err(error) = fs::rename(&part, local) {
                guard.preserve();
                return Err(JobError::Failed(format!(
                    "renomeando {}: {error}",
                    part.display()
                )));
            }
            guard.disarm();
            progress.item_done();
            return Ok(());
        }

        let mut input = match self.ftp.retr_as_stream(remote) {
            Ok(input) => input,
            Err(error) => {
                guard.preserve();
                return Err(ftp_job_error("abrindo arquivo remoto", error));
            }
        };
        let _ = input.get_ref().set_read_timeout(Some(DATA_POLL));

        let mut buffer = vec![0u8; CHUNK_SIZE];
        loop {
            if job.cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
                self.needs_reconnect = true;
                return Err(JobError::Cancelled);
            }
            if let Err(error) = self.drain_control(job) {
                if !matches!(error, JobError::Cancelled) {
                    guard.preserve();
                }
                return Err(error);
            }
            match input.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    output.write_all(&buffer[..read]).map_err(|error| {
                        JobError::Failed(format!("gravando {}: {error}", part.display()))
                    })?;
                    progress.add(read as u64, remote);
                }
                Err(error) if is_would_block(&error) => {
                    if let Err(error) = self.drain_control(job) {
                        if !matches!(error, JobError::Cancelled) {
                            guard.preserve();
                        }
                        return Err(error);
                    }
                }
                Err(error) => {
                    guard.preserve();
                    return Err(JobError::Failed(format!("lendo {remote}: {error}")));
                }
            }
        }

        if let Err(error) = self.ftp.finalize_retr_stream(input) {
            guard.preserve();
            return Err(ftp_job_error("fechando transferência", error));
        }
        if job.cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
            self.needs_reconnect = true;
            return Err(JobError::Cancelled);
        }
        drop(output);
        if let Err(error) = fs::rename(&part, local) {
            guard.preserve();
            return Err(JobError::Failed(format!(
                "renomeando {}: {error}",
                part.display()
            )));
        }
        guard.disarm();
        progress.item_done();
        Ok(())
    }

    fn upload_file(
        &mut self,
        job: &Job,
        local: &Path,
        remote: &str,
        progress: &mut Progress,
    ) -> Result<(), JobError> {
        let part = remote_part_path(remote);
        let local_size = fs::metadata(local)
            .map_err(|error| JobError::Failed(format!("lendo {}: {error}", local.display())))?
            .len();
        let part_stat = self.stat_remote(&part)?;
        let part_exists = part_stat.is_some();
        let mut offset = match part_stat {
            Some(stat) if stat.kind == RemoteKind::File => stat.size,
            Some(_) => {
                return Err(JobError::Failed(format!(
                    "o temporário {part} existe e não é arquivo"
                )));
            }
            None => 0,
        };
        if offset > local_size {
            self.cleanup_remote_part(&part);
            offset = 0;
        }
        if offset < local_size && offset > 0 && !self.hints.has_rest {
            self.cleanup_remote_part(&part);
            offset = 0;
        }
        if offset > 0 && offset < local_size && self.hints.has_rest {
            match self.ftp.resume_transfer(offset as usize) {
                Ok(()) => {}
                Err(error) if is_unsupported(&error) => {
                    self.hints.has_rest = false;
                    self.cleanup_remote_part(&part);
                    offset = 0;
                }
                Err(error) => {
                    return Err(ftp_job_error("retomando upload", error));
                }
            }
        }
        progress.seed(offset);

        if offset < local_size {
            let mut input = File::open(local).map_err(|error| {
                JobError::Failed(format!("abrindo {}: {error}", local.display()))
            })?;
            if offset > 0 {
                input.seek(SeekFrom::Start(offset)).map_err(|error| {
                    JobError::Failed(format!("posicionando {}: {error}", local.display()))
                })?;
            }
            let mut output = self
                .ftp
                .put_with_stream(&part)
                .map_err(|error| ftp_job_error("criando temporário remoto", error))?;
            let _ = output.get_ref().set_write_timeout(Some(DATA_POLL));

            let mut buffer = vec![0u8; CHUNK_SIZE];
            loop {
                if job.cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
                    self.cleanup_remote_part(&part);
                    self.needs_reconnect = true;
                    return Err(JobError::Cancelled);
                }
                if let Err(error) = self.drain_control(job) {
                    if matches!(error, JobError::Cancelled) {
                        self.cleanup_remote_part(&part);
                    }
                    return Err(error);
                }
                let read = input.read(&mut buffer).map_err(|error| {
                    JobError::Failed(format!("lendo {}: {error}", local.display()))
                })?;
                if read == 0 {
                    break;
                }
                let mut written = 0;
                while written < read {
                    match output.write(&buffer[written..read]) {
                        Ok(0) => {
                            return Err(JobError::Failed(format!(
                                "servidor não aceitou bytes em {part}"
                            )));
                        }
                        Ok(count) => written += count,
                        Err(error) if is_would_block(&error) => {
                            if let Err(error) = self.drain_control(job) {
                                if matches!(error, JobError::Cancelled) {
                                    self.cleanup_remote_part(&part);
                                }
                                return Err(error);
                            }
                        }
                        Err(error) => {
                            return Err(JobError::Failed(format!("gravando {part}: {error}")));
                        }
                    }
                }
                progress.add(read as u64, remote);
            }

            self.ftp
                .finalize_put_stream(output)
                .map_err(|error| ftp_job_error("fechando transferência", error))?;
        } else if offset == 0 && local_size == 0 && !part_exists {
            // Arquivo vazio: cria o temporário para poder renomear.
            let output = self
                .ftp
                .put_with_stream(&part)
                .map_err(|error| ftp_job_error("criando temporário remoto", error))?;
            self.ftp
                .finalize_put_stream(output)
                .map_err(|error| ftp_job_error("fechando transferência", error))?;
        }

        if job.cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
            self.cleanup_remote_part(&part);
            self.needs_reconnect = true;
            return Err(JobError::Cancelled);
        }
        self.finish_upload_rename(&part, remote)?;
        progress.item_done();
        Ok(())
    }

    fn cleanup_remote_part(&mut self, part: &str) {
        let _ = self.ftp.rm(part);
    }

    fn finish_upload_rename(&mut self, part: &str, remote: &str) -> Result<(), JobError> {
        if self.stat_remote(remote)?.is_some() {
            self.ftp
                .rm(remote)
                .map_err(|error| ftp_job_error("substituindo destino", error))?;
        }
        match self.ftp.rename(part, remote) {
            Ok(()) => Ok(()),
            Err(error) => {
                // Se o destino reapareceu (corrida), tenta remover e renomear
                // uma vez; o temporário completo fica para um novo retry.
                if self.stat_remote(remote)?.is_some() {
                    let _ = self.ftp.rm(remote);
                    if self.ftp.rename(part, remote).is_ok() {
                        return Ok(());
                    }
                }
                Err(ftp_job_error("renomeando temporário", error))
            }
        }
    }

    fn numbered_remote(&mut self, path: &str) -> Result<String, JobError> {
        for number in 2..1000 {
            let candidate = numbered(path, number);
            if self.stat_remote(&candidate)?.is_none() {
                return Ok(candidate);
            }
        }
        Err(JobError::Failed(format!(
            "não achei nome livre para {path}"
        )))
    }
}

struct Progress {
    events: Sender<RemoteEvent>,
    id: u64,
    items_done: u64,
    bytes_done: u64,
    bytes_total: u64,
    last: Instant,
}

impl Progress {
    fn new(events: &Sender<RemoteEvent>, id: u64, bytes_total: u64) -> Self {
        Self {
            events: events.clone(),
            id,
            items_done: 0,
            bytes_done: 0,
            bytes_total,
            last: Instant::now(),
        }
    }

    fn seed(&mut self, bytes: u64) {
        self.bytes_done += bytes;
    }

    fn add(&mut self, bytes: u64, current: &str) {
        self.bytes_done += bytes;
        if self.last.elapsed() < PROGRESS_INTERVAL {
            return;
        }
        self.last = Instant::now();
        let _ = self.events.send(RemoteEvent::JobProgress {
            id: self.id,
            items_done: self.items_done,
            bytes_done: self.bytes_done,
            bytes_total: Some(self.bytes_total),
            current: current.to_string(),
        });
    }

    fn item_done(&mut self) {
        self.items_done += 1;
    }

    fn finish(&self, items_total: u64, bytes_total: u64, current: &str) {
        let _ = self.events.send(RemoteEvent::JobProgress {
            id: self.id,
            items_done: items_total,
            bytes_done: bytes_total,
            bytes_total: Some(bytes_total),
            current: current.to_string(),
        });
    }
}

struct PartGuard {
    path: PathBuf,
    keep: bool,
}

impl PartGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, keep: false }
    }

    fn disarm(&mut self) {
        self.keep = true;
    }

    /// Mantém o `.part` para uma retomada futura.
    fn preserve(&mut self) {
        self.keep = true;
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn parse_ftp_file(line: &str, mlsd: bool) -> Option<FtpFile> {
    if mlsd {
        FtpFile::from_mlsx_line(line).ok()
    } else {
        FtpFile::from_posix_line(line)
            .or_else(|_| FtpFile::from_dos_line(line))
            .ok()
    }
}

fn entry_from_file(base: &str, file: &FtpFile, name: &str) -> RemoteEntry {
    let kind = if file.is_directory() {
        RemoteKind::Dir
    } else if file.is_symlink() {
        RemoteKind::Symlink
    } else if file.is_file() {
        RemoteKind::File
    } else {
        RemoteKind::Other
    };
    RemoteEntry {
        name: name.to_string(),
        path: join_ftp(base, name),
        kind,
        size: file.size() as u64,
        modified: system_time_secs(file.modified()),
        mode: Some(mode_bits(file)),
        link_target: file
            .symlink()
            .map(|target| target.to_string_lossy().into_owned()),
    }
}

fn stat_from_file(file: &FtpFile) -> RemoteStat {
    let kind = if file.is_directory() {
        RemoteKind::Dir
    } else if file.is_symlink() {
        RemoteKind::Symlink
    } else if file.is_file() {
        RemoteKind::File
    } else {
        RemoteKind::Other
    };
    RemoteStat {
        kind,
        size: file.size() as u64,
    }
}

fn mode_bits(file: &FtpFile) -> u32 {
    let mut mode = 0;
    if file.can_read(PosixPexQuery::Owner) {
        mode |= 0o400;
    }
    if file.can_write(PosixPexQuery::Owner) {
        mode |= 0o200;
    }
    if file.can_execute(PosixPexQuery::Owner) {
        mode |= 0o100;
    }
    if file.can_read(PosixPexQuery::Group) {
        mode |= 0o040;
    }
    if file.can_write(PosixPexQuery::Group) {
        mode |= 0o020;
    }
    if file.can_execute(PosixPexQuery::Group) {
        mode |= 0o010;
    }
    if file.can_read(PosixPexQuery::Others) {
        mode |= 0o004;
    }
    if file.can_write(PosixPexQuery::Others) {
        mode |= 0o002;
    }
    if file.can_execute(PosixPexQuery::Others) {
        mode |= 0o001;
    }
    mode
}

fn system_time_secs(time: SystemTime) -> Option<u32> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs().min(u32::MAX as u64) as u32)
}

fn normalize_ftp(path: &str) -> Option<String> {
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let mut normalized = String::from("/");
    normalized.push_str(&parts.join("/"));
    Some(normalized)
}

fn parent_ftp(path: &str) -> Option<String> {
    let normalized = normalize_ftp(path)?;
    if normalized == "/" {
        return None;
    }
    let index = normalized.rfind('/')?;
    let parent = if index == 0 {
        "/".to_string()
    } else {
        normalized[..index].to_string()
    };
    Some(parent)
}

fn join_ftp(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

fn remote_file_name(path: &str) -> Option<&str> {
    path.rsplit('/').next().filter(|name| !name.is_empty())
}

fn is_root(path: &str) -> bool {
    normalize_ftp(path).as_deref() == Some("/")
}

fn clean_note(value: &str) -> String {
    value
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn is_would_block(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

fn status_code(error: &FtpError) -> Option<u32> {
    match error {
        FtpError::UnexpectedResponse(response) => Some(response.status.code()),
        _ => None,
    }
}

fn is_auth_error(error: &FtpError) -> bool {
    matches!(status_code(error), Some(430 | 530))
}

fn is_unsupported(error: &FtpError) -> bool {
    matches!(status_code(error), Some(500 | 502 | 504))
}

fn is_disconnect(error: &FtpError) -> bool {
    match error {
        FtpError::ConnectionError(error) => matches!(
            error.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::WouldBlock
        ),
        FtpError::UnexpectedResponse(response) => matches!(response.status.code(), 421 | 530),
        _ => false,
    }
}

fn friendly_error(error: &FtpError) -> String {
    let detail = match error {
        FtpError::UnexpectedResponse(response) => response
            .as_string()
            .unwrap_or_else(|_| response.to_string()),
        FtpError::ConnectionError(error) => error.to_string(),
        FtpError::BadResponse => "resposta inválida do servidor".to_string(),
        FtpError::InvalidAddress(error) => error.to_string(),
    };
    match status_code(error) {
        Some(530 | 430) => format!("login recusado: {detail}"),
        Some(421) => format!("servidor encerrou o controle: {detail}"),
        Some(425 | 426) => {
            format!("conexão de dados recusada (modo passivo/firewall): {detail}")
        }
        Some(550) => format!("sem permissão ou caminho inexistente: {detail}"),
        Some(code) => format!("servidor respondeu {code}: {detail}"),
        None => detail,
    }
}

fn ftp_job_error(context: &str, error: FtpError) -> JobError {
    let message = format!("{context}: {}", friendly_error(&error));
    if is_disconnect(&error) {
        JobError::Disconnected(message)
    } else {
        JobError::Failed(message)
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

fn remote_part_path(remote: &str) -> String {
    format!("{remote}.part")
}

fn local_part_len(path: &Path) -> u64 {
    fs::metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

fn numbered(path: &str, number: u32) -> String {
    let (directory, name) = match path.rfind('/') {
        Some(index) => (&path[..=index], &path[index + 1..]),
        None => ("", path),
    };
    let candidate = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            format!("{stem} ({number}).{extension}")
        }
        _ => format!("{name} ({number})"),
    };
    format!("{directory}{candidate}")
}

fn numbered_local(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("arquivo");
    parent.join(numbered(name, 2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_ftp_clamps_to_root() {
        assert_eq!(normalize_ftp("/a//b/../c").as_deref(), Some("/a/c"));
        assert_eq!(normalize_ftp("/..").as_deref(), Some("/"));
        assert_eq!(normalize_ftp("rel").as_deref(), Some("/rel"));
        assert_eq!(normalize_ftp(""), None);
    }

    #[test]
    fn parent_ftp_stops_at_root() {
        assert_eq!(parent_ftp("/a/b").as_deref(), Some("/a"));
        assert_eq!(parent_ftp("/a").as_deref(), Some("/"));
        assert_eq!(parent_ftp("/"), None);
    }

    #[test]
    fn numbered_keeps_extension() {
        assert_eq!(numbered("/a/b.txt", 2), "/a/b (2).txt");
        assert_eq!(numbered("/a/b", 2), "/a/b (2)");
        assert_eq!(
            numbered_local(Path::new("/tmp/a.txt")),
            PathBuf::from("/tmp/a (2).txt")
        );
    }

    #[test]
    fn part_is_sibling_with_suffix() {
        assert_eq!(
            part_path(Path::new("/tmp/a.txt")),
            PathBuf::from("/tmp/a.txt.part")
        );
    }
}
