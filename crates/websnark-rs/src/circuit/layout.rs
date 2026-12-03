//! Lookup tables for signal and sub-component names.
//!
//! Every name in a circuit's `signalName2Idx` and `componentName2Idx` has the
//! form `<owner component>.<base name>[i][j]...`. [`Layout::build`] groups the
//! names by `(owner, base name)` into dense row-major arrays, so resolving an
//! access like `getSignal("in", [i])` is a bounds-checked array index instead
//! of formatting the full name and hashing it.
//!
//! Names that don't fit a dense array (more than [`MAX_DIMS`] selectors, very
//! sparse indices, or a base name used with different numbers of selectors)
//! are left out; callers look those up by their full name.

#![allow(
    clippy::cast_possible_truncation,
    reason = "circuits are trusted inputs with far fewer than 2^32 names"
)]

use rustc_hash::FxHashMap;

use crate::circuit::circuit::Circuit;

/// Maximum number of selectors on a signal or component access.
const MAX_DIMS: usize = 16;

/// Lookup tables for a circuit's signal and sub-component names.
#[derive(Debug, Clone)]
pub struct Layout {
    /// Entries are witness indices.
    signals: NameTable,
    /// Entries are component indices.
    components: NameTable,
}

/// Dense arrays of indices, keyed by owner component and base name.
#[derive(Debug, Clone, Default)]
struct NameTable {
    names: Interner,
    /// `(owner component, base name id)` to array.
    arrays: FxHashMap<(u32, u32), ArrayRef>,
    /// Dimension sizes of every array.
    dims: Vec<u32>,
    /// Entries of every array, row-major. `None` marks a hole.
    entries: Vec<Option<u32>>,
}

/// An array in a [`NameTable`]. A scalar is a zero-dimensional array with one
/// entry.
#[derive(Debug, Clone, Copy)]
struct ArrayRef {
    /// Offset into [`NameTable::entries`].
    start: u32,
    /// Offset into [`NameTable::dims`].
    dims: u32,
    ndims: u32,
}

/// Interns names to dense `u32` ids.
#[derive(Debug, Clone, Default)]
struct Interner {
    ids: FxHashMap<String, u32>,
    names: Vec<String>,
}

/// Collects `<owner>.<base>[i]...` names into a [`NameTable`].
///
/// Dimensions are tracked as names arrive, so `finish` can size every array and
/// scatter entries into place in one pass.
#[derive(Default)]
struct Builder {
    names: Interner,
    group_of: FxHashMap<(u32, u32), u32>,
    groups: Vec<Group>,
    /// `(group, selectors, index)`.
    entries: Vec<(u32, Sels, u32)>,
}

/// An array being collected by [`Builder`].
struct Group {
    key: (u32, u32),
    /// Extent of each dimension seen so far.
    dims: Sels,
    count: usize,
    /// Set if names disagree on the number of selectors.
    mixed: bool,
}

/// Selectors stored inline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Sels {
    len: u8,
    v: [u32; MAX_DIMS],
}

impl Layout {
    /// Builds the tables for `circuit`.
    pub fn build(circuit: &Circuit) -> Self {
        let owners = &circuit.component_name2_idx;
        let mut signals = Builder::default();
        for (full, &idx) in &circuit.signal_name2_idx {
            signals.add(full, idx, owners);
        }
        let mut components = Builder::default();
        for (full, &idx) in owners {
            components.add(full, idx, owners);
        }
        Layout {
            signals: signals.finish(),
            components: components.finish(),
        }
    }

    /// Witness index of `<component comp>.<name>[sels]`, if it is in a table.
    pub fn signal(&self, comp: usize, name: &str, sels: &[u32]) -> Option<usize> {
        self.signals.get(comp, name, sels)
    }

    /// Component index of `<component comp>.<name>[sels]`, if it is in a
    /// table.
    pub fn component(&self, comp: usize, name: &str, sels: &[u32]) -> Option<usize> {
        self.components.get(comp, name, sels)
    }
}

impl NameTable {
    /// Entry `<component comp>.<name>[sels]`, if present.
    fn get(&self, comp: usize, name: &str, sels: &[u32]) -> Option<usize> {
        let r = self.arrays.get(&(comp as u32, self.names.get(name)?))?;
        let dims = &self.dims[r.dims as usize..(r.dims + r.ndims) as usize];
        if sels.len() != dims.len() {
            return None;
        }
        let mut offset = 0;
        for (&s, &d) in sels.iter().zip(dims) {
            if s >= d {
                return None;
            }
            offset = offset * d as usize + s as usize;
        }
        self.entries[r.start as usize + offset].map(|idx| idx as usize)
    }
}

impl Interner {
    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&existing) = self.ids.get(name) {
            return existing;
        }
        let new = self.names.len() as u32;
        self.ids.insert(name.to_string(), new);
        self.names.push(name.to_string());
        new
    }

    fn get(&self, name: &str) -> Option<u32> {
        self.ids.get(name).copied()
    }
}

impl Builder {
    /// Adds `full -> idx`. Names whose owner isn't a component, or that
    /// don't parse, are skipped.
    fn add(&mut self, full: &str, idx: usize, owners: &FxHashMap<String, usize>) {
        let Some((owner, local)) = split_owner(full) else {
            return;
        };
        let Some(&owner) = owners.get(owner) else {
            return;
        };
        let Some((base, sels)) = parse_selectors(local) else {
            return;
        };

        let key = (owner as u32, self.names.intern(base));
        let groups = &mut self.groups;
        let g = *self.group_of.entry(key).or_insert_with(|| {
            groups.push(Group::new(key, sels.len));
            groups.len() as u32 - 1
        });
        self.groups[g as usize].add(sels);
        self.entries.push((g, sels, idx as u32));
    }

    /// Lays out every array row-major.
    fn finish(self) -> NameTable {
        let mut arrays = FxHashMap::default();
        let mut dims = Vec::new();
        let mut refs = Vec::with_capacity(self.groups.len());
        let mut size = 0;
        for g in &self.groups {
            let r = g.len().map(|len| {
                let r = ArrayRef {
                    start: size as u32,
                    dims: dims.len() as u32,
                    ndims: u32::from(g.dims.len),
                };
                dims.extend_from_slice(g.dims.as_slice());
                size += len;
                arrays.insert(g.key, r);
                r
            });
            refs.push(r);
        }

        let mut entries = vec![None; size];
        for &(g, sels, idx) in &self.entries {
            let Some(r) = refs[g as usize] else {
                continue;
            };
            let dims = self.groups[g as usize].dims;
            let mut offset = 0;
            for (&s, &d) in sels.as_slice().iter().zip(dims.as_slice()) {
                offset = offset * d as usize + s as usize;
            }
            entries[r.start as usize + offset] = Some(idx);
        }
        NameTable {
            names: self.names,
            arrays,
            dims,
            entries,
        }
    }
}

impl Group {
    /// An array may be at most this many times larger than its number of
    /// entries before it is left out.
    const MAX_SPARSITY: usize = 16;
    /// Arrays up to this size are always kept, however sparse.
    const MIN_SPARSE_LIMIT: usize = 1 << 16;

    fn new(key: (u32, u32), ndims: u8) -> Self {
        Group {
            key,
            dims: Sels {
                len: ndims,
                ..Sels::default()
            },
            count: 0,
            mixed: false,
        }
    }

    /// Records a name with selectors `sels`.
    fn add(&mut self, sels: Sels) {
        self.count += 1;
        if sels.len == self.dims.len {
            for (d, &s) in self.dims.v.iter_mut().zip(sels.as_slice()) {
                *d = (*d).max(s + 1);
            }
        } else {
            self.mixed = true;
        }
    }

    /// Number of entries in the dense array, or `None` if the names don't fit
    /// one.
    fn len(&self) -> Option<usize> {
        if self.mixed {
            return None;
        }
        let limit = (self.count * Self::MAX_SPARSITY).max(Self::MIN_SPARSE_LIMIT);
        self.dims
            .as_slice()
            .iter()
            .try_fold(1usize, |acc, &d| acc.checked_mul(d as usize))
            .filter(|&n| n <= limit)
    }
}

impl Sels {
    fn as_slice(&self) -> &[u32] {
        &self.v[..self.len as usize]
    }

    /// Appends `s`, or returns `None` if there are already [`MAX_DIMS`].
    fn try_push(&mut self, s: u32) -> Option<()> {
        *self.v.get_mut(self.len as usize)? = s;
        self.len += 1;
        Some(())
    }
}

/// Splits `"main.a[1].b[2]"` into `("main.a[1]", "b[2]")`.
fn split_owner(full: &str) -> Option<(&str, &str)> {
    full.rsplit_once('.')
}

/// Splits `"b[2][3]"` into `"b"` and `[2, 3]`.
///
/// Returns `None` if the selectors are malformed or there are more than [`MAX_DIMS`].
fn parse_selectors(local: &str) -> Option<(&str, Sels)> {
    let mut sels = Sels::default();
    let Some((name, rest)) = local.split_once('[') else {
        return Some((local, sels));
    };
    for part in rest.split('[') {
        sels.try_push(part.strip_suffix(']')?.parse().ok()?)?;
    }
    Some((name, sels))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sels(local: &str) -> Option<(&str, Vec<u32>)> {
        parse_selectors(local).map(|(base, sels)| (base, sels.as_slice().to_vec()))
    }

    /// Builds a table for names owned by component 0, `"main"`.
    fn build(names: &[(&str, usize)]) -> NameTable {
        let owners = [("main".to_string(), 0)].into_iter().collect();
        let mut builder = Builder::default();
        for &(name, idx) in names {
            builder.add(name, idx, &owners);
        }
        builder.finish()
    }

    #[test]
    fn split_owner_splits_at_last_dot() {
        assert_eq!(split_owner("main.a[1].b[2]"), Some(("main.a[1]", "b[2]")));
        assert_eq!(split_owner("one"), None);
    }

    #[test]
    fn parse_selectors_reads_indices() {
        assert_eq!(sels("b"), Some(("b", vec![])));
        assert_eq!(sels("b[2][31]"), Some(("b", vec![2, 31])));
    }

    #[test]
    fn parse_selectors_rejects_malformed_names() {
        for name in ["b[x]", "b[1", "b[]", "b[1]x", "b[99999999999]"] {
            assert_eq!(sels(name), None, "{name}");
        }
    }

    #[test]
    fn arrays_are_dense_and_bounds_checked() {
        let table = build(&[("main.x[0][1]", 10), ("main.x[1][0]", 20)]);
        assert_eq!(table.get(0, "x", &[0, 1]), Some(10));
        assert_eq!(table.get(0, "x", &[1, 0]), Some(20));
        assert_eq!(table.get(0, "x", &[0, 0]), None);
        assert_eq!(table.get(0, "x", &[2, 0]), None);
        assert_eq!(table.get(0, "x", &[0]), None);
    }

    #[test]
    fn scalar_signals_have_no_selectors() {
        let table = build(&[("main.y", 30)]);
        assert_eq!(table.get(0, "y", &[]), Some(30));
    }

    #[test]
    fn names_with_unknown_owners_are_skipped() {
        let table = build(&[("other.w", 50)]);
        assert!(table.names.get("w").is_none());
    }

    #[test]
    fn mixed_dimensionality_is_left_out() {
        let table = build(&[("main.z[0]", 40), ("main.z[0][0]", 41)]);
        assert_eq!(table.get(0, "z", &[0]), None);
        assert_eq!(table.get(0, "z", &[0, 0]), None);
    }

    #[test]
    fn sparse_arrays_are_left_out() {
        let table = build(&[("main.s[100000000]", 60)]);
        assert_eq!(table.get(0, "s", &[100_000_000]), None);
    }

    #[test]
    fn high_dimensional_names_are_left_out() {
        let name = "main.d[0][0][0][0][0][0][0][0][0][0][0][0][0][0][0][0][0]";
        let table = build(&[(name, 70)]);
        assert!(table.arrays.is_empty());
    }
}
