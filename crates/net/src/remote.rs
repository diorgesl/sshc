//! Protocolo remoto comum aos explorers de arquivos (SFTP e FTP).
//!
//! A UI fala só estes tipos; cada ator traduz para o seu protocolo. O
//! `RemoteConnection` embrulha o ator escolhido e expõe a mesma superfície.

use crate::ftp::FtpConnection;
use crate::sftp::SftpConnection;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::Receiver;

/// Tipo de uma entrada remota.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// Entrada de uma listagem remota.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    /// Caminho absoluto POSIX.
    pub path: String,
    pub kind: RemoteKind,
    pub size: u64,
    /// Segundos desde a época Unix.
    pub modified: Option<u32>,
    /// Bits de permissão (sem o tipo do arquivo).
    pub mode: Option<u32>,
    pub link_target: Option<String>,
}

/// Sentido de uma transferência.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Download,
    Upload,
}

/// Política inicial de um job quando o destino já existe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Pergunta ao usuário por arquivo, com um RemoteEvent::Conflict por vez.
    Ask,
    /// Sobrescreve sem perguntar.
    Overwrite,
    /// Pula o arquivo conflitante sem perguntar, deixando o destino intacto.
    Skip,
}

/// Resposta do usuário para um conflito de arquivo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictDecision {
    /// Sobrescreve o destino com o conteúdo transferido.
    Overwrite,
    /// Grava ao lado do destino como "stem (n).ext".
    Rename,
    /// Mantém o destino e não transfere o arquivo.
    Skip,
}

/// Desfecho de um job de transferência.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    Completed { ignored_links: u64 },
    Cancelled,
    Failed(String),
}

/// O que a UI manda para o ator remoto.
#[derive(Debug, Clone)]
pub enum RemoteCmd {
    List {
        id: u64,
        path: String,
    },
    Mkdir {
        id: u64,
        path: String,
    },
    Rename {
        id: u64,
        from: String,
        to: String,
    },
    Delete {
        id: u64,
        paths: Vec<String>,
        recursive: bool,
    },
    Chmod {
        id: u64,
        paths: Vec<String>,
        mode: u32,
    },
    Download {
        job_id: u64,
        /// Caminhos remotos dos arquivos.
        sources: Vec<String>,
        /// Pasta local de destino.
        dest: PathBuf,
        policy: ConflictPolicy,
    },
    Upload {
        job_id: u64,
        /// Arquivos locais.
        sources: Vec<PathBuf>,
        /// Pasta remota de destino.
        dest: String,
        policy: ConflictPolicy,
    },
    /// Resposta a um RemoteEvent::Conflict de um job em andamento.
    ResolveConflict {
        job_id: u64,
        decision: ConflictDecision,
        /// Fixa a decisão para os conflitos restantes do job.
        apply_all: bool,
    },
    Cancel {
        job_id: u64,
    },
    Disconnect,
}

/// O que o ator remoto manda para a UI.
#[derive(Debug)]
pub enum RemoteEvent {
    Listed {
        id: u64,
        path: String,
        result: std::result::Result<Vec<RemoteEntry>, String>,
    },
    OpDone {
        id: u64,
        result: std::result::Result<(), String>,
    },
    /// Emitido antes do primeiro chunk, depois que o planejamento terminou.
    JobStarted {
        id: u64,
        items_total: u64,
        bytes_total: Option<u64>,
    },
    /// No máximo um a cada 100 ms por job, mais um progresso final com o
    /// total completo antes de JobDone::Completed.
    JobProgress {
        id: u64,
        items_done: u64,
        bytes_done: u64,
        bytes_total: Option<u64>,
        current: String,
    },
    /// O destino de um arquivo já existe e a política do job pede decisão.
    /// O job fica pausado até RemoteCmd::ResolveConflict.
    Conflict {
        id: u64,
        direction: Direction,
        /// Origem: caminho remoto no download, local no upload.
        source: String,
        /// Destino: caminho local no download, remoto no upload.
        dest: String,
        source_size: u64,
        dest_size: u64,
    },
    JobDone {
        id: u64,
        outcome: JobOutcome,
    },
    Closed {
        reason: String,
    },
}

/// O que o explorer pode oferecer para um backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteCaps {
    pub chmod: bool,
    pub max_active_jobs: usize,
    pub home_tilde: bool,
    pub mode_column: bool,
    pub symlink_display: bool,
}

pub fn sftp_caps() -> RemoteCaps {
    RemoteCaps {
        chmod: true,
        max_active_jobs: 3,
        home_tilde: true,
        mode_column: true,
        symlink_display: true,
    }
}

pub fn ftp_caps() -> RemoteCaps {
    RemoteCaps {
        chmod: false,
        max_active_jobs: 1,
        home_tilde: false,
        mode_column: true,
        symlink_display: true,
    }
}

enum RemoteInner {
    Sftp(SftpConnection),
    Ftp(FtpConnection),
}

/// Conexão remota pronta para a UI: SFTP ou FTP.
pub struct RemoteConnection {
    inner: RemoteInner,
    pub caps: RemoteCaps,
    /// Aviso do handshake (host key, banner etc.).
    pub note: String,
    /// Caminho inicial remoto.
    pub home: Option<String>,
}

impl RemoteConnection {
    pub fn from_sftp(conn: SftpConnection) -> Self {
        Self {
            note: conn.note.clone(),
            home: conn.home.clone(),
            caps: sftp_caps(),
            inner: RemoteInner::Sftp(conn),
        }
    }

    pub fn from_ftp(conn: FtpConnection) -> Self {
        Self {
            note: conn.note.clone(),
            home: conn.home.clone(),
            caps: ftp_caps(),
            inner: RemoteInner::Ftp(conn),
        }
    }

    pub fn send(&self, cmd: RemoteCmd) -> bool {
        match &self.inner {
            RemoteInner::Sftp(conn) => conn.send(cmd),
            RemoteInner::Ftp(conn) => conn.send(cmd),
        }
    }

    pub fn events(&self) -> &Receiver<RemoteEvent> {
        match &self.inner {
            RemoteInner::Sftp(conn) => &conn.events,
            RemoteInner::Ftp(conn) => &conn.events,
        }
    }

    pub fn is_closed(&self) -> bool {
        match &self.inner {
            RemoteInner::Sftp(conn) => conn.is_closed(),
            RemoteInner::Ftp(conn) => conn.is_closed(),
        }
    }
}

/// Monta o destino local de um item baixado: junta root e o caminho
/// relativo rel (POSIX, com '/') rejeitando qualquer componente que possa
/// escapar da pasta de destino. No Windows também recusa separador '\\',
/// prefixo de unidade e prefixo de raiz — em Unix '\\' é um nome válido.
pub fn local_dest(root: &Path, rel: &str) -> anyhow::Result<PathBuf> {
    if rel.is_empty() || rel.contains('\0') {
        anyhow::bail!("nome de destino inválido: {rel:?}");
    }
    #[cfg(windows)]
    if rel.contains('\\') {
        anyhow::bail!("nome de destino inválido: {rel:?}");
    }

    let mut joined = root.to_path_buf();
    for component in rel.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            anyhow::bail!("nome de destino inválido: {rel:?}");
        }
        let piece = Path::new(component);
        if piece.components().count() != 1
            || matches!(
                piece.components().next(),
                Some(Component::Prefix(_)) | Some(Component::RootDir)
            )
        {
            anyhow::bail!("nome de destino inválido: {rel:?}");
        }
        joined.push(component);
    }

    // Defesa em profundidade: nenhum caminho pode sair da pasta escolhida.
    if !joined.starts_with(root) {
        anyhow::bail!("destino fora da pasta: {rel:?}");
    }
    Ok(joined)
}
