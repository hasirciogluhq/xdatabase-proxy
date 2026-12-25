//! The real binary: configuration errors, probes, logs and signals.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_xdatabase-proxy");

fn command(vars: &[(&str, &str)]) -> Command {
    let mut c = Command::new(BIN);
    c.env_clear().envs(vars.iter().copied());
    c
}

fn free_port() -> String {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port().to_string()
}

struct Proxy {
    child: Child,
    port: String,
    health: String,
    stdout: BufReader<std::process::ChildStdout>,
}

impl Proxy {
    /// Starts the binary and waits until it listens.
    fn start(vars: &[(&str, &str)]) -> Self {
        let (port, health) = (free_port(), free_port());
        let mut child = command(vars)
            .envs([("PROXY_START_PORT", &port), ("HEALTH_SERVER_PORT", &health)])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        // The port has always been a string in this line.
        while !line.contains(&format!(r#""msg":"listening","port":"{port}""#)) {
            line.clear();
            assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "exited before listening");
        }
        Self { child, port, health, stdout }
    }

    fn terminate(&self) {
        assert!(Command::new("kill").arg(self.child.id().to_string()).status().unwrap().success());
    }

    fn connect(&self) -> TcpStream {
        let conn = TcpStream::connect(format!("127.0.0.1:{}", self.port)).unwrap();
        conn.set_read_timeout(Some(common::WAIT)).unwrap();
        conn
    }

    /// Waits for the exit; returns whether it was successful and the remaining log.
    fn finish(mut self) -> (bool, String) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut log = String::new();
        self.stdout.read_to_string(&mut log).unwrap();
        (self.child.wait().unwrap().success(), log)
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn code_and_stderr(out: Output) -> (Option<i32>, String) {
    (out.status.code(), String::from_utf8(out.stderr).unwrap())
}

#[test]
fn configuration_errors_stop_the_start() {
    let (code, err) = code_and_stderr(command(&[("DATABASE_TYPE", "oracle")]).output().unwrap());
    assert_eq!(code, Some(1));
    assert!(err.starts_with("configuration error: unsupported DATABASE_TYPE \"oracle\""), "{err}");
    let (code, _) = code_and_stderr(command(&[]).arg("--bogus").output().unwrap());
    assert_eq!(code, Some(2));
}

#[test]
fn bad_static_backends_and_missing_cluster_are_fatal() {
    let health = free_port();
    for (vars, want) in [
        (vec![("STATIC_BACKENDS", "broken")], "invalid STATIC_BACKENDS entry"),
        (vec![], "outside a pod set KUBECONFIG"),
    ] {
        let out = command(&vars).env("HEALTH_SERVER_PORT", &health).output().unwrap();
        let log = String::from_utf8(out.stdout).unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(log.contains(r#""msg":"fatal""#) && log.contains(want), "{log}");
    }
}

#[test]
fn healthcheck_follows_the_process() {
    let proxy = Proxy::start(&[("STATIC_BACKENDS", "db1=127.0.0.1:1")]);
    let check = || {
        let mut c = command(&[("HEALTH_SERVER_PORT", &proxy.health)]);
        c.arg("-healthcheck").status().unwrap().success()
    };
    assert!(check());
    proxy.terminate();
    let health = proxy.health.clone();
    assert!(proxy.finish().0);
    assert!(!command(&[("HEALTH_SERVER_PORT", &health)]).arg("-healthcheck").status().unwrap().success());
}

#[test]
fn sigterm_drains_running_sessions() {
    let backend = TcpListener::bind("127.0.0.1:0").unwrap();
    let spec = format!("db1={}", backend.local_addr().unwrap());
    let vars = [("STATIC_BACKENDS", &*spec), ("DATABASE_TYPE", "redis"), ("TLS_ENABLED", "false"), ("DEBUG", "true")];
    let proxy = Proxy::start(&vars);

    let mut client = proxy.connect();
    client.write_all(b"*3\r\n$4\r\nAUTH\r\n$9\r\nalice.db1\r\n$6\r\nsecret\r\n").unwrap();
    let (mut session, _) = backend.accept().unwrap();
    let mut login = [0; 37];
    session.read_exact(&mut login).unwrap();
    assert_eq!(&login, b"*3\r\n$4\r\nAUTH\r\n$5\r\nalice\r\n$6\r\nsecret\r\n");

    proxy.terminate();
    while TcpStream::connect(format!("127.0.0.1:{}", proxy.port)).is_ok() {
        std::thread::sleep(Duration::from_millis(5));
    }
    session.write_all(b"+OK\r\n").unwrap();
    let mut answer = [0; 5];
    client.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"+OK\r\n");
    drop((client, session));

    let (ok, log) = proxy.finish();
    assert!(ok && log.contains(r#""msg":"stopped""#), "{log}");
    assert!(log.contains(r#""msg":"session started""#) && log.contains(r#""deployment":"db1""#), "{log}");
    assert!(!log.contains("secret"), "password logged: {log}");
}

/// Clients that a load balancer still sends after SIGTERM are served.
#[test]
fn sigterm_accepts_connections_during_the_delay() {
    let backend = TcpListener::bind("127.0.0.1:0").unwrap();
    let spec = format!("db1={}", backend.local_addr().unwrap());
    let vars = [("STATIC_BACKENDS", &*spec), ("DATABASE_TYPE", "redis"), ("TLS_ENABLED", "false")];
    let proxy = Proxy::start(&[&vars[..], &[("SHUTDOWN_DELAY_SECONDS", "2")]].concat());
    proxy.terminate();
    let stopping = Instant::now();
    std::thread::sleep(Duration::from_millis(500));

    let mut client = proxy.connect();
    client.write_all(b"*3\r\n$4\r\nAUTH\r\n$9\r\nalice.db1\r\n$1\r\nx\r\n").unwrap();
    let (mut session, _) = backend.accept().unwrap();
    session.write_all(b"+OK\r\n").unwrap();
    let mut answer = [0; 5];
    client.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"+OK\r\n");
    drop((client, session));

    let (ok, log) = proxy.finish();
    assert!(ok && stopping.elapsed() >= Duration::from_secs(2));
    assert!(log.contains(r#""msg":"stopping, still accepting connections""#), "{log}");
}
