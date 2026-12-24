# Operator Guide: Running `magoidb-server`

`magoidb-server` opens a system and serves SQL on it over TCP. This guide covers starting it, managing profiles and databases, TLS, shutdown, and limits.

- **Shapes, backups, and repair:** [`operations.md`](operations.md)
- **SQL dialect:** [`docs/client/sql.md`](../client/sql.md)
- **Node.js client:** [`clients/js/README.md`](../../clients/js/README.md)
- **Wire protocol, for writing a client:** [`sql-protocol.md`](../client-implementors/sql-protocol.md)

The commands and output below were run on 21 December 2026, on other ports and with TLS on the loopback address only.

## 1. Quick start

The server is a crate of its own. Build it in `server/` with `cargo build --release`, which makes `server/target/release/magoidb-server`.

Create the first administrator while the server is stopped, then start it:

```text
$ echo secret | magoidb-server profile data root
making a new system in data, of one block server and one partition server
root is an administrator
$ magoidb-server data
listening on 127.0.0.1:5480
```

From another terminal, create a database and a profile for an application:

```text
$ echo secret | magoidb-server admin 127.0.0.1:5480 --as root create-database shop
ok
$ printf 'secret\nhers\n' | magoidb-server admin 127.0.0.1:5480 --as root put-profile ann
ok
```

- **Passwords are read from standard input**, one per line, and never from the command line. For `put-profile`, the first line is the administrator's password and the second is the new profile's. At a terminal the program prompts for each, and shows it as it is typed.
- **The directory:** an existing system is opened in the shape it records. A missing or empty directory becomes a new system of the single shape (one copy of everything). To run three of each, reshape it ([`operations.md`](operations.md), section 4).
- **The listening address** is `127.0.0.1:5480` unless you give `--listen ADDRESS`.

### One owner per directory

While the server runs, it owns the directory. `admin reshape` and the `sql` shell are refused with `data is in use by another system`. Do not copy the files either: nothing stops you, but the copy may not be usable. Make live changes through `magoidb-server admin`.

## 2. Profiles and databases

Each command is run as an administrator: `magoidb-server admin ADDRESS --as NAME [--ca FILE] COMMAND`.

| Command | Effect |
| --- | --- |
| `profiles` | Lists the profiles, marking administrators and disabled ones |
| `put-profile NAME` | Creates a profile, or changes an existing one |
| `drop-profile NAME` | Deletes a profile |
| `create-database NAME` | Creates a database |
| `space` | Shows what the stored bytes are used for ([`operations.md`](operations.md), section 8). The report is the last one the server made. By default its sizes are worked out once an hour, and those of the newest versions once a day. Both are worked out sooner after old versions have been dropped. |
| `retention` | Shows or changes how long old versions of the databases are kept (below) |
| `stop` | Shuts the server down (section 4) |

`put-profile` takes three flags:

- `--admin` makes the profile an administrator.
- `--disabled` stops it from logging in.
- `--keep-password` keeps the current password, and reads no second line.

**`put-profile` sets both the administrator and disabled states each time.** Changing an administrator without `--admin` makes it an ordinary profile, and changing a disabled profile without `--disabled` enables it.

```text
$ echo secret | magoidb-server admin 127.0.0.1:5480 --as root put-profile ann --keep-password --disabled
ok
$ echo secret | magoidb-server admin 127.0.0.1:5480 --as root profiles
ann, disabled
root, an administrator
```

- **When a change applies:** from the profile's next transaction. Transactions already open run to their end.
- **Permissions:** every enabled profile can use every database.
- **Names and passwords** are 1 to 255 bytes long.

### How long old versions are kept

`retention` shows it for every database. `--versions 90d` (or `36h`, or `forever`), `--at-least N` and `--snapshots 1d:180d:10` (or `none`) ask for another setting, and `--database NAME` for one database alone. Without `--yes` the command only says how many versions the change would drop:

```text
$ echo secret | magoidb-server admin 127.0.0.1:5480 --as root retention --database shop --versions 90d
partition shop: versions for 90 days, 100 at least
  all 7 versions so far are kept
Nothing was changed. Give --yes to make the change.
```

- Without `--database` the change is for every database, for those created later, and for `_server`, in which the server keeps its profiles.
- Versions that are dropped are gone for good. Section 8 of [`operations.md`](operations.md) has the details, and says what `--snapshots` keeps.
- A transaction that has been open for longer than versions are kept fails with `Reclaimed`. The client can run it again.

### Lost administrator access

The server always keeps one enabled administrator. Deleting, disabling, or demoting the last one is refused and changes nothing:

```text
$ echo secret | magoidb-server admin 127.0.0.1:5480 --as root drop-profile root
error: asking: the last enabled administrator: make another before it is dropped, disabled or made an ordinary profile (LastAdministrator)
```

A disabled administrator does not count as another. If the password is lost, end the server's process and run:

```text
$ echo secret | magoidb-server profile data root
root is an administrator
```

This creates the profile, or resets an existing one's password and makes it an enabled administrator.

## 3. TLS

A server on any address other than loopback needs a certificate, because passwords cross the connection. Without one it does not start: `... is not a loopback address: it needs a certificate`.

To make your own certificate authority with OpenSSL, and a certificate for the names and addresses that clients connect to:

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
    -subj "/CN=our authority" -keyout ca.key -out ca.pem
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -subj "/CN=db.example" -keyout server.key -out server.csr
printf 'basicConstraints=CA:FALSE\nsubjectAltName=DNS:localhost,DNS:db.example,IP:127.0.0.1\n' > names
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 3650 \
    -extfile names -out server.pem
```

| File | Where it goes |
| --- | --- |
| `ca.pem` | To every client |
| `ca.key` | Away from the server, somewhere safe: it can sign new certificates |
| `server.pem`, `server.key` | On the server, with `server.key` readable by the server alone |

Start the server with the certificate, and give `--ca` to `admin` commands:

```text
$ magoidb-server data --listen 0.0.0.0:5480 --cert server.pem --key server.key
$ echo secret | magoidb-server admin localhost:5480 --as root --ca ca.pem profiles
```

The host in the address must be one of the certificate's names. If you leave out `--ca`, the connection fails with `error: connecting: unexpected end of file`.

## 4. Stopping and backing up

```text
$ echo secret | magoidb-server admin 127.0.0.1:5480 --as root stop
the server is stopping
```

The server then:

1. begins no new transactions, and waits up to 10 seconds for open ones;
2. stops any statements still running;
3. exits once every commit that had started has ended, printing `stopped`.

`the server is stopping` can appear before the process has exited, so wait for the process to end before you back up. Then follow [`operations.md`](operations.md), section 3.

Ctrl+C ends the server at once. No acknowledged commit is lost, because each is synced before it is acknowledged.

## 5. Limits

These are fields of `magoidb_server::Limits`. They have no command-line options: changing one means changing the program.

| Limit | Default |
| --- | --- |
| Connections | 256 |
| Open transactions, whole server / per connection | 64 / 32 |
| Requests waiting for one transaction | 64 |
| Bytes of requests waiting for one transaction | 64 MiB |
| Time to log in after connecting | 10 s |
| Transaction with no request | 5 minutes |
| Connection with no frame and nothing running | 10 minutes |
| Write to a client that is not reading | 30 s |
| Wait for open transactions when stopping | 10 s |
| Rows one statement holds in memory | 128 MiB |
| Results held for one transaction | 64 MiB |
| Large value that a statement loads whole | 64 MiB |
| Uploads at once per connection | 4 |
| Upload bytes sent ahead of what the server has taken | 1 MiB |
| Length of an upload | No limit |

One more limit is the system's own, `LocalConfig::reclaim.unfinished_for`: data that is not committed is protected for 24 hours. A transaction, or an upload, that takes longer from its first write to its commit fails with `Expired` or `UploadExpired`.

**Memory:** with 64 transactions each using all it may, the memory that is counted can reach about 21 GiB.

### Large values

- **Storing a large value delays other commits to the same database.** On a laptop with a SATA disk:

  | Value | Longest delay | Server's peak memory |
  | --- | --- | --- |
  | 4 GiB | 1.3 s | 591 MiB |
  | 16 GiB | 4.9 s | 914 MiB |

- **Practical maximum:** a merge may take at most 30 s. Past roughly 60 GiB (calculated, not tested), a commit made alongside others may never succeed.
- **An upload that no row uses is usually removed from the disk** some time after 24 hours. A value that a row once had stays for as long as the versions that have it are kept.
