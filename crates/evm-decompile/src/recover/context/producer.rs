//! Pure jump-operand templates with explicit entry-stack placeholders. Resolving
//! a template substitutes trusted value expressions, never numeric resemblance.
use crate::{Progress, U256, artifact::Builder, recover::state::State};
use evm_bytecode::Program;
use evm_domain::{
    identity::Symbol,
    symbolic::{ExprId, ExprLimits},
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

type Resolved = BTreeMap<Vec<ExprId>, Option<ExprId>>;

#[cfg(test)]
mod tests;

#[derive(Clone)]
enum Word {
    Unknown,
    Literal(U256),
    Expression(ExprId),
    Parameter(usize),
}

#[derive(Clone)]
pub(in crate::recover) struct Producer {
    pub(super) expression: ExprId,
    parameters: Vec<(usize, ExprId)>,
    fold_work: usize,
    resolved: Rc<RefCell<Resolved>>,
}

impl Producer {
    pub(in crate::recover) fn resolve(
        &self,
        state: &State,
        owner: &mut Builder<impl FnMut(Progress)>,
    ) -> Option<Option<ExprId>> {
        let mut inputs = Vec::new();
        for (depth, _) in &self.parameters {
            let Some(cell) = state
                .stack
                .len()
                .checked_sub(depth + 1)
                .and_then(|slot| state.stack.get(slot))
            else {
                return Some(None);
            };
            if !owner.pay(
                cell.abstract_value
                    .singleton_work()
                    .saturating_add(cell.abstract_value.work_size())
                    .saturating_add(64),
            ) {
                return None;
            }
            let Some(expression) = cell.abstract_value.symbolic_expression() else {
                return Some(None);
            };
            inputs.push(expression);
        }
        let key_work = inputs.iter().fold(1usize, |n, expression| {
            n.saturating_add(expression.work_size())
        });
        let cached = {
            let cache = self.resolved.borrow();
            if !owner.pay(analysis_kernel::cost::key_lookup_work(
                cache.len(),
                key_work,
            )) {
                return None;
            }
            cache.get(&inputs).cloned()
        };
        if let Some(result) = cached {
            return Some(result);
        }
        if !owner.pay(
            self.fold_work
                .saturating_add(self.expression.work_size().saturating_mul(16))
                .saturating_add(inputs.len().saturating_mul(64)),
        ) {
            return None;
        }
        let replacements = self
            .parameters
            .iter()
            .zip(&inputs)
            .map(|((_, variable), expression)| (variable.clone(), expression.clone()))
            .collect();
        let result = self.expression.rename_fresh(&replacements, limits()).ok();
        let mut cache = self.resolved.borrow_mut();
        if cache.len() < 64 {
            let value_work = result.as_ref().map_or(1, ExprId::work_size);
            if !owner.pay(analysis_kernel::cost::key_insert_work(
                cache.len(),
                key_work,
                value_work,
            )) {
                return None;
            }
            cache.insert(inputs, result.clone());
        }
        Some(result)
    }
}

fn limits() -> ExprLimits {
    ExprLimits {
        max_nodes: 128,
        max_depth: 64,
    }
}

fn expression(word: &Word, parameters: &mut BTreeMap<usize, ExprId>) -> Option<ExprId> {
    match word {
        Word::Unknown => None,
        Word::Literal(word) => Some(ExprId::constant(*word)),
        Word::Expression(expression) => Some(expression.clone()),
        Word::Parameter(depth) => {
            if let Some(expression) = parameters.get(depth) {
                return Some(expression.clone());
            }
            let expression = ExprId::fresh()?;
            parameters.insert(*depth, expression.clone());
            Some(expression)
        }
    }
}

pub(super) fn compute(
    program: &Program,
    owner: &mut Builder<impl FnMut(Progress)>,
) -> Option<Vec<Option<Producer>>> {
    let mut result = Vec::new();
    for block in program.blocks() {
        let mut stack: Vec<Word> = Vec::new();
        let mut consumed = 0usize;
        let mut parameters = BTreeMap::new();
        let mut selected = None;
        for op in &block.instructions {
            if !owner.pay(32) {
                return None;
            }
            if !op.is_valid() || stack.len() > 1024 || consumed > 1024 {
                break;
            }
            let code = op.opcode;
            if (0x80..=0x8f).contains(&code) {
                let depth = usize::from(code - 0x7f);
                let word = stack
                    .len()
                    .checked_sub(depth)
                    .map(|slot| stack[slot].clone())
                    .unwrap_or_else(|| Word::Parameter(consumed + depth - stack.len() - 1));
                stack.push(word);
                continue;
            }
            if (0x90..=0x9f).contains(&code) {
                let depth = usize::from(code - 0x8f);
                if stack.len() <= depth {
                    let missing = depth + 1 - stack.len();
                    stack.splice(
                        0..0,
                        (consumed..consumed + missing).rev().map(Word::Parameter),
                    );
                    consumed += missing;
                }
                let top = stack.len() - 1;
                stack.swap(top, top - depth);
                continue;
            }
            let (inputs, outputs) = op.stack_io();
            let args: Vec<_> = (0..inputs)
                .map(|_| {
                    stack.pop().unwrap_or_else(|| {
                        let word = Word::Parameter(consumed);
                        consumed += 1;
                        word
                    })
                })
                .collect();
            if matches!(code, 0x56 | 0x57) {
                if !owner.pay(parameters.len().saturating_mul(64).saturating_add(128)) {
                    return None;
                }
                selected = args
                    .first()
                    .filter(|word| !matches!(word, Word::Literal(_) | Word::Unknown))
                    .and_then(|word| expression(word, &mut parameters));
                break;
            }
            if matches!(code, 0x00 | 0xf3 | 0xfd | 0xff) {
                break;
            }
            let literal = |index: usize| match args.get(index) {
                Some(Word::Literal(word)) => Some(*word),
                _ => None,
            };
            let symbol = match code {
                0x30 => Some(Symbol::To),
                0x32 => Some(Symbol::Origin),
                0x33 => Some(Symbol::Caller),
                0x34 => Some(Symbol::CallValue),
                0x35 => literal(0).map(Symbol::CalldataWord),
                0x36 => Some(Symbol::CalldataLength),
                0x3a => Some(Symbol::GasPrice),
                0x40 => literal(0).map(Symbol::BlockHash),
                0x41 => Some(Symbol::Coinbase),
                0x42 => Some(Symbol::Timestamp),
                0x43 => Some(Symbol::Number),
                0x44 => Some(Symbol::Prevrandao),
                0x45 => Some(Symbol::GasLimit),
                0x46 => Some(Symbol::ChainId),
                0x48 => Some(Symbol::BaseFee),
                0x49 => literal(0).map(Symbol::BlobHash),
                0x4a => Some(Symbol::BlobBaseFee),
                _ => None,
            };
            let word = if (0x5f..=0x7f).contains(&code) {
                Word::Literal(op.immediate.unwrap_or(U256::ZERO))
            } else if matches!(code, 0x38 | 0x58) {
                Word::Literal(U256::from(if code == 0x38 {
                    program.byte_len()
                } else {
                    op.pc
                }))
            } else if let Some(symbol) = symbol {
                if !owner.pay(64) {
                    return None;
                }
                Word::Expression(ExprId::input(0, symbol))
            } else if evm_bytecode::word::arity(code) == Some(args.len()) {
                let constants: Option<Vec<_>> = args
                    .iter()
                    .map(|word| match word {
                        Word::Literal(word) => Some(*word),
                        _ => None,
                    })
                    .collect();
                if let Some(constants) = constants {
                    if !owner.pay(evm_bytecode::word::evaluation_work(code)) {
                        return None;
                    }
                    evm_bytecode::word::evaluate(code, &constants)
                        .map_or(Word::Unknown, Word::Literal)
                } else {
                    let work = args.iter().fold(128usize, |n, word| {
                        n.saturating_add(match word {
                            Word::Expression(expression) => {
                                expression.work_size().saturating_mul(8)
                            }
                            _ => 64,
                        })
                    });
                    if !owner.pay(work) {
                        return None;
                    }
                    let operands: Option<Vec<_>> = args
                        .iter()
                        .map(|word| expression(word, &mut parameters))
                        .collect();
                    operands
                        .and_then(|args| ExprId::operation(code, &args, limits()).ok())
                        .map_or(Word::Unknown, |expression| {
                            expression
                                .as_constant()
                                .map_or_else(|| Word::Expression(expression.clone()), Word::Literal)
                        })
                }
            } else {
                Word::Unknown
            };
            stack.extend(std::iter::repeat_n(word, outputs));
        }
        let selected = if let Some(expression) = selected {
            if !owner.pay(expression.work_size().saturating_mul(8)) {
                return None;
            }
            let used = expression.fresh_leaves();
            let mut nodes = vec![&expression];
            let mut fold_work = 0usize;
            while let Some(node) = nodes.pop() {
                if let evm_domain::symbolic::ExprKind::Operation { opcode, args } = node.kind() {
                    fold_work =
                        fold_work.saturating_add(evm_bytecode::word::evaluation_work(*opcode));
                    nodes.extend(args);
                }
            }
            Some(Producer {
                expression,
                parameters: parameters
                    .into_iter()
                    .filter(|(_, parameter)| used.contains(parameter))
                    .collect(),
                fold_work,
                resolved: Rc::default(),
            })
        } else {
            None
        };
        result.push(selected);
    }
    Some(result)
}
