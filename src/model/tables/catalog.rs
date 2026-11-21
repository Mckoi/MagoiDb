//! The catalog, table ids and reading a table: the record at [`CATALOG`] is a
//! `DelimitedList` of `name 0xFE id` entries in the byte order of the names, the id a
//! `u32` seven bits to a byte (5 bytes). A name is UTF-8, which holds neither `0xFE`
//! nor `0xFF`. Table ids come from a `Sequence` at [`TABLE_IDS`], from 1.

use std::sync::Arc;

use super::schema::Schema;
use super::{CATALOG, Error, TABLE_IDS, Table, schema_key, stored};
use crate::collections::{DelimitedList, EntrySearch, Sequence};
use crate::magoi::{self, Edit, Snapshot};

/// The separator between a name and its id.
const SEPARATOR: u8 = 0xFE;

/// The bytes an id takes: `ceil(32 / 7)`.
const ID_BYTES: usize = 5;

/// The highest table id: `u32::MAX` holds the system keys.
const LAST_TABLE: u64 = u32::MAX as u64 - 1;

const BAD_ENTRY: &str = "a catalog entry that does not read";

fn list() -> DelimitedList {
    DelimitedList::at(CATALOG)
}

fn entry(name: &str, id: u32) -> Vec<u8> {
    let mut out = name.as_bytes().to_vec();
    out.push(SEPARATOR);
    for i in (0..ID_BYTES).rev() {
        out.push(((id >> (7 * i)) & 0x7F) as u8);
    }
    out
}

/// An entry's name and id: `None` if it does not read as one.
fn decode(entry: &[u8]) -> Option<(String, u32)> {
    let at = entry.len().checked_sub(ID_BYTES + 1)?;
    if entry[at] != SEPARATOR {
        return None;
    }
    let mut id = 0u64;
    for &b in &entry[at + 1..] {
        if b >= 0x80 {
            return None;
        }
        id = id << 7 | u64::from(b);
    }
    let name = String::from_utf8(entry[..at].to_vec()).ok()?;
    Some((name, u32::try_from(id).ok()?))
}

/// The name part of an entry: the bytes before its last six.
fn name_of(entry: &[u8]) -> Result<&[u8], crate::collections::Error> {
    entry
        .len()
        .checked_sub(ID_BYTES + 1)
        .map(|at| &entry[..at])
        .ok_or(crate::collections::Error::Malformed {
            key: CATALOG,
            why: BAD_ENTRY,
        })
}

fn find(s: &impl Snapshot, name: &str) -> Result<EntrySearch, magoi::Error> {
    list()
        .search_by(s, |entry| Ok(name_of(entry)?.cmp(name.as_bytes())))
        .map_err(stored)
}

fn decoded(entry: &[u8]) -> Result<(String, u32), magoi::Error> {
    decode(entry).ok_or_else(|| Error::malformed(CATALOG, BAD_ENTRY))
}

/// The id of the table named `name`.
pub(crate) fn lookup(s: &impl Snapshot, name: &str) -> Result<Option<u32>, magoi::Error> {
    match find(s, name)? {
        EntrySearch::Found { entry, .. } => Ok(Some(decoded(&entry)?.1)),
        EntrySearch::Missing { .. } => Ok(None),
    }
}

/// Adds `name` with `id`. The name must not be in the catalog.
pub(crate) fn add(e: &mut impl Edit, name: &str, id: u32) -> Result<(), magoi::Error> {
    let offset = match find(&*e, name)? {
        EntrySearch::Found { .. } => unreachable!("the caller checked the name"),
        EntrySearch::Missing { offset } => offset,
    };
    list()
        .insert_at(e, offset, &entry(name, id))
        .map_err(stored)
}

/// Removes `name`, and returns its id, if it is in the catalog.
pub(crate) fn remove(e: &mut impl Edit, name: &str) -> Result<Option<u32>, magoi::Error> {
    match find(&*e, name)? {
        EntrySearch::Found { offset, entry } => {
            let id = decoded(&entry)?.1;
            list().remove_at(e, offset).map_err(stored)?;
            Ok(Some(id))
        }
        EntrySearch::Missing { .. } => Ok(None),
    }
}

/// Every table's name, in byte order.
pub(crate) fn names(s: &impl Snapshot) -> Result<Vec<String>, magoi::Error> {
    list()
        .iter_from(s, 0)
        .map_err(stored)?
        .map(|item| Ok(decoded(&item.map_err(stored)?.1)?.0))
        .collect()
}

/// A new table id. [`Error::BadDefinition`] once every id has been given.
pub(crate) fn next_id(e: &mut impl Edit) -> Result<u32, magoi::Error> {
    let ids = Sequence::at(TABLE_IDS);
    if ids.current(&*e).map_err(stored)? >= LAST_TABLE {
        return Err(Error::BadDefinition("every table id has been given").into());
    }
    let id = ids.next(e).map_err(stored)?;
    Ok(u32::try_from(id).expect("checked above"))
}

/// The table named `name`, read from its schema record.
pub(crate) fn table(s: &impl Snapshot, name: &str) -> Result<Option<Table>, magoi::Error> {
    let Some(id) = lookup(s, name)? else {
        return Ok(None);
    };
    match schema(s, id)? {
        Some(schema) if schema.name == name => Ok(Some(Table {
            id,
            schema: Arc::new(schema),
        })),
        _ => Err(Error::malformed(
            schema_key(id),
            "a catalog name without its schema",
        )),
    }
}

/// The schema of table `id`, if it exists.
pub(crate) fn schema(s: &impl Snapshot, id: u32) -> Result<Option<Schema>, magoi::Error> {
    let key = schema_key(id);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut s.record(key)?, &mut bytes)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    Schema::decode(&bytes)
        .map(Some)
        .ok_or_else(|| Error::malformed(key, "a schema that does not read"))
}

/// Writes a new table's schema and catalog entry, and returns its id.
pub(crate) fn create(e: &mut impl Edit, schema: &Schema) -> Result<u32, magoi::Error> {
    let id = next_id(e)?;
    e.put(schema_key(id), &schema.encode())?;
    add(e, &schema.name, id)?;
    Ok(id)
}
