//! A throwaway PostgreSQL under `target/pg-test/` on a free loopback port.
//! Its programs are found in `CALN_PG_BIN`, or else in `PATH`.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct TestPg {
    dir: tempfile::TempDir,
    port: u16,
}

fn tool(name: &str) -> PathBuf {
    match std::env::var_os("CALN_PG_BIN") {
        Some(dir) if !dir.is_empty() => Path::new(&dir).join(name),
        _ => PathBuf::from(name),
    }
}

/// Its output goes nowhere: a started server would keep a pipe open.
fn succeeds(command: &mut Command) -> bool {
    use std::process::Stdio;
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("PostgreSQL programs: set CALN_PG_BIN")
        .success()
}

impl TestPg {
    pub fn start() -> Self {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/pg-test");
        std::fs::create_dir_all(&base).expect("create target/pg-test");
        let dir = tempfile::Builder::new()
            .prefix("pg")
            .tempdir_in(&base)
            .expect("temporary folder");
        let data = dir.path().join("d");
        let mut initdb = Command::new(tool("initdb"));
        assert!(succeeds(initdb.arg("-D").arg(&data).args([
            "-A",
            "trust",
            "-U",
            "caln",
            "--no-sync",
            "-E",
            "UTF8",
            "--locale=C",
        ])));
        // Between the choice of a free port and the start somebody else can take it, so a start is tried again.
        let log = dir.path().join("postgres.log");
        for _ in 0..5 {
            let port = TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .expect("free loopback port")
                .port();
            let options = format!(
                "-h 127.0.0.1 -p {port} -c unix_socket_directories= -c fsync=off \
                 -c synchronous_commit=off -c full_page_writes=off"
            );
            let mut start = Command::new(tool("pg_ctl"));
            start.arg("-D").arg(&data).args(["-o", &options, "-l"]);
            if succeeds(start.arg(&log).args(["-w", "start"])) {
                return Self { dir, port };
            }
        }
        let log = std::fs::read_to_string(&log).unwrap_or_default();
        panic!("PostgreSQL does not start:\n{log}");
    }

    pub fn conninfo(&self) -> String {
        format!(
            "host=127.0.0.1 port={} user=caln dbname=postgres",
            self.port
        )
    }
}

impl Drop for TestPg {
    fn drop(&mut self) {
        let _ = Command::new(tool("pg_ctl"))
            .arg("-D")
            .arg(self.dir.path().join("d"))
            .args(["-m", "immediate", "-w", "stop"])
            .output();
    }
}
