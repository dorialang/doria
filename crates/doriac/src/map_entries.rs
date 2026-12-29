//! A map serialized as a list of its entries in key order, for maps whose
//! keys a JSON object cannot name, such as a pair or a struct. Key order
//! makes the encoding of a hash map the same every time. Use it on a field
//! with `#[serde(with = "crate::map_entries")]`.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub fn serialize<'map, M, K, V, S>(map: &'map M, serializer: S) -> Result<S::Ok, S::Error>
where
    &'map M: IntoIterator<Item = (&'map K, &'map V)>,
    K: Serialize + Ord + 'map,
    V: Serialize + 'map,
    S: Serializer,
{
    let mut entries = map.into_iter().collect::<Vec<_>>();
    entries.sort_by_key(|(key, _)| *key);
    serializer.collect_seq(entries)
}

/// A set serialized as its elements in order.
pub fn serialize_set<'set, C, T, S>(set: &'set C, serializer: S) -> Result<S::Ok, S::Error>
where
    &'set C: IntoIterator<Item = &'set T>,
    T: Serialize + Ord + 'set,
    S: Serializer,
{
    let mut elements = set.into_iter().collect::<Vec<_>>();
    elements.sort();
    serializer.collect_seq(elements)
}

pub fn deserialize<'de, M, K, V, D>(deserializer: D) -> Result<M, D::Error>
where
    M: FromIterator<(K, V)>,
    K: Deserialize<'de>,
    V: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Vec::<(K, V)>::deserialize(deserializer)?
        .into_iter()
        .collect())
}
