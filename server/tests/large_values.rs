//! A value larger than memory, through the program (`docs/sql-server-plan.md`, sections 7 and 11, and
//! step 6's gate): stored, committed beside other commits, and read back, with the time of each and
//! the server's peak memory. Run by hand, in release:
//!
//! ```text
//! cargo test --release --test large_values -- --ignored --nocapture
//! LARGE_MIB=4096 LARGE_DIR=/somewhere cargo test --release --test large_values ...
//! ```

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use magoidb_server::client::Client;
use magoidb_server::protocol::{Execute, Request, Value};

struct Pattern {
    at: u64,
    len: u64,
}

/// Eight bytes at a time, each number its place: quick to make, and a lost piece shows.
impl Read for Pattern {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let len = (into.len() as u64 & !7).min(self.len - self.at) as usize;
        for slot in into[..len].as_chunks_mut::<8>().0 {
            *slot = self.at.to_le_bytes();
            self.at += 8;
        }
        Ok(len)
    }
}

struct Served {
    child: Child,
    dir: PathBuf,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The process's peak memory, in MiB.
fn peak(process: u32) -> u64 {
    let output = if cfg!(windows) {
        let command = format!("(Get-Process -Id {process}).PeakWorkingSet64");
        let mut shell = Command::new("powershell");
        shell.args(["-NoProfile", "-Command", &command]).output()
    } else {
        Command::new("awk")
            .args(["/VmHWM/ {print $2 * 1024}"])
            .arg(format!("/proc/{process}/status"))
            .output()
    };
    let text = String::from_utf8(output.unwrap().stdout).unwrap();
    let bytes: f64 = text.trim().parse().unwrap();
    bytes as u64 >> 20
}

#[test]
#[ignore = "half a GiB, or as much as LARGE_MIB says"]
fn a_large_value_is_stored_committed_and_read_back() {
    let mib: u64 = std::env::var("LARGE_MIB").map_or(512, |n| n.parse().unwrap());
    let len = mib << 20;
    let under = std::env::var("LARGE_DIR").map_or(std::env::temp_dir(), PathBuf::from);
    let dir = under.join(format!("magoidb-server-large-{}", std::process::id()));
    let path = dir.to_str().unwrap();
    let program = || Command::new(env!("CARGO_BIN_EXE_magoidb-server"));
    let mut made = program()
        .args(["profile", path, "root"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    made.stdin.take().unwrap().write_all(b"secret\n").unwrap();
    assert!(made.wait().unwrap().success());
    let mut child = program()
        .args([path, "--listen", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    let stdout = child.stdout.take().unwrap();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let address = line.trim().rsplit(' ').next().unwrap().to_string();
    let served = Served { child, dir };
    let connect = || {
        let mut client = Client::connect(&*address, None).unwrap();
        client.login("root", "secret").unwrap();
        client
    };
    let mut client = connect();
    let name = "shop".into();
    client.ask(0, &Request::CreateDatabase { name }).unwrap();
    let tx = client.begin("shop").unwrap();
    for sql in [
        "CREATE TABLE files (id INTEGER PRIMARY KEY, data BLOB)",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)",
        "INSERT INTO t VALUES (1, 0)",
    ] {
        client.execute(tx, Execute::new(sql)).unwrap();
    }
    client.commit(tx).unwrap();
    let process = served.child.id();
    println!("{mib} MiB, the server at {} MiB before", peak(process));

    let start = Instant::now();
    let (number, stored) = client.upload("shop", Pattern { at: 0, len }).unwrap();
    assert_eq!(stored, len);
    let took = start.elapsed();
    println!("uploaded in {took:?}, peak {} MiB", peak(process));

    // Another client commits all the while: how long each took, and the longest while this ran.
    let over = AtomicBool::new(false);
    let others = || {
        let mut client = connect();
        let mut times = Vec::new();
        while !over.load(Ordering::Relaxed) {
            let start = Instant::now();
            let tx = client.begin("shop").unwrap();
            let update = Execute::new("UPDATE t SET n = n + 1 WHERE id = 1");
            client.execute(tx, update).unwrap();
            client.commit(tx).unwrap();
            times.push(start.elapsed());
        }
        times.sort();
        times
    };
    let store = |client: &mut Client, id: i64| {
        let start = Instant::now();
        let tx = client.begin("shop").unwrap();
        let insert = Execute::new("INSERT INTO files VALUES (?, ?)");
        let insert = insert.with([Value::Integer(id), Value::Upload(number)]);
        client.execute(tx, insert).unwrap();
        let inserted = start.elapsed();
        let mut committed = client.commit(tx).map(|_| ());
        let mut doubts = 0;
        while let Err(err) = &committed {
            let code = err.failure().expect("the server's word").code;
            assert_eq!(code, magoidb_server::protocol::Code::InDoubt, "{err}");
            doubts += 1;
            assert!(doubts < 5, "in doubt for good");
            committed = client.ask(tx, &Request::Resume).map(|_| ());
        }
        let committed = start.elapsed() - inserted;
        println!(
            "row {id}: the insert {inserted:?}, its commit {committed:?}, in doubt {doubts} times"
        );
    };
    store(&mut client, 1);
    let times = thread::scope(|scope| {
        let committing = scope.spawn(others);
        thread::sleep(Duration::from_secs(2));
        store(&mut client, 2);
        over.store(true, Ordering::Relaxed);
        committing.join().unwrap()
    });
    let (middle, longest) = (times[times.len() / 2], times[times.len() - 1]);
    println!(
        "the other client's {} commits: {middle:?} at the median, the longest {longest:?}",
        times.len()
    );
    println!("peak {} MiB", peak(process));

    let start = Instant::now();
    let tx = client.begin("shop").unwrap();
    let select = Execute {
        references: true,
        ..Execute::new("SELECT data FROM files WHERE id = 2")
    };
    let rows = client.execute(tx, select).unwrap();
    let Value::Reference { id, len: there } = rows.rows[0][0] else {
        panic!("{:?}", rows.rows);
    };
    assert_eq!(there, len);
    let mut at = 0;
    let mut expected = vec![0; 1 << 20];
    let mut pattern = Pattern { at: 0, len };
    while at < len {
        let piece = client.read(tx, id, at, 1 << 20).unwrap();
        pattern.read_exact(&mut expected[..piece.len()]).unwrap();
        assert!(piece == expected[..piece.len()], "at {at}");
        at += piece.len() as u64;
    }
    println!(
        "read back in {:?}, peak {} MiB",
        start.elapsed(),
        peak(process)
    );
    // The places of its leaves in the tree take some of it.
    let most = 400 + mib / 8;
    assert!(peak(process) < most, "the value was held in memory");
}
