//! Who may connect, and what each may do (`docs/sql-server-plan.md`, sections 8 and 9).
//!
//! The profiles are rows of a table in the partition [`PARTITION`], which no request reaches.
//! They are read once and kept, and read again when the partition's head has moved, so that a
//! change made by any server on the system applies at the next `Begin`.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Condvar, Mutex};

use magoidb::engine::{self, Connector, Engine, TreeCaps};
use magoidb::model::tables::{self, Db, Tx, Value, worth_another_attempt};
use magoidb::model::{Backoff, tables::Error as TablesError};
use magoidb::sql::{self, Params, Prepared};
use ring::{pbkdf2, rand};

use crate::failures;
use crate::lock;
use crate::protocol::{Code, Failure, ProfileInfo};

/// The partition the profiles are kept in.
pub const PARTITION: &str = "_server";

/// The rounds of PBKDF2 a new password is kept by.
pub const ITERATIONS: u32 = 600_000;

const SALT: usize = 16;
const HASH: usize = 32;

/// The most hashes made at once, so that logins leave the statements their processors.
const HASHES_AT_ONCE: usize = 4;

/// The longest name and the longest password.
const MAX_LEN: usize = 255;

const TABLE: &str = "CREATE TABLE IF NOT EXISTS profiles (name TEXT PRIMARY KEY, \
     salt BLOB NOT NULL, iterations INTEGER NOT NULL, hash BLOB NOT NULL, \
     admin BOOLEAN NOT NULL, enabled BOOLEAN NOT NULL)";

/// What a request asks to do, as [`Profile::allows`] is asked.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Action<'a> {
    Begin(&'a str),
    Upload(&'a str),
    /// What permissions on tables would look at.
    #[expect(dead_code)]
    Execute(&'a Prepared),
    CreateDatabase(&'a str),
    Administer,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Profile {
    pub(crate) name: String,
    salt: Vec<u8>,
    iterations: NonZeroU32,
    hash: Vec<u8>,
    pub(crate) admin: bool,
    pub(crate) enabled: bool,
}

impl Profile {
    /// The one check every request passes before anything of it runs.
    pub(crate) fn allows(&self, action: &Action<'_>) -> Result<(), Failure> {
        let refused = match action {
            _ if !self.enabled => Some("the profile is disabled"),
            Action::Begin(database)
            | Action::Upload(database)
            | Action::CreateDatabase(database)
                if *database == PARTITION =>
            {
                Some("the server's own database")
            }
            Action::CreateDatabase(_) | Action::Administer if !self.admin => {
                Some("for administrators alone")
            }
            _ => None,
        };
        match refused {
            None => Ok(()),
            Some(why) => Err(Failure::new(
                Code::NotAllowed,
                format!("not allowed: {why}"),
            )),
        }
    }
}

type Found = Arc<BTreeMap<String, Profile>>;

pub(crate) struct Profiles<C: Connector> {
    db: Db<C>,
    /// The profiles, as of the entry of this index.
    kept: Mutex<Option<(u64, Found)>>,
    hashes: Mutex<usize>,
    hashed: Condvar,
    iterations: NonZeroU32,
}

impl<C: Connector> Profiles<C> {
    /// The profiles of the system, their partition and their table made where they are missing.
    /// A new password is hashed `iterations` times.
    pub(crate) fn open(engine: &Engine<C>, iterations: NonZeroU32) -> Result<Self, engine::Error> {
        engine.create_partition(PARTITION, tables::KIND, TreeCaps::DEFAULT)?;
        let profiles = Self {
            db: Db::new(&engine.partition(PARTITION)?)?,
            kept: Mutex::new(None),
            hashes: Mutex::new(0),
            hashed: Condvar::new(),
            iterations,
        };
        profiles.write(|tx| run(tx, TABLE, []).map(|_| ()))?;
        Ok(profiles)
    }

    /// Runs `write` in a transaction, again after a conflict.
    fn write<T>(
        &self,
        write: impl Fn(&mut Tx<C>) -> Result<T, engine::Error>,
    ) -> Result<T, engine::Error> {
        let backoff = Backoff::default();
        let mut attempt = 1;
        loop {
            let mut tx = self.db.begin()?;
            let written = write(&mut tx)?;
            match tx.commit() {
                Err(engine::Error::Rejected { reason, .. })
                    if worth_another_attempt(&reason) && backoff.another_after(attempt) =>
                {
                    backoff.wait(self.db.partition(), attempt);
                    attempt += 1;
                }
                committed => return committed.map(|_| written),
            }
        }
    }

    fn all(&self) -> Result<Found, engine::Error> {
        let head = self.db.partition().head()?.index;
        if let Some((index, found)) = &*lock(&self.kept)
            && *index == head
        {
            return Ok(Arc::clone(found));
        }
        let mut tx = self.db.begin()?;
        let index = tx.base().index;
        let select = "SELECT name, salt, iterations, hash, admin, enabled FROM profiles";
        let mut found = BTreeMap::new();
        for row in run(&mut tx, select, [])? {
            let profile = profile(row).ok_or_else(malformed)?;
            found.insert(profile.name.clone(), profile);
        }
        let found = Arc::new(found);
        let mut kept = lock(&self.kept);
        if kept.as_ref().is_none_or(|(at, _)| *at < index) {
            *kept = Some((index, Arc::clone(&found)));
        }
        Ok(found)
    }

    /// The profile `name`, if what it does is `action` allows it, as it is now.
    pub(crate) fn check(&self, name: &str, action: &Action<'_>) -> Result<Profile, Failure> {
        let all = self.all().map_err(|err| failures::below(&err))?;
        match all.get(name) {
            None => Err(Failure::new(
                Code::NotAllowed,
                "not allowed: the profile is gone",
            )),
            Some(profile) => profile.allows(action).map(|()| profile.clone()),
        }
    }

    /// The profile `name`, if `password` is its own. A name there is not takes as long, and is
    /// answered the same.
    pub(crate) fn login(&self, name: &str, password: &str) -> Result<Profile, Failure> {
        let all = self.all().map_err(|err| failures::below(&err))?;
        let profile = all.get(name);
        let nobody = ([0; SALT], self.iterations, [0; HASH]);
        let (salt, iterations, hash) = match profile {
            Some(p) => (&p.salt[..], p.iterations, &p.hash[..]),
            None => (&nobody.0[..], nobody.1, &nobody.2[..]),
        };
        let known = self.hashing(|| {
            let algorithm = pbkdf2::PBKDF2_HMAC_SHA256;
            pbkdf2::verify(algorithm, iterations, salt, password.as_bytes(), hash).is_ok()
        });
        match profile {
            Some(profile) if known && profile.enabled => Ok(profile.clone()),
            _ => Err(Failure::new(
                Code::LoginFailed,
                "no such profile, or another password",
            )),
        }
    }

    /// Runs `hash` once fewer than [`HASHES_AT_ONCE`] run.
    fn hashing<T>(&self, hash: impl FnOnce() -> T) -> T {
        let mut running = lock(&self.hashes);
        while *running >= HASHES_AT_ONCE {
            running = self.hashed.wait(running).unwrap_or_else(|e| e.into_inner());
        }
        *running += 1;
        drop(running);
        let result = hash();
        *lock(&self.hashes) -= 1;
        self.hashed.notify_one();
        result
    }

    /// Makes the profile `name`, or changes it: its password kept where none is given. Refused
    /// where it would leave no enabled administrator ([`keeps_an_administrator`]).
    pub(crate) fn put(
        &self,
        name: &str,
        password: Option<&str>,
        admin: bool,
        enabled: bool,
    ) -> Result<(), Failure> {
        for text in [Some(name), password].into_iter().flatten() {
            if text.is_empty() || text.len() > MAX_LEN {
                let text = format!("a name and a password are 1 to {MAX_LEN} bytes");
                return Err(Failure::new(Code::BadName, text));
            }
        }
        let kept = match password {
            None => None,
            Some(password) => {
                let random = rand::SystemRandom::new();
                let salt: [u8; SALT] = rand::generate(&random)
                    .map_err(|_| failures::internal(&"no random bytes"))?
                    .expose();
                let mut hash = [0; HASH];
                self.hashing(|| {
                    let algorithm = pbkdf2::PBKDF2_HMAC_SHA256;
                    let password = password.as_bytes();
                    pbkdf2::derive(algorithm, self.iterations, &salt, password, &mut hash);
                });
                Some((salt, hash))
            }
        };
        let flags = [Value::Boolean(admin), Value::Boolean(enabled)];
        let written = self.write(|tx| {
            let name = Value::text(name);
            let there = run(tx, "SELECT 1 FROM profiles WHERE name = ?", [name.clone()])?;
            let [admin, enabled] = flags.clone();
            if there.is_empty() && kept.is_none() {
                return Ok(Err(Failure::new(
                    Code::BadName,
                    "a new profile needs a password",
                )));
            }
            if flags != [Value::Boolean(true), Value::Boolean(true)]
                && !keeps_an_administrator(tx, &name)?
            {
                return Ok(Err(last_administrator()));
            }
            let Some((salt, hash)) = &kept else {
                let update = "UPDATE profiles SET admin = ?2, enabled = ?3 WHERE name = ?1";
                run(tx, update, [name, admin, enabled])?;
                return Ok(Ok(()));
            };
            let write = match there.is_empty() {
                true => "INSERT INTO profiles VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                false => {
                    "UPDATE profiles SET salt = ?2, iterations = ?3, hash = ?4, admin = ?5, \
                     enabled = ?6 WHERE name = ?1"
                }
            };
            let iterations = Value::Integer(i64::from(self.iterations.get()));
            let (salt, hash) = (Value::blob(*salt), Value::blob(*hash));
            run(tx, write, [name, salt, iterations, hash, admin, enabled])?;
            Ok(Ok(()))
        });
        written.unwrap_or_else(|err| Err(failures::below(&err)))
    }

    /// Drops the profile `name`. Refused where it would leave no enabled administrator
    /// ([`keeps_an_administrator`]).
    pub(crate) fn remove(&self, name: &str) -> Result<(), Failure> {
        self.write(|tx| remove(tx, name))
            .unwrap_or_else(|err| Err(failures::below(&err)))
    }

    pub(crate) fn list(&self) -> Result<Vec<ProfileInfo>, Failure> {
        let all = self.all().map_err(|err| failures::below(&err))?;
        let info = |profile: &Profile| ProfileInfo {
            name: profile.name.clone(),
            admin: profile.admin,
            enabled: profile.enabled,
        };
        Ok(all.values().map(info).collect())
    }
}

/// Makes `name` an administrator of the system `engine`, its password `password`: the first one, or
/// one whose password is lost. While a server runs, an administrator's `PutProfile` does it.
pub fn put_admin<C: Connector>(
    engine: &Engine<C>,
    name: &str,
    password: &str,
) -> Result<(), Failure> {
    let iterations = NonZeroU32::new(ITERATIONS).expect("not zero");
    let profiles = Profiles::open(engine, iterations).map_err(|err| failures::below(&err))?;
    profiles.put(name, Some(password), true, true)
}

/// Drops the profile `name` in `tx`, or says why not, nothing written.
pub(crate) fn remove<C: Connector>(
    tx: &mut Tx<C>,
    name: &str,
) -> Result<Result<(), Failure>, engine::Error> {
    let key = Value::text(name);
    let there = run(tx, "SELECT 1 FROM profiles WHERE name = ?", [key.clone()])?;
    if there.is_empty() {
        let text = format!("no profile {name:?}");
        return Ok(Err(Failure::new(Code::NoProfile, text)));
    }
    if !keeps_an_administrator(tx, &key)? {
        return Ok(Err(last_administrator()));
    }
    run(tx, "DELETE FROM profiles WHERE name = ?", [key])?;
    Ok(Ok(()))
}

/// Whether an enabled administrator is left once `name` is none, which `tx` is about to make
/// it. Where `name` is one now, the one that is left is written again as it is: two of these at
/// once are changes to different rows, which would merge, each having seen the other's there.
/// So each writes a row it leans on, and the second to commit conflicts and is run again.
fn keeps_an_administrator<C: Connector>(
    tx: &mut Tx<C>,
    name: &Value,
) -> Result<bool, engine::Error> {
    let is_one = "SELECT 1 FROM profiles WHERE name = ? AND admin AND enabled";
    if run(tx, is_one, [name.clone()])?.is_empty() {
        return Ok(true);
    }
    let another = "SELECT name FROM profiles WHERE name <> ? AND admin AND enabled \
         ORDER BY name LIMIT 1";
    let Some(another) = run(tx, another, [name.clone()])?
        .pop()
        .and_then(|mut r| r.pop())
    else {
        return Ok(false);
    };
    let again = "UPDATE profiles SET enabled = TRUE WHERE name = ?";
    run(tx, again, [another])?;
    Ok(true)
}

fn last_administrator() -> Failure {
    Failure::new(
        Code::LastAdministrator,
        "the last enabled administrator: make another before it is dropped, disabled or made \
         an ordinary profile",
    )
}

/// The rows `sql`, a statement of this module's, gives in `tx`.
fn run<C: Connector, const N: usize>(
    tx: &mut Tx<C>,
    sql: &str,
    params: [Value; N],
) -> Result<Vec<Vec<Value>>, engine::Error> {
    let run = |tx| {
        let prepared = sql::prepare(sql)?;
        sql::execute(tx, &prepared, &Params::positional(params))
    };
    match run(tx) {
        Ok(result) => Ok(result.into_rows()),
        Err(sql::Error::Db(err)) => Err(err),
        Err(err) => Err(engine::Error::Io(std::io::Error::other(err))),
    }
}

/// A row of the table as a profile.
fn profile(row: Vec<Value>) -> Option<Profile> {
    let row: [Value; 6] = row.try_into().ok()?;
    match row {
        [
            Value::Text(name),
            Value::Blob(salt),
            Value::Integer(iterations),
            Value::Blob(hash),
            Value::Boolean(admin),
            Value::Boolean(enabled),
        ] => Some(Profile {
            name,
            salt,
            iterations: NonZeroU32::new(u32::try_from(iterations).ok()?)?,
            hash,
            admin,
            enabled,
        }),
        _ => None,
    }
}

fn malformed() -> engine::Error {
    TablesError::BadDefinition("a profile that does not read as one").into()
}
