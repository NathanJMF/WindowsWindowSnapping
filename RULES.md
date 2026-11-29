# Windows Window Snapping rules

Behaviour specification for keyboard and mouse window snapping (`wws`).

## Scope

Keyboard shortcuts replace `Win` + the four arrow keys (`Win+Left`, `Win+Right`, `Win+Up`, `Win+Down`). `Win+Shift+Arrow` keeps Windows' built-in monitor-movement behaviour. Windows' built-in Aero Snap, Snap Assist flyouts, and Snap Layouts drop-down bar are disabled cleanly while `wws` runs and restored on exit.

"Full screen" in these rules means maximized within the monitor's usable work area, keeping the taskbar and docked appbars visible. It does not mean immersive fullscreen (F11).

## First arrow press

A fresh sequence starts when the window has no tracked keyboard position, or after manually moving, resizing, or mouse-snapping a window. A monitor crossing retains its destination entry-half position as tracked state.

| Keys | Result |
| --- | --- |
| Win+Up | Top half |
| Win+Down | Bottom half |
| Win+Left | Left half |
| Win+Right | Right half |

Each window has its own sequence. Switching focus to another window does not erase the first window's position. No shortcut in `wws` minimizes a window.

## Quarter snapping

Perpendicular directions combine, in either order:

| Two arrows, with Win held for each | Result |
| --- | --- |
| Up then Left, or Left then Up | Top-left quarter |
| Up then Right, or Right then Up | Top-right quarter |
| Down then Left, or Left then Down | Bottom-left quarter |
| Down then Right, or Right then Down | Bottom-right quarter |

From a half, pressing the opposite direction first maximizes on the current monitor. Another press then selects the opposite half. This never crosses monitors during the full-size intermediate step:

- Left half → Right → full → Right → right half.
- Right half → Left → full → Left → left half.
- Top half → Down → full → Down → bottom half.
- Bottom half → Up → full → Up → top half.

From a quarter, an opposite arrow first removes that axis's split, keeping the other axis. Another press then adds the opposite split. No monitor crossing happens during these intermediate steps:

- Bottom-right → Up → right half → Up → top-right.
- Top-right → Down → right half → Down → bottom-right.
- Bottom-left → Up → left half → Up → top-left.
- Top-left → Down → left half → Down → bottom-left.
- Bottom-right → Left → bottom half → Left → bottom-left.
- Bottom-left → Right → bottom half → Right → bottom-right.
- Top-right → Left → top half → Left → top-left.
- Top-left → Right → top half → Right → top-right.

## Repeated direction and monitor movement

A window must occupy the full half along the requested edge before it can cross monitors. From a quarter, pressing toward an occupied edge first removes the perpendicular split: bottom-right + Right becomes right half; bottom-right + Down becomes bottom half. This expansion happens whether or not there is a neighboring monitor. Only the next press from that half looks for a physically adjacent monitor in that direction. Virtual desktop monitor geometry determines adjacency; no numbered-monitor assumption is made.

If a monitor is present, move the window there and take the half nearest the monitor it came from:

| Crossing direction | Arrival on destination |
| --- | --- |
| Right | Left half |
| Left | Right half |
| Down | Top half |
| Up | Bottom half |

Keep that entry half as the tracked position. Subsequent keys follow the same intermediate rules as any other half. For example, crossing Right lands left; another Right first goes full on that monitor, then another Right takes its right half. A perpendicular key immediately forms the corresponding quarter from the entry half.

Examples:

- Left, Left: left half, then right half of the monitor to the left.
- Right, Right: right half, then left half of the monitor to the right.
- Down, Down: bottom half, then top half of the monitor below.
- Up, Up: top half, then bottom half of the monitor above.
- Up, Left, Left, Left: top half, top-left quarter, left half, then right half of the monitor to the left.
- Left, Down, Down, Down: left half, bottom-left quarter, bottom half, then top half of the monitor below.
- Left, Left, Down: left half, right half of the left monitor, then bottom-right quarter there.

Quarters always expand to a half first; only halves cross. Crossing never wraps from an outermost monitor to the other end of the layout.

## No monitor in that direction

| Repeated direction | Result at outer boundary |
| --- | --- |
| Left | Keep current left half (a left quarter first expands to left half) |
| Right | Keep current right half (a right quarter first expands to right half) |
| Down | Keep current bottom half (a bottom quarter first expands to bottom half); never minimize |
| Up | From top half, maximize on the current monitor (a top quarter first expands to top half) |

Thus Up twice maximizes locally if there is no monitor above. If a monitor is above, it arrives in that monitor's bottom half instead.

## Mouse window snapping (Ubuntu style)

Dragging a resizable window to the edges or corners of a monitor work area previews and snaps to full, all four halves, or all four quarters:

| Cursor target | Result |
| --- | --- |
| Top edge (middle, quick release) | Full (maximize within work area) |
| Top edge (middle, hover ~550 ms) | Top half (preview smoothly shifts from Full to Top half, matching Ubuntu Tiling Assistant) |
| Left edge (middle) | Left half |
| Right edge (middle) | Right half |
| Bottom edge (middle) | Bottom half |
| Top-left corner | Top-left quarter |
| Top-right corner | Top-right quarter |
| Bottom-left corner | Bottom-left quarter |
| Bottom-right corner | Bottom-right quarter |
| Interior | No snap |

Mouse snapping behaviour:

- Shared edges between adjacent monitors use a tighter activation margin and a short dwell threshold so dragging a window casually across monitors does not false-trigger a snap.
- Dragging a cursor onto a taskbar strip adjacent to the work area still activates that edge or corner.
- Dragging an already-snapped window beyond the drag-out threshold restores its pre-snap `untiled_rect`, horizontally anchored proportionally under the cursor and preserving vertical titlebar grab offset.
- A mouse-snapped window starts a fresh keyboard sequence on the next `Win+Arrow`; its first arrow selects a half rather than inferring prior keyboard history.

## Practical behaviour

- Use each monitor's usable work area so taskbars and docked appbars are respected, including mixed resolutions, mixed Per-Monitor V2 DPI scaling, and negative virtual desktop coordinates.
- Compensate for Windows 11's invisible resize borders (`DWMWA_EXTENDED_FRAME_BOUNDS`) so visible window edges align flush with work-area boundaries and adjacent snapped windows.
- Application minimum sizes can prevent an exact half or quarter; oversized windows grow from their slot toward the centre of the monitor work area.
- A held key does not rapidly cycle screens; release and press again for another step.
- Rapid presses while an animation is running interrupt and fold up to 3 queued presses into a smooth continuation from the current visual frame.
- Animations respect Windows' client-area animation preference (`SPI_GETCLIENTAREAANIMATION`) and can be disabled with `--no-animate`.
