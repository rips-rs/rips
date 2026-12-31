//! Compact 24-byte sorted string-to-`f64` map backed by a shared schema.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Index;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

static POSITIVE_ZERO: f64 = 0.0;

/// Shared, sorted, deduplicated category-name layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategorySchema {
    names: Box<[Arc<str>]>,
    config_to_sorted: Box<[usize]>,
}

impl CategorySchema {
    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a Arc<str>>) -> Arc<Self> {
        let raw: Vec<&Arc<str>> = names.into_iter().collect();
        let mut order: Vec<(usize, &Arc<str>)> = raw.iter().copied().enumerate().collect();
        order.sort_by(|a, b| a.1.as_ref().cmp(b.1.as_ref()));
        let mut unique: Vec<Arc<str>> = Vec::with_capacity(order.len());
        let mut config_to_sorted = vec![0_usize; raw.len()];
        for (cfg_idx, name) in order {
            if unique.last().is_some_and(|l| l.as_ref() == name.as_ref()) {
                config_to_sorted[cfg_idx] = unique.len() - 1;
            } else {
                config_to_sorted[cfg_idx] = unique.len();
                unique.push(Arc::clone(name));
            }
        }
        Arc::new(Self {
            names: unique.into_boxed_slice(),
            config_to_sorted: config_to_sorted.into_boxed_slice(),
        })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.names.len()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
    #[inline]
    pub fn config_len(&self) -> usize {
        self.config_to_sorted.len()
    }
    #[inline]
    pub fn config_to_sorted(&self) -> &[usize] {
        &self.config_to_sorted
    }
    #[inline]
    pub fn names(&self) -> &[Arc<str>] {
        &self.names
    }
    #[inline]
    pub fn local_clone(&self) -> Arc<Self> {
        Arc::new(self.clone())
    }
    #[inline]
    fn index_of(&self, key: &str) -> Option<usize> {
        self.names.binary_search_by(|n| n.as_ref().cmp(key)).ok()
    }
}

#[derive(Debug, Clone)]
enum HeapEntries {
    SchemaDense {
        schema: Arc<CategorySchema>,
        values: Box<[f64]>,
    },
    AdHoc(BTreeMap<Arc<str>, f64>),
}

#[derive(Debug, Clone, Default)]
enum Repr {
    #[default]
    Empty,
    AllZero(Arc<CategorySchema>),
    Sparse1 {
        idx: u32,
        schema: Arc<CategorySchema>,
        value: f64,
    },
    Heap(Box<HeapEntries>),
}

/// A 24-byte sorted string-to-`f64` map preserving `BTreeMap` semantics,
/// exact IEEE-754 bits (`-0.0`/`NaN`), and JSON format without `unsafe`.
#[derive(Clone, Default)]
pub struct CategoryMap(Repr);

impl CategoryMap {
    #[inline]
    pub const fn new() -> Self {
        Self(Repr::Empty)
    }

    #[inline]
    pub fn from_schema_values(schema: &Arc<CategorySchema>, vals: &[f64]) -> Self {
        debug_assert_eq!(vals.len(), schema.len());
        if vals.is_empty() {
            return Self(Repr::Empty);
        }
        let mut nz: Option<(usize, f64)> = None;
        for (i, &v) in vals.iter().enumerate() {
            if v.to_bits() != POSITIVE_ZERO.to_bits() {
                if nz.is_none() {
                    nz = Some((i, v));
                } else {
                    return Self::heap_dense(schema, vals);
                }
            }
        }
        match nz {
            None => Self(Repr::AllZero(Arc::clone(schema))),
            Some((i, value)) => u32::try_from(i).map_or_else(
                |_| Self::heap_dense(schema, vals),
                |idx| {
                    Self(Repr::Sparse1 {
                        idx,
                        schema: Arc::clone(schema),
                        value,
                    })
                },
            ),
        }
    }

    fn heap_dense(schema: &Arc<CategorySchema>, vals: &[f64]) -> Self {
        Self(Repr::Heap(Box::new(HeapEntries::SchemaDense {
            schema: Arc::clone(schema),
            values: vals.into(),
        })))
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.0 {
            Repr::Empty => 0,
            Repr::AllZero(s) | Repr::Sparse1 { schema: s, .. } => s.len(),
            Repr::Heap(e) => match e.as_ref() {
                HeapEntries::SchemaDense { values, .. } => values.len(),
                HeapEntries::AdHoc(m) => m.len(),
            },
        }
    }

    #[inline]
    pub fn get(&self, key: &str) -> Option<&f64> {
        match &self.0 {
            Repr::Empty => None,
            Repr::AllZero(s) => s.index_of(key).map(|_| &POSITIVE_ZERO),
            Repr::Sparse1 { idx, schema, value } => schema.index_of(key).map(|i| {
                if i == *idx as usize {
                    value
                } else {
                    &POSITIVE_ZERO
                }
            }),
            Repr::Heap(e) => match e.as_ref() {
                HeapEntries::SchemaDense { schema, values } => {
                    schema.index_of(key).map(|i| &values[i])
                }
                HeapEntries::AdHoc(m) => m.get(key),
            },
        }
    }

    #[inline]
    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn insert(&mut self, key: impl Into<Arc<str>>, value: f64) -> Option<f64> {
        let key = key.into();
        if let Repr::Heap(e) = &mut self.0 {
            match e.as_mut() {
                HeapEntries::AdHoc(m) => return m.insert(key, value),
                HeapEntries::SchemaDense { schema, values } => {
                    if let Some(i) = schema.index_of(key.as_ref()) {
                        return Some(std::mem::replace(&mut values[i], value));
                    }
                }
            }
        }
        let mut map: BTreeMap<Arc<str>, f64> =
            self.iter().map(|(k, &v)| (Arc::clone(k), v)).collect();
        let prev = map.insert(key, value);
        self.0 = Repr::Heap(Box::new(HeapEntries::AdHoc(map)));
        prev
    }

    #[inline]
    pub fn iter(&self) -> CategoryMapIter<'_> {
        match &self.0 {
            Repr::Empty => CategoryMapIter::Empty,
            Repr::AllZero(s) => CategoryMapIter::AllZero {
                names: &s.names,
                pos: 0,
            },
            Repr::Sparse1 { idx, schema, value } => CategoryMapIter::Sparse1 {
                names: &schema.names,
                pos: 0,
                idx: *idx as usize,
                value,
            },
            Repr::Heap(e) => match e.as_ref() {
                HeapEntries::SchemaDense { schema, values } => CategoryMapIter::Dense {
                    names: &schema.names,
                    values,
                    pos: 0,
                },
                HeapEntries::AdHoc(m) => CategoryMapIter::AdHoc(m.iter()),
            },
        }
    }
}

pub enum CategoryMapIter<'a> {
    Empty,
    AllZero {
        names: &'a [Arc<str>],
        pos: usize,
    },
    Sparse1 {
        names: &'a [Arc<str>],
        pos: usize,
        idx: usize,
        value: &'a f64,
    },
    Dense {
        names: &'a [Arc<str>],
        values: &'a [f64],
        pos: usize,
    },
    AdHoc(std::collections::btree_map::Iter<'a, Arc<str>, f64>),
}

impl<'a> Iterator for CategoryMapIter<'a> {
    type Item = (&'a Arc<str>, &'a f64);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::AllZero { names, pos } => {
                let i = *pos;
                *pos = i + 1;
                Some((names.get(i)?, &POSITIVE_ZERO))
            }
            Self::Sparse1 {
                names,
                pos,
                idx,
                value,
            } => {
                let i = *pos;
                *pos = i + 1;
                Some((
                    names.get(i)?,
                    if i == *idx { value } else { &POSITIVE_ZERO },
                ))
            }
            Self::Dense { names, values, pos } => {
                let i = *pos;
                *pos = i + 1;
                Some((names.get(i)?, &values[i]))
            }
            Self::AdHoc(it) => it.next(),
        }
    }
}

impl<'a> IntoIterator for &'a CategoryMap {
    type Item = (&'a Arc<str>, &'a f64);
    type IntoIter = CategoryMapIter<'a>;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl Index<&str> for CategoryMap {
    type Output = f64;
    #[inline]
    fn index(&self, key: &str) -> &Self::Output {
        self.get(key)
            .unwrap_or_else(|| panic!("no entry found for key {key:?}"))
    }
}

impl fmt::Debug for CategoryMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.iter().map(|(k, v)| (k.as_ref(), v)))
            .finish()
    }
}

impl PartialEq for CategoryMap {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl From<BTreeMap<Arc<str>, f64>> for CategoryMap {
    fn from(m: BTreeMap<Arc<str>, f64>) -> Self {
        if m.is_empty() {
            Self(Repr::Empty)
        } else {
            Self(Repr::Heap(Box::new(HeapEntries::AdHoc(m))))
        }
    }
}

impl<const N: usize> From<[(Arc<str>, f64); N]> for CategoryMap {
    fn from(items: [(Arc<str>, f64); N]) -> Self {
        items.into_iter().collect()
    }
}

impl FromIterator<(Arc<str>, f64)> for CategoryMap {
    fn from_iter<T: IntoIterator<Item = (Arc<str>, f64)>>(iter: T) -> Self {
        Self::from(iter.into_iter().collect::<BTreeMap<Arc<str>, f64>>())
    }
}

impl Serialize for CategoryMap {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(self.iter().map(|(k, v)| (k.as_ref(), v)))
    }
}

impl<'de> Deserialize<'de> for CategoryMap {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self::from(BTreeMap::<Arc<str>, f64>::deserialize(d)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_map_layout_equivalence_and_bits() {
        assert_eq!(std::mem::size_of::<CategoryMap>(), 24);
        let dup: Vec<Arc<str>> = vec!["dup".into(), "alpha".into(), "dup".into()];
        let ds = CategorySchema::from_names(&dup);
        assert_eq!(
            (ds.len(), ds.config_len(), ds.config_to_sorted()),
            (2, 3, &[1, 0, 1][..])
        );
        let names: Vec<Arc<str>> = vec!["renewal".into(), "first_year".into(), "bonus".into()];
        let sc = CategorySchema::from_names(&names);
        assert_eq!(sc.config_to_sorted(), &[2, 1, 0]);
        assert!(CategoryMap::new().is_empty() && CategoryMap::new().get("bonus").is_none());
        let z = CategoryMap::from_schema_values(&sc, &[0.0, 0.0, 0.0]);
        assert!(
            matches!(z.0, Repr::AllZero(_))
                && z["bonus"] == 0.0
                && z.contains_key("renewal")
                && !z.contains_key("missing")
        );
        let sp = CategoryMap::from_schema_values(&sc, &[0.0, 42.5, 0.0]);
        assert!(
            matches!(sp.0, Repr::Sparse1 { idx: 1, .. })
                && sp["first_year"] == 42.5
                && sp["bonus"] == 0.0
        );
        let nz = CategoryMap::from_schema_values(&sc, &[0.0, -0.0, 0.0]);
        assert!(
            matches!(nz.0, Repr::Sparse1 { idx: 1, .. })
                && nz["first_year"].to_bits() == (-0.0_f64).to_bits()
        );
        let d = CategoryMap::from_schema_values(&sc, &[1.0, 2.0, 3.0]);
        let exp: BTreeMap<String, f64> = [("bonus", 1.0), ("first_year", 2.0), ("renewal", 3.0)]
            .into_iter()
            .map(|(k, v)| (k.into(), v))
            .collect();
        let ah: CategoryMap = exp
            .iter()
            .map(|(k, &v)| (Arc::<str>::from(k.as_str()), v))
            .collect();
        assert_eq!(d, ah);
        let j = serde_json::to_string(&d).unwrap();
        assert_eq!(j, serde_json::to_string(&exp).unwrap());
        assert_eq!(serde_json::from_str::<CategoryMap>(&j).unwrap(), d);
        let (mut p, mut ud) = (sp, d);
        assert_eq!(
            (p.insert("extra", 9.0), p.len(), p["first_year"], p["extra"]),
            (None, 4, 42.5, 9.0)
        );
        assert_eq!(
            (
                ud.insert("first_year", 20.0),
                ud.insert("new", 5.0),
                ud.len()
            ),
            (Some(2.0), None, 4)
        );
    }
}
