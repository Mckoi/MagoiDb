//! Values, and the row codec: a stored row entry is
//!
//! ```text
//! entry  = [row id: 10 bytes, seven bits to a byte][escaped body] 0xFF
//! body   = [version: 5 bytes, seven bits to a byte][slots: 2 bytes, seven bits to a byte]
//!          [null bits][values of the slots that are not null]
//! ```
//!
//! The row id is stored as `collections`' `SevenBitKey` stores a `u64`, so it holds no
//! `0xFF` and sorts as bytes. The body is escaped so that it holds no `0xFF`: `0xFE` is
//! written `0xFE 0x00` and `0xFF` is written `0xFE 0x01`. The version, a `u32`, is stored
//! as the row id is, seven bits to a byte in 5 bytes, so that the escape never lengthens
//! it and a row's length does not change with its version.
//!
//! **Slots.** A table's columns are its slots, numbered from 1 in the order they were
//! made, a dropped column's slot kept (`docs/schema-change-plan.md`, section 4). The
//! count is how many slots the row was written with, the high seven bits first, so the
//! escape never lengthens it either. A row with fewer slots than its table reads, in
//! each slot it lacks, the column's fill value, or NULL if it has none; a row with more
//! is malformed.
//!
//! The null bits are one a slot, in slot order, the lowest bit of the first byte
//! first; a set bit is a NULL. Each value that is not NULL follows, in slot order:
//!
//! | Type | Stored as |
//! | --- | --- |
//! | INTEGER | zigzag, then seven bits to a byte, low bits first, the top bit set on the last byte alone: 1 to 10 bytes, and 10 at most after the escape |
//! | REAL | its 8 bytes, big-endian |
//! | BOOLEAN | 1 byte, 0 or 1 |
//! | TEXT, BLOB | its length plus one, as an INTEGER's length is stored, then its bytes; a length of 0 marks a large value, whose bytes are in a record of their own |

use super::Error;
use crate::engine::Uploaded;

/// A column's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Type {
    /// An `i64`.
    Integer,
    /// An `f64`.
    Real,
    /// UTF-8 text.
    Text,
    /// Bytes.
    Blob,
    /// `true` or `false`.
    Boolean,
}

impl Type {
    /// Whether a value of the type can be large: TEXT and BLOB.
    pub fn is_string(self) -> bool {
        matches!(self, Type::Text | Type::Blob)
    }
}

/// A column's value.
///
/// Two values are equal if they are the same variant with the same contents, a REAL by
/// its bits: so a NaN equals itself, and `0.0` and `-0.0` differ. NULL equals NULL here,
/// though in a unique index a key that holds one equals no other.
#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Boolean(bool),
    Text(String),
    Blob(Vec<u8>),
    /// A BLOB whose bytes are not in memory: given to a write, an upload to be stored, and
    /// given by a read asked for one, a reference ([`StoredBlob`]).
    Stored(Box<StoredBlob>),
}

/// A BLOB whose bytes are not in memory ([`Value::Stored`]): an upload, which a write stores
/// by pointing the row at it ([`Value::upload`]), or a reference to a large value of a row,
/// which a read gives where it is asked to
/// ([`Chosen::by_reference`](super::Chosen::by_reference)) and the same transaction or view
/// reads through ([`Tx::open_stored`](super::Tx::open_stored)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBlob {
    pub(crate) at: StoredAt,
    pub(crate) len: u64,
}

/// Where a [`StoredBlob`]'s bytes are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StoredAt {
    Upload(Uploaded),
    Row {
        /// The transaction or the view that gave it, and how many calls had written rows there.
        reader: u64,
        writes: u64,
        table: u32,
        column: u16,
        row: u64,
    },
}

impl StoredBlob {
    /// Its length, in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The upload it is, unless it is a reference.
    pub(crate) fn uploaded(&self) -> Option<&Uploaded> {
        match &self.at {
            StoredAt::Upload(uploaded) => Some(uploaded),
            StoredAt::Row { .. } => None,
        }
    }
}

impl Value {
    /// A TEXT value.
    pub fn text(text: impl Into<String>) -> Self {
        Value::Text(text.into())
    }

    /// A BLOB value.
    pub fn blob(bytes: impl Into<Vec<u8>>) -> Self {
        Value::Blob(bytes.into())
    }

    /// The BLOB value of the bytes `uploaded`
    /// ([`Db::upload`](super::Db::upload)), which are not read: a write points the row at them.
    pub fn upload(uploaded: Uploaded) -> Self {
        // An empty value is never large, so it has no record to point at an upload.
        if uploaded.is_empty() {
            return Value::Blob(Vec::new());
        }
        Value::Stored(Box::new(StoredBlob {
            len: uploaded.len(),
            at: StoredAt::Upload(uploaded),
        }))
    }

    /// The value's type, or `None` for NULL.
    pub fn type_of(&self) -> Option<Type> {
        match self {
            Value::Null => None,
            Value::Integer(_) => Some(Type::Integer),
            Value::Real(_) => Some(Type::Real),
            Value::Boolean(_) => Some(Type::Boolean),
            Value::Text(_) => Some(Type::Text),
            Value::Blob(_) | Value::Stored(_) => Some(Type::Blob),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// A TEXT or BLOB value's bytes, where they are in memory.
    pub(crate) fn string_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Text(text) => Some(text.as_bytes()),
            Value::Blob(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// A TEXT or BLOB value of type `ty` from its bytes: `None` for TEXT that is not
    /// UTF-8, or a type that cannot be large.
    pub(crate) fn from_bytes(ty: Type, bytes: Vec<u8>) -> Option<Self> {
        match ty {
            Type::Text => String::from_utf8(bytes).ok().map(Value::Text),
            Type::Blob => Some(Value::Blob(bytes)),
            _ => None,
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Integer(a), Value::Integer(b)) => a == b,
            (Value::Real(a), Value::Real(b)) => a.to_bits() == b.to_bits(),
            (Value::Boolean(a), Value::Boolean(b)) => a == b,
            (Value::Text(a), Value::Text(b)) => a == b,
            (Value::Blob(a), Value::Blob(b)) => a == b,
            (Value::Stored(a), Value::Stored(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Value {}

/// A column's value as a row holds it: the value itself, or the mark of a large value,
/// whose bytes are in a record of their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cell {
    Value(Value),
    Large,
}

impl Cell {
    pub(crate) fn is_large(&self) -> bool {
        matches!(self, Cell::Large)
    }
}

/// The bytes a row id takes: `ceil(64 / 7)`.
pub(crate) const ROW_ID_BYTES: usize = 10;

/// Adds the row id's 10 bytes, seven bits to a byte, most significant first.
pub(crate) fn encode_row_id(row: u64, out: &mut Vec<u8>) {
    for i in (0..ROW_ID_BYTES).rev() {
        out.push(((row >> (7 * i)) & 0x7F) as u8);
    }
}

/// The row id in the first 10 bytes of `bytes`: `None` if there are fewer, if one is
/// `0x80` or more, or if they hold more than 64 bits.
pub(crate) fn decode_row_id(bytes: &[u8]) -> Option<u64> {
    let bytes = bytes.get(..ROW_ID_BYTES)?;
    // The first byte holds the top bit alone.
    if bytes[0] > 1 {
        return None;
    }
    let mut row = 0u64;
    for &b in bytes {
        if b >= 0x80 {
            return None;
        }
        row = row << 7 | u64::from(b);
    }
    Some(row)
}

/// The bytes a version takes: `ceil(32 / 7)`.
pub(crate) const VERSION_BYTES: usize = 5;

fn encode_version(version: u32, out: &mut Vec<u8>) {
    for i in (0..VERSION_BYTES).rev() {
        out.push(((version >> (7 * i)) & 0x7F) as u8);
    }
}

/// The version in the first 5 bytes: `None` if one is `0x80` or more, or they hold
/// more than 32 bits.
fn decode_version(bytes: &[u8]) -> Option<u32> {
    let bytes = bytes.get(..VERSION_BYTES)?;
    if bytes[0] > 0x0F {
        return None;
    }
    let mut version = 0u32;
    for &b in bytes {
        if b >= 0x80 {
            return None;
        }
        version = version << 7 | u32::from(b);
    }
    Some(version)
}

/// The bytes a row's count of slots takes.
pub(crate) const SLOTS_BYTES: usize = 2;

/// The most slots a count can hold: 14 bits.
const MAX_COUNT: usize = (1 << 14) - 1;

/// The row id's 10 bytes.
pub(crate) fn row_id_bytes(row: u64) -> [u8; ROW_ID_BYTES] {
    let mut out = Vec::with_capacity(ROW_ID_BYTES);
    encode_row_id(row, &mut out);
    out.try_into().expect("10 bytes")
}

const ESCAPE: u8 = 0xFE;
const END: u8 = 0xFF;

/// Adds `bytes` escaped: `0xFE` as `0xFE 0x00`, `0xFF` as `0xFE 0x01`.
pub(crate) fn escape(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        match b {
            ESCAPE => out.extend_from_slice(&[ESCAPE, 0]),
            END => out.extend_from_slice(&[ESCAPE, 1]),
            b => out.push(b),
        }
    }
}

/// The length of `bytes` escaped.
pub(crate) fn escaped_len(bytes: &[u8]) -> usize {
    bytes.len() + bytes.iter().filter(|&&b| b >= ESCAPE).count()
}

/// `bytes` unescaped: `None` if it holds `0xFF`, or a `0xFE` not followed by 0 or 1.
pub(crate) fn unescape(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut iter = bytes.iter();
    while let Some(&b) = iter.next() {
        match b {
            ESCAPE => match iter.next()? {
                0 => out.push(ESCAPE),
                1 => out.push(END),
                _ => return None,
            },
            END => return None,
            b => out.push(b),
        }
    }
    Some(out)
}

/// Adds `n`, seven bits to a byte, low bits first, the top bit set on the last byte
/// alone. So every byte but the last is below `0x80`, and only a last byte whose seven
/// bits are `0x7E` or `0x7F` needs the escape: never one of 10 bytes, which holds bit 63
/// alone.
pub(crate) fn put_varint(mut n: u64, out: &mut Vec<u8>) {
    while n >= 0x80 {
        out.push(n as u8 & 0x7F);
        n >>= 7;
    }
    out.push(n as u8 | 0x80);
}

/// The number at the start of `bytes`, which moves past it: `None` if it does not end
/// within 10 bytes or holds more than 64 bits.
pub(crate) fn get_varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut n = 0u64;
    for i in 0..10 {
        let b = *bytes.get(i)?;
        if i == 9 && b & 0x7F > 1 {
            return None;
        }
        n |= u64::from(b & 0x7F) << (7 * i);
        if b >= 0x80 {
            *bytes = &bytes[i + 1..];
            return Some(n);
        }
    }
    None
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzigzag(u: u64) -> i64 {
    ((u >> 1) as i64) ^ -((u & 1) as i64)
}

/// Adds a value that is not NULL, as a row holds it. The caller has checked its type.
pub(crate) fn encode_value(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Integer(v) => put_varint(zigzag(*v), out),
        Value::Real(v) => out.extend_from_slice(&v.to_bits().to_be_bytes()),
        Value::Boolean(v) => out.push(u8::from(*v)),
        Value::Text(_) | Value::Blob(_) => {
            let bytes = value.string_bytes().expect("a string");
            put_varint(bytes.len() as u64 + 1, out);
            out.extend_from_slice(bytes);
        }
        Value::Null => unreachable!("a NULL is a null bit"),
        Value::Stored(_) => unreachable!("a value whose bytes are not in memory goes large"),
    }
}

/// The cell of type `ty` at the start of `rest`, which moves past it: `None` if it does
/// not read as one. A TEXT or BLOB of length 0 is the large mark.
pub(crate) fn decode_cell(ty: Type, rest: &mut &[u8]) -> Option<Cell> {
    Some(match ty {
        Type::Integer => Cell::Value(Value::Integer(unzigzag(get_varint(rest)?))),
        Type::Real => {
            let bytes = rest.get(..8)?;
            *rest = &rest[8..];
            Cell::Value(Value::Real(f64::from_bits(u64::from_be_bytes(
                bytes.try_into().ok()?,
            ))))
        }
        Type::Boolean => {
            let (&b, tail) = rest.split_first()?;
            *rest = tail;
            match b {
                0 => Cell::Value(Value::Boolean(false)),
                1 => Cell::Value(Value::Boolean(true)),
                _ => return None,
            }
        }
        Type::Text | Type::Blob => {
            let len = get_varint(rest)?;
            if len == 0 {
                Cell::Large
            } else {
                let len = usize::try_from(len - 1).ok()?;
                let bytes = rest.get(..len)?.to_vec();
                *rest = &rest[len..];
                Cell::Value(Value::from_bytes(ty, bytes)?)
            }
        }
    })
}

/// The unescaped body of a row: its version, its count of slots, then its cells, one
/// for each slot. `types` has a type for each slot. A value whose type is not its
/// column's is [`Error::WrongValue`], with the column's id from `ids`.
pub(crate) fn encode_body(
    version: u32,
    cells: &[Cell],
    types: &[Type],
    ids: &[u16],
) -> Result<Vec<u8>, Error> {
    if cells.len() != types.len() {
        return Err(Error::ColumnCount {
            given: cells.len(),
            expected: types.len(),
        });
    }
    debug_assert!(types.len() <= MAX_COUNT, "a schema's slots are checked");
    let mut out = Vec::new();
    encode_version(version, &mut out);
    out.push((types.len() >> 7) as u8 & 0x7F);
    out.push(types.len() as u8 & 0x7F);
    let nulls = out.len();
    out.resize(nulls + types.len().div_ceil(8), 0);
    for (i, (cell, &ty)) in cells.iter().zip(types).enumerate() {
        let wrong = || Error::WrongValue {
            column: ids[i],
            expected: ty,
        };
        match cell {
            Cell::Large if ty.is_string() => put_varint(0, &mut out),
            Cell::Large => return Err(wrong()),
            Cell::Value(Value::Null) => out[nulls + i / 8] |= 1 << (i % 8),
            Cell::Value(value) => {
                if value.type_of() != Some(ty) {
                    return Err(wrong());
                }
                encode_value(value, &mut out);
            }
        }
    }
    Ok(out)
}

/// A row's version and cells, one for each slot of `types`, from its unescaped body:
/// `None` if it does not read as a row of `types`, has more slots, or has bytes left
/// over. Each slot the row lacks reads its fill value from `fills`, or NULL where
/// `fills` has none (an empty `fills` has none for any slot).
pub(crate) fn decode_body(
    body: &[u8],
    types: &[Type],
    fills: &[Option<Value>],
) -> Option<(u32, Vec<Cell>)> {
    let version = decode_version(body)?;
    let count = body.get(VERSION_BYTES..VERSION_BYTES + SLOTS_BYTES)?;
    if count[0] >= 0x80 || count[1] >= 0x80 {
        return None;
    }
    let slots = usize::from(count[0]) << 7 | usize::from(count[1]);
    if slots > types.len() {
        return None;
    }
    let start = VERSION_BYTES + SLOTS_BYTES;
    let null_len = slots.div_ceil(8);
    let nulls = body.get(start..start + null_len)?;
    // Bits past the row's last slot are clear.
    if !slots.is_multiple_of(8) && nulls.last()? >> (slots % 8) != 0 {
        return None;
    }
    let mut rest = &body[start + null_len..];
    let mut cells = Vec::with_capacity(types.len());
    for (i, &ty) in types[..slots].iter().enumerate() {
        if nulls[i / 8] & (1 << (i % 8)) != 0 {
            cells.push(Cell::Value(Value::Null));
        } else {
            cells.push(decode_cell(ty, &mut rest)?);
        }
    }
    if !rest.is_empty() {
        return None;
    }
    for i in slots..types.len() {
        let fill = fills.get(i).cloned().flatten();
        cells.push(Cell::Value(fill.unwrap_or(Value::Null)));
    }
    Some((version, cells))
}

/// A row's version and the cells of the slots `chosen`, in the order chosen (a slot chosen
/// twice given twice), from its unescaped body, read as [`decode_body`] reads it and refused
/// where it refuses (a row of more slots, null bits past its last slot, a cell that does not
/// read, bytes left over), a slot the row lacks its fill value or NULL. A cell not chosen is
/// passed over by its length, a TEXT one's bytes checked as UTF-8, and made no `Value`
/// (`docs/sql-new-reads-plan.md`, section 13).
pub(crate) fn decode_body_of(
    body: &[u8],
    types: &[Type],
    fills: &[Option<Value>],
    chosen: &[usize],
) -> Option<(u32, Vec<Cell>)> {
    let version = decode_version(body)?;
    let count = body.get(VERSION_BYTES..VERSION_BYTES + SLOTS_BYTES)?;
    if count[0] >= 0x80 || count[1] >= 0x80 {
        return None;
    }
    let slots = usize::from(count[0]) << 7 | usize::from(count[1]);
    if slots > types.len() {
        return None;
    }
    let start = VERSION_BYTES + SLOTS_BYTES;
    let null_len = slots.div_ceil(8);
    let nulls = body.get(start..start + null_len)?;
    if !slots.is_multiple_of(8) && nulls.last()? >> (slots % 8) != 0 {
        return None;
    }
    let mut wanted = vec![false; types.len()];
    for &i in chosen {
        *wanted.get_mut(i)? = true;
    }
    let mut cells: Vec<Option<Cell>> = vec![None; types.len()];
    let mut rest = &body[start + null_len..];
    for (i, &ty) in types[..slots].iter().enumerate() {
        if nulls[i / 8] & (1 << (i % 8)) != 0 {
            if wanted[i] {
                cells[i] = Some(Cell::Value(Value::Null));
            }
        } else if wanted[i] {
            cells[i] = Some(decode_cell(ty, &mut rest)?);
        } else {
            skip_cell(ty, &mut rest)?;
        }
    }
    if !rest.is_empty() {
        return None;
    }
    for i in (slots..types.len()).filter(|&i| wanted[i]) {
        let fill = fills.get(i).cloned().flatten();
        cells[i] = Some(Cell::Value(fill.unwrap_or(Value::Null)));
    }
    let cells = (chosen.iter())
        .map(|&i| cells[i].clone().expect("a chosen slot's cell"))
        .collect();
    Some((version, cells))
}

/// Moves `rest` past the cell of type `ty` at its start, as [`decode_cell`] reads it,
/// making no `Value`: `None` where it would not read.
fn skip_cell(ty: Type, rest: &mut &[u8]) -> Option<()> {
    match ty {
        Type::Integer => {
            get_varint(rest)?;
        }
        Type::Real => *rest = rest.get(8..)?,
        Type::Boolean => {
            let (&b, tail) = rest.split_first()?;
            if b > 1 {
                return None;
            }
            *rest = tail;
        }
        Type::Text | Type::Blob => {
            let len = get_varint(rest)?;
            if len > 0 {
                let len = usize::try_from(len - 1).ok()?;
                let bytes = rest.get(..len)?;
                if ty == Type::Text {
                    std::str::from_utf8(bytes).ok()?;
                }
                *rest = &rest[len..];
            }
        }
    }
    Some(())
}

/// A whole row entry, without its `0xFF`: the row id and the escaped body.
pub(crate) fn encode_entry(row: u64, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ROW_ID_BYTES + escaped_len(body));
    encode_row_id(row, &mut out);
    escape(body, &mut out);
    out
}

/// A row entry's id and unescaped body: `None` if it does not read as one.
pub(crate) fn decode_entry(entry: &[u8]) -> Option<(u64, Vec<u8>)> {
    let row = decode_row_id(entry)?;
    Some((row, unescape(&entry[ROW_ID_BYTES..])?))
}

/// The tests reach the varint and zigzag codecs through these.
#[cfg(test)]
pub(crate) mod raw {
    pub(crate) fn put_varint(n: u64, out: &mut Vec<u8>) {
        super::put_varint(n, out);
    }

    pub(crate) fn get_varint(bytes: &mut &[u8]) -> Option<u64> {
        super::get_varint(bytes)
    }

    pub(crate) fn zigzag(v: i64) -> u64 {
        super::zigzag(v)
    }

    pub(crate) fn unzigzag(u: u64) -> i64 {
        super::unzigzag(u)
    }
}
