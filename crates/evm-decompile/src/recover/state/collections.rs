//! Recovery snapshots share their payloads. A work quote is metadata, never
//! a lattice fact: invalidating or populating a quote cannot wake a block.
use super::{AbstractValue, Address, Cell, map_work};
use std::{
    cell::Cell as Cache,
    collections::BTreeMap,
    ops::{Deref, DerefMut},
    rc::Rc,
};

#[derive(Clone, Debug, Default)]
struct Entries<T> {
    data: T,
    quote: Cache<Option<usize>>,
}
impl<T: PartialEq> PartialEq for Entries<T> {
    fn eq(&self, other: &Self) -> bool {
        self.data == other.data
    }
}
impl<T: Eq> Eq for Entries<T> {}

/// One immutable plane of a block-entry snapshot. A branch only copies the
/// planes it actually changes. Logical work estimates follow the same version.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::recover) struct Snapshot<T>(Rc<Entries<T>>);
impl<T> From<T> for Snapshot<T> {
    fn from(data: T) -> Self {
        Self(Rc::new(Entries {
            data,
            quote: Cache::new(None),
        }))
    }
}
impl<T> Deref for Snapshot<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0.data
    }
}
impl<T: Clone> DerefMut for Snapshot<T> {
    fn deref_mut(&mut self) -> &mut T {
        let owned = Rc::make_mut(&mut self.0);
        owned.quote.set(None);
        &mut owned.data
    }
}
impl<T> Snapshot<T> {
    pub(in crate::recover) fn shared(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
    pub(super) fn quote(&self, compute: impl FnOnce(&T) -> usize) -> usize {
        if let Some(n) = self.0.quote.get() {
            return n;
        }
        let n = compute(&self.0.data);
        self.0.quote.set(Some(n));
        n
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::recover) struct Words(Rc<Entries<BTreeMap<Address, AbstractValue>>>);
impl Deref for Words {
    type Target = BTreeMap<Address, AbstractValue>;
    fn deref(&self) -> &Self::Target {
        &self.0.data
    }
}
impl DerefMut for Words {
    fn deref_mut(&mut self) -> &mut Self::Target {
        let inner = Rc::make_mut(&mut self.0);
        inner.quote.set(None);
        &mut inner.data
    }
}
impl Words {
    pub(in crate::recover) fn clear(&mut self) {
        if !self.is_empty() {
            if let Some(data) = Rc::get_mut(&mut self.0) {
                data.data.clear();
                data.quote.set(Some(1));
            } else {
                *self = Self::default();
            }
        }
    }
    pub(super) fn work(&self) -> usize {
        if let Some(n) = self.0.quote.get() {
            return n;
        }
        let n = map_work(&self.0.data);
        self.0.quote.set(Some(n));
        n
    }
    pub(super) fn replace(&mut self, data: BTreeMap<Address, AbstractValue>) {
        self.0 = Rc::new(Entries {
            data,
            quote: Cache::new(None),
        });
    }
    pub(super) fn has_runtime(&self) -> bool {
        self.values().any(|v| {
            !v.identity()
                .runtime_eq(&evm_domain::identity::ValueIdentity::none())
        })
    }
    pub(super) fn forget_runtime(&mut self) {
        // Called only when a live word has a transient observation.
        {
            for value in Rc::make_mut(&mut self.0).data.values_mut() {
                value.forget_identity();
            }
        }
    }
}

/// Numeric products and their evidence are immutable across stack copies.
/// Only an actual operand use needs a block-execution identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::recover) struct SharedValue(Rc<AbstractValue>);
impl From<AbstractValue> for SharedValue {
    fn from(value: AbstractValue) -> Self {
        Self(Rc::new(value))
    }
}
impl Deref for SharedValue {
    type Target = AbstractValue;
    fn deref(&self) -> &AbstractValue {
        self.0.as_ref()
    }
}
impl DerefMut for SharedValue {
    fn deref_mut(&mut self) -> &mut AbstractValue {
        Rc::make_mut(&mut self.0)
    }
}
impl SharedValue {
    pub(in crate::recover) fn owned(&self) -> AbstractValue {
        self.0.as_ref().clone()
    }
    fn has_runtime(&self) -> bool {
        !self
            .identity()
            .runtime_eq(&evm_domain::identity::ValueIdentity::none())
    }
    pub(in crate::recover) fn same_snapshot(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}
impl Cell {
    pub(in crate::recover) fn operand(mut self, execution: u64) -> Self {
        if !self.abstract_value.has_runtime()
            && let Ok(id) = u32::try_from(self.value.0)
        {
            self.abstract_value.set_runtime_identity(execution, id);
        }
        self
    }
    pub(super) fn quote(&self) -> usize {
        self.abstract_value
            .clone_work()
            .saturating_add(self.abstract_value.work_size())
            .saturating_add(self.cover.as_ref().map_or(0, |x| x.len().saturating_mul(4)))
            .saturating_add(self.addresses.as_ref().map_or(0, |p| p.work()))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::recover) struct Stack(Rc<Entries<Vec<Cell>>>);
impl Deref for Stack {
    type Target = [Cell];
    fn deref(&self) -> &[Cell] {
        &self.0.data
    }
}
impl Stack {
    pub(super) fn mutation_work(&self) -> usize {
        if Rc::strong_count(&self.0) > 1 || self.0.data.len() == self.0.data.capacity() {
            self.len().saturating_mul(12)
        } else {
            1
        }
    }
    pub(super) fn work(&self) -> usize {
        if let Some(n) = self.0.quote.get() {
            return n;
        }
        let n = self
            .iter()
            .fold(1usize, |total, cell| total.saturating_add(cell.quote()));
        self.0.quote.set(Some(n));
        n
    }
    pub(in crate::recover) fn iter_mut(&mut self) -> std::slice::IterMut<'_, Cell> {
        let inner = Rc::make_mut(&mut self.0);
        inner.quote.set(None);
        inner.data.iter_mut()
    }
    pub(in crate::recover) fn last_mut(&mut self) -> Option<&mut Cell> {
        let inner = Rc::make_mut(&mut self.0);
        inner.quote.set(None);
        inner.data.last_mut()
    }
    pub(in crate::recover) fn swap(&mut self, a: usize, b: usize) {
        Rc::make_mut(&mut self.0).data.swap(a, b);
    }
    pub(in crate::recover) fn push(&mut self, cell: Cell) {
        let inner = Rc::make_mut(&mut self.0);
        if let Some(n) = inner.quote.get() {
            inner.quote.set(Some(n.saturating_add(cell.quote())));
        }
        inner.data.push(cell);
    }
    pub(in crate::recover) fn pop(&mut self) -> Option<Cell> {
        let inner = Rc::make_mut(&mut self.0);
        let cell = inner.data.pop()?;
        if let Some(n) = inner.quote.get() {
            inner.quote.set(if n == usize::MAX {
                None
            } else {
                Some(n - cell.quote())
            });
        }
        Some(cell)
    }
    pub(super) fn forget_runtime(&mut self) {
        if self.iter().any(|cell| cell.abstract_value.has_runtime()) {
            for cell in &mut Rc::make_mut(&mut self.0).data {
                if cell.abstract_value.has_runtime() {
                    cell.abstract_value.forget_identity();
                }
            }
        }
    }
}
impl<'a> IntoIterator for &'a Stack {
    type Item = &'a Cell;
    type IntoIter = std::slice::Iter<'a, Cell>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<'a> IntoIterator for &'a mut Stack {
    type Item = &'a mut Cell;
    type IntoIter = std::slice::IterMut<'a, Cell>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}
