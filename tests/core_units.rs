//! Unit tests for pure core modules: handover, follow-up learning, layer layout,
//! eased animation path, minimum-size framing, monitor adjacency, 9-zone mouse
//! snapping, and structured trace formatting.

use serde_json::json;

use windows_window_snapping::core::engine::{Direction, Horizontal, Layout, Vertical, FULL};
use windows_window_snapping::core::follow_up::{
    follow_up_delay, learn_follow_up, FollowUpStore, FOLLOW_SAMPLES,
};
use windows_window_snapping::core::geometry::{
    grown_frame, interpolate_rect, same_frame, same_size, travel_duration, zoom_for, Anchor,
    EasedPath, Rect, Size, MIN_ZOOM,
};
use windows_window_snapping::core::handover::{
    Handover, HandoverInput, FADE_MS, FOLLOW_CAP_MS, FOLLOW_QUIET_MS, MIN_FADE_MS, QUIET_MS,
};
use windows_window_snapping::core::layers::{
    content_anchor, revealed_window_layout, snapshot_layout,
};
use windows_window_snapping::core::monitor::{
    find_neighbor, monitor_containing_point, monitor_for_rect, MonitorRect,
};
use windows_window_snapping::core::mouse_zones::{
    exceeded_drag_threshold, hit_test_zone, restore_rect_under_cursor, SnapZone, ZoneConfig,
    ZoneDwellTracker,
};
use windows_window_snapping::core::trace::{format_log_line, Timer, Tracer};

fn ms(n: f64) -> i64 {
    (n * 1000.0).round() as i64
}

fn start_of(handover: &mut Handover, sized_at: Option<f64>, draws_at: &[f64]) -> Option<f64> {
    let mut elapsed = 0.0;
    while elapsed <= handover.duration {
        let now = ms(elapsed);
        let sized = sized_at.is_some_and(|s| elapsed >= s);
        let mut last = 0.0f64;
        if let Some(s) = sized_at {
            if s <= elapsed {
                last = last.max(s);
            }
        }
        for &d in draws_at {
            if d <= elapsed {
                last = last.max(d);
            }
        }
        let fade = handover.update(HandoverInput {
            elapsed,
            now_us: now,
            sized,
            last_damage_us: ms(last),
        });
        if fade.is_some() {
            return Some(elapsed);
        }
        elapsed += 2.0;
    }
    None
}

// --- Handover tests (ported from uws/tests/units.test.js) ---

#[test]
fn handover_quiet_and_fade_timing() {
    let mut h = Handover::new(100.0, 0.0);
    assert_eq!(start_of(&mut h, Some(20.0), &[]), Some(20.0 + QUIET_MS));
    assert_eq!(h.fade_ms, FADE_MS.min(0.9 * 100.0 - 44.0));
    assert_eq!(h.progress(44.0), Some(0.0));
    assert_eq!(h.progress(44.0 + h.fade_ms), Some(1.0));
}

#[test]
fn handover_later_draw_restarts_quiet_period() {
    let mut h = Handover::new(200.0, 0.0);
    assert_eq!(
        start_of(&mut h, Some(20.0), &[30.0]),
        Some(30.0 + QUIET_MS)
    );
}

#[test]
fn handover_fallback_without_draws() {
    let mut h = Handover::new(100.0, 0.0);
    assert_eq!(start_of(&mut h, None, &[]), Some(60.0));
    assert_eq!(h.fade_ms, MIN_FADE_MS.max(FADE_MS.min(90.0 - 60.0)));
    assert_eq!(h.remaining(80.0), h.fade_ms - 20.0);
    assert_eq!(Handover::new(100.0, 0.0).remaining(100.0), MIN_FADE_MS);
}

#[test]
fn handover_learned_follow_up_and_cap() {
    let mut h = Handover::new(200.0, 45.0);
    assert_eq!(
        start_of(&mut h, Some(21.0), &[66.0]),
        Some(21.0 + 45.0 + FOLLOW_QUIET_MS)
    );
    assert_eq!(Handover::new(100.0, 45.0).ready_limit, 0.75);
    assert_eq!(
        start_of(&mut Handover::new(100.0, 45.0), None, &[]),
        Some(76.0)
    );

    let mut capped = Handover::new(300.0, 70.0);
    assert_eq!(
        start_of(&mut capped, Some(20.0), &[]),
        Some(20.0 + FOLLOW_CAP_MS + FOLLOW_QUIET_MS)
    );
    assert!(!Handover::new(100.0, 5.0).follows);
}

#[test]
fn handover_reset_sized_on_reaim() {
    let mut h = Handover::new(200.0, 0.0);
    h.update(HandoverInput {
        elapsed: 10.0,
        now_us: ms(10.0),
        sized: true,
        last_damage_us: ms(10.0),
    });
    h.reset_sized();
    assert_eq!(h.sized_at, None);
    h.update(HandoverInput {
        elapsed: 30.0,
        now_us: ms(30.0),
        sized: true,
        last_damage_us: ms(30.0),
    });
    assert_eq!(h.sized_at, Some(ms(30.0)));
}

// --- Follow-up learning tests ---

#[test]
fn follow_up_delay_and_learning() {
    assert_eq!(
        follow_up_delay(ms(0.0), &[ms(0.5), ms(43.0), ms(44.0), ms(45.0)], true),
        Some(43.0)
    );
    assert_eq!(
        follow_up_delay(ms(0.0), &[ms(20.0), ms(50.0)], true),
        Some(50.0)
    );
    assert_eq!(follow_up_delay(ms(0.0), &[ms(90.0)], true), Some(0.0));
    assert_eq!(follow_up_delay(ms(0.0), &[], true), Some(0.0));
    assert_eq!(follow_up_delay(ms(0.0), &[], false), None);

    let mut samples = Vec::new();
    for d in [44.0, 43.0, 45.0, 44.0, 42.0, 46.0] {
        learn_follow_up(&mut samples, d);
    }
    assert!(learn_follow_up(&mut samples, 0.0) >= 44.0);
    assert!(learn_follow_up(&mut samples, 76.0) <= 46.0);
    for _ in 0..20 {
        learn_follow_up(&mut samples, 10.0);
    }
    assert_eq!(samples.len(), FOLLOW_SAMPLES);
    assert_eq!(learn_follow_up(&mut samples, 10.0), 10.0);

    let mut store = FollowUpStore::new();
    assert_eq!(store.learned("chrome"), 0.0);
    assert_eq!(store.record("chrome", 45.0), 45.0);
    assert_eq!(store.learned("chrome"), 45.0);
    store.remove("chrome");
    assert_eq!(store.learned("chrome"), 0.0);
}

// --- Layers tests ---

#[test]
fn layer_anchor_snapshot_and_revealed_window_math() {
    let half = Rect::new(0, 0, 500, 800);
    let full = Rect::new(0, 0, 1000, 800);
    assert_eq!(content_anchor(half, full), Anchor::new(0.0, 0.0));
    assert_eq!(
        content_anchor(Rect::new(500, 0, 500, 800), full).x,
        1.0
    );
    assert_eq!(
        content_anchor(half, Rect::new(1500, 0, 500, 800)).x,
        0.0
    );

    let outline = Rect::new(100, 0, 700, 800);
    let crop = snapshot_layout(outline, Size::new(1000, 800), Anchor::new(0.0, 0.0), true);
    assert_eq!(crop.width, 1000.0);
    assert_eq!(crop.x, 100.0);
    assert_eq!(crop.clip.width, 700.0);
    assert_eq!(crop.clip.x, 0.0);

    let right = snapshot_layout(outline, Size::new(1000, 800), Anchor::new(1.0, 0.0), true);
    assert_eq!(right.x + right.width, 800.0);
    assert_eq!(right.clip.x, 300.0);

    let stretched = snapshot_layout(outline, Size::new(500, 800), Anchor::new(0.0, 0.0), true);
    assert_eq!(stretched.width, 700.0);

    let crisp = snapshot_layout(outline, Size::new(500, 800), Anchor::new(0.0, 0.0), false);
    assert_eq!(crisp.width, 500.0);
    assert_eq!(crisp.clip.width, 700.0);

    let live = revealed_window_layout(
        Rect::new(1000, 50, 900, 700),
        (980, 30),
        Rect::new(600, 50, 500, 700),
        Anchor::new(0.0, 0.0),
    );
    assert_eq!(live.translation_x, -400.0);
    assert_eq!(live.translation_y, 0.0);
    assert_eq!(live.clip.x, 600.0 - 980.0 + 400.0);
    assert_eq!(live.clip.width, 500.0);
}

// --- EasedPath, zoom_for, grown_frame, travel_duration ---

#[test]
fn eased_path_per_axis_easing_and_smooth_retarget() {
    let from = Rect::new(0, 0, 200, 1000);
    let to = Rect::new(500, 0, 500, 800);
    let mut path = EasedPath::new(from, to, 100.0);
    assert!(path.grow_x && !path.grow_y && path.growing());

    let early = path.at(25.0);
    let width_done = (early.width - 200) as f64 / 300.0;
    let height_done = (1000 - early.height) as f64 / 200.0;
    assert!(height_done > width_done + 0.2);

    assert!(same_size(path.at(100.0), to, 0));
    assert_eq!(path.at(100.0).x, 500);

    let before = path.at(40.0);
    path.retarget(40.0, Rect::new(500, 0, 700, 800), 40.0);
    let after = path.at(40.0);
    assert_eq!(before.x, after.x);
    assert_eq!(before.width, after.width);
    assert_eq!(path.at(100.0).width, 700);
}

#[test]
fn zoom_for_and_grown_frame_match_reference() {
    let slot = Rect::new(540, 0, 540, 1880);
    assert_eq!(zoom_for(Size::new(540, 1880), slot), None);
    assert_eq!(zoom_for(Size::new(542, 1880), slot), None);

    let z = zoom_for(Size::new(600, 1880), slot).unwrap();
    assert!((z.scale - 0.9).abs() < 1e-9);
    assert_eq!(z.width, 600);
    assert_eq!(z.height, 2089);

    let tall = zoom_for(Size::new(540, 2000), slot).unwrap();
    assert!((tall.scale - 0.94).abs() < 0.001);
    assert_eq!(tall.height, 2000);

    assert_eq!(zoom_for(Size::new(1200, 1880), slot), None);
    assert!(zoom_for(Size::new((540.0 / MIN_ZOOM) as i32, 1880), slot).is_some());

    // grown_frame
    let area = Rect::new(0, 0, 1080, 1880);
    let right = Rect::new(540, 0, 540, 1880);
    let left = Rect::new(0, 0, 540, 1880);
    let bottom = Rect::new(540, 940, 540, 940);
    let min = Size::new(1010, 400);

    assert_eq!(grown_frame(right, area, Size::new(540, 400)), None);
    let r = grown_frame(right, area, min).unwrap();
    assert_eq!(r, Rect::new(70, 0, 1010, 1880));
    let l = grown_frame(left, area, min).unwrap();
    assert_eq!(l.x, 0);
    assert_eq!(l.width, 1010);
    let b = grown_frame(bottom, area, Size::new(540, 1000)).unwrap();
    assert_eq!(b, Rect::new(540, 880, 540, 1000));
    let inner = grown_frame(Rect::new(600, 0, 300, 1880), area, Size::new(500, 400)).unwrap();
    assert_eq!(inner.x, 400);
    let huge = grown_frame(right, area, Size::new(1200, 400)).unwrap();
    assert_eq!(huge.x, 0);
    assert_eq!(huge.width, 1200);
    let offset = Rect::new(2000, 0, 400, 1000);
    let o = grown_frame(Rect::new(2200, 0, 200, 1000), offset, Size::new(300, 100)).unwrap();
    assert_eq!(o.x, 2100);
}

#[test]
fn travel_duration_and_interpolate_helpers() {
    let a = Rect::new(0, 0, 500, 500);
    let b = Rect::new(1000, 0, 500, 500);
    assert_eq!(travel_duration(120.0, a, b), 120);
    assert_eq!(travel_duration(120.0, a, Rect::new(10, 0, 500, 500)), 90); // 0.75 * 120
    assert_eq!(travel_duration(120.0, a, Rect::new(5000, 0, 500, 500)), 162); // 1.35 * 120

    assert_eq!(interpolate_rect(a, b, 0.5), Rect::new(500, 0, 500, 500));
    assert!(same_frame(a, Rect::new(2, -2, 503, 498), 3));
    assert!(!same_frame(a, Rect::new(4, 0, 500, 500), 3));
}

// --- Monitor adjacency tests ---

fn make_mon(id: isize, bounds: Rect, taskbar_h: i32, dpi: u32, primary: bool) -> MonitorRect {
    MonitorRect {
        id,
        bounds,
        work_area: Rect::new(bounds.x, bounds.y, bounds.width, bounds.height - taskbar_h),
        scale_dpi: dpi,
        primary,
    }
}

#[test]
fn monitor_adjacency_negative_coords_mixed_res_and_l_shape() {
    // Layout:
    //              [3: Top (0, -1080, 1920x1080)]
    // [0: Left (-1920, 0, 1920x1080)] [1: Primary (0, 0, 2560x1440)] [2: Right (2560, 180, 1920x1080)]
    let monitors = vec![
        make_mon(10, Rect::new(-1920, 0, 1920, 1080), 48, 96, false),
        make_mon(20, Rect::new(0, 0, 2560, 1440), 48, 144, true),
        make_mon(30, Rect::new(2560, 180, 1920, 1080), 48, 96, false),
        make_mon(40, Rect::new(0, -1080, 1920, 1080), 48, 96, false),
    ];

    // Primary -> Left, Right, Up, Down
    assert_eq!(find_neighbor(&monitors, 1, Direction::Left), Some(0));
    assert_eq!(find_neighbor(&monitors, 1, Direction::Right), Some(2));
    assert_eq!(find_neighbor(&monitors, 1, Direction::Up), Some(3));
    assert_eq!(find_neighbor(&monitors, 1, Direction::Down), None);

    // Outermost edges never wrap
    assert_eq!(find_neighbor(&monitors, 0, Direction::Left), None);
    assert_eq!(find_neighbor(&monitors, 2, Direction::Right), None);
    assert_eq!(find_neighbor(&monitors, 3, Direction::Up), None);

    // L-shape: Top (0,-1080..1920,0) has NO vertical overlap with Left (-1920,0..0,1080)
    assert_eq!(find_neighbor(&monitors, 3, Direction::Left), None);
    assert_eq!(find_neighbor(&monitors, 3, Direction::Down), Some(1));

    // Closest monitor wins when multiple exist in same direction (0 -> 1, not 2)
    assert_eq!(find_neighbor(&monitors, 0, Direction::Right), Some(1));
    assert_eq!(find_neighbor(&monitors, 2, Direction::Left), Some(1));

    // Point & rect lookups
    assert_eq!(monitor_containing_point(&monitors, -100, 500), Some(0));
    assert_eq!(monitor_containing_point(&monitors, 100, -500), Some(3));
    assert_eq!(
        monitor_for_rect(&monitors, Rect::new(2500, 300, 400, 400)),
        Some(2)
    );
}

#[test]
fn monitor_adjacency_handles_gaps_and_stacked_tiebreak() {
    // Tall portrait left monitor with two stacked monitors to its right separated by a 20px gap
    let monitors = vec![
        make_mon(1, Rect::new(0, 0, 1080, 1920), 40, 96, true),
        make_mon(2, Rect::new(1100, 0, 1920, 1080), 40, 96, false),
        make_mon(3, Rect::new(1100, 1080, 1920, 840), 40, 96, false),
    ];
    // Monitor 2 has 1080px vertical overlap with 0 vs 840px for monitor 3 -> picks 2
    assert_eq!(find_neighbor(&monitors, 0, Direction::Right), Some(1));
    assert_eq!(find_neighbor(&monitors, 1, Direction::Down), Some(2));
    assert_eq!(find_neighbor(&monitors, 2, Direction::Up), Some(1));
}

// --- 9-zone mouse snapping tests ---

#[test]
fn mouse_zones_all_9_regions_on_single_monitor() {
    let monitors = vec![make_mon(1, Rect::new(0, 0, 1920, 1080), 48, 96, true)];
    let wa = monitors[0].work_area; // (0, 0, 1920, 1032)
    let cfg = ZoneConfig::default();

    // 1. Center (no snap)
    assert_eq!(hit_test_zone(&monitors, 960, 500, &cfg), None);

    // 2. Top edge middle -> Full
    let top = hit_test_zone(&monitors, 960, 4, &cfg).unwrap();
    assert_eq!(top.zone, SnapZone::Full);
    assert_eq!(top.target_rect, wa);
    assert!(!top.is_shared_edge);

    // 3. Left edge middle -> Left half
    let left = hit_test_zone(&monitors, 4, 500, &cfg).unwrap();
    assert_eq!(left.zone, SnapZone::Left);
    assert_eq!(left.target_rect, Rect::new(0, 0, 960, 1032));

    // 4. Right edge middle -> Right half
    let right = hit_test_zone(&monitors, 1915, 500, &cfg).unwrap();
    assert_eq!(right.zone, SnapZone::Right);
    assert_eq!(right.target_rect, Rect::new(960, 0, 960, 1032));

    // 5. Bottom edge middle -> Bottom half (both just above taskbar AND on taskbar strip)
    let bottom = hit_test_zone(&monitors, 960, 1025, &cfg).unwrap();
    assert_eq!(bottom.zone, SnapZone::Bottom);
    assert_eq!(bottom.target_rect, Rect::new(0, 516, 1920, 516));
    let bottom_taskbar = hit_test_zone(&monitors, 960, 1075, &cfg).unwrap();
    assert_eq!(bottom_taskbar.zone, SnapZone::Bottom);

    // 6-9. Four corners -> four quarters
    let tl = hit_test_zone(&monitors, 4, 40, &cfg).unwrap();
    assert_eq!(tl.zone, SnapZone::TopLeft);
    assert_eq!(
        tl.zone.to_layout(),
        Layout::new(Some(Horizontal::Left), Some(Vertical::Up))
    );
    assert_eq!(tl.target_rect, Rect::new(0, 0, 960, 516));

    let tr = hit_test_zone(&monitors, 1880, 4, &cfg).unwrap();
    assert_eq!(tr.zone, SnapZone::TopRight);
    assert_eq!(tr.target_rect, Rect::new(960, 0, 960, 516));

    let bl = hit_test_zone(&monitors, 40, 1070, &cfg).unwrap();
    assert_eq!(bl.zone, SnapZone::BottomLeft);
    assert_eq!(bl.target_rect, Rect::new(0, 516, 960, 516));

    let br = hit_test_zone(&monitors, 1916, 1020, &cfg).unwrap();
    assert_eq!(br.zone, SnapZone::BottomRight);
    assert_eq!(br.target_rect, Rect::new(960, 516, 960, 516));

    assert_eq!(SnapZone::Full.to_layout(), FULL);
}

#[test]
fn mouse_zones_shared_edge_dwell_prevents_accidental_snap() {
    let monitors = vec![
        make_mon(1, Rect::new(0, 0, 1920, 1080), 48, 96, true),
        make_mon(2, Rect::new(1920, 0, 1920, 1080), 48, 96, false),
    ];
    let cfg = ZoneConfig::default();

    // Near shared right edge of monitor 0 -> shared_edge_margin_px (8px)
    assert_eq!(hit_test_zone(&monitors, 1908, 500, &cfg), None); // 11px away: outside shared margin
    let shared_hit = hit_test_zone(&monitors, 1916, 500, &cfg).unwrap();
    assert_eq!(shared_hit.monitor_idx, 0);
    assert_eq!(shared_hit.zone, SnapZone::Right);
    assert!(shared_hit.is_shared_edge);

    // Dwell tracker suppresses activation until shared_edge_dwell_ms passes
    let mut dwell = ZoneDwellTracker::new();
    assert_eq!(dwell.update(Some(shared_hit), 1000, &cfg), None);
    assert_eq!(dwell.update(Some(shared_hit), 1100, &cfg), None);
    assert_eq!(dwell.update(Some(shared_hit), 1180, &cfg), Some(shared_hit));

    // Outer edge on monitor 0 activates immediately without dwell
    let outer_hit = hit_test_zone(&monitors, 4, 500, &cfg).unwrap();
    assert!(!outer_hit.is_shared_edge);
    assert_eq!(dwell.update(Some(outer_hit), 1200, &cfg), Some(outer_hit));

    // Leaving clears active state
    assert_eq!(dwell.update(None, 1210, &cfg), None);
}

#[test]
fn mouse_zones_top_edge_hover_converts_full_to_top_half() {
    let monitors = vec![
        make_mon(1, Rect::new(0, 0, 1920, 1080), 48, 96, true),
        make_mon(2, Rect::new(0, -1080, 1920, 1080), 48, 96, false),
    ];
    let cfg = ZoneConfig::default();

    // 1. Outer top edge (monitor 1, top is outer) -> immediate Full, then Top half after 550ms
    let outer_top = hit_test_zone(&monitors, 960, -1076, &cfg).unwrap();
    assert_eq!(outer_top.monitor_idx, 1);
    assert_eq!(outer_top.zone, SnapZone::Full);
    assert!(!outer_top.is_shared_edge);

    let mut dwell = ZoneDwellTracker::new();
    let t0 = dwell.update(Some(outer_top), 1000, &cfg).unwrap();
    assert_eq!(t0.zone, SnapZone::Full);
    assert_eq!(t0.target_rect, Rect::new(0, -1080, 1920, 1032));

    // Lateral movement along the top edge keeps the hover timer running
    let outer_top_shifted = hit_test_zone(&monitors, 1200, -1075, &cfg).unwrap();
    assert_eq!(outer_top_shifted.zone, SnapZone::Full);
    let t1 = dwell.update(Some(outer_top_shifted), 1549, &cfg).unwrap();
    assert_eq!(t1.zone, SnapZone::Full);

    let t2 = dwell.update(Some(outer_top_shifted), 1550, &cfg).unwrap();
    assert_eq!(t2.zone, SnapZone::Top);
    assert_eq!(t2.target_rect, Rect::new(0, -1080, 1920, 516));
    assert_eq!(
        t2.zone.to_layout(),
        Layout::new(None, Some(Vertical::Up))
    );

    // Staying hovered remains Top half
    let t3 = dwell.update(Some(outer_top), 2000, &cfg).unwrap();
    assert_eq!(t3.zone, SnapZone::Top);

    // Brushing briefly into a corner resets the top-half timer back to Full
    let top_left = hit_test_zone(&monitors, 40, -1076, &cfg).unwrap();
    assert_eq!(top_left.zone, SnapZone::TopLeft);
    assert_eq!(dwell.update(Some(top_left), 2020, &cfg).unwrap().zone, SnapZone::TopLeft);
    assert_eq!(dwell.update(Some(outer_top), 2040, &cfg).unwrap().zone, SnapZone::Full);
    assert_eq!(dwell.update(Some(outer_top), 2589, &cfg).unwrap().zone, SnapZone::Full);
    assert_eq!(dwell.update(Some(outer_top), 2590, &cfg).unwrap().zone, SnapZone::Top);

    // Leaving to interior and returning resets back to Full first
    assert_eq!(dwell.update(None, 2650, &cfg), None);
    let t4 = dwell.update(Some(outer_top), 2700, &cfg).unwrap();
    assert_eq!(t4.zone, SnapZone::Full);

    // 2. Shared top edge (monitor 0, below monitor 1): waits shared_edge_dwell_ms (180ms) for Full,
    //    then top_half_dwell_ms (550ms) for Top half, and stays Top half without resetting!
    let shared_top = hit_test_zone(&monitors, 960, 4, &cfg).unwrap();
    assert_eq!(shared_top.monitor_idx, 0);
    assert_eq!(shared_top.zone, SnapZone::Full);
    assert!(shared_top.is_shared_edge);

    dwell.reset();
    assert_eq!(dwell.update(Some(shared_top), 3000, &cfg), None);
    assert_eq!(dwell.update(Some(shared_top), 3179, &cfg), None);
    let s_full = dwell.update(Some(shared_top), 3180, &cfg).unwrap();
    assert_eq!(s_full.zone, SnapZone::Full);
    assert_eq!(dwell.update(Some(shared_top), 3729, &cfg).unwrap().zone, SnapZone::Full);
    let s_top = dwell.update(Some(shared_top), 3730, &cfg).unwrap();
    assert_eq!(s_top.zone, SnapZone::Top);
    assert_eq!(s_top.target_rect, Rect::new(0, 0, 1920, 516));
    // Must stay Top on subsequent ticks without dropping back to pending
    assert_eq!(dwell.update(Some(shared_top), 3800, &cfg).unwrap().zone, SnapZone::Top);

    // 3. top_half_dwell_ms = 0 disables conversion
    let no_top_cfg = ZoneConfig {
        top_half_dwell_ms: 0,
        ..cfg
    };
    dwell.reset();
    assert_eq!(dwell.update(Some(outer_top), 4000, &no_top_cfg).unwrap().zone, SnapZone::Full);
    assert_eq!(dwell.update(Some(outer_top), 9000, &no_top_cfg).unwrap().zone, SnapZone::Full);
}

#[test]
fn mouse_drag_out_threshold_and_proportional_restore() {
    assert!(!exceeded_drag_threshold((100, 100), (110, 110), 16)); // dist ~14.1
    assert!(exceeded_drag_threshold((100, 100), (116, 100), 16));
    assert!(exceeded_drag_threshold((100, 100), (112, 112), 16)); // dist ~16.97

    // Maximized 1920x1032 window grabbed at center of titlebar (x=960, y=16),
    // dragged down to (960, 60) -> restored 800x600 window centered under cursor.
    let current = Rect::new(0, 0, 1920, 1032);
    let untiled = Rect::new(200, 150, 800, 600);
    let restored = restore_rect_under_cursor((960, 60), current, untiled, Some((960, 16)));
    assert_eq!(restored, Rect::new(560, 44, 800, 600));

    // Grabbed near right edge (90% across) -> cursor stays at 90% of restored width
    let restored_right =
        restore_rect_under_cursor((1728, 80), current, untiled, Some((1728, 20)));
    assert_eq!(restored_right, Rect::new(1728 - 720, 60, 800, 600));
}

// --- Trace formatting & disabled fast-path ---

#[test]
fn trace_line_format_and_disabled_noop() {
    let line = format_log_line(12.345678, "TRACE", &json!({"phase": "animate", "app": "notepad"}));
    assert!(line.starts_with("12.345678 wws: TRACE "));
    assert!(line.contains("\"phase\":\"animate\""));
    assert!(line.contains("\"app\":\"notepad\""));

    let tracer = Tracer::disabled();
    assert!(!tracer.is_enabled());
    tracer.trace("decision", json!({"target": 1}));
    tracer.frame(json!({"elapsed": 16.0}));
    tracer.set_enabled(true);
    assert!(tracer.is_enabled());

    let t = Timer::start();
    assert!(t.elapsed_us() < 10_000_000);
}
