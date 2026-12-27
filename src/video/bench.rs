//! Run with: cargo test --release --locked video::bench::nvenc_profiles -- --ignored --nocapture --test-threads=1
//! This measures codec work only. Capture, network, GPU presentation, Slint,
//! synthetic scene generation and frame-rate throttling are outside the timers.
use super::{Codec, Decoder, Encoder};
use crate::fixture::Scene;
use crate::picture::Profile;
use std::{
    hint::black_box,
    io,
    time::{Duration, Instant},
};

const WARMUP_SECONDS: u32 = 1;
const SAMPLE_SECONDS: u32 = 4;
const MAX_BATCH_BYTES: usize = 96 * 1024 * 1024;

fn report(stage: &str, samples: &mut [Duration], fps: u32) {
    samples.sort_unstable();
    let n = samples.len();
    let total = samples.iter().sum::<Duration>().as_secs_f64();
    let percentile_ms =
        |percent: usize| samples[(n * percent).div_ceil(100) - 1].as_secs_f64() * 1000.0;
    let late = samples
        .iter()
        .filter(|d| d.as_secs_f64() > 1.0 / fps as f64)
        .count();
    println!(
        "  {stage:<16} n={n} total={:.1}ms p50={:.3}ms p95={:.3}ms throughput={:.1} fps over_budget={late}/{n}",
        total * 1000.0,
        percentile_ms(50),
        percentile_ms(95),
        n as f64 / total,
    );
}

// Run encoding and decoding in distinct passes. This avoids conflating the
// speed of one stage with the other, while retaining one uninterrupted GOP
// history across the warm-up boundary on both sides.
fn measure(profile: Profile) -> io::Result<()> {
    let (w, h, fps, bps) = profile.target();
    let scene = Scene::new(w, h);
    let init = Instant::now();
    let mut encoder = Encoder::new(w, h, fps, bps, true)?;
    let init_ms = init.elapsed().as_secs_f64() * 1000.0;
    let mut decoder = Decoder::new();
    println!(
        "{profile:?} {w}x{h}@{fps} target={} Mb/s budget={:.3}ms encoder={} codec={:?} encoder_init={init_ms:.1}ms",
        bps as f64 / 1e6,
        1000.0 / fps as f64,
        encoder.name(),
        encoder.codec(),
    );
    // Never attribute software results to NVENC, including mid-stream fallback.
    assert_eq!(encoder.name(), "NVENC", "hardware encoder unavailable");
    let mut index = 0;
    for (phase, seconds) in [("warmup", WARMUP_SECONDS), ("steady", SAMPLE_SECONDS)] {
        let count = (fps * seconds) as usize;
        let mut packets = Vec::with_capacity(count);
        let mut encode_times = Vec::with_capacity(count);
        let mut decode_times = Vec::with_capacity(count);
        let mut bytes = 0;
        for _ in 0..count {
            let image = scene.at(index);
            index += 1;
            let start = Instant::now();
            let packet = encoder.encode(black_box(&image))?;
            encode_times.push(start.elapsed());
            assert_eq!(encoder.name(), "NVENC", "backend changed at frame {index}");
            assert_eq!(encoder.codec(), Codec::H264);
            let packet = packet.expect("NVENC must return an access unit for each picture");
            bytes += packet.len();
            assert!(bytes <= MAX_BATCH_BYTES, "unexpected packet volume");
            packets.push(packet);
        }
        for packet in &packets {
            let start = Instant::now();
            let decoded = decoder.decode(encoder.codec(), black_box(packet))?;
            decode_times.push(start.elapsed());
            let image = decoded.expect("low-latency decoder must return every picture");
            assert_eq!((image.width(), image.height()), (w, h));
            decoder.recycle(Some(black_box(image)));
        }
        println!(
            "{phase} {} {:?} -> OpenH264 RGB, timeline={seconds}s payload={bytes} bytes ({:.2} Mb/s at target cadence)",
            encoder.name(),
            encoder.codec(),
            bytes as f64 * 8.0 / seconds as f64 / 1e6
        );
        report("RGB -> H.264", &mut encode_times, fps);
        report("H.264 -> RGB", &mut decode_times, fps);
    }
    Ok(())
}

#[test]
#[ignore = "requires a supported NVIDIA GPU, run in release mode"]
fn nvenc_profiles() -> io::Result<()> {
    if cfg!(debug_assertions) {
        eprintln!("WARNING: debug timings are unsuitable for performance comparisons");
    }
    measure(Profile::Game)?;
    measure(Profile::Detail)
}
