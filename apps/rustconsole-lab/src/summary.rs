//! Reads a stream recording and prints the figures that judge a run.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn fields(line: &str) -> BTreeMap<&str, f64> {
    line.trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .split(',')
        .filter_map(|pair| {
            let (key, value) = pair.split_once(':')?;
            Some((key.trim().trim_matches('"'), value.trim().parse().ok()?))
        })
        .collect()
}

fn percentile(values: &mut [f64], percent: usize) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    values[(values.len() - 1) * percent / 100]
}

pub fn run(path: &Path, skip_seconds: f64) -> Result<(), Box<dyn std::error::Error>> {
    let text = fs::read_to_string(path)?;
    let rows: Vec<_> = text
        .lines()
        .map(fields)
        .filter(|row| row.get("t").is_some_and(|t| *t >= skip_seconds))
        .collect();
    if rows.is_empty() {
        return Err("no intervals after the skipped start".into());
    }
    let column = |key: &str| -> Vec<f64> {
        rows.iter()
            .map(|row| row.get(key).copied().unwrap_or(0.0))
            .collect()
    };
    let mean = |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64;
    let seconds = rows.len() as f64 * 0.5;
    let encoded = column("encoded");
    let target = column("target");
    let frames = column("frames");
    let mut delay_p50 = column("delay_p50");
    let mut delay_p99 = column("delay_p99");
    let delay_max = column("delay_max");
    let mut network = column("network_p50");
    let mut gaps = column("frame_gap_max");
    let stalls = gaps.iter().filter(|gap| **gap > 100_000.0).count();
    let first_full = rows
        .iter()
        .find(|row| {
            row.get("target").copied().unwrap_or(0.0) >= 0.9 * percentile(&mut target.clone(), 100)
        })
        .and_then(|row| row.get("t").copied())
        .unwrap_or(0.0);
    let millis = |micros: f64| micros / 1000.0;
    println!(
        "intervals          {} ({seconds:.1} s after {skip_seconds} s)",
        rows.len()
    );
    println!(
        "encoded Mbit/s     mean {:.2}  p10 {:.2}  p50 {:.2}  max {:.2}",
        mean(&encoded) / 1e6,
        percentile(&mut encoded.clone(), 10) / 1e6,
        percentile(&mut encoded.clone(), 50) / 1e6,
        percentile(&mut encoded.clone(), 100) / 1e6
    );
    println!(
        "target Mbit/s      mean {:.2}  min {:.2}  max {:.2}  reached 90% of max at {first_full:.1} s",
        mean(&target) / 1e6,
        percentile(&mut target.clone(), 0) / 1e6,
        percentile(&mut target.clone(), 100) / 1e6
    );
    println!("frames/s           mean {:.1}", mean(&frames) * 2.0);
    println!(
        "delay ms           p50-of-p50 {:.1}  p90-of-p99 {:.1}  worst {:.1}",
        millis(percentile(&mut delay_p50, 50)),
        millis(percentile(&mut delay_p99, 90)),
        millis(percentile(&mut delay_max.clone(), 100))
    );
    println!(
        "network ms         p50 {:.1}  p90 {:.1}",
        millis(percentile(&mut network.clone(), 50)),
        millis(percentile(&mut network, 90))
    );
    println!(
        "frame gap ms       p90 {:.1}  worst {:.1}  intervals over 100 ms: {stalls}",
        millis(percentile(&mut gaps.clone(), 90)),
        millis(percentile(&mut gaps, 100))
    );
    // Loss counters are running totals over the session.
    let growth = |key: &str| {
        let values = column(key);
        values.last().copied().unwrap_or(0.0) - values.first().copied().unwrap_or(0.0)
    };
    println!(
        "keyframes {}  lost chunks {}  late {}  incomplete {}  frames dropped before decoding {}",
        column("keyframes").iter().sum::<f64>(),
        growth("lost"),
        growth("late"),
        growth("incomplete"),
        growth("queue_drops")
    );
    Ok(())
}
