//! The catalog, the record of index names, table ids and reading a table: the record
//! at [`CATALOG`] is a `DelimitedList` of `name 0xFE id` entries in the byte order of
//! the names, the id a `u32` seven bits to a byte (5 bytes), and so is the record at
//! [`INDEX_NAMES`], each entry an index's name and its table's id. A name is UTF-8,
//! which holds neither `0xFE` nor `0xFF`. Table ids come from a `Sequence` at
//! [`TABLE_IDS`], from 1.

use std::sync::Arc;

use super::schema::Schema;
use super::{CATALOG, Error, INDEX_NAMES, TABLE_IDS, Table, schema_key, stored};
use crate::btree::RecordKey;
use crate::collections::{DelimitedList, EntrySearch, Sequence};
use crate::engine::{self, Edit, Snapshot};

/// The separator between a name and its id.
const SEPARATOR: u8 = 0xFE;

/// The bytes an id takes: `ceil(32 / 7)`.
const ID_BYTES: usize = 5;

/// The highest table id: `u32::MAX` holds the system keys.
const LAST_TABLE: u64 = u32::MAX as u64 - 1;

const BAD_ENTRY: &str = "an entry of a record of names that does not read";

/// One of the two records of names to table ids, in the catalog's form, at its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Names(RecordKey);

/// The catalog: each table's name, to its id.
pub(crate) const TABLES: Names = Names(CATALOG);

/// The record of index names: each index's name, to its table's id.
pub(crate) const INDEXES: Names = Names(INDEX_NAMES);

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

impl Names {
    fn list(self) -> DelimitedList {
        DelimitedList::at(self.0)
    }

    /// The name part of an entry: the bytes before its last six.
    fn name_of(self, entry: &[u8]) -> Result<&[u8], crate::collections::Error> {
        entry
            .len()
            .checked_sub(ID_BYTES + 1)
            .map(|at| &entry[..at])
            .ok_or(crate::collections::Error::Malformed {
                key: self.0,
                why: BAD_ENTRY,
            })
    }

    fn find(self, s: &impl Snapshot, name: &str) -> Result<EntrySearch, engine::Error> {
        self.list()
            .search_by(s, |entry| Ok(self.name_of(entry)?.cmp(name.as_bytes())))
            .map_err(stored)
    }

    fn decoded(self, entry: &[u8]) -> Result<(String, u32), engine::Error> {
        decode(entry).ok_or_else(|| Error::malformed(self.0, BAD_ENTRY))
    }

    /// The table id of `name`.
    pub(crate) fn lookup(
        self,
        s: &impl Snapshot,
        name: &str,
    ) -> Result<Option<u32>, engine::Error> {
        match self.find(s, name)? {
            EntrySearch::Found { entry, .. } => Ok(Some(self.decoded(&entry)?.1)),
            EntrySearch::Missing { .. } => Ok(None),
        }
    }

    /// Adds `name` with `id`. The name must not be in the record.
    pub(crate) fn add(self, e: &mut impl Edit, name: &str, id: u32) -> Result<(), engine::Error> {
        let offset = match self.find(&*e, name)? {
            EntrySearch::Found { .. } => unreachable!("the caller checked the name"),
            EntrySearch::Missing { offset } => offset,
        };
        self.list()
            .insert_at(e, offset, &entry(name, id))
            .map_err(stored)
    }

    /// Removes `name`, and returns its id, if it is in the record.
    pub(crate) fn remove(
        self,
        e: &mut impl Edit,
        name: &str,
    ) -> Result<Option<u32>, engine::Error> {
        match self.find(&*e, name)? {
            EntrySearch::Found { offset, entry } => {
                let id = self.decoded(&entry)?.1;
                self.list().remove_at(e, offset).map_err(stored)?;
                Ok(Some(id))
            }
            EntrySearch::Missing { .. } => Ok(None),
        }
    }

    /// Every name, in byte order.
    pub(crate) fn names(self, s: &impl Snapshot) -> Result<Vec<String>, engine::Error> {
        self.list()
            .iter_from(s, 0)
            .map_err(stored)?
            .map(|item| Ok(self.decoded(&item.map_err(stored)?.1)?.0))
            .collect()
    }
}

/// A new table id. [`Error::BadDefinition`] once every id has been given.
pub(crate) fn next_id(e: &mut impl Edit) -> Result<u32, engine::Error> {
    let ids = Sequence::at(TABLE_IDS);
    if ids.current(&*e).map_err(stored)? >= LAST_TABLE {
        return Err(Error::BadDefinition("every table id has been given").into());
    }
    let id = ids.next(e).map_err(stored)?;
    Ok(u32::try_from(id).expect("checked above"))
}

/// The table named `name`, read from its schema record.
pub(crate) fn table(s: &impl Snapshot, name: &str) -> Result<Option<Table>, engine::Error> {
    let Some(id) = TABLES.lookup(s, name)? else {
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

/// The table that has the index named `name`: one search of the record of index names,
/// then the table's schema record. A name whose table lacks the index is malformed.
pub(crate) fn index_table(s: &impl Snapshot, name: &str) -> Result<Option<Table>, engine::Error> {
    let Some(id) = INDEXES.lookup(s, name)? else {
        return Ok(None);
    };
    match schema(s, id)? {
        Some(schema) if schema.index(name).is_some() => Ok(Some(Table {
            id,
            schema: Arc::new(schema),
        })),
        _ => Err(Error::malformed(
            INDEX_NAMES,
            "an index name whose table lacks the index",
        )),
    }
}

/// The first of `names` that the record of index names has: [`Error::IndexExists`].
pub(crate) fn check_index_names<'a>(
    s: &impl Snapshot,
    names: impl IntoIterator<Item = &'a str>,
) -> Result<(), engine::Error> {
    for name in names {
        if INDEXES.lookup(s, name)?.is_some() {
            return Err(Error::IndexExists(name.to_string()).into());
        }
    }
    Ok(())
}

/// Removes the index name `name` of table `id` from the record, where it must be.
pub(crate) fn remove_index_name(
    e: &mut impl Edit,
    name: &str,
    id: u32,
) -> Result<(), engine::Error> {
    match INDEXES.remove(e, name)? {
        Some(found) if found == id => Ok(()),
        _ => Err(Error::malformed(
            INDEX_NAMES,
            "an index whose name is not in the record",
        )),
    }
}

/// The schema of table `id`, if it exists.
pub(crate) fn schema(s: &impl Snapshot, id: u32) -> Result<Option<Schema>, engine::Error> {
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

/// Writes a new table's schema, its catalog entry and its indexes' names, and returns
/// its id. Neither the table's name nor any of its indexes' may be in its record.
pub(crate) fn create(e: &mut impl Edit, schema: &Schema) -> Result<u32, engine::Error> {
    let id = next_id(e)?;
    e.put(schema_key(id), &schema.encode())?;
    TABLES.add(e, &schema.name, id)?;
    for index in &schema.indexes {
        INDEXES.add(e, index.def.name(), id)?;
    }
    Ok(id)
}
