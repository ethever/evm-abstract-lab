//! Independent, deliberately incomplete upper-bound checker. It evaluates raw
//! decoded opcodes and predecessor arguments; wire ValueFacts and the producer's
//! list of discovered target witnesses are not premises.
mod predicate;
use evm_bytecode::{Instruction, Program};
use evm_decompile::{Block, Edge, EntityId, Ir, Operation, U256};
use std::collections::{BTreeMap, BTreeSet};
const VALUES: usize = 4096;

#[derive(Clone)]
enum Bound {
    Any,
    Words(Vec<U256>),
}
impl Bound {
    fn one(x: U256) -> Self {
        Self::Words(vec![x])
    }
    fn single(&self) -> Option<U256> {
        match self {
            Self::Words(xs) if xs.len() == 1 => Some(xs[0]),
            _ => None,
        }
    }
}
#[derive(Clone, Copy)]
enum Definition<'a> {
    Op(&'a Block, usize),
    Param(EntityId, usize),
}
pub(super) struct Checker<'a> {
    defs: BTreeMap<EntityId, Definition<'a>>,
    incoming: BTreeMap<EntityId, Vec<&'a Edge>>,
    raw: BTreeMap<usize, &'a Instruction>,
    cache: BTreeMap<EntityId, Bound>,
    // Only a raw two-arm conditional may introduce a zero/nonzero premise.
    arms: BTreeMap<EntityId, predicate::Arm>,
    truth_cache: BTreeMap<(EntityId, bool), bool>,
    active: BTreeSet<EntityId>,
    entry: Option<EntityId>,
    bytes: &'a [u8],
    destinations: BTreeSet<usize>,
}
impl<'a> Checker<'a> {
    pub(super) fn new(ir: &'a Ir, decoded: &'a Program) -> Self {
        let mut defs = BTreeMap::new();
        for b in &ir.blocks {
            for (i, id) in b.parameters.iter().enumerate() {
                defs.insert(*id, Definition::Param(b.id, i));
            }
            for (i, op) in b.operations.iter().enumerate() {
                for id in &op.outputs {
                    defs.insert(*id, Definition::Op(b, i));
                }
            }
        }
        let mut incoming = BTreeMap::<_, Vec<_>>::new();
        for e in &ir.edges {
            incoming.entry(e.to).or_default().push(e);
        }
        Self {
            defs,
            incoming,
            raw: decoded
                .blocks()
                .iter()
                .flat_map(|b| &b.instructions)
                .map(|op| (op.pc, op))
                .collect(),
            cache: BTreeMap::new(),
            arms: predicate::original_arms(ir),
            truth_cache: BTreeMap::new(),
            active: BTreeSet::new(),
            entry: ir.entry,
            bytes: decoded.bytes(),
            destinations: decoded.jumpdest_blocks().keys().copied().collect(),
        }
    }
    pub(super) fn covers(
        &mut self,
        last: &Operation,
        reported: &BTreeSet<usize>,
        invalid: &[U256],
        invalid_fallback: bool,
    ) -> (bool, &'static str) {
        if last.opcode == 0x57 && last.inputs.get(1).is_some_and(|id| self.must_be_zero(*id)) {
            return (true, "zero conditional");
        }
        let Some(id) = last.inputs.first() else {
            return (false, "missing target operand");
        };
        match self.word(*id) {
            Bound::Words(values) => {
                let guaranteed = values.iter().all(|v| {
                    match usize::try_from(*v)
                        .ok()
                        .filter(|pc| self.destinations.contains(pc))
                    {
                        Some(pc) => reported.contains(&pc),
                        None => invalid_fallback || invalid.contains(v),
                    }
                });
                (guaranteed, "checked source word cover")
            }
            Bound::Any => (
                self.destinations.is_subset(reported) && invalid_fallback,
                "complete decoded destination universe",
            ),
        }
    }
    pub(super) fn must_be_zero(&mut self, id: EntityId) -> bool {
        self.proves_truth(id, false)
    }
    pub(super) fn must_be_nonzero(&mut self, id: EntityId) -> bool {
        self.proves_truth(id, true)
    }
    fn word(&mut self, id: EntityId) -> Bound {
        if let Some(b) = self.cache.get(&id) {
            return b.clone();
        }
        // A refused proof is top. It cannot remove an EVM possibility.
        if self.active.len() >= 64 || !self.active.insert(id) {
            return Bound::Any;
        }
        let result = match self.defs.get(&id).copied() {
            None => Bound::Any,
            Some(Definition::Op(b, i)) => self.operation(b, i),
            Some(Definition::Param(b, i)) => {
                let preds = self.incoming.get(&b).cloned().unwrap_or_default();
                let mut values = BTreeSet::new();
                let mut closed = !preds.is_empty();
                for edge in preds {
                    let Some(arg) = edge.arguments.get(i) else {
                        closed = false;
                        break;
                    };
                    let Bound::Words(xs) = self.word(*arg) else {
                        closed = false;
                        break;
                    };
                    values.extend(xs);
                    if values.len() > VALUES {
                        closed = false;
                        break;
                    }
                }
                if closed {
                    Bound::Words(values.into_iter().collect())
                } else {
                    Bound::Any
                }
            }
        };
        self.active.remove(&id);
        self.cache.insert(id, result.clone());
        result
    }
    fn operation(&mut self, b: &Block, i: usize) -> Bound {
        let op = &b.operations[i];
        let Some(raw) = op.source.and_then(|s| self.raw.get(&s.pc).copied()) else {
            return Bound::Any;
        };
        if op.opcode != raw.opcode {
            return Bound::Any;
        }
        match raw.opcode {
            0x5f..=0x7f => return Bound::one(raw.immediate.unwrap_or(U256::ZERO)),
            0x58 => return Bound::one(U256::from(raw.pc)),
            0x38 => return Bound::one(U256::from(self.bytes.len())),
            0x51 => return self.load_word(b, i),
            0xf1 | 0xf2 | 0xf4 | 0xfa => {
                return Bound::Words(vec![U256::ZERO, U256::ONE]);
            }
            _ => {}
        }
        if evm_bytecode::word::arity(op.opcode).is_none() {
            return Bound::Any;
        }
        let args: Vec<_> = op.inputs.iter().map(|id| self.word(*id)).collect();
        if let Some(values) = evaluate_finite(op.opcode, &args) {
            return Bound::Words(values);
        }
        // These rules bound the image of an arbitrary input; they do not
        // assert that any particular member can pass the preceding path.
        let small_range = |n: usize| Bound::Words((0..n).map(U256::from).collect());
        match (op.opcode, args.as_slice()) {
            (0x10..=0x15, _) => small_range(2),
            (0x1a, [_, _]) => small_range(256),
            (0x06, [_, d]) => d
                .single()
                .and_then(|x| usize::try_from(x).ok())
                .filter(|n| *n <= VALUES)
                .map(|n| small_range(n.max(1)))
                .unwrap_or(Bound::Any),
            (0x1c, [shift, _]) => shift
                .single()
                .map(|s| {
                    if s >= U256::from(256) {
                        Bound::one(U256::ZERO)
                    } else if s >= U256::from(244) {
                        small_range(1usize << (256 - usize::try_from(s).unwrap()))
                    } else {
                        Bound::Any
                    }
                })
                .unwrap_or(Bound::Any),
            (0x16, [a, b]) => {
                let Some(mask) = a.single().or_else(|| b.single()) else {
                    return Bound::Any;
                };
                if mask.count_ones() > 12 {
                    return Bound::Any;
                }
                let mut words = vec![];
                let mut sub = mask;
                loop {
                    words.push(sub);
                    if sub == U256::ZERO {
                        break;
                    }
                    sub = (sub - U256::ONE) & mask;
                }
                Bound::Words(words)
            }
            _ => Bound::Any,
        }
    }
    fn load_word(&mut self, b: &Block, i: usize) -> Bound {
        let Some(at) = b.operations[i]
            .inputs
            .first()
            .and_then(|id| self.word(*id).single())
            .and_then(|n| u64::try_from(n).ok())
        else {
            return Bound::Any;
        };
        if at.checked_add(31).is_none() {
            return Bound::Any;
        }
        let mut pristine = Some(b.id) == self.entry && !self.incoming.contains_key(&b.id);
        let mut copy = None;
        for op in &b.operations[..i] {
            // Only source opcodes decide whether a previous write may affect this
            // MLOAD. The producer's memory/effect annotations are not evidence.
            if !matches!(
                op.opcode,
                0x37 | 0x39 | 0x3c | 0x3e | 0x52 | 0x53 | 0x5e | 0xf1 | 0xf2 | 0xf4 | 0xfa
            ) {
                continue;
            }
            if op.opcode == 0x39 && op.inputs.len() == 3 {
                let dst = self
                    .word(op.inputs[0])
                    .single()
                    .and_then(|x| u64::try_from(x).ok());
                let width = self
                    .word(op.inputs[2])
                    .single()
                    .and_then(|x| u64::try_from(x).ok());
                if width == Some(0) {
                    continue;
                }
                let src = self.word(op.inputs[1]);
                if copy.is_some() {
                    pristine = false;
                }
                copy = dst
                    .zip(width)
                    .and_then(|(d, n)| d.checked_add(n).map(|e| (d, e, src)));
                if copy.is_none() {
                    pristine = false;
                }
            } else {
                copy = None;
                pristine = false;
            }
        }
        let Some((start, end, Bound::Words(sources))) = copy else {
            return if pristine && copy.is_none() {
                Bound::one(U256::ZERO)
            } else {
                Bound::Any
            };
        };
        if !pristine && (start > at || end <= at + 31) {
            return Bound::Any;
        }
        let mut values = BTreeSet::new();
        for src in sources {
            let mut word = [0u8; 32];
            for (idx, byte) in word.iter_mut().enumerate() {
                let pc = at + idx as u64;
                if (start..end).contains(&pc) {
                    *byte = src
                        .checked_add(U256::from(pc - start))
                        .and_then(|x| usize::try_from(x).ok())
                        .and_then(|offset| self.bytes.get(offset).copied())
                        .unwrap_or(0);
                }
            }
            values.insert(U256::from_be_bytes(word));
        }
        Bound::Words(values.into_iter().collect())
    }
}
fn evaluate_finite(op: u8, args: &[Bound]) -> Option<Vec<U256>> {
    let sets = args
        .iter()
        .map(|a| match a {
            Bound::Words(s) => Some(s.as_slice()),
            Bound::Any => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let n = sets
        .iter()
        .try_fold(1usize, |n, s| n.checked_mul(s.len()))?;
    if n == 0 || n > VALUES {
        return None;
    }
    let mut out = BTreeSet::new();
    for i in 0..n {
        let mut k = i;
        let mut operands = Vec::with_capacity(sets.len());
        for xs in &sets {
            operands.push(xs[k % xs.len()]);
            k /= xs.len();
        }
        out.insert(evm_bytecode::word::evaluate(op, &operands).ok()?);
    }
    Some(out.into_iter().collect())
}
