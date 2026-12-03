//! Recovery owns its SSA identifiers. The builder allocates them monotonically
//! across blocks, operations and values, so lookup needs no tree per value.
//! Witness sets follow value positions and share unchanged contributions.
use super::targets::TargetCandidates;
use crate::EntityId;
use std::rc::Rc;

#[derive(Default)]
pub(super) struct RecoveryValues {
    positions: Vec<usize>,
    witnesses: Vec<Option<Rc<TargetCandidates>>>,
}
impl RecoveryValues {
    pub(super) fn register(&mut self, id: EntityId) {
        // Every ID here was allocated in this process, never decoded from a
        // supplied artifact. The live builder has already checked entity limits.
        let id = usize::try_from(id.0).expect("allocated identity fits this process");
        if id >= self.positions.len() {
            self.positions.resize(id + 1, usize::MAX);
        }
        self.positions[id] = self.witnesses.len();
        self.witnesses.push(None);
    }
    pub(super) fn position(&self, id: EntityId) -> usize {
        self.positions[usize::try_from(id.0).expect("registered value identity")]
    }
    pub(super) fn witnesses(&self, id: EntityId) -> Option<&Rc<TargetCandidates>> {
        self.witnesses[self.position(id)].as_ref()
    }
    pub(super) fn inherit(
        &mut self,
        id: EntityId,
        source: Rc<TargetCandidates>,
        cap: usize,
    ) -> bool {
        let index = self.position(id);
        let slot = &mut self.witnesses[index];
        let Some(known) = slot else {
            *slot = Some(source);
            return true;
        };
        if Rc::ptr_eq(known, &source)
            || (source.legal.iter().all(|pc| known.legal.contains(pc))
                && (known.invalid.len() >= cap
                    || source
                        .invalid
                        .iter()
                        .all(|word| known.invalid.contains(word))))
        {
            return false;
        }
        let known = Rc::make_mut(known);
        known.legal.extend(source.legal.iter().copied());
        for &word in &source.invalid {
            if known.invalid.len() >= cap {
                break;
            }
            known.invalid.insert(word);
        }
        true
    }
}
