//! Many clients at once, their connections cut at random.

use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::support::{Served, config, serve_with, until};
use crate::client::{Client, Error};
use crate::protocol::{Code, Execute, Part, Request, Value};

const ACCOUNTS: u64 = 12;
const CLIENTS: u64 = 16;

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Moves `amount` from one row to another, by statements one by one or in a batch.
fn transfer(client: &mut Client, random: &mut Random) -> Result<(), Error> {
    let from = 1 + random.below(ACCOUNTS);
    let to = 1 + (from + random.below(ACCOUNTS - 1)) % ACCOUNTS;
    let amount = random.below(100) as i64;
    let add = |id: u64, amount: i64| {
        let sql = "UPDATE t SET n = n + ? WHERE id = ?";
        Execute::new(sql).with([Value::Integer(amount), Value::Integer(id as i64)])
    };
    if random.below(2) == 0 {
        let begin = Part::Begin {
            database: "shop".into(),
        };
        let commit = Part::Commit {
            unless_failed: false,
        };
        let first = Part::Execute(add(from, -amount));
        let parts = vec![begin, first, Part::Execute(add(to, amount)), commit];
        let tx = client.new_transaction();
        return client.batch(tx, parts).map(|_| ());
    }
    let tx = client.begin("shop")?;
    client.execute(tx, add(from, -amount))?;
    client.execute(tx, add(to, amount))?;
    client.commit(tx).map(|_| ())
}

/// Cuts the connection at a place of its own in the middle of a transfer.
fn cut(mut client: Client, random: &mut Random) {
    let Ok(tx) = client.begin("shop") else {
        return;
    };
    let update = |sql: &str| Request::Execute(Execute::new(sql));
    let commit = Request::Commit {
        unless_failed: true,
    };
    let requests = [
        update("UPDATE t SET n = n - 5 WHERE id = 1"),
        update("UPDATE t SET n = n + 5 WHERE id = 2"),
        commit,
    ];
    for request in requests.iter().take(random.below(4) as usize) {
        let _ = client.send(tx, request);
    }
    thread::sleep(Duration::from_micros(random.below(2_000)));
}

/// Transfers between the rows by 16 clients, each run again where the server says that it may be,
/// and connections cut at random: the rows' sum never changes, in any transaction that reads it.
#[test]
fn the_total_never_changes() {
    let seconds = std::env::var("SOAK_SECONDS").map_or(4, |s| s.parse().unwrap());
    let served = serve_with("soak", config(), ACCOUNTS as u32);
    let end = Instant::now() + Duration::from_secs(seconds);
    let (made, again, cuts) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    thread::scope(|scope| {
        for n in 0..CLIENTS {
            let (served, made, again, cuts) = (&served, &made, &again, &cuts);
            scope.spawn(move || {
                let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ (n + 1));
                let mut client = served.client();
                while Instant::now() < end {
                    if random.below(40) == 0 {
                        cut(std::mem::replace(&mut client, served.client()), &mut random);
                        cuts.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if random.below(20) == 0 {
                        assert_total(served, &mut client);
                        continue;
                    }
                    while let Err(err) = transfer(&mut client, &mut random) {
                        let failure = err.failure().unwrap_or_else(|| panic!("{err}"));
                        assert!(failure.retry, "{failure}");
                        let expected = [Code::Conflict, Code::TooManyTransactions];
                        assert!(expected.contains(&failure.code), "{failure}");
                        again.fetch_add(1, Ordering::Relaxed);
                        if Instant::now() > end {
                            return;
                        }
                    }
                    made.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
    println!("{made:?} transfers, {again:?} run again, {cuts:?} connections cut");
    assert!(made.load(Ordering::Relaxed) > 50);
    until("every transaction ends", || served.transactions() == 0);
    assert_total(&served, &mut served.client());
}

fn assert_total(_served: &Served, client: &mut Client) {
    let Ok(tx) = client.begin("shop") else {
        return;
    };
    let total = Execute::new("SELECT sum(n) FROM t");
    let rows = client.execute(tx, total).unwrap();
    assert_eq!(rows.rows, [[Value::Integer(0)]]);
    client.commit(tx).unwrap();
}
