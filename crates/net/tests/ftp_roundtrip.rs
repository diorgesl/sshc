use sshc_core::{Protocol, Session};
use sshc_net::ftp::{connect, FtpConnectError, FtpConnection, FtpCredentials};
use sshc_net::remote::{
    ConflictDecision, ConflictPolicy, Direction, JobOutcome, RemoteCmd, RemoteEntry, RemoteEvent,
    RemoteKind,
};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[derive(Debug, Clone)]
struct Config {
    has_mlsd: bool,
    reject_login: bool,
    close_after_retr: Option<usize>,
    close_after_stor: Option<usize>,
    reject_second: bool,
    slow: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            has_mlsd: true,
            reject_login: false,
            close_after_retr: None,
            close_after_stor: None,
            reject_second: false,
            slow: false,
        }
    }
}

struct TestFtpServer {
    addr: SocketAddr,
    config: Arc<Mutex<Config>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TestFtpServer {
    fn start(root: &Path) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let root = root.to_path_buf();
        let config = Arc::new(Mutex::new(Config::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicUsize::new(0));
        let config_thread = config.clone();
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_thread.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(stream) = incoming else {
                    continue;
                };
                let root = root.clone();
                let config = config_thread.clone();
                let active = active.clone();
                thread::spawn(move || handle_client(stream, root, config, active));
            }
        });
        Self {
            addr,
            config,
            stop,
            handle: Some(handle),
        }
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn config(&self, update: impl FnOnce(&mut Config)) {
        update(&mut self.config.lock().unwrap());
    }

    fn session(&self) -> Session {
        Session {
            name: "ftp-teste".into(),
            protocol: Protocol::Ftp,
            host: "127.0.0.1".into(),
            port: self.port(),
            user: Some("teste".into()),
            emulation: "xterm-256color".into(),
            auth: None,
            description: None,
            baud: None,
        }
    }
}

impl Drop for TestFtpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn handle_client(
    stream: TcpStream,
    root: PathBuf,
    config: Arc<Mutex<Config>>,
    active: Arc<AtomicUsize>,
) {
    let active_count = active.fetch_add(1, Ordering::SeqCst) + 1;
    let _active_guard = ActiveGuard(active);
    if active_count > 1 && config.lock().unwrap().reject_second {
        let mut writer = stream;
        send_line(&mut writer, "421 Too many connections");
        return;
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut writer = stream;
    let reader = BufReader::new(reader_stream);
    let mut cwd = String::from("/");
    let mut passive: Option<TcpListener> = None;
    let mut rest_offset = 0usize;
    let mut rename_from: Option<String> = None;

    send_line(&mut writer, "220 TestFTP ready");
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let line = line.trim_end_matches('\r').to_string();
        let (verb, argument) = split_command(&line);
        let verb = verb.to_ascii_uppercase();
        match verb.as_str() {
            "USER" => send_line(&mut writer, "331 Password required"),
            "PASS" => {
                let reject = config.lock().unwrap().reject_login;
                if reject {
                    send_line(&mut writer, "530 Login incorrect");
                } else {
                    send_line(&mut writer, "230 Logged in");
                }
            }
            "SYST" => send_line(&mut writer, "215 UNIX Type: L8"),
            "FEAT" => {
                let has_mlsd = config.lock().unwrap().has_mlsd;
                send_line(&mut writer, "211-Features:");
                if has_mlsd {
                    send_line(&mut writer, " MLSD");
                }
                send_line(&mut writer, " UTF8");
                send_line(&mut writer, " SIZE");
                send_line(&mut writer, " MDTM");
                send_line(&mut writer, " REST STREAM");
                send_line(&mut writer, "211 End");
            }
            "TYPE" => send_line(&mut writer, "200 Type set"),
            "OPTS" => send_line(&mut writer, "200 OPTS ok"),
            "NOOP" => send_line(&mut writer, "200 NOOP ok"),
            "ABOR" => send_line(&mut writer, "226 Abort successful"),
            "PWD" => {
                let response = format!(r#"257 "{}""#, cwd);
                send_line(&mut writer, &response);
            }
            "CWD" => match resolve_virtual(&cwd, argument) {
                Some(path) if fs_path(&root, &path).is_dir() => {
                    cwd = path;
                    send_line(&mut writer, "250 Directory changed");
                }
                _ => send_line(&mut writer, "550 No such directory"),
            },
            "CDUP" => match resolve_virtual(&cwd, "..") {
                Some(path) => {
                    cwd = path;
                    send_line(&mut writer, "250 Directory changed");
                }
                None => send_line(&mut writer, "550 No such directory"),
            },
            "PASV" => match TcpListener::bind("127.0.0.1:0") {
                Ok(listener) => match listener.local_addr() {
                    Ok(address) => {
                        let port = address.port();
                        passive = Some(listener);
                        let response = format!(
                            "227 Entering Passive Mode (127,0,0,1,{},{})",
                            port / 256,
                            port % 256
                        );
                        send_line(&mut writer, &response);
                    }
                    Err(_) => send_line(&mut writer, "425 Can't open data connection"),
                },
                Err(_) => send_line(&mut writer, "425 Can't open data connection"),
            },
            "LIST" => {
                let has_mlsd = config.lock().unwrap().has_mlsd;
                let _ = has_mlsd;
                send_listing(&root, &cwd, argument, &mut passive, false, &mut writer);
            }
            "MLSD" => {
                let has_mlsd = config.lock().unwrap().has_mlsd;
                if !has_mlsd {
                    send_line(&mut writer, "500 MLSD not supported");
                } else {
                    send_listing(&root, &cwd, argument, &mut passive, true, &mut writer);
                }
            }
            "NLST" => {
                let has_mlsd = config.lock().unwrap().has_mlsd;
                let _ = has_mlsd;
                send_listing(&root, &cwd, argument, &mut passive, false, &mut writer);
            }
            "REST" => {
                rest_offset = argument.parse().unwrap_or(0);
                send_line(&mut writer, "350 Restart position accepted");
            }
            "RETR" => {
                let Some(path) = resolve_virtual(&cwd, argument) else {
                    send_line(&mut writer, "550 No such file");
                    continue;
                };
                let Ok(bytes) = fs::read(fs_path(&root, &path)) else {
                    send_line(&mut writer, "550 No such file");
                    continue;
                };
                let start = rest_offset.min(bytes.len());
                rest_offset = 0;
                let Some(mut data) = take_data(&mut passive, &mut writer) else {
                    continue;
                };
                send_line(&mut writer, "150 Opening binary mode data connection");
                let config = config.lock().unwrap().clone();
                let mut written = 0;
                for chunk in bytes[start..].chunks(16 * 1024) {
                    if data.write_all(chunk).is_err() {
                        break;
                    }
                    written += chunk.len();
                    if config.slow {
                        thread::sleep(Duration::from_millis(10));
                    }
                    if let Some(limit) = config.close_after_retr {
                        if written >= limit {
                            let _ = data.shutdown(Shutdown::Both);
                            let _ = writer.shutdown(Shutdown::Both);
                            return;
                        }
                    }
                }
                let _ = data.shutdown(Shutdown::Both);
                drop(data);
                send_line(&mut writer, "226 Transfer complete");
            }
            "STOR" => {
                let Some(path) = resolve_virtual(&cwd, argument) else {
                    send_line(&mut writer, "550 Invalid path");
                    continue;
                };
                let full = fs_path(&root, &path);
                let start = rest_offset;
                rest_offset = 0;
                let Some(mut data) = take_data(&mut passive, &mut writer) else {
                    continue;
                };
                let mut file = match fs::OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&full)
                {
                    Ok(file) => file,
                    Err(_) => {
                        let _ = data.shutdown(Shutdown::Both);
                        send_line(&mut writer, "550 Can't create file");
                        continue;
                    }
                };
                if start == 0 {
                    let _ = file.set_len(0);
                }
                if file.seek(SeekFrom::Start(start as u64)).is_err() {
                    let _ = data.shutdown(Shutdown::Both);
                    send_line(&mut writer, "550 Can't seek file");
                    continue;
                }
                send_line(&mut writer, "150 Opening binary mode data connection");
                let config = config.lock().unwrap().clone();
                let mut total = start;
                let mut buffer = [0u8; 16 * 1024];
                loop {
                    match data.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => {
                            if file.write_all(&buffer[..read]).is_err() {
                                break;
                            }
                            total += read;
                            if config.slow {
                                thread::sleep(Duration::from_millis(10));
                            }
                            if let Some(limit) = config.close_after_stor {
                                if total >= limit {
                                    let _ = file.flush();
                                    let _ = data.shutdown(Shutdown::Both);
                                    let _ = writer.shutdown(Shutdown::Both);
                                    return;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = file.set_len(total as u64);
                let _ = file.flush();
                drop(file);
                let _ = data.shutdown(Shutdown::Both);
                send_line(&mut writer, "226 Transfer complete");
            }
            "SIZE" => {
                let Some(path) = resolve_virtual(&cwd, argument) else {
                    send_line(&mut writer, "550 Not a file");
                    continue;
                };
                match fs::metadata(fs_path(&root, &path)) {
                    Ok(metadata) if metadata.is_file() => {
                        send_line(&mut writer, &format!("213 {}", metadata.len()));
                    }
                    _ => send_line(&mut writer, "550 Not a file"),
                }
            }
            "MDTM" => {
                let Some(path) = resolve_virtual(&cwd, argument) else {
                    send_line(&mut writer, "550 Not a file");
                    continue;
                };
                if fs_path(&root, &path).is_file() {
                    send_line(&mut writer, "213 20260101000000");
                } else {
                    send_line(&mut writer, "550 Not a file");
                }
            }
            "DELE" => {
                let Some(path) = resolve_virtual(&cwd, argument) else {
                    send_line(&mut writer, "550 No such file");
                    continue;
                };
                if fs::remove_file(fs_path(&root, &path)).is_ok() {
                    send_line(&mut writer, "250 File deleted");
                } else {
                    send_line(&mut writer, "550 No such file");
                }
            }
            "MKD" => {
                let Some(path) = resolve_virtual(&cwd, argument) else {
                    send_line(&mut writer, "550 Invalid path");
                    continue;
                };
                if fs::create_dir(fs_path(&root, &path)).is_ok() {
                    let response = format!(r#"257 "{}" created"#, path);
                    send_line(&mut writer, &response);
                } else {
                    send_line(&mut writer, "550 Can't create directory");
                }
            }
            "RMD" => {
                let Some(path) = resolve_virtual(&cwd, argument) else {
                    send_line(&mut writer, "550 No such directory");
                    continue;
                };
                if fs::remove_dir(fs_path(&root, &path)).is_ok() {
                    send_line(&mut writer, "250 Directory removed");
                } else {
                    send_line(&mut writer, "550 Can't remove directory");
                }
            }
            "RNFR" => {
                let Some(path) = resolve_virtual(&cwd, argument) else {
                    send_line(&mut writer, "550 No such file");
                    continue;
                };
                if fs_path(&root, &path).exists() {
                    rename_from = Some(path);
                    send_line(&mut writer, "350 Ready for RNTO");
                } else {
                    send_line(&mut writer, "550 No such file");
                }
            }
            "RNTO" => {
                let Some(from) = rename_from.take() else {
                    send_line(&mut writer, "503 RNFR first");
                    continue;
                };
                let Some(to) = resolve_virtual(&cwd, argument) else {
                    send_line(&mut writer, "550 Invalid path");
                    continue;
                };
                if fs::rename(fs_path(&root, &from), fs_path(&root, &to)).is_ok() {
                    send_line(&mut writer, "250 Renamed");
                } else {
                    send_line(&mut writer, "550 Rename failed");
                }
            }
            "QUIT" => {
                send_line(&mut writer, "221 Bye");
                break;
            }
            _ => send_line(&mut writer, "502 Command not implemented"),
        }
    }
}

fn send_line(writer: &mut TcpStream, line: &str) {
    let _ = write!(writer, "{line}\r\n");
    let _ = writer.flush();
}

fn send_data_line(writer: &mut TcpStream, line: &str) {
    let _ = write!(writer, "{line}\r\n");
}

fn split_command(line: &str) -> (&str, &str) {
    match line.split_once(' ') {
        Some((verb, argument)) => (verb, argument.trim()),
        None => (line, ""),
    }
}

fn resolve_virtual(cwd: &str, argument: &str) -> Option<String> {
    let argument = argument.trim();
    let base = if argument.starts_with('/') {
        "/".to_string()
    } else {
        cwd.to_string()
    };
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in argument.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

fn fs_path(root: &Path, virtual_path: &str) -> PathBuf {
    root.join(virtual_path.trim_start_matches('/'))
}

fn take_data(passive: &mut Option<TcpListener>, writer: &mut TcpStream) -> Option<TcpStream> {
    let Some(listener) = passive.take() else {
        send_line(writer, "425 Use PASV first");
        return None;
    };
    let _ = listener.set_nonblocking(true);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                return Some(stream);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
    send_line(writer, "425 Can't open data connection");
    None
}

fn send_listing(
    root: &Path,
    cwd: &str,
    argument: &str,
    passive: &mut Option<TcpListener>,
    mlsd: bool,
    writer: &mut TcpStream,
) {
    let Some(virtual_path) = resolve_virtual(cwd, argument) else {
        send_line(writer, "550 Invalid path");
        return;
    };
    let path = fs_path(root, &virtual_path);
    if !path.is_dir() {
        send_line(writer, "550 Not a directory");
        return;
    }
    let Some(mut data) = take_data(passive, writer) else {
        return;
    };
    send_line(writer, "150 Here comes the directory listing");
    let Ok(read_dir) = fs::read_dir(&path) else {
        send_line(writer, "550 Can't read directory");
        return;
    };
    let mut entries: Vec<_> = read_dir.filter_map(|entry| entry.ok()).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = metadata.is_dir();
        let size = if is_dir { 0 } else { metadata.len() };
        let line = if mlsd {
            format!(
                "type={};size={};modify=20260101000000; {name}",
                if is_dir { "dir" } else { "file" },
                size
            )
        } else {
            format!(
                "{}rwxr-xr-x 1 owner group {} Jan 01 2026 {name}",
                if is_dir { "d" } else { "-" },
                size
            )
        };
        send_data_line(&mut data, &line);
    }
    let _ = data.shutdown(Shutdown::Both);
    drop(data);
    send_line(writer, "226 Directory send OK");
}

fn credentials() -> FtpCredentials {
    FtpCredentials {
        user: "teste".into(),
        password: "segredo".into(),
        anonymous: false,
    }
}

fn connect_to(server: &TestFtpServer) -> FtpConnection {
    connect(&server.session(), credentials()).unwrap()
}

fn recv(connection: &FtpConnection) -> RemoteEvent {
    connection
        .events
        .recv_timeout(Duration::from_secs(10))
        .expect("evento FTP")
}

fn list(connection: &FtpConnection, id: u64, path: &str) -> Result<Vec<RemoteEntry>, String> {
    assert!(connection.send(RemoteCmd::List {
        id,
        path: path.to_string(),
    }));
    loop {
        if let RemoteEvent::Listed {
            id: listed_id,
            result,
            ..
        } = recv(connection)
        {
            if listed_id == id {
                return result;
            }
        }
    }
}

fn op(connection: &FtpConnection, id: u64, command: RemoteCmd) -> Result<(), String> {
    assert!(connection.send(command));
    loop {
        if let RemoteEvent::OpDone {
            id: done_id,
            result,
        } = recv(connection)
        {
            if done_id == id {
                return result;
            }
        }
    }
}

fn wait_job(
    connection: &FtpConnection,
    job_id: u64,
    mut decide: impl FnMut(&RemoteEvent) -> ConflictDecision,
) -> JobOutcome {
    loop {
        let event = recv(connection);
        match &event {
            RemoteEvent::Conflict { id, .. } if *id == job_id => {
                let decision = decide(&event);
                assert!(connection.send(RemoteCmd::ResolveConflict {
                    job_id,
                    decision,
                    apply_all: false,
                }));
            }
            RemoteEvent::JobDone { id, outcome } if *id == job_id => {
                return outcome.clone();
            }
            _ => {}
        }
    }
}

fn upload(
    connection: &FtpConnection,
    job_id: u64,
    sources: Vec<PathBuf>,
    dest: &str,
    policy: ConflictPolicy,
    decide: impl FnMut(&RemoteEvent) -> ConflictDecision,
) -> JobOutcome {
    assert!(connection.send(RemoteCmd::Upload {
        job_id,
        sources,
        dest: dest.to_string(),
        policy,
    }));
    wait_job(connection, job_id, decide)
}

fn download(
    connection: &FtpConnection,
    job_id: u64,
    sources: Vec<String>,
    dest: &Path,
    policy: ConflictPolicy,
    decide: impl FnMut(&RemoteEvent) -> ConflictDecision,
) -> JobOutcome {
    assert!(connection.send(RemoteCmd::Download {
        job_id,
        sources,
        dest: dest.to_path_buf(),
        policy,
    }));
    wait_job(connection, job_id, decide)
}

fn no_conflict(event: &RemoteEvent) -> ConflictDecision {
    panic!("conflito inesperado: {event:?}")
}

#[test]
fn connect_lists_and_reports_note_and_home() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("a.txt"), b"hello").unwrap();
    fs::create_dir(root.path().join("dir")).unwrap();
    fs::write(root.path().join("dir/b.txt"), b"world!").unwrap();
    let server = TestFtpServer::start(root.path());
    let connection = connect_to(&server);

    assert_eq!(connection.home.as_deref(), Some("/"));
    assert!(connection.note.contains("TestFTP"), "{}", connection.note);

    let entries = list(&connection, 1, "/").unwrap();
    let a = entries.iter().find(|entry| entry.name == "a.txt").unwrap();
    assert_eq!(a.kind, RemoteKind::File);
    assert_eq!(a.size, 5);
    assert_eq!(a.path, "/a.txt");
    assert!(entries
        .iter()
        .any(|entry| entry.name == "dir" && entry.kind == RemoteKind::Dir));

    let entries = list(&connection, 2, "/dir").unwrap();
    let b = entries.iter().find(|entry| entry.name == "b.txt").unwrap();
    assert_eq!(b.size, 6);
    assert_eq!(b.path, "/dir/b.txt");
}

#[test]
fn list_falls_back_to_list_without_mlsd() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("a.txt"), b"abc").unwrap();
    fs::create_dir(root.path().join("dir")).unwrap();
    let server = TestFtpServer::start(root.path());
    server.config(|config| config.has_mlsd = false);
    let connection = connect_to(&server);

    let entries = list(&connection, 1, "/").unwrap();
    assert!(entries.iter().any(|entry| entry.name == "a.txt"));
    assert!(entries
        .iter()
        .any(|entry| entry.name == "dir" && entry.kind == RemoteKind::Dir));
}

#[test]
fn ops_mkdir_rename_delete_and_chmod_is_unsupported() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("a.txt"), b"abc").unwrap();
    let server = TestFtpServer::start(root.path());
    let connection = connect_to(&server);

    op(
        &connection,
        1,
        RemoteCmd::Mkdir {
            id: 1,
            path: "/nova".into(),
        },
    )
    .unwrap();
    assert!(root.path().join("nova").is_dir());

    op(
        &connection,
        2,
        RemoteCmd::Rename {
            id: 2,
            from: "/a.txt".into(),
            to: "/b.txt".into(),
        },
    )
    .unwrap();
    assert!(!root.path().join("a.txt").exists());
    assert!(root.path().join("b.txt").exists());

    fs::create_dir(root.path().join("dir")).unwrap();
    fs::write(root.path().join("dir/x.txt"), b"x").unwrap();
    op(
        &connection,
        3,
        RemoteCmd::Delete {
            id: 3,
            paths: vec!["/dir".into()],
            recursive: true,
        },
    )
    .unwrap();
    assert!(!root.path().join("dir").exists());

    let error = op(
        &connection,
        4,
        RemoteCmd::Chmod {
            id: 4,
            paths: vec!["/b.txt".into()],
            mode: 0o644,
        },
    )
    .unwrap_err();
    assert!(error.contains("não suporta"), "{error}");
}

#[test]
fn upload_and_download_roundtrip_with_folder_zero_byte_and_unicode() {
    let source = TempDir::new().unwrap();
    let sub = source.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let bytes: Vec<u8> = (0..70_001).map(|index| (index % 251) as u8).collect();
    fs::write(sub.join("a.bin"), &bytes).unwrap();
    fs::write(sub.join("vazio.txt"), b"").unwrap();
    fs::create_dir(sub.join("nested")).unwrap();
    fs::write(sub.join("nested/ç.txt"), b"acentos").unwrap();

    let root = TempDir::new().unwrap();
    let server = TestFtpServer::start(root.path());
    let connection = connect_to(&server);

    let outcome = upload(
        &connection,
        1,
        vec![sub.clone()],
        "/",
        ConflictPolicy::Overwrite,
        no_conflict,
    );
    assert_eq!(outcome, JobOutcome::Completed { ignored_links: 0 });
    assert_eq!(fs::read(root.path().join("sub/a.bin")).unwrap(), bytes);
    assert!(root.path().join("sub/vazio.txt").is_file());
    assert_eq!(
        fs::read(root.path().join("sub/nested/ç.txt")).unwrap(),
        b"acentos"
    );

    let output = TempDir::new().unwrap();
    let outcome = download(
        &connection,
        2,
        vec!["/sub".into()],
        output.path(),
        ConflictPolicy::Overwrite,
        no_conflict,
    );
    assert_eq!(outcome, JobOutcome::Completed { ignored_links: 0 });
    assert_eq!(fs::read(output.path().join("sub/a.bin")).unwrap(), bytes);
    assert!(output.path().join("sub/vazio.txt").is_file());
    assert!(!output.path().join("sub/a.bin.part").exists());
}

#[test]
fn upload_conflict_ask_rename_then_overwrite_and_skip() {
    let source = TempDir::new().unwrap();
    fs::write(source.path().join("a.txt"), b"novo").unwrap();
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("a.txt"), b"velho").unwrap();
    let server = TestFtpServer::start(root.path());
    let connection = connect_to(&server);

    let outcome = upload(
        &connection,
        1,
        vec![source.path().join("a.txt")],
        "/",
        ConflictPolicy::Ask,
        |event| {
            assert!(matches!(
                event,
                RemoteEvent::Conflict {
                    direction: Direction::Upload,
                    ..
                }
            ));
            ConflictDecision::Rename
        },
    );
    assert_eq!(outcome, JobOutcome::Completed { ignored_links: 0 });
    assert_eq!(fs::read(root.path().join("a.txt")).unwrap(), b"velho");
    assert_eq!(fs::read(root.path().join("a (2).txt")).unwrap(), b"novo");

    fs::write(source.path().join("a.txt"), b"mais novo").unwrap();
    let outcome = upload(
        &connection,
        2,
        vec![source.path().join("a.txt")],
        "/",
        ConflictPolicy::Overwrite,
        no_conflict,
    );
    assert_eq!(outcome, JobOutcome::Completed { ignored_links: 0 });
    assert_eq!(fs::read(root.path().join("a.txt")).unwrap(), b"mais novo");

    fs::write(root.path().join("a.txt"), b"fica").unwrap();
    let outcome = upload(
        &connection,
        3,
        vec![source.path().join("a.txt")],
        "/",
        ConflictPolicy::Skip,
        no_conflict,
    );
    assert_eq!(outcome, JobOutcome::Completed { ignored_links: 0 });
    assert_eq!(fs::read(root.path().join("a.txt")).unwrap(), b"fica");
}

#[test]
fn cancel_download_removes_part_and_keeps_connection_usable() {
    let root = TempDir::new().unwrap();
    let big: Vec<u8> = (0..2_000_000).map(|index| (index % 251) as u8).collect();
    fs::write(root.path().join("big.bin"), &big).unwrap();
    let server = TestFtpServer::start(root.path());
    server.config(|config| config.slow = true);
    let connection = connect_to(&server);
    let output = TempDir::new().unwrap();

    assert!(connection.send(RemoteCmd::Download {
        job_id: 1,
        sources: vec!["/big.bin".into()],
        dest: output.path().to_path_buf(),
        policy: ConflictPolicy::Overwrite,
    }));
    loop {
        match recv(&connection) {
            RemoteEvent::JobStarted { id: 1, .. } => {
                assert!(connection.send(RemoteCmd::Cancel { job_id: 1 }));
                break;
            }
            RemoteEvent::JobDone { id: 1, outcome } => {
                panic!("terminou antes do cancelamento: {outcome:?}");
            }
            _ => {}
        }
    }
    let outcome = wait_job(&connection, 1, no_conflict);
    assert_eq!(outcome, JobOutcome::Cancelled);
    assert!(!output.path().join("big.bin").exists());
    assert!(!output.path().join("big.bin.part").exists());

    let entries = list(&connection, 2, "/").unwrap();
    assert!(entries.iter().any(|entry| entry.name == "big.bin"));
}

#[test]
fn server_drop_mid_download_emits_closed() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("big.bin"), vec![7u8; 100_000]).unwrap();
    let server = TestFtpServer::start(root.path());
    server.config(|config| config.close_after_retr = Some(1024));
    let connection = connect_to(&server);
    let output = TempDir::new().unwrap();

    assert!(connection.send(RemoteCmd::Download {
        job_id: 1,
        sources: vec!["/big.bin".into()],
        dest: output.path().to_path_buf(),
        policy: ConflictPolicy::Overwrite,
    }));
    loop {
        match recv(&connection) {
            RemoteEvent::Closed { reason } => {
                assert!(!reason.is_empty());
                break;
            }
            RemoteEvent::JobDone { id: 1, outcome } => {
                assert!(
                    !matches!(outcome, JobOutcome::Completed { .. }),
                    "não deveria completar"
                );
            }
            _ => {}
        }
    }
    assert!(output.path().join("big.bin.part").is_file());
    assert!(!output.path().join("big.bin").exists());
}

#[test]
fn resume_download_after_connection_drop() {
    let root = TempDir::new().unwrap();
    let bytes: Vec<u8> = (0..120_000).map(|index| (index % 251) as u8).collect();
    fs::write(root.path().join("big.bin"), &bytes).unwrap();
    let server = TestFtpServer::start(root.path());
    server.config(|config| config.close_after_retr = Some(4096));
    let connection = connect_to(&server);
    let output = TempDir::new().unwrap();

    assert!(connection.send(RemoteCmd::Download {
        job_id: 1,
        sources: vec!["/big.bin".into()],
        dest: output.path().to_path_buf(),
        policy: ConflictPolicy::Overwrite,
    }));
    loop {
        match recv(&connection) {
            RemoteEvent::Closed { .. } => break,
            RemoteEvent::JobDone { id: 1, outcome } => {
                panic!("não deveria terminar: {outcome:?}");
            }
            _ => {}
        }
    }
    let part = output.path().join("big.bin.part");
    assert!(part.is_file());
    let part_len = fs::metadata(&part).unwrap().len();
    assert!(part_len > 0 && part_len < bytes.len() as u64);
    drop(connection);

    server.config(|config| config.close_after_retr = None);
    let connection = connect_to(&server);
    let outcome = download(
        &connection,
        2,
        vec!["/big.bin".into()],
        output.path(),
        ConflictPolicy::Overwrite,
        no_conflict,
    );
    assert_eq!(outcome, JobOutcome::Completed { ignored_links: 0 });
    assert_eq!(fs::read(output.path().join("big.bin")).unwrap(), bytes);
    assert!(!part.exists());
}

#[test]
fn resume_upload_after_connection_drop() {
    let source = TempDir::new().unwrap();
    let bytes: Vec<u8> = (0..120_000).map(|index| (index % 251) as u8).collect();
    fs::write(source.path().join("firmware.bin"), &bytes).unwrap();
    let root = TempDir::new().unwrap();
    let server = TestFtpServer::start(root.path());
    server.config(|config| config.close_after_stor = Some(4096));
    let connection = connect_to(&server);

    assert!(connection.send(RemoteCmd::Upload {
        job_id: 1,
        sources: vec![source.path().join("firmware.bin")],
        dest: "/".into(),
        policy: ConflictPolicy::Overwrite,
    }));
    loop {
        match recv(&connection) {
            RemoteEvent::Closed { .. } => break,
            RemoteEvent::JobDone { id: 1, outcome } => {
                panic!("não deveria terminar: {outcome:?}");
            }
            _ => {}
        }
    }
    let part = root.path().join("firmware.bin.part");
    assert!(part.is_file());
    let part_len = fs::metadata(&part).unwrap().len();
    assert!(part_len > 0 && part_len < bytes.len() as u64);
    assert!(!root.path().join("firmware.bin").exists());
    drop(connection);

    server.config(|config| config.close_after_stor = None);
    let connection = connect_to(&server);
    let outcome = upload(
        &connection,
        2,
        vec![source.path().join("firmware.bin")],
        "/",
        ConflictPolicy::Overwrite,
        no_conflict,
    );
    assert_eq!(outcome, JobOutcome::Completed { ignored_links: 0 });
    assert_eq!(fs::read(root.path().join("firmware.bin")).unwrap(), bytes);
    assert!(!part.exists());
}

#[test]
fn list_during_transfer_uses_second_connection() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("big.bin"), vec![9u8; 2_000_000]).unwrap();
    let server = TestFtpServer::start(root.path());
    server.config(|config| config.slow = true);
    let connection = connect_to(&server);
    let output = TempDir::new().unwrap();

    assert!(connection.send(RemoteCmd::Download {
        job_id: 1,
        sources: vec!["/big.bin".into()],
        dest: output.path().to_path_buf(),
        policy: ConflictPolicy::Overwrite,
    }));
    loop {
        if let RemoteEvent::JobStarted { id: 1, .. } = recv(&connection) {
            break;
        }
    }
    assert!(connection.send(RemoteCmd::List {
        id: 2,
        path: "/".into(),
    }));

    let mut listed_before_done = false;
    loop {
        match recv(&connection) {
            RemoteEvent::Listed { id: 2, result, .. } => {
                let entries = result.unwrap();
                assert!(entries.iter().any(|entry| entry.name == "big.bin"));
                listed_before_done = true;
            }
            RemoteEvent::JobDone { id: 1, .. } => {
                assert!(
                    listed_before_done,
                    "a listagem ficou presa atrás da transferência"
                );
                break;
            }
            _ => {}
        }
    }
}

#[test]
fn rejected_second_connection_falls_back_to_main() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("a.txt"), b"abc").unwrap();
    let server = TestFtpServer::start(root.path());
    server.config(|config| config.reject_second = true);
    let connection = connect_to(&server);
    assert!(
        connection.note.contains("uma conexão"),
        "{}",
        connection.note
    );
    let entries = list(&connection, 1, "/").unwrap();
    assert!(entries.iter().any(|entry| entry.name == "a.txt"));
}

#[test]
fn auth_rejected_is_reported_as_auth_error() {
    let root = TempDir::new().unwrap();
    let server = TestFtpServer::start(root.path());
    server.config(|config| config.reject_login = true);
    let error = match connect(&server.session(), credentials()) {
        Ok(_) => panic!("conexão deveria falhar"),
        Err(error) => error,
    };
    match error {
        FtpConnectError::Auth(message) => assert!(message.contains("login recusado"), "{message}"),
        other => panic!("esperava Auth, veio {other:?}"),
    }
}
