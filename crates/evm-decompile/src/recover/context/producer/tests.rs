use super::{Builder, ExprId, Producer, Program, Progress, State, Symbol, U256, compute, limits};
use crate::{
    Cancellation, Config, EntityId, Fork, Input,
    recover::{
        context::ContextKey,
        state::{AbstractValue, Cell},
    },
};

fn quiet(_: Progress) {}
fn header() -> (Producer, Builder<fn(Progress)>) {
    let input = Input::new(
        vec![
            0x5b, 0x90, 0x80, 0x60, 16, 0x1c, 0x90, 0x61, 0xff, 0xff, 0x16, 0x56,
        ],
        Fork::Osaka,
    );
    let mut owner = Builder::new(
        &input,
        &Config::default(),
        &Cancellation::new(),
        quiet as fn(Progress),
    );
    let decoded = Program::decode_with_fork(&input.runtime_bytecode, Fork::Osaka).unwrap();
    let producer = compute(&decoded, &mut owner).unwrap().remove(0).unwrap();
    (producer, owner)
}
fn state(prefix: usize, expression: Option<ExprId>) -> State {
    let mut state = State::new();
    for slot in 0..prefix {
        state.stack.push(Cell {
            value: EntityId(u64::try_from(slot).unwrap()),
            abstract_value: AbstractValue::constant(U256::from(slot)).into(),
            control: None,
            addresses: None,
            cover: None,
        });
    }
    let value = expression.map_or_else(AbstractValue::top, |expression| {
        AbstractValue::top().with_expression(expression)
    });
    state.stack.push(Cell {
        value: EntityId(10000),
        abstract_value: value.into(),
        control: None,
        addresses: None,
        cover: None,
    });
    state.stack.push(Cell {
        value: EntityId(10001),
        abstract_value: AbstractValue::constant(U256::ZERO).into(),
        control: None,
        addresses: None,
        cover: None,
    });
    state
}

#[test]
fn fresh_and_shifted_packets_have_distinct_producers_without_merging_heights() {
    let (producer, mut owner) = header();
    let input = ExprId::input(0, Symbol::CalldataWord(U256::ZERO));
    let first = state(0, Some(input.clone()));
    let taller = state(6, Some(input.clone()));
    let resolved = producer.resolve(&first, &mut owner).unwrap().unwrap();
    assert_eq!(
        producer.resolve(&taller, &mut owner).unwrap(),
        Some(resolved.clone())
    );
    assert_ne!(
        ContextKey::new(0, &first.stack, Vec::new()),
        ContextKey::new(0, &taller.stack, Vec::new())
    );
    let shifted =
        ExprId::operation(0x1c, &[ExprId::constant(U256::from(16)), input], limits()).unwrap();
    assert_ne!(
        producer
            .resolve(&state(0, Some(shifted)), &mut owner)
            .unwrap(),
        Some(resolved.clone())
    );
    let other = ExprId::input(0, Symbol::CalldataWord(U256::from(32)));
    assert_ne!(
        producer
            .resolve(&state(0, Some(other)), &mut owner)
            .unwrap(),
        Some(resolved)
    );
    assert_eq!(producer.resolve(&state(0, None), &mut owner).unwrap(), None);
}
