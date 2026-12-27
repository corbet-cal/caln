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
fn run(command: &mut Command) {
    use std::process::Stdio;
    let status = command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("PostgreSQL programs: set CALN_PG_BIN");
    assert!(status.success(), "{command:?} failed");
}

impl TestPg {
    pub fn start() -> Self {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/pg-test");
        std::fs::create_dir_all(&base).expect("create target/pg-test");
        let dir = tempfile::Builder::new()
            .prefix("pg")
            .tempdir_in(&base)
            .expect("temporary folder");
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("free loopback port")
            .port();
        let data = dir.path().join("d");
        run(Command::new(tool("initdb")).arg("-D").arg(&data).args([
            "-A",
            "trust",
            "-U",
            "caln",
            "--no-sync",
            "-E",
            "UTF8",
            "--locale=C",
        ]));
        let options = format!(
            "-h 127.0.0.1 -p {port} -c unix_socket_directories= -c fsync=off \
             -c synchronous_commit=off -c full_page_writes=off"
        );
        run(Command::new(tool("pg_ctl"))
            .arg("-D")
            .arg(&data)
            .args(["-o", &options, "-l"])
            .arg(dir.path().join("postgres.log"))
            .args(["-w", "start"]));
        Self { dir, port }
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
