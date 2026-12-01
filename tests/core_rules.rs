//! Exhaustive keyboard snapping rule tests ported from UbuntuWindowSnapping's
//! `tests/rules.test.js`, plus additional invariants from `RULES.md`.

use windows_window_snapping::core::engine::{
    rectangle, step, Direction, Horizontal, Layout, StepResult, Vertical, FULL,
};
use windows_window_snapping::core::geometry::Rect;

fn entry_half(direction: Direction) -> Layout {
    Layout::half(direction.opposite())
}

fn sequence<F>(keys: &[Direction], mut has_neighbor: F) -> Vec<StepResult>
where
    F: FnMut(Direction) -> bool,
{
    let mut state = FULL;
    let mut results = Vec::with_capacity(keys.len());
    for &key in keys {
        let result = step(state, key, has_neighbor(key));
        state = result.layout;
        results.push(result);
    }
    results
}

#[test]
fn first_press_halves_crossings_and_outer_boundaries() {
    for d in Direction::ALL {
        let expected = Layout::half(d);

        // First press starts at half.
        assert_eq!(
            sequence(&[d], |_| false)[0],
            StepResult {
                layout: expected,
                cross: None
            },
            "{d:?} starts at half"
        );

        // Second press with neighbor crosses and arrives on entry half.
        assert_eq!(
            sequence(&[d, d], |_| true)[1],
            StepResult {
                layout: entry_half(d),
                cross: Some(d)
            },
            "{d:?} crossing arrives on entry half"
        );

        // Third press passes through local full without crossing.
        assert_eq!(
            sequence(&[d, d, d], |_| true)[2],
            StepResult {
                layout: FULL,
                cross: None
            },
            "{d:?} after entry half passes through local full"
        );

        // Fourth press chooses outward half without another crossing.
        assert_eq!(
            sequence(&[d, d, d, d], |_| true)[3],
            StepResult {
                layout: expected,
                cross: None
            },
            "{d:?} next chooses outward half without another crossing"
        );

        // Outer boundary (no neighbor): Up maximizes locally; others keep half.
        let boundary = sequence(&[d, d], |_| false)[1];
        assert_eq!(boundary.cross, None);
        assert_eq!(
            boundary.layout,
            if d == Direction::Up { FULL } else { expected },
            "{d:?} outer boundary"
        );
    }
}

#[test]
fn quarters_in_both_orders_and_expansion_before_crossing() {
    for (dir_x, h) in [
        (Direction::Left, Horizontal::Left),
        (Direction::Right, Horizontal::Right),
    ] {
        for (dir_y, v) in [
            (Direction::Up, Vertical::Up),
            (Direction::Down, Vertical::Down),
        ] {
            let quarter = Layout::new(Some(h), Some(v));

            assert_eq!(
                sequence(&[dir_x, dir_y], |_| false)[1].layout,
                quarter,
                "{dir_x:?},{dir_y:?} quarter"
            );
            assert_eq!(
                sequence(&[dir_y, dir_x], |_| false)[1].layout,
                quarter,
                "{dir_y:?},{dir_x:?} quarter"
            );

            for d in [dir_x, dir_y] {
                let half = Layout::half(d);

                // Quarter expands before crossing when neighbor exists.
                assert_eq!(
                    step(quarter, d, true),
                    StepResult {
                        layout: half,
                        cross: None
                    },
                    "quarter {h:?}/{v:?} expands before {d:?} crossing"
                );

                // Quarter also expands even when NO neighbor exists.
                assert_eq!(
                    step(quarter, d, false),
                    StepResult {
                        layout: half,
                        cross: None
                    },
                    "quarter {h:?}/{v:?} expands at {d:?} boundary"
                );

                // Expanded half then crosses when neighbor exists.
                assert_eq!(
                    step(half, d, true),
                    StepResult {
                        layout: entry_half(d),
                        cross: Some(d)
                    },
                    "expanded half then crosses {d:?}"
                );

                // Expanded half at outer boundary: Up maximizes, others stay.
                assert_eq!(
                    step(half, d, false),
                    StepResult {
                        layout: if d == Direction::Up { FULL } else { half },
                        cross: None
                    },
                    "expanded half {d:?} boundary"
                );
            }
        }
    }
}

#[test]
fn entry_half_tracked_for_perpendicular_quarter_snapping() {
    let crossing = sequence(&[Direction::Left, Direction::Left, Direction::Down], |d| {
        d == Direction::Left
    });
    assert_eq!(
        crossing[2],
        StepResult {
            layout: Layout::new(Some(Horizontal::Right), Some(Vertical::Down)),
            cross: None,
        }
    );
}

#[test]
fn opposite_half_passes_through_full_without_crossing() {
    assert_eq!(
        sequence(&[Direction::Left, Direction::Right], |_| false)[1].layout,
        FULL
    );
    assert_eq!(
        sequence(&[Direction::Up, Direction::Down], |_| false)[1].layout,
        FULL
    );

    for (first, opposite) in [
        (Direction::Left, Direction::Right),
        (Direction::Right, Direction::Left),
        (Direction::Up, Direction::Down),
        (Direction::Down, Direction::Up),
    ] {
        for neighbors in [false, true] {
            let results = sequence(&[first, opposite, opposite], |_| neighbors);
            let opp_half = Layout::half(opposite);
            assert_eq!(
                results[1],
                StepResult {
                    layout: FULL,
                    cross: None
                },
                "{first:?} -> {opposite:?} first goes full, neighbor={neighbors}"
            );
            assert_eq!(
                results[2],
                StepResult {
                    layout: opp_half,
                    cross: None
                },
                "{first:?} -> {opposite:?} -> {opposite:?} then half, neighbor={neighbors}"
            );
        }
    }
}

#[test]
fn opposite_arrow_from_quarter_removes_only_reversed_axis() {
    assert_eq!(
        sequence(&[Direction::Up, Direction::Left, Direction::Right], |_| {
            false
        })[2]
            .layout,
        Layout::new(None, Some(Vertical::Up))
    );

    for (dir_x, h) in [
        (Direction::Left, Horizontal::Left),
        (Direction::Right, Horizontal::Right),
    ] {
        for (dir_y, v) in [
            (Direction::Up, Vertical::Up),
            (Direction::Down, Vertical::Down),
        ] {
            let quarter = Layout::new(Some(h), Some(v));
            for occupied in [dir_x, dir_y] {
                let opposite = occupied.opposite();
                let expected_half = if occupied.is_horizontal() {
                    Layout::new(None, Some(v))
                } else {
                    Layout::new(Some(h), None)
                };
                let expected_dest = if occupied.is_horizontal() {
                    Layout::new(Some(h.opposite()), Some(v))
                } else {
                    Layout::new(Some(h), Some(v.opposite()))
                };

                for neighbors in [false, true] {
                    let first = step(quarter, opposite, neighbors);
                    assert_eq!(
                        first,
                        StepResult {
                            layout: expected_half,
                            cross: None
                        },
                        "{h:?}/{v:?} -> {opposite:?} removes only reversed split, neighbor={neighbors}"
                    );
                    assert_eq!(
                        step(first.layout, opposite, neighbors),
                        StepResult {
                            layout: expected_dest,
                            cross: None
                        },
                        "{h:?}/{v:?} -> {opposite:?} twice reaches opposite quarter, neighbor={neighbors}"
                    );
                }
            }
        }
    }
}

#[test]
fn cannot_cross_on_first_press() {
    for d in Direction::ALL {
        assert_eq!(step(FULL, d, false), step(FULL, d, true));
        assert_eq!(step(FULL, d, true).cross, None);
    }
}

#[test]
fn rectangle_splitting_odd_dimensions_and_negative_coords() {
    let area = Rect::new(-1920, 24, 1919, 1055);
    let left = rectangle(Layout::half(Direction::Left), area);
    let right = rectangle(Layout::half(Direction::Right), area);
    let top = rectangle(Layout::half(Direction::Up), area);
    let bottom = rectangle(Layout::half(Direction::Down), area);

    assert_eq!(left.width + right.width, area.width);
    assert_eq!(left.right(), right.left());
    assert_eq!(right.right(), area.right());

    assert_eq!(top.height + bottom.height, area.height);
    assert_eq!(top.bottom(), bottom.top());
    assert_eq!(bottom.bottom(), area.bottom());

    assert_eq!(rectangle(FULL, area), area);
}

#[test]
fn repeated_down_never_minimizes() {
    let mut bottom = Layout::half(Direction::Down);
    for _ in 0..20 {
        let res = step(bottom, Direction::Down, false);
        assert_eq!(res.cross, None);
        bottom = res.layout;
    }
    assert_eq!(bottom, Layout::half(Direction::Down));
}

#[test]
fn rules_md_named_multi_step_examples() {
    // Up, Left, Left, Left: top half, top-left quarter, left half, right half of left monitor
    let seq1 = sequence(
        &[
            Direction::Up,
            Direction::Left,
            Direction::Left,
            Direction::Left,
        ],
        |d| d == Direction::Left,
    );
    assert_eq!(seq1[0].layout, Layout::half(Direction::Up));
    assert_eq!(
        seq1[1].layout,
        Layout::new(Some(Horizontal::Left), Some(Vertical::Up))
    );
    assert_eq!(
        seq1[2],
        StepResult {
            layout: Layout::half(Direction::Left),
            cross: None
        }
    );
    assert_eq!(
        seq1[3],
        StepResult {
            layout: Layout::half(Direction::Right),
            cross: Some(Direction::Left)
        }
    );

    // Left, Down, Down, Down: left half, bottom-left quarter, bottom half, top half of lower monitor
    let seq2 = sequence(
        &[
            Direction::Left,
            Direction::Down,
            Direction::Down,
            Direction::Down,
        ],
        |d| d == Direction::Down,
    );
    assert_eq!(seq2[0].layout, Layout::half(Direction::Left));
    assert_eq!(
        seq2[1].layout,
        Layout::new(Some(Horizontal::Left), Some(Vertical::Down))
    );
    assert_eq!(
        seq2[2],
        StepResult {
            layout: Layout::half(Direction::Down),
            cross: None
        }
    );
    assert_eq!(
        seq2[3],
        StepResult {
            layout: Layout::half(Direction::Up),
            cross: Some(Direction::Down)
        }
    );
}
