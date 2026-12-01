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

use rustc_hash::FxHashMap;

use crate::circuit::circuit::Circuit;

/// Marks an absent entry in an [`ArrayRef`] table.
const MISSING: u32 = u32::MAX;

/// Maximum number of selectors on a signal or component access.
const MAX_DIMS: usize = 16;

/// `(owner component, base name id)` to array.
type ArrayMap = FxHashMap<(u32, u32), ArrayRef>;

/// Interns names to dense `u32` ids.
#[derive(Debug, Default, Clone)]
struct Interner {
    ids: FxHashMap<String, u32>,
    names: Vec<String>,
}

/// A dense array of signal or component indices. A scalar is a
/// zero-dimensional array with one entry.
#[derive(Debug, Clone, Copy)]
struct ArrayRef {
    /// Offset into the backing table, or [`MISSING`].
    table: u32,
    /// Offset into [`Layout::dims`].
    dims: u32,
    ndims: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Layout {
    signal_names: Interner,
    component_names: Interner,
    /// Dimension sizes of every array.
    dims: Vec<u32>,
    /// Backing table for signal arrays; entries are witness indices.
    signal_table: Vec<u32>,
    /// Backing table for sub-component arrays; entries are component indices.
    component_table: Vec<u32>,
    signals: ArrayMap,
    subcomponents: ArrayMap,
}

/// Selectors parsed from a name, stored inline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Sels {
    len: u8,
    v: [u32; MAX_DIMS],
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

/// Output of [`Builder::finish`].
struct Tables {
    table: Vec<u32>,
    arrays: ArrayMap,
}

/// Collects `<owner>.<base>[i]...` names into arrays.
///
/// Dimensions are tracked as names arrive, so `finish` can size every array and
/// scatter entries into place in one pass.
struct Builder {
    group_of: FxHashMap<(u32, u32), u32>,
    groups: Vec<Group>,
    /// `(group, selectors, index)`.
    entries: Vec<(u32, Sels, u32)>,
}

impl Interner {
    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&existing) = self.ids.get(name) {
            return existing;
        }
        let new = id(self.names.len());
        self.ids.insert(name.to_string(), new);
        self.names.push(name.to_string());
        new
    }

    fn get(&self, name: &str) -> Option<u32> {
        self.ids.get(name).copied()
    }
}

impl ArrayRef {
    const MISSING: ArrayRef = ArrayRef {
        table: MISSING,
        dims: 0,
        ndims: 0,
    };

    fn is_missing(self) -> bool {
        self.table == MISSING
    }
}

impl Layout {
    /// Builds the tables for `circuit`.
    pub fn build(circuit: &Circuit) -> Self {
        let owners = &circuit.component_name2_idx;
        let mut signal_names = Interner::default();
        let mut component_names = Interner::default();

        let mut signals = Builder::with_capacity(circuit.signal_name2_idx.len());
        for (full, &idx) in &circuit.signal_name2_idx {
            signals.add(full, idx, owners, &mut signal_names);
        }
        let mut subcomponents = Builder::with_capacity(owners.len());
        for (full, &idx) in owners {
            subcomponents.add(full, idx, owners, &mut component_names);
        }

        let mut dims = Vec::new();
        let signals = signals.finish(&mut dims);
        let subcomponents = subcomponents.finish(&mut dims);
        Layout {
            signal_names,
            component_names,
            dims,
            signal_table: signals.table,
            component_table: subcomponents.table,
            signals: signals.arrays,
            subcomponents: subcomponents.arrays,
        }
    }

    /// Witness index of `<component comp>.<name>[sels]`, if it is in a table.
    pub fn signal(&self, comp: usize, name: &str, sels: &[u32]) -> Option<usize> {
        let r = array(&self.signals, &self.signal_names, comp, name)?;
        self.index(&self.signal_table, r, sels)
    }

    /// Component index of `<component comp>.<name>[sels]`, if it is in a
    /// table.
    pub fn component(&self, comp: usize, name: &str, sels: &[u32]) -> Option<usize> {
        let r = array(&self.subcomponents, &self.component_names, comp, name)?;
        self.index(&self.component_table, r, sels)
    }

    /// Returns the entry of `r` in `table` at `sels`, if present.
    fn index(&self, table: &[u32], r: ArrayRef, sels: &[u32]) -> Option<usize> {
        if r.is_missing() || sels.len() != r.ndims as usize {
            return None;
        }
        let mut flat = 0usize;
        for (&s, &d) in sels.iter().zip(self.dims_of(r)) {
            if s >= d {
                return None;
            }
            flat = flat * d as usize + s as usize;
        }
        match table[r.table as usize + flat] {
            MISSING => None,
            idx => Some(idx as usize),
        }
    }

    fn dims_of(&self, r: ArrayRef) -> &[u32] {
        &self.dims[r.dims as usize..(r.dims + r.ndims) as usize]
    }
}

impl Sels {
    fn as_slice(&self) -> &[u32] {
        &self.v[..self.len as usize]
    }

    /// Appends `s`, or returns `None` if there are already [`MAX_DIMS`].
    fn push(&mut self, s: u32) -> Option<()> {
        *self.v.get_mut(self.len as usize)? = s;
        self.len += 1;
        Some(())
    }
}

impl Builder {
    fn with_capacity(n: usize) -> Self {
        Builder {
            group_of: FxHashMap::default(),
            groups: Vec::new(),
            entries: Vec::with_capacity(n),
        }
    }

    /// Adds `full -> idx`. Names whose owner isn't a component, or that
    /// don't parse, are skipped.
    fn add(
        &mut self,
        full: &str,
        idx: usize,
        owners: &FxHashMap<String, usize>,
        names: &mut Interner,
    ) {
        let Some((owner, local)) = split_owner(full) else {
            return;
        };
        let (Some(&owner), Ok(idx)) = (owners.get(owner), u32::try_from(idx)) else {
            return;
        };
        let (Some((base, sels)), Ok(owner)) = (parse_selectors(local), u32::try_from(owner)) else {
            return;
        };

        let key = (owner, names.intern(base));
        let groups = &mut self.groups;
        let g = *self.group_of.entry(key).or_insert_with(|| {
            groups.push(Group {
                key,
                dims: Sels {
                    len: sels.len,
                    ..Sels::default()
                },
                count: 0,
                mixed: false,
            });
            id(groups.len() - 1)
        });
        let group = &mut self.groups[g as usize];
        group.count += 1;
        if sels.len == group.dims.len {
            for (d, &s) in group.dims.v.iter_mut().zip(sels.as_slice()) {
                *d = (*d).max(s + 1);
            }
        } else {
            group.mixed = true;
        }
        self.entries.push((g, sels, idx));
    }

    /// Lays out every array row-major, filling holes with [`MISSING`].
    fn finish(self, dims_pool: &mut Vec<u32>) -> Tables {
        /// An array may be at most this many times larger than its number of
        /// entries before its names go to the fallback map instead.
        const MAX_SPARSITY: usize = 16;
        /// Arrays up to this size are always dense, however sparse.
        const MIN_SPARSE_LIMIT: usize = 1 << 16;

        let mut arrays = ArrayMap::default();
        arrays.reserve(self.groups.len());
        let mut refs = Vec::with_capacity(self.groups.len());
        let mut size = 0usize;
        for g in &self.groups {
            let limit = g.count.saturating_mul(MAX_SPARSITY).max(MIN_SPARSE_LIMIT);
            let len = g
                .dims
                .as_slice()
                .iter()
                .try_fold(1usize, |acc, &d| acc.checked_mul(d as usize))
                .filter(|&n| n <= limit);
            let r = match len {
                Some(len) if !g.mixed && size + len < MISSING as usize => {
                    let r = ArrayRef {
                        table: id(size),
                        dims: id(dims_pool.len()),
                        ndims: u32::from(g.dims.len),
                    };
                    dims_pool.extend_from_slice(g.dims.as_slice());
                    size += len;
                    r
                }
                _ => ArrayRef::MISSING,
            };
            arrays.insert(g.key, r);
            refs.push(r);
        }

        let mut table = vec![MISSING; size];
        for &(g, sels, idx) in &self.entries {
            let r = refs[g as usize];
            if r.is_missing() {
                continue;
            }
            let dims = self.groups[g as usize].dims;
            let mut flat = 0usize;
            for (&s, &d) in sels.as_slice().iter().zip(dims.as_slice()) {
                flat = flat * d as usize + s as usize;
            }
            table[r.table as usize + flat] = idx;
        }
        Tables { table, arrays }
    }
}

/// The array named `name` owned by component `comp`, if any.
fn array(map: &ArrayMap, names: &Interner, comp: usize, name: &str) -> Option<ArrayRef> {
    let key = (u32::try_from(comp).ok()?, names.get(name)?);
    map.get(&key).copied()
}

/// Converts the length of an internal table into the id of its next entry.
///
/// # Panics
/// If the table already holds `u32::MAX` entries. Tables grow with the size of
/// the circuit, which can't get anywhere near that in memory.
fn id(len: usize) -> u32 {
    u32::try_from(len).expect("internal tables hold fewer than 2^32 entries")
}

/// Splits `"main.a[1].b[2]"` into `("main.a[1]", "b[2]")`.
fn split_owner(full: &str) -> Option<(&str, &str)> {
    let dot = full.bytes().rposition(|c| c == b'.')?;
    Some((&full[..dot], &full[dot + 1..]))
}

/// Splits `"b[2][3]"` into `"b"` and `[2, 3]`. Returns `None` if the
/// selectors are malformed or there are more than [`MAX_DIMS`].
fn parse_selectors(local: &str) -> Option<(&str, Sels)> {
    let bytes = local.as_bytes();
    let mut sels = Sels::default();
    let Some(open) = bytes.iter().position(|&c| c == b'[') else {
        return Some((local, sels));
    };
    let mut i = open;
    while i < bytes.len() {
        if bytes[i] != b'[' {
            return None;
        }
        i += 1;
        let start = i;
        let mut n: u32 = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            n = n.checked_mul(10)?.checked_add(u32::from(bytes[i] - b'0'))?;
            i += 1;
        }
        if i == start || bytes.get(i) != Some(&b']') {
            return None;
        }
        i += 1;
        sels.push(n)?;
    }
    Some((&local[..open], sels))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sels(local: &str) -> Option<(&str, Vec<u32>)> {
        parse_selectors(local).map(|(base, sels)| (base, sels.as_slice().to_vec()))
    }

    /// Builds tables for signal names owned by component 0, `"main"`.
    fn build(names: &[(&str, usize)]) -> Layout {
        let owners = [("main".to_string(), 0)].into_iter().collect();
        let mut signal_names = Interner::default();
        let mut builder = Builder::with_capacity(names.len());
        for &(name, idx) in names {
            builder.add(name, idx, &owners, &mut signal_names);
        }
        let mut dims = Vec::new();
        let tables = builder.finish(&mut dims);
        Layout {
            signal_names,
            dims,
            signal_table: tables.table,
            signals: tables.arrays,
            ..Layout::default()
        }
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
        let layout = build(&[("main.x[0][1]", 10), ("main.x[1][0]", 20)]);
        assert_eq!(layout.signal(0, "x", &[0, 1]), Some(10));
        assert_eq!(layout.signal(0, "x", &[1, 0]), Some(20));
        assert_eq!(layout.signal(0, "x", &[0, 0]), None);
        assert_eq!(layout.signal(0, "x", &[2, 0]), None);
        assert_eq!(layout.signal(0, "x", &[0]), None);
    }

    #[test]
    fn scalar_signals_have_no_selectors() {
        let layout = build(&[("main.y", 30)]);
        assert_eq!(layout.signal(0, "y", &[]), Some(30));
    }

    #[test]
    fn names_with_unknown_owners_are_skipped() {
        let layout = build(&[("other.w", 50)]);
        assert!(layout.signal_names.get("w").is_none());
    }

    #[test]
    fn mixed_dimensionality_is_left_out() {
        let layout = build(&[("main.z[0]", 40), ("main.z[0][0]", 41)]);
        assert_eq!(layout.signal(0, "z", &[0]), None);
        assert_eq!(layout.signal(0, "z", &[0, 0]), None);
    }

    #[test]
    fn sparse_arrays_are_left_out() {
        let layout = build(&[("main.s[100000000]", 60)]);
        assert_eq!(layout.signal(0, "s", &[100_000_000]), None);
    }

    #[test]
    fn high_dimensional_names_are_left_out() {
        let name = "main.d[0][0][0][0][0][0][0][0][0][0][0][0][0][0][0][0][0]";
        let layout = build(&[(name, 70)]);
        assert!(layout.signals.is_empty());
    }
}
