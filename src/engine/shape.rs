//! The shape of a system, and the file in its directory that records it.
//!
//! A *shape* is four numbers: block servers, partition servers, copies of each block
//! and members of each partition. [`Engine::local`](super::Engine::local) writes the
//! shape file, `magoi.shape`, in a directory it makes a system in, and refuses a
//! config whose shape is not the file's. A reshape (`docs/operators/operations.md`) writes it as
//! the last thing it does to its target.
//!
//! ```text
//! file: [magic: 4 bytes] [version: u32] [block servers: u32] [partition servers: u32]
//!       [replication: u32] [partition replication: u32] [checksum: u32]
//! ```
//!
//! The checksum is CRC-32C over everything before it. The file is written under a
//! temporary name, synced, and renamed, so it is whole or missing.

use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;

use crate::service::names;
use crate::wire::crc32c;

/// How a system is made up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Shape {
    pub block_servers: usize,
    pub partition_servers: usize,
    /// Copies of each block (`LookupConfig::replication`).
    pub replication: usize,
    /// Members of each partition (`LookupConfig::partition_replication`).
    pub partition_replication: usize,
}

impl Shape {
    /// One block server and one partition server, one copy of each block and one
    /// member for each partition.
    pub fn single() -> Self {
        Self::whole(1, 1)
    }

    /// The shape in which every server of a kind holds everything of that kind: as
    /// many copies as block servers, and as many members as partition servers.
    pub fn whole(block_servers: usize, partition_servers: usize) -> Self {
        Self {
            block_servers,
            partition_servers,
            replication: block_servers,
            partition_replication: partition_servers,
        }
    }

    /// Whether every server of a kind holds everything of that kind.
    pub fn is_whole(&self) -> bool {
        self.replication == self.block_servers
            && self.partition_replication == self.partition_servers
    }
}

impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let plural = |n: usize, one: &'static str, many: &'static str| {
            if n == 1 { one } else { many }
        };
        write!(
            f,
            "{} {}, {} {}, {} {} of each block and {} {} for each partition",
            self.block_servers,
            plural(self.block_servers, "block server", "block servers"),
            self.partition_servers,
            plural(
                self.partition_servers,
                "partition server",
                "partition servers"
            ),
            self.replication,
            plural(self.replication, "copy", "copies"),
            self.partition_replication,
            plural(self.partition_replication, "member", "members"),
        )
    }
}

/// The name of the shape file in a system's directory.
pub(crate) const SHAPE_FILE: &str = "magoi.shape";

/// The name the shape file has while it is written.
const SHAPE_TEMPORARY: &str = "magoi.shape.tmp";

/// The name of the lookup service's subdirectory, whose presence says that a system
/// was made in a directory.
pub(crate) const LOOKUP_DIR: &str = "lookup";

const MAGIC: [u8; 4] = *b"DBSH";
const VERSION: u32 = 1;
const FILE_LEN: usize = 4 + 4 + 4 * 4 + 4;

impl Shape {
    fn encode(&self) -> io::Result<[u8; FILE_LEN]> {
        let mut out = [0u8; FILE_LEN];
        out[..4].copy_from_slice(&MAGIC);
        out[4..8].copy_from_slice(&VERSION.to_le_bytes());
        let numbers = [
            self.block_servers,
            self.partition_servers,
            self.replication,
            self.partition_replication,
        ];
        for (i, n) in numbers.into_iter().enumerate() {
            let n = u32::try_from(n).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a shape's numbers fit in a u32",
                )
            })?;
            out[8 + 4 * i..12 + 4 * i].copy_from_slice(&n.to_le_bytes());
        }
        let checksum = crc32c(&out[..FILE_LEN - 4]);
        out[FILE_LEN - 4..].copy_from_slice(&checksum.to_le_bytes());
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != FILE_LEN || bytes[..4] != MAGIC {
            return None;
        }
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
        if u32_at(4) != VERSION || crc32c(&bytes[..FILE_LEN - 4]) != u32_at(FILE_LEN - 4) {
            return None;
        }
        Some(Self {
            block_servers: u32_at(8) as usize,
            partition_servers: u32_at(12) as usize,
            replication: u32_at(16) as usize,
            partition_replication: u32_at(20) as usize,
        })
    }
}

/// The shape recorded in `dir`, `None` if it has no shape file. A file that is not a
/// whole shape file of this version is `InvalidData`.
pub(crate) fn read(dir: &Path) -> io::Result<Option<Shape>> {
    let path = dir.join(SHAPE_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    Shape::decode(&bytes).map(Some).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is damaged", path.display()),
        )
    })
}

/// Writes `shape` as `dir`'s shape file: under a temporary name, synced, then renamed
/// into place, so that the file is whole or missing. Its name is durable once this
/// returns.
pub(crate) fn write(dir: &Path, shape: Shape) -> io::Result<()> {
    let bytes = shape.encode()?;
    let tmp = dir.join(SHAPE_TEMPORARY);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    names::rename(&tmp, &dir.join(SHAPE_FILE))?;
    names::sync_dir(dir, true)
}

/// Checks `wanted`, a config's shape, against the shape `dir` records, before any
/// service starts there. A directory that holds no system yet gets `wanted` as its
/// shape file. Refused, with `InvalidInput`, a shape that is not the file's; and with
/// `InvalidData`, a damaged file, or a directory that holds a system and no file: one
/// made before shape files, or the target of a reshape that did not finish.
pub(crate) fn settle(dir: &Path, wanted: Shape) -> io::Result<()> {
    match read(dir)? {
        Some(recorded) if recorded == wanted => Ok(()),
        Some(recorded) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} was made as a system of {recorded}, and the config asks for {wanted}: \
                 start it with the shape it was made with, or reshape it \
                 (docs/operators/operations.md)",
                dir.display()
            ),
        )),
        None if dir.join(LOOKUP_DIR).exists() => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} holds a system and no shape file ({SHAPE_FILE}): a system made before \
                 shape files, or the target of a reshape that did not finish \
                 (docs/operators/operations.md)",
                dir.display()
            ),
        )),
        None => write(dir, wanted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn a_shape_reads_back_and_damage_is_refused() {
        let dir = TempDir::new("shape_file");
        assert_eq!(read(dir.path()).unwrap(), None);
        let shape = Shape {
            block_servers: 5,
            partition_servers: 3,
            replication: 3,
            partition_replication: 3,
        };
        write(dir.path(), shape).unwrap();
        assert_eq!(read(dir.path()).unwrap(), Some(shape));
        assert!(!dir.path().join(SHAPE_TEMPORARY).exists());
        let path = dir.path().join(SHAPE_FILE);
        let whole = std::fs::read(&path).unwrap();
        for i in 0..whole.len() {
            let mut bytes = whole.clone();
            bytes[i] ^= 1;
            std::fs::write(&path, &bytes).unwrap();
            let err = read(dir.path()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "byte {i}");
        }
        for cut in 0..whole.len() {
            std::fs::write(&path, &whole[..cut]).unwrap();
            let err = read(dir.path()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "cut at {cut}");
        }
    }

    /// The file's name is durable once it is written, or the write fails.
    #[test]
    fn the_shape_files_name_is_durable_once_written() {
        use crate::test_support::failing_syncs;
        let dir = TempDir::new("shape_name");
        write(dir.path(), Shape::single()).unwrap();
        assert!(crate::test_support::names::pending(dir.path()).is_empty());
        failing_syncs::fail(dir.path());
        assert!(write(dir.path(), Shape::single()).is_err());
        failing_syncs::heal(dir.path());
    }

    #[test]
    fn whole_shapes() {
        assert!(Shape::single().is_whole());
        assert!(Shape::whole(3, 3).is_whole());
        assert!(Shape::whole(5, 1).is_whole());
        let not_whole = Shape {
            replication: 3,
            ..Shape::whole(5, 3)
        };
        assert!(!not_whole.is_whole());
        assert_eq!(
            Shape::single().to_string(),
            "1 block server, 1 partition server, 1 copy of each block and 1 member for \
             each partition"
        );
    }
}
