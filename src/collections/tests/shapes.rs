//! The call shapes: the composed index of the plan's section 10, on the reference
//! model's handle, compiled for any connector.

use crate::collections::*;
use crate::engine::{Connector, Partition, RecordKey};
use crate::model::named;

/// A row put in a map of rows, and its id in an index ordered by the rows' strings
/// and then by id.
pub(super) fn composed_index<C: Connector>(
    db1: &Partition<C>,
    rows_key: RecordKey,
    index_key: RecordKey,
) -> Result<(), Error> {
    let rows: FixedKeyStringMap<u64> = FixedKeyStringMap::at(rows_key);
    let by_name: FixedList<u64> = FixedList::at(index_key);

    let mut tx = named::begin(db1)?;
    rows.insert(&mut tx, 8, "bee")?;
    let place = by_name.search_by(&tx, |&id| {
        let name = rows.get(&tx, id)?.expect("an indexed row exists");
        Ok(name.as_str().cmp("bee").then(id.cmp(&8)))
    })?;
    by_name.insert_at(&mut tx, place.index(), &8)?;
    tx.commit()?;
    Ok(())
}

#[test]
fn the_composed_index_compiles() {
    let _ = composed_index::<crate::test_support::SimConnector>;
}
