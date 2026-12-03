//! Backward demand on the statically known part of the decoded CFG. Unknown
//! control flow conservatively preserves stack tags. Extra memory partitions
//! are optional: only a literal memory address traced into a jump requests one.
use crate::{
    Progress, U256,
    artifact::Builder,
    recover::state::{Address, State},
};
use analysis_kernel::cost;
use evm_bytecode::{BasicBlock, Program};
use std::collections::{BTreeSet, VecDeque};

const STACK_LIMIT: usize = 1024;

#[derive(Clone, Copy)]
enum Word {
    Unknown,
    Literal(U256),
    Memory(U256),
}

#[derive(Default)]
struct Flow {
    successors: [Option<usize>; 2],
    open: bool,
    return_slot: Option<U256>,
    overwritten: BTreeSet<U256>,
    computed_controls: Vec<Option<usize>>,
}

impl Flow {
    fn of(
        block: &BasicBlock,
        program: &Program,
        owner: &mut Builder<impl FnMut(Progress)>,
    ) -> Option<Self> {
        let mut flow = Self::default();
        let mut stack = Vec::new();
        let next = (block.id + 1 < program.blocks().len()).then_some(block.id + 1);
        for (position, op) in block.instructions.iter().enumerate() {
            if stack.len() > STACK_LIMIT {
                return Some(flow);
            }
            let code = op.opcode;
            if !op.is_valid() || matches!(code, 0x00 | 0xf3 | 0xfd | 0xff) {
                return Some(flow);
            }
            if (0x80..=0x8f).contains(&code) {
                let depth = usize::from(code - 0x7f);
                let word = stack
                    .len()
                    .checked_sub(depth)
                    .and_then(|slot| stack.get(slot))
                    .copied()
                    .unwrap_or(Word::Unknown);
                stack.push(word);
                continue;
            }
            if (0x90..=0x9f).contains(&code) {
                let depth = usize::from(code - 0x8f);
                if stack.len() <= depth {
                    let missing = depth + 1 - stack.len();
                    stack.splice(0..0, std::iter::repeat_n(Word::Unknown, missing));
                }
                let top = stack.len() - 1;
                stack.swap(top, top - depth);
                continue;
            }
            let first = stack.last().copied().unwrap_or(Word::Unknown);
            if matches!(code, 0x56 | 0x57) {
                match first {
                    Word::Literal(pc) => {
                        flow.successors[0] = usize::try_from(pc)
                            .ok()
                            .and_then(|pc| program.jumpdest_blocks().get(&pc).copied())
                    }
                    Word::Memory(slot) => {
                        flow.return_slot = Some(slot);
                        flow.open = true;
                    }
                    Word::Unknown => flow.open = true,
                }
                if code == 0x57 {
                    flow.successors[1] = next;
                }
                return Some(flow);
            }
            if code == 0x52
                && let Word::Literal(slot) = first
            {
                flow.overwritten.insert(slot);
            }
            let word = match (code, first) {
                (0x5f..=0x7f, _) => Word::Literal(op.immediate.unwrap_or(U256::ZERO)),
                (0x58, _) => Word::Literal(U256::from(op.pc)),
                (0x38, _) => Word::Literal(U256::from(program.byte_len())),
                (0x51, Word::Literal(slot)) if !flow.overwritten.contains(&slot) => {
                    Word::Memory(slot)
                }
                _ => {
                    let operands = evm_bytecode::word::arity(code).and_then(|arity| {
                        if stack.len() < arity {
                            return None;
                        }
                        stack
                            .iter()
                            .rev()
                            .take(arity)
                            .map(|word| match word {
                                Word::Literal(word) => Some(*word),
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>()
                    });
                    if let Some(operands) = operands {
                        if !owner.pay(
                            evm_bytecode::word::evaluation_work(code)
                                .saturating_add(operands.len().saturating_mul(8)),
                        ) {
                            return None;
                        }
                        Word::Literal(
                            evm_bytecode::word::evaluate(code, &operands)
                                .expect("validated pure opcode and arity"),
                        )
                    } else {
                        Word::Unknown
                    }
                }
            };
            if !(0x5f..=0x7f).contains(&code)
                && let Word::Literal(word) = word
            {
                if !owner.pay(cost::key_lookup_work(program.jumpdest_blocks().len(), 1)) {
                    return None;
                }
                if let Some(pc) = usize::try_from(word)
                    .ok()
                    .filter(|pc| program.jumpdest_blocks().contains_key(pc))
                {
                    if flow.computed_controls.is_empty() {
                        if !owner.pay(block.instructions.len()) {
                            return None;
                        }
                        flow.computed_controls
                            .resize(block.instructions.len(), None);
                    }
                    flow.computed_controls[position] = Some(pc);
                }
            }
            let (inputs, outputs) = op.stack_io();
            stack.truncate(stack.len().saturating_sub(inputs));
            stack.extend(std::iter::repeat_n(word, outputs));
        }
        flow.successors[0] = next;
        Some(flow)
    }
}

/// Number of entry words, counted from the top, that might still be observed.
/// POP alone can discard a value. Treat other consumers as observable, even
/// when the numeric result later dies. Holes inside the prefix remain tagged.
fn entry_depth(block: &BasicBlock, mut live: usize, mut discarded: impl FnMut(usize)) -> usize {
    for (position, op) in block.instructions.iter().enumerate().rev() {
        if live == 0
            && ((0x5f..=0x7f).contains(&op.opcode)
                || matches!(op.opcode, 0x38 | 0x58)
                || evm_bytecode::word::arity(op.opcode).is_some())
        {
            discarded(position);
        }
        live = match op.opcode {
            0x50 if live == 0 => 0,
            0x80..=0x8f if live > 0 => (live - 1).max(usize::from(op.opcode - 0x7f)),
            0x90..=0x9f if live > 0 => live.max(usize::from(op.opcode - 0x8e)),
            0x80..=0x9f => 0,
            _ => {
                let (inputs, outputs) = op.stack_io();
                live.saturating_sub(outputs).saturating_add(inputs)
            }
        }
        .min(STACK_LIMIT);
    }
    live
}

pub(in crate::recover) struct ContextDemand {
    slots: BTreeSet<U256>,
    discarded_pushes: Vec<bool>,
    computed_controls: Vec<Option<usize>>,
    stop_suffix: bool,
}

impl ContextDemand {
    pub(in crate::recover) fn compute(
        program: &Program,
        owner: &mut Builder<impl FnMut(Progress)>,
    ) -> Option<Vec<Self>> {
        let blocks = program.blocks();
        let n = blocks.len();
        if !owner.pay(n.saturating_mul(8)) {
            return None;
        }
        let mut predecessors = vec![Vec::new(); n];
        let mut flows = Vec::with_capacity(n);
        let mut live_depths = vec![0; n];
        let mut demands: Vec<_> = (0..n)
            .map(|_| Self {
                slots: BTreeSet::new(),
                discarded_pushes: Vec::new(),
                computed_controls: Vec::new(),
                stop_suffix: false,
            })
            .collect();
        for b in blocks {
            if !owner.pay(
                b.instructions
                    .len()
                    .saturating_mul(cost::tree_work(b.instructions.len()).saturating_add(18)),
            ) {
                return None;
            }
            let flow = Flow::of(b, program, owner)?;
            for target in flow.successors.iter().flatten() {
                predecessors[*target].push(b.id);
            }
            flows.push(flow);
        }
        let mut queue: VecDeque<_> = (0..n).rev().collect();
        let mut queued = vec![true; n];
        while let Some(id) = queue.pop_front() {
            queued[id] = false;
            let flow = &flows[id];
            let mut live = if flow.open { STACK_LIMIT } else { 0 };
            let mut slots: BTreeSet<_> = flow.return_slot.into_iter().collect();
            if !owner.pay(
                blocks[id]
                    .instructions
                    .len()
                    .saturating_add(predecessors[id].len())
                    .saturating_add(2),
            ) {
                return None;
            }
            for &target in flow.successors.iter().flatten() {
                let next = &demands[target];
                live = live.max(live_depths[target]);
                let width = slots
                    .len()
                    .saturating_add(next.slots.len())
                    .saturating_add(flow.overwritten.len());
                if !owner.pay(
                    next.slots
                        .len()
                        .saturating_mul(cost::tree_work(width).saturating_mul(3).saturating_add(4)),
                ) {
                    return None;
                }
                slots.extend(
                    next.slots
                        .iter()
                        .filter(|s| !flow.overwritten.contains(*s))
                        .copied(),
                );
            }
            let live = entry_depth(&blocks[id], live, |_| {});
            if live_depths[id] != live || demands[id].slots != slots {
                live_depths[id] = live;
                demands[id].slots = slots;
                for &pred in &predecessors[id] {
                    if !queued[pred] {
                        queue.push_back(pred);
                        queued[pred] = true;
                    }
                }
            }
        }
        // Keep a tag for the entire lifetime of a literal that was ever
        // observed. Dropping it only after its last use can merge distinct
        // caller paths carrying correlated live data through a later shim.
        for block in blocks {
            if !owner.pay(block.instructions.len()) {
                return None;
            }
            let flow = &flows[block.id];
            let live = if flow.open {
                STACK_LIMIT
            } else {
                flow.successors
                    .iter()
                    .flatten()
                    .map(|&i| live_depths[i])
                    .max()
                    .unwrap_or(0)
            };
            let discarded = &mut demands[block.id].discarded_pushes;
            entry_depth(block, live, |position| {
                if discarded.is_empty() {
                    discarded.resize(block.instructions.len(), false);
                }
                discarded[position] = true;
            });
        }
        // A decoded fallthrough chain has one sequential continuation. Prove
        // its STOP boundary backward; an actual JUMP/JUMPI or memory terminal
        // keeps the dispatch phase live, even if a numeric fact could fold it.
        let mut next_stops = false;
        for block in blocks.iter().rev() {
            if !owner.pay(block.instructions.len().saturating_add(1)) {
                return None;
            }
            let boundary = block.instructions.iter().find(|op| {
                !op.is_valid() || matches!(op.opcode, 0x00 | 0x56 | 0x57 | 0xf3 | 0xfd | 0xff)
            });
            let stops = boundary.map_or(next_stops, |op| op.is_valid() && op.opcode == 0x00);
            demands[block.id].stop_suffix = stops;
            next_stops = stops;
        }
        for (demand, flow) in demands.iter_mut().zip(flows) {
            demand.computed_controls = flow.computed_controls;
        }
        Some(demands)
    }
    /// Every decoded continuation reaches STOP through fallthroughs, with no
    /// local jump or memory terminal. Opcode exceptions may halt earlier.
    pub(in crate::recover) fn is_stop_suffix(&self) -> bool {
        self.stop_suffix
    }

    /// Only constants derived within this decoded block qualify. Exact values
    /// reached by a particular loop iteration never acquire a changing tag.
    pub(in crate::recover) fn computed_control(&self, position: usize) -> Option<usize> {
        self.computed_controls.get(position).copied().flatten()
    }

    pub(in crate::recover) fn keeps_literal(&self, position: usize) -> bool {
        !self
            .discarded_pushes
            .get(position)
            .copied()
            .unwrap_or(false)
    }

    pub(in crate::recover) fn memory_returns(
        &self,
        state: &State,
        program: &Program,
        owner: &mut Builder<impl FnMut(Progress)>,
    ) -> Option<Vec<(U256, usize)>> {
        let mut returns = Vec::new();
        for slot in &self.slots {
            if !owner.pay(cost::key_lookup_work(state.memory.words.len(), 1)) {
                return None;
            }
            if let Some(value) = state.memory.words.get(&Address::Exact(*slot)) {
                if !owner.pay(
                    value
                        .singleton_work()
                        .saturating_add(cost::tree_work(program.jumpdest_blocks().len())),
                ) {
                    return None;
                }
                if let Some(pc) = value
                    .singleton()
                    .and_then(|word| usize::try_from(word).ok())
                    && program.jumpdest_blocks().contains_key(&pc)
                {
                    returns.push((*slot, pc));
                }
            }
        }
        Some(returns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cancellation, Config, Fork, Input};

    fn stop_suffixes(bytes: &[u8]) -> Vec<bool> {
        let input = Input::new(bytes.to_vec(), Fork::Osaka);
        let program = Program::decode_with_fork(bytes, input.fork).unwrap();
        let mut owner = Builder::new(&input, &Config::default(), &Cancellation::default(), |_| {});
        ContextDemand::compute(&program, &mut owner)
            .unwrap()
            .iter()
            .map(ContextDemand::is_stop_suffix)
            .collect()
    }

    #[test]
    fn stop_suffix_proof_tracks_fallthroughs_and_ignores_push_data() {
        assert_eq!(stop_suffixes(&[0x5b, 0x5b, 0x00]), [true, true]);
        assert_eq!(
            stop_suffixes(&[0x5b, 0x60, 0x56, 0x50, 0x5b, 0x00]),
            [true, true]
        );
    }

    #[test]
    fn stop_suffix_proof_keeps_every_future_jump_and_memory_terminal_live() {
        for code in [
            vec![0x5b, 0x5b, 0x5f, 0x60, 0, 0x57, 0x00],
            vec![0x5b, 0x60, 0, 0x56, 0x00],
            vec![0x5b, 0x5f, 0x5f, 0xf3],
            vec![0x5b, 0x5f, 0x5f, 0xfd],
            vec![0x5b, 0x5f, 0xff],
            vec![0x5b, 0xfe],
            vec![0x5b],
        ] {
            assert!(!stop_suffixes(&code)[0], "{code:02x?}");
        }
    }
}
