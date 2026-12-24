//! Who may connect, and what each may do.

use std::time::Duration;

use super::support::{ADMIN, PASSWORD, Served, code, config, serve, system, until};
use magoidb::engine::RetentionChange;

use crate::client::{Client, Error};
use crate::profiles;
use crate::protocol::{Answer, Code, Execute, Part, ProfileInfo, Request, VERSION, Value};

/// Makes the profile `name`, its password its name, or changes it.
fn put(client: &mut Client, name: &str, admin: bool, enabled: bool) {
    let request = Request::PutProfile {
        name: name.into(),
        password: Some(name.into()),
        admin,
        enabled,
    };
    assert_eq!(client.ask(0, &request).unwrap(), Answer::Ok);
}

fn login(served: &Served, name: &str, password: &str) -> Result<Client, Error> {
    let mut client = served.connect();
    client.login(name, password).map(|()| client)
}

#[test]
fn a_login_takes_the_profiles_password() {
    let served = serve("login");
    let mut client = served.client();
    put(&mut client, "ann", false, true);
    let mut refused = served.connect();
    for (name, password) in [
        ("ann", "Ann"),
        ("ann", ""),
        ("nobody", "nobody"),
        ("", ""),
        (ADMIN, "ann"),
    ] {
        let failed = refused.login(name, password);
        assert_eq!(code(failed), (Code::LoginFailed, false), "{name}");
    }
    // It may try again, in the time a login has.
    refused.login("ann", "ann").unwrap();
    refused.begin("shop").unwrap();
    // Two at once, each with its own.
    let mut other = served.client();
    other.begin("shop").unwrap();
    refused.begin("shop").unwrap();
    assert_eq!(
        code(refused.ask(0, &Request::ListProfiles)),
        (Code::NotAllowed, false)
    );
    assert_eq!(other.profiles().unwrap().len(), 2);
}

/// What is kept of a password is not the password, nor the same for the same one.
#[test]
fn passwords_are_hashed_with_a_salt_of_their_own() {
    let served = serve("salted");
    let profiles = &served.server().inner.profiles;
    for name in ["ann", "bob"] {
        profiles.put(name, Some("the same"), false, true).unwrap();
    }
    let mut system = served
        .server()
        .inner
        .database("_server")
        .unwrap()
        .begin()
        .unwrap();
    let select = "SELECT salt, hash, iterations FROM profiles WHERE name IN ('ann', 'bob')";
    let select = magoidb::sql::prepare(select).unwrap();
    let rows = magoidb::sql::execute(&mut system, &select, &magoidb::sql::Params::new()).unwrap();
    let [ann, bob] = rows.rows() else {
        panic!("{rows:?}");
    };
    for column in 0..2 {
        assert_ne!(ann[column], bob[column]);
    }
    assert_eq!(ann[2], magoidb::model::tables::Value::Integer(10));
}

/// Each administrator's request, from a profile that is none.
#[test]
fn administrators_requests_are_refused_to_others() {
    let served = serve("admins");
    let mut client = served.client();
    put(&mut client, "ann", false, true);
    let mut ann = login(&served, "ann", "ann").unwrap();
    let name = || "x".to_string();
    let requests = [
        Request::CreateDatabase { name: name() },
        Request::PutProfile {
            name: "ann".into(),
            password: None,
            admin: true,
            enabled: true,
        },
        Request::DropProfile { name: ADMIN.into() },
        Request::ListProfiles,
        Request::GetSpace,
        Request::Retention {
            database: None,
            change: RetentionChange::default(),
            apply: false,
        },
        Request::Stop,
    ];
    for request in requests {
        let refused = ann.ask(0, &request);
        assert_eq!(code(refused), (Code::NotAllowed, false), "{request:?}");
    }
    let expected = [("ann", false), (ADMIN, true)].map(|(name, admin)| ProfileInfo {
        name: name.into(),
        admin,
        enabled: true,
    });
    assert_eq!(client.profiles().unwrap(), expected);
    // Made one, at its next request.
    put(&mut client, "ann", true, true);
    ann.ask(0, &Request::CreateDatabase { name: name() })
        .unwrap();
}

/// The server's own database, by every way in, to an administrator.
#[test]
fn the_reserved_partition_is_refused_to_all() {
    let served = serve("reserved");
    let mut client = served.client();
    let own = || "_server".to_string();
    assert_eq!(code(client.begin("_server")), (Code::NotAllowed, true));
    let batch = vec![Part::Begin { database: own() }];
    let tx = client.new_transaction();
    assert_eq!(code(client.batch(tx, batch)), (Code::NotAllowed, true));
    for request in [
        Request::CreateDatabase { name: own() },
        Request::Upload { database: own() },
    ] {
        let refused = client.ask(0, &request);
        assert_eq!(code(refused), (Code::NotAllowed, false), "{request:?}");
    }
}

/// Disabled, then dropped, while it is connected: its open transaction runs to its end, and it
/// begins no other.
#[test]
fn a_change_applies_at_the_next_begin() {
    let served = serve("disabled");
    let mut client = served.client();
    for (n, enabled) in [(1, false), (2, true)] {
        put(&mut client, "ann", true, true);
        let mut ann = login(&served, "ann", "ann").unwrap();
        let open = ann.begin("shop").unwrap();
        match enabled {
            false => put(&mut client, "ann", true, false),
            true => {
                let name = "ann".into();
                client.ask(0, &Request::DropProfile { name }).unwrap();
            }
        }
        assert_eq!(code(ann.begin("shop")), (Code::NotAllowed, true));
        assert_eq!(
            code(ann.ask(0, &Request::ListProfiles)),
            (Code::NotAllowed, false)
        );
        let update = Execute::new(format!("UPDATE t SET n = {n} WHERE id = 1"));
        ann.execute(open, update).unwrap();
        ann.commit(open).unwrap();
        let select = "SELECT n FROM t WHERE id = 1";
        assert_eq!(served.value(select), Value::Integer(n));
        let again = login(&served, "ann", "ann").map(|_| ());
        assert_eq!(code(again), (Code::LoginFailed, false));
    }
}

#[test]
fn a_profile_is_put_dropped_and_listed() {
    let served = serve("put");
    let mut client = served.client();
    let put = |name: &str, password: Option<&str>| Request::PutProfile {
        name: name.into(),
        password: password.map(str::to_string),
        admin: false,
        enabled: true,
    };
    // A new one needs a password; a change keeps the one there is.
    assert_eq!(
        code(client.ask(0, &put("ann", None))),
        (Code::BadName, false)
    );
    let long = "x".repeat(256);
    for request in [
        put("", Some("x")),
        put(&long, Some("x")),
        put("x", Some("")),
    ] {
        assert_eq!(code(client.ask(0, &request)), (Code::BadName, false));
    }
    client.ask(0, &put("ann", Some("first"))).unwrap();
    client.ask(0, &put("ann", None)).unwrap();
    login(&served, "ann", "first").unwrap();
    client.ask(0, &put("ann", Some("second"))).unwrap();
    assert!(login(&served, "ann", "first").is_err());
    login(&served, "ann", "second").unwrap();
    let drop = Request::DropProfile { name: "ann".into() };
    client.ask(0, &drop).unwrap();
    assert_eq!(code(client.ask(0, &drop)), (Code::NoProfile, false));
    assert_eq!(client.profiles().unwrap().len(), 1);
}

/// The changes that make `name` no enabled administrator: dropped, disabled, made an ordinary
/// profile, and both at once, with a new password and without.
fn endings(name: &str) -> Vec<Request> {
    let mut endings = vec![Request::DropProfile { name: name.into() }];
    for (admin, enabled) in [(true, false), (false, true), (false, false)] {
        for password in [None, Some("another".to_string())] {
            endings.push(Request::PutProfile {
                name: name.into(),
                password,
                admin,
                enabled,
            });
        }
    }
    endings
}

/// Every way to be rid of the only one, its own request, changes nothing: not its password
/// either. Neither a disabled administrator nor an ordinary profile counts as another.
#[test]
fn the_last_administrator_stays() {
    let served = serve("last");
    let mut client = served.client();
    put(&mut client, "ann", true, false);
    put(&mut client, "bob", false, true);
    let before = client.profiles().unwrap();
    for request in endings(ADMIN) {
        let refused = client.ask(0, &request);
        assert_eq!(
            code(refused),
            (Code::LastAdministrator, false),
            "{request:?}"
        );
        assert_eq!(client.profiles().unwrap(), before, "{request:?}");
        served.client();
    }
    // Its password is its own to change, and the others are anyone's.
    put(&mut client, ADMIN, true, true);
    login(&served, ADMIN, ADMIN).unwrap();
    put(&mut client, "ann", false, false);
    for name in ["ann", "bob"] {
        let name = name.into();
        client.ask(0, &Request::DropProfile { name }).unwrap();
    }
}

/// With another there, each way is taken, and the other is then the last.
#[test]
fn an_administrator_goes_while_another_stays() {
    let served = serve("another");
    let mut client = served.client();
    for request in endings("ann") {
        put(&mut client, "ann", true, true);
        client.ask(0, &request).unwrap();
        let name = ADMIN.into();
        let refused = client.ask(0, &Request::DropProfile { name });
        assert_eq!(
            code(refused),
            (Code::LastAdministrator, false),
            "{request:?}"
        );
    }
    // The one that stays keeps its password.
    served.client();
}

/// Two transactions that each drop an administrator, having seen the other's there: the second
/// to commit is refused, and finds it is the last when it is run again.
#[test]
fn two_administrators_dropped_at_once_conflict() {
    let served = serve("conflict");
    let mut client = served.client();
    put(&mut client, "ann", true, true);
    let db = served.server().inner.database("_server").unwrap();
    let mut first = db.begin().unwrap();
    let mut second = db.begin().unwrap();
    profiles::remove(&mut first, "ann").unwrap().unwrap();
    profiles::remove(&mut second, ADMIN).unwrap().unwrap();
    first.commit().unwrap();
    let Err(magoidb::engine::Error::Rejected { reason, .. }) = second.commit() else {
        panic!("both were dropped");
    };
    assert!(magoidb::model::tables::worth_another_attempt(&reason));
    let mut again = db.begin().unwrap();
    let refused = profiles::remove(&mut again, ADMIN).unwrap().unwrap_err();
    assert_eq!(refused.code, Code::LastAdministrator);
}

/// The same by requests, each administrator ending the others' at the same moment, in every
/// way: at least one is left each time.
#[test]
fn administrators_ending_each_other_leave_one() {
    let served = serve("each-other");
    let names = ["ann", "bob", "eve"];
    let profiles = &served.server().inner.profiles;
    for round in 0..endings("").len() * 3 {
        for name in names {
            profiles.put(name, Some(name), true, true).unwrap();
        }
        // The three are all there are.
        profiles.remove(ADMIN).map_or_else(
            |failure| assert_eq!(failure.code, Code::NoProfile),
            |()| assert_eq!(round, 0),
        );
        let start = std::sync::Barrier::new(names.len());
        std::thread::scope(|scope| {
            for (n, name) in names.into_iter().enumerate() {
                let (served, start) = (&served, &start);
                scope.spawn(move || {
                    let mut client = login(served, name, name).unwrap();
                    let other = names[(n + 1) % names.len()];
                    let request = endings(other).swap_remove(round % endings(other).len());
                    start.wait();
                    match client.ask(0, &request) {
                        Ok(answer) => assert_eq!(answer, Answer::Ok),
                        // The last, or no administrator's request any more.
                        refused => {
                            let (code, _) = code(refused);
                            let allowed = [Code::LastAdministrator, Code::NotAllowed];
                            assert!(allowed.contains(&code), "{code:?}");
                        }
                    }
                });
            }
        });
        let left = profiles.list().unwrap();
        let left = left.iter().filter(|p| p.admin && p.enabled).count();
        assert!(left > 0, "round {round}");
    }
}

/// A message out of its place, another version, and something that is no client at all.
#[test]
fn a_connection_begins_with_a_hello_and_a_login() {
    let served = serve("hello");
    let goodbye = |request: Request| {
        let mut client = served.connect();
        client.send(0, &request).unwrap();
        client.goodbye().unwrap().code
    };
    assert_eq!(goodbye(Request::Ping), Code::Unexpected);
    let hello = |version| Request::Hello {
        version,
        client: "x".into(),
    };
    assert_eq!(goodbye(hello(VERSION)), Code::Unexpected);
    // `connect` says hello itself, so another version is sent by hand.
    let address = served.server().address();
    let answer = |bytes: &[u8]| {
        use std::io::{Read, Write};
        let mut socket = std::net::TcpStream::connect(address).unwrap();
        socket.write_all(bytes).unwrap();
        let mut answer = Vec::new();
        socket.read_to_end(&mut answer).unwrap();
        let mut frames = crate::protocol::Frames::default();
        frames.room().extend_from_slice(&answer);
        let raw = frames.next(4_096).unwrap().unwrap();
        Answer::decode(&raw).unwrap().message
    };
    let code_of = |answer| match answer {
        Answer::Goodbye(failure) => failure.code,
        answer => panic!("{answer:?}"),
    };
    let version = answer(&hello(VERSION + 1).encode(1, 0));
    assert_eq!(code_of(version), Code::Version);
    assert_eq!(code_of(answer(b"GET / HTTP/1.1\r\n\r\n")), Code::Malformed);
    let login = Request::Login {
        profile: ADMIN.into(),
        password: PASSWORD.into(),
    };
    assert_eq!(code_of(answer(&login.encode(1, 0))), Code::Unexpected);
    // Longer than any frame before login.
    let long = hello(VERSION).encode(1, 0);
    let long = [&5_000u32.to_le_bytes()[..], &long[4..]].concat();
    assert_eq!(code_of(answer(&long)), Code::Malformed);
}

/// The profiles are the system's: there after a restart, and for a second server on it.
#[test]
fn profiles_and_databases_are_there_after_a_restart() {
    let served = serve("restart");
    let mut client = served.client();
    put(&mut client, "ann", false, true);
    assert_eq!(client.ask(0, &Request::Stop).unwrap(), Answer::Ok);
    let dir = served.wait();
    assert_eq!(client.goodbye().unwrap().code, Code::Closing);
    let served = Served::again(dir, system(), config());
    let mut ann = login(&served, "ann", "ann").unwrap();
    ann.begin("shop").unwrap();
    assert_eq!(served.value("SELECT count(*) FROM t"), Value::Integer(10));
    until("its transactions end", || {
        std::thread::sleep(Duration::from_millis(1));
        served.transactions() <= 1
    });
}
