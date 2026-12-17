use super::*;

const W: DaemonId = DaemonId::from_bytes([1; 32]);
const ROOT: SeatId = SeatId(OpId::from_bytes([1; 16]));
const PARENT: SeatId = SeatId(OpId::from_bytes([2; 16]));
const LEAF: SeatId = SeatId(OpId::from_bytes([3; 16]));
const SIBLING: SeatId = SeatId(OpId::from_bytes([4; 16]));

fn tree() -> BudgetTree {
    let mut tree = BudgetTree::default();
    for (seat, parent, cap) in [
        (ROOT, None, 100),
        (PARENT, Some(ROOT), 75),
        (LEAF, Some(PARENT), 60),
        (SIBLING, Some(ROOT), 60),
    ] {
        tree.add_seat(seat, parent, W, units(cap)).unwrap();
    }
    tree
}

fn units(n: u64) -> Envelope {
    Envelope {
        requests: n,
        tool_calls: n,
        runtime_quanta: n,
        currency_micros: n,
    }
}

#[test]
fn child_budget_moves_from_parent_credit_without_growing_ancestors() {
    let mut tree = BudgetTree::default();
    tree.add_seat(ROOT, None, W, units(5)).unwrap();
    tree.add_seat(PARENT, Some(ROOT), W, units(5)).unwrap();
    tree.reserve(credit(1), PARENT, ROOT, units(5), None)
        .unwrap();
    let child = SeatId(OpId::from_bytes([9; 16]));
    let (moved, remaining, executor) = tree
        .move_credit_to_child(credit(1), credit(2), child, PARENT, W, units(2))
        .unwrap();
    assert_eq!(moved.amount, units(2));
    assert_eq!(remaining, units(3));
    assert_eq!(executor, W);
    assert_eq!(tree.balance(ROOT).unwrap().children, units(5));
    assert_eq!(tree.balance(PARENT).unwrap().unused, units(0));
    let other = SeatId(OpId::from_bytes([10; 16]));
    assert!(
        tree.move_credit_to_child(credit(1), credit(3), other, PARENT, W, units(4))
            .is_err(),
        "a child cannot take more than the parent's remaining credit"
    );
    assert!(
        tree.reserve(credit(4), PARENT, ROOT, units(3), None)
            .is_err(),
        "the ancestor cap did not grow"
    );
}

fn credit(n: u128) -> CreditId {
    CreditId(OpId::from_bytes(n.to_be_bytes()))
}

fn checkpoint(seq: u64, settled: u64) -> UsageCheckpoint {
    UsageCheckpoint {
        sequence: seq,
        debited: units(settled),
        settled: units(settled),
        unknown: Envelope::ZERO,
    }
}

#[test]
fn shuffled_and_duplicate_checkpoints_do_not_rebill_a_subtree() {
    let mut tree = tree();
    let id = credit(1);
    tree.reserve(id, LEAF, PARENT, units(8), None).unwrap();
    for (sequence, used) in [(2, 4), (1, 2), (2, 4), (3, 5), (1, 2)] {
        tree.checkpoint(W, id, checkpoint(sequence, used), false)
            .unwrap();
    }
    assert!(tree.checkpoint(W, id, checkpoint(3, 1), false).is_err());
    assert!(
        tree.checkpoint(DaemonId::from_bytes([0; 32]), id, checkpoint(4, 8), false)
            .is_err()
    );
    assert_eq!(tree.balance(ROOT).unwrap().settled, units(5));
    assert_eq!(tree.balance(PARENT).unwrap().settled, units(5));
    assert_eq!(tree.balance(ROOT).unwrap().held, units(3));
}

#[test]
fn lowering_a_cap_stops_topups_without_freeing_a_hold() {
    let mut tree = tree();
    let id = credit(1);
    tree.reserve(id, LEAF, PARENT, units(30), None).unwrap();
    tree.set_cap(PARENT, units(20)).unwrap();
    assert!(
        tree.reserve(credit(2), LEAF, PARENT, units(1), None)
            .is_err()
    );
    assert_eq!(tree.balance(ROOT).unwrap().held, units(30));
    tree.checkpoint(W, id, checkpoint(1, 10), true).unwrap();
    tree.reserve(credit(2), LEAF, PARENT, units(10), None)
        .unwrap();
    assert!(
        tree.reserve(credit(3), PARENT, ROOT, units(1), None)
            .is_err()
    );
}

#[test]
fn parent_can_fund_more_than_the_blocked_effect_without_exceeding_its_cap() {
    let mut tree = tree();
    let request = OpId::from_bytes([7; 16]);
    tree.request(W, LEAF, request, units(2)).unwrap();
    assert!(
        tree.reserve(credit(1), LEAF, PARENT, units(1), Some(request))
            .is_err()
    );
    assert!(
        tree.reserve(credit(1), LEAF, PARENT, units(61), Some(request))
            .is_err()
    );
    let grant = tree
        .reserve(credit(1), LEAF, PARENT, units(5), Some(request))
        .unwrap();
    assert_eq!(grant.amount, units(5));
    assert_eq!(tree.balance(PARENT).unwrap().unused, units(70));
    assert!(
        tree.reserve(credit(2), LEAF, PARENT, units(5), Some(request))
            .is_err()
    );
}

#[test]
fn random_interleavings_conserve_every_ancestor_envelope() {
    let seats = [(PARENT, ROOT), (LEAF, PARENT), (SIBLING, ROOT)];
    for seed in 0_u64..48 {
        let mut tree = tree();
        let mut rng = seed;
        let mut random = |limit: usize| {
            rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (rng >> 32) as usize % limit
        };
        let mut live = Vec::<(CreditId, u64, u64, u64)>::new();
        for i in 1..500 {
            if live.is_empty() || random(3) == 0 {
                let (seat, parent) = seats[random(seats.len())];
                let amount = 1 + random(10) as u64;
                let id = credit(i);
                if tree.reserve(id, seat, parent, units(amount), None).is_ok() {
                    live.push((id, amount, 0, 0));
                    assert!(tree.reserve(id, seat, parent, units(amount), None).is_err());
                }
            } else {
                let idx = random(live.len());
                let (id, amount, used, sequence) = &mut live[idx];
                *sequence += 1;
                let seal = random(4) == 0;
                if !seal && *used < *amount {
                    *used += 1;
                }
                let cp = checkpoint(*sequence, *used);
                tree.checkpoint(W, *id, cp, seal).unwrap();
                tree.checkpoint(W, *id, cp, seal).unwrap();
                if seal {
                    live.swap_remove(idx);
                }
            }
            for (seat, limit) in [(ROOT, 100), (PARENT, 75), (LEAF, 60), (SIBLING, 60)] {
                let b = tree.balance(seat).unwrap();
                let exposure = b.own.checked_add(b.children).unwrap();
                assert_eq!(Some(units(limit)), exposure.checked_add(b.unused));
                assert_eq!(
                    Some(exposure),
                    b.held
                        .checked_add(b.settled)
                        .unwrap()
                        .checked_add(b.unknown)
                );
            }
            let all_own = [PARENT, LEAF, SIBLING]
                .into_iter()
                .fold(Envelope::ZERO, |sum, seat| {
                    sum.checked_add(tree.balance(seat).unwrap().own).unwrap()
                });
            assert_eq!(tree.balance(ROOT).unwrap().children, all_own);
        }
    }
}
