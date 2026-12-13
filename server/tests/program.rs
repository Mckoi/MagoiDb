//! The program, run as its operator runs it.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use magoidb_server::client::Client;
use magoidb_server::protocol::{Code, Execute, Value};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("magoidb-server-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn program(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_magoidb-server"));
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Runs the program with `input` to its end.
fn run(args: &[&str], input: &str) -> Output {
    let mut child = program(args).spawn().unwrap();
    // One that does not read its input may have ended.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

/// What a run that succeeded printed.
fn printed(args: &[&str], input: &str) -> String {
    let output = run(args, input);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {error}");
    String::from_utf8(output.stdout).unwrap().replace('\r', "")
}

/// A server that runs, and where. Killed when it is dropped.
struct Served {
    child: Child,
    address: String,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn serve(dir: &Path, more: &[&str]) -> Served {
    let dir = dir.to_str().unwrap();
    let args = [&[dir, "--listen", "127.0.0.1:0"], more].concat();
    let mut child = program(&args).spawn().unwrap();
    let mut line = String::new();
    let stdout = child.stdout.take().unwrap();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let address = line.trim().strip_prefix("listening on ");
    let address = address.expect("where it listens").to_string();
    Served { child, address }
}

#[test]
fn an_operator_makes_a_system_serves_it_kills_it_and_stops_it() {
    let dir = TempDir::new("program");
    let path = dir.0.to_str().unwrap();
    let made = printed(&["profile", path, "root"], "secret\r\n");
    assert_eq!(made, "root is an administrator\n");
    let served = serve(&dir.0, &[]);
    let address = served.address.clone();
    let admin = |address: &str, ask: &[&str], input: &str| {
        let args = [&["admin", address, "--as", "root"], ask].concat();
        run(&args, &format!("secret\n{input}"))
    };
    for (ask, input, expected) in [
        (vec!["create-database", "shop"], "", "ok\n"),
        (vec!["put-profile", "ann"], "hers\n", "ok\n"),
        (
            vec!["put-profile", "ann", "--disabled", "--keep-password"],
            "",
            "ok\n",
        ),
        (
            vec!["profiles"],
            "",
            "ann, disabled\nroot, an administrator\n",
        ),
        (vec!["drop-profile", "ann"], "", "ok\n"),
    ] {
        let output = admin(&address, &ask, input);
        let printed = String::from_utf8(output.stdout).unwrap();
        assert_eq!(printed.replace('\r', ""), expected, "{ask:?}");
    }
    let failed = admin(&address, &["drop-profile", "ann"], "");
    assert_eq!(failed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&failed.stderr).contains("no profile"));
    // The directory has one owner.
    let second = run(&[path, "--listen", "127.0.0.1:0"], "");
    assert_eq!(second.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&second.stderr).contains("in use"));

    let begin = |address: &str| {
        let mut client = Client::connect(address, None).unwrap();
        client.login("root", "secret").unwrap();
        let tx = client.begin("shop").unwrap();
        (client, tx)
    };
    let (mut client, tx) = begin(&address);
    let create = "CREATE TABLE t (id INTEGER PRIMARY KEY)";
    client.execute(tx, Execute::new(create)).unwrap();
    client.commit(tx).unwrap();
    for id in 0..20 {
        let tx = client.begin("shop").unwrap();
        let insert = Execute::new("INSERT INTO t VALUES (?)").with([Value::Integer(id)]);
        client.execute(tx, insert).unwrap();
        client.commit(tx).unwrap();
    }
    // Killed with a transaction open: what was committed is there after a restart.
    let tx = client.begin("shop").unwrap();
    let insert = Execute::new("INSERT INTO t VALUES (100)");
    client.execute(tx, insert).unwrap();
    drop(served);
    let mut served = serve(&dir.0, &[]);
    let (mut client, tx) = begin(&served.address);
    let count = client.execute(tx, Execute::new("SELECT count(*) FROM t"));
    assert_eq!(count.unwrap().rows, [[Value::Integer(20)]]);
    client.commit(tx).unwrap();
    let stopped = admin(&served.address, &["stop"], "");
    assert!(stopped.status.success(), "{stopped:?}");
    assert_eq!(client.goodbye().unwrap().code, Code::Closing);
    assert!(served.child.wait().unwrap().success());
}

#[test]
fn encryption_is_by_the_certificates_given() {
    let cert = |name: &str| {
        let certs = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        certs.join(name).to_str().unwrap().to_string()
    };
    let dir = TempDir::new("encrypted");
    let path = dir.0.to_str().unwrap();
    printed(&["profile", path, "root"], "secret\n");
    let refused = run(&[path, "--listen", "0.0.0.0:0"], "");
    assert_eq!(refused.status.code(), Some(1));
    let why = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(why.contains("needs a certificate"), "{why}");
    let (pem, key) = (cert("server.pem"), cert("server.key"));
    let served = serve(&dir.0, &["--cert", &pem, "--key", &key]);
    let admin = |ca: Option<&str>| {
        let ca = ca.map(cert);
        let mut args = vec!["admin", &served.address, "--as", "root"];
        if let Some(ca) = &ca {
            args.extend(["--ca", ca]);
        }
        args.push("profiles");
        run(&args, "secret\n")
    };
    let listed = admin(Some("ca.pem"));
    assert!(listed.status.success(), "{listed:?}");
    for ca in [Some("other-ca.pem"), None] {
        assert_eq!(admin(ca).status.code(), Some(1), "{ca:?}");
    }
}

#[test]
fn a_command_line_that_is_none_is_refused() {
    let output = run(&["admin"], "");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage:"));
}
