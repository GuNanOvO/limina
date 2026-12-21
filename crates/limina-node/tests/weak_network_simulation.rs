//! Deterministic weak-network model checks for transport timing math.
//!
//! These tests exercise the same coalescing, RTT, and edge-state algorithms
//! used by the runtime with synthetic high-rate and impaired-link traces.
//! They run in software and are not a physical-network or hardware acceptance
//! claim.

use std::time::{Duration, Instant};

use limina_input::coalesce::PointerCoalescer;
use limina_node::edge_push::EdgePush;
use limina_node::input_state::{RttEstimator, entry_motion_arms};
use limina_proto::{InputEvent, Side};

fn motion_frame(dx: i32) -> Vec<InputEvent> {
    vec![
        InputEvent {
            kind: 2,
            code: 0,
            value: dx,
        },
        InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        },
    ]
}

fn percentile(values: &mut [f64], percentile: usize) -> f64 {
    assert!(!values.is_empty());
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let index = (values.len() - 1) * percentile / 100;
    values[index]
}

fn simulate_pointer_stream(rate_hz: u32, rttvar_ms: f64, loss_rate: f64) -> (usize, i64, Vec<f64>) {
    let origin = Instant::now();
    let mut coalescer = PointerCoalescer::at(origin);
    coalescer.set_link_stats(rttvar_ms, loss_rate);
    let mut frames = 0usize;
    let mut total = 0i64;
    let mut first_event: Option<Instant> = None;
    let mut latencies = Vec::new();
    for index in 0..rate_hz {
        let now = origin + Duration::from_secs_f64(f64::from(index) / f64::from(rate_hz));
        if coalescer.deadline().is_none() {
            first_event.get_or_insert(now);
        }
        coalescer.push(&motion_frame(1), now);
        if let Some(events) = coalescer.due(now) {
            frames += 1;
            total += i64::from(events[0].value);
            if let Some(start) = first_event.take() {
                latencies.push(now.saturating_duration_since(start).as_secs_f64() * 1000.0);
            }
            first_event = None;
        }
    }
    let mut end = origin + Duration::from_secs_f64(f64::from(rate_hz + 8) / f64::from(rate_hz));
    for _ in 0..1000 {
        if !coalescer.has_pending() {
            break;
        }
        end += Duration::from_millis(1);
        if let Some(events) = coalescer.due(end) {
            frames += 1;
            total += i64::from(events[0].value);
            if let Some(start) = first_event.take() {
                latencies.push(end.saturating_duration_since(start).as_secs_f64() * 1000.0);
            }
        }
    }
    (frames, total, latencies)
}

#[test]
fn wired_8000hz_and_degraded_link_metrics() {
    let (wired_frames, wired_total, mut wired_latencies) = simulate_pointer_stream(8000, 0.0, 0.0);
    let wired_p50 = percentile(&mut wired_latencies, 50);
    let wired_p99 = percentile(&mut wired_latencies, 99);
    println!(
        "wired 8kHz: frames={wired_frames} pps total={wired_total} p50={wired_p50:.2}ms p99={wired_p99:.2}ms"
    );
    assert_eq!(wired_total, 8000, "coalescing must preserve total motion");
    assert!((400..=666).contains(&wired_frames));
    assert!(wired_p99 <= 8.0);

    let (degraded_frames, degraded_total, mut degraded_latencies) =
        simulate_pointer_stream(8000, 40.0, 0.03);
    let degraded_p50 = percentile(&mut degraded_latencies, 50);
    let degraded_p99 = percentile(&mut degraded_latencies, 99);
    println!(
        "degraded 8kHz: frames={degraded_frames}pps total={degraded_total} p50={degraded_p50:.2}ms p99={degraded_p99:.2}ms"
    );
    assert_eq!(degraded_total, 8000);
    assert!(
        (125..=260).contains(&degraded_frames),
        "degraded link should pace near 125-250 Hz, got {degraded_frames}"
    );
    assert!(
        degraded_frames < wired_frames,
        "higher jitter/loss must lower the packet rate"
    );
}

#[test]
fn rtt_estimator_adapts_ack_timeout_for_wired_and_flaky_wireless() {
    let mut wired = RttEstimator::default();
    for _ in 0..20 {
        wired.sample(2.0);
    }
    assert_eq!(wired.ack_timeout_ms(50.0, 450, 3_000), 450);

    let mut wireless = RttEstimator::default();
    let mut seed = 0x1234_5678u32;
    for index in 0..40 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let jitter = f64::from((seed >> 16) % 241) - 120.0;
        let loss_spike = if index % 13 == 12 { 300.0 } else { 0.0 };
        wireless.sample(300.0 + jitter + loss_spike);
    }
    let timeout = wireless.ack_timeout_ms(50.0, 450, 3_000);
    println!(
        "wireless srtt={:.1}ms rttvar={:.1}ms adaptive_ack={timeout}ms",
        wireless.srtt_ms().unwrap_or(0.0),
        wireless.rttvar_ms().unwrap_or(0.0)
    );
    assert!(timeout > 450, "jitter must raise the ACK timeout");
    assert!(timeout <= 3_000);
}

#[test]
fn edge_kinematics_tolerates_sensor_jitter_without_false_crossing() {
    let now = Instant::now();
    let mut push = EdgePush::begin(Side::Right, 120, 0, now);
    for _ in 0..30 {
        push.motion(2, 0, now);
    }
    assert!(!push.withdrew());
    push.motion(-1, 0, now);
    push.motion(-2, 0, now);
    assert!(!push.withdrew(), "micro jitter must not reset the push");
    for _ in 0..32 {
        push.motion(2, 0, now);
    }
    assert!(push.crossed());
    assert!(push.accumulated_px() >= 120);

    let inward = InputEvent {
        kind: 2,
        code: 0,
        value: 5,
    };
    assert!(
        !entry_motion_arms(Side::Left, &[inward]),
        "5 px into the screen must not arm the return edge"
    );
}
