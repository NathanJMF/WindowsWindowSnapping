//! Pure keyboard snapping state machine.
//!
//! Exact port of UbuntuWindowSnapping's `engine.js`. No Win32 or mouse logic belongs here.

use serde::{Deserialize, Serialize};

use crate::core::geometry::Rect;

/// Cardinal direction corresponding to `Win+Arrow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub const ALL: [Direction; 4] = [
        Direction::Left,
        Direction::Right,
        Direction::Up,
        Direction::Down,
    ];

    pub const fn opposite(self) -> Direction {
        match self {
            Direction::Left => Direction::Right,
            Direction::Right => Direction::Left,
            Direction::Up => Direction::Down,
            Direction::Down => Direction::Up,
        }
    }

    pub const fn is_horizontal(self) -> bool {
        matches!(self, Direction::Left | Direction::Right)
    }

    pub const fn is_vertical(self) -> bool {
        matches!(self, Direction::Up | Direction::Down)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Direction::Left => "left",
            Direction::Right => "right",
            Direction::Up => "up",
            Direction::Down => "down",
        }
    }
}

/// Horizontal split half.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Horizontal {
    Left,
    Right,
}

impl Horizontal {
    pub const fn opposite(self) -> Horizontal {
        match self {
            Horizontal::Left => Horizontal::Right,
            Horizontal::Right => Horizontal::Left,
        }
    }
}

/// Vertical split half.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vertical {
    Up,
    Down,
}

impl Vertical {
    pub const fn opposite(self) -> Vertical {
        match self {
            Vertical::Up => Vertical::Down,
            Vertical::Down => Vertical::Up,
        }
    }
}

/// Tracked snap layout on a single monitor (`FULL`, half, or quarter).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Layout {
    pub x: Option<Horizontal>,
    pub y: Option<Vertical>,
}

/// Full work area (maximized within the monitor's usable work area).
pub const FULL: Layout = Layout { x: None, y: None };

impl Layout {
    pub const fn new(x: Option<Horizontal>, y: Option<Vertical>) -> Self {
        Self { x, y }
    }

    pub const fn is_full(self) -> bool {
        self.x.is_none() && self.y.is_none()
    }

    pub const fn is_half(self) -> bool {
        self.x.is_some() ^ self.y.is_some()
    }

    pub const fn is_quarter(self) -> bool {
        self.x.is_some() && self.y.is_some()
    }

    pub const fn half(direction: Direction) -> Self {
        match direction {
            Direction::Left => Layout {
                x: Some(Horizontal::Left),
                y: None,
            },
            Direction::Right => Layout {
                x: Some(Horizontal::Right),
                y: None,
            },
            Direction::Up => Layout {
                x: None,
                y: Some(Vertical::Up),
            },
            Direction::Down => Layout {
                x: None,
                y: Some(Vertical::Down),
            },
        }
    }
}

/// Output of a single keyboard arrow transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepResult {
    pub layout: Layout,
    pub cross: Option<Direction>,
}

/// Advance `layout` by one `Win+Arrow` press given whether a physically adjacent
/// monitor exists in `direction`.
pub fn step(layout: Layout, direction: Direction, has_neighbor: bool) -> StepResult {
    match direction {
        Direction::Left | Direction::Right => {
            let dir_h = match direction {
                Direction::Left => Horizontal::Left,
                Direction::Right => Horizontal::Right,
                _ => unreachable!(),
            };
            if layout.x == Some(dir_h) {
                // A quarter must expand to the requested full side before crossing.
                // This step applies even when no neighboring monitor exists.
                if layout.y.is_some() {
                    return StepResult {
                        layout: Layout {
                            x: layout.x,
                            y: None,
                        },
                        cross: None,
                    };
                }
                if has_neighbor {
                    return StepResult {
                        layout: Layout {
                            x: Some(dir_h.opposite()),
                            y: None,
                        },
                        cross: Some(direction),
                    };
                }
                return StepResult {
                    layout,
                    cross: None,
                };
            }
            // An opposite arrow removes its existing split first. A quarter becomes
            // a half; a half becomes full. The next press adds the opposite split.
            if layout.x.is_some() {
                return StepResult {
                    layout: Layout {
                        x: None,
                        y: layout.y,
                    },
                    cross: None,
                };
            }
            StepResult {
                layout: Layout {
                    x: Some(dir_h),
                    y: layout.y,
                },
                cross: None,
            }
        }
        Direction::Up | Direction::Down => {
            let dir_v = match direction {
                Direction::Up => Vertical::Up,
                Direction::Down => Vertical::Down,
                _ => unreachable!(),
            };
            if layout.y == Some(dir_v) {
                // Quarter expands to full vertical half before crossing or outer-edge action.
                if layout.x.is_some() {
                    return StepResult {
                        layout: Layout {
                            x: None,
                            y: layout.y,
                        },
                        cross: None,
                    };
                }
                if has_neighbor {
                    return StepResult {
                        layout: Layout {
                            x: None,
                            y: Some(dir_v.opposite()),
                        },
                        cross: Some(direction),
                    };
                }
                if direction == Direction::Up {
                    return StepResult {
                        layout: FULL,
                        cross: None,
                    };
                }
                return StepResult {
                    layout,
                    cross: None,
                };
            }
            if layout.y.is_some() {
                return StepResult {
                    layout: Layout {
                        x: layout.x,
                        y: None,
                    },
                    cross: None,
                };
            }
            StepResult {
                layout: Layout {
                    x: layout.x,
                    y: Some(dir_v),
                },
                cross: None,
            }
        }
    }
}

/// Convert a `Layout` within a monitor's usable work `area` into pixel bounds.
///
/// Odd dimensions split seamlessly with zero gap or overlap (`left + right == width`,
/// `top + bottom == height`).
pub fn rectangle(layout: Layout, area: Rect) -> Rect {
    let x_half = area.width.div_euclid(2);
    let y_half = area.height.div_euclid(2);
    Rect {
        x: area.x
            + match layout.x {
                Some(Horizontal::Right) => x_half,
                _ => 0,
            },
        y: area.y
            + match layout.y {
                Some(Vertical::Down) => y_half,
                _ => 0,
            },
        width: match layout.x {
            Some(Horizontal::Right) => area.width - x_half,
            Some(Horizontal::Left) => x_half,
            None => area.width,
        },
        height: match layout.y {
            Some(Vertical::Down) => area.height - y_half,
            Some(Vertical::Up) => y_half,
            None => area.height,
        },
    }
}
