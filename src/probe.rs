//! CPU topology probing via cache coherence measurement.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::graph::DistanceMatrix;
use crate::info::System;
use crate::Result;

/// Pin the current thread to a specific CPU.
#[cfg(target_os = "linux")]
fn pin_to_cpu(cpu: u32) {
    use std::mem;

    unsafe {
        let mut set: libc::cpu_set_t = mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu as usize, &mut set);
        libc::sched_setaffinity(0, mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

#[cfg(target_os = "macos")]
fn pin_to_cpu(cpu: u32) {
    use std::mem;

    #[repr(C)]
    struct ThreadAffinityPolicy {
        affinity_tag: i32,
    }

    const THREAD_AFFINITY_POLICY: u32 = 4;

    extern "C" {
        fn mach_thread_self() -> u32;
        fn thread_policy_set(
            thread: u32,
            flavor: u32,
            policy_info: *const ThreadAffinityPolicy,
            count: u32,
        ) -> i32;
    }

    unsafe {
        let policy = ThreadAffinityPolicy {
            affinity_tag: cpu as i32,
        };
        let thread = mach_thread_self();
        thread_policy_set(
            thread,
            THREAD_AFFINITY_POLICY,
            &policy,
            (mem::size_of::<ThreadAffinityPolicy>() / mem::size_of::<i32>()) as u32,
        );
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn pin_to_cpu(_cpu: u32) {
    // No-op on unsupported platforms.
}

/// Yield the CPU to other threads.
fn yield_cpu() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    unsafe {
        libc::sched_yield();
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    std::thread::yield_now();
}

/// Shared state for a probe worker thread.
struct WorkerState {
    /// Counter to increment (shared with partner).
    counter: Arc<AtomicU64>,
    /// Global running flag.
    running: Arc<AtomicBool>,
}

/// Spawn a worker thread that increments a shared counter.
/// The worker waits (yielding) until the counter is non-zero, then increments.
/// Exits when running becomes false.
fn spawn_worker(cpu: u32, state: WorkerState) -> JoinHandle<()> {
    thread::spawn(move || {
        pin_to_cpu(cpu);

        while state.running.load(Ordering::Relaxed) {
            // Wait until counter is non-zero (signaling start).
            if state.counter.load(Ordering::Relaxed) == 0 {
                yield_cpu();
                continue;
            }

            // Increment the shared counter.
            state.counter.fetch_add(1, Ordering::Relaxed);
        }
    })
}

/// Configuration for probing.
#[derive(Debug, Clone)]
pub struct ProbeConfig {
    /// Duration to run each measurement batch.
    pub measurement_duration: Duration,
    /// Number of times to repeat each measurement (takes median).
    pub iterations: usize,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            measurement_duration: Duration::from_millis(10),
            iterations: 11,
        }
    }
}

/// Generate all pairs for a given batch index using round-robin tournament scheduling.
/// This ensures each CPU appears in at most one pair per batch.
fn generate_batch_pairs(cpu_ids: &[u32], batch: usize) -> Vec<(u32, u32)> {
    let n = cpu_ids.len();
    if n < 2 {
        return vec![];
    }

    // Use round-robin tournament scheduling.
    // With n players, we need n-1 rounds to cover all pairs.
    let round = batch % (n - 1);

    // Standard round-robin: fix position 0, rotate others.
    let mut positions: Vec<usize> = (0..n).collect();

    // Rotate positions 1..n by 'round' steps.
    if round > 0 && n > 1 {
        let tail: Vec<usize> = (1..n).collect();
        let rotated: Vec<usize> = tail
            .iter()
            .cycle()
            .skip(round)
            .take(n - 1)
            .copied()
            .collect();
        for (i, &val) in rotated.iter().enumerate() {
            positions[i + 1] = val;
        }
    }

    // Pair up: position 0 with position n-1, position 1 with position n-2, etc.
    let mut pairs = Vec::new();
    for i in 0..(n / 2) {
        let idx_a = positions[i];
        let idx_b = positions[n - 1 - i];
        if idx_a < n && idx_b < n {
            pairs.push((cpu_ids[idx_a], cpu_ids[idx_b]));
        }
    }

    pairs
}

/// Compute the median of a slice of values.
fn median(values: &mut [u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort();
    let mid = values.len() / 2;
    if values.len() % 2 == 0 {
        (values[mid - 1] + values[mid]) / 2
    } else {
        values[mid]
    }
}

/// Shuffle a slice using Fisher-Yates algorithm.
fn shuffle<T>(slice: &mut [T]) {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let mut hasher = RandomState::new().build_hasher();
    for i in (1..slice.len()).rev() {
        hasher.write_usize(i);
        let j = (hasher.finish() as usize) % (i + 1);
        slice.swap(i, j);
    }
}

/// Run a single measurement batch for the given pairs.
/// Returns a map from pair key to measured speed.
fn measure_batch(
    pairs: &[(u32, u32)],
    duration: Duration,
) -> HashMap<(u32, u32), u64> {
    let mut results = HashMap::new();

    if pairs.is_empty() {
        return results;
    }

    // Global running flag for all workers.
    let running = Arc::new(AtomicBool::new(true));

    // Create a shared counter for each pair and spawn workers.
    let mut pair_data: Vec<(u32, u32, Arc<AtomicU64>, JoinHandle<()>, JoinHandle<()>)> = Vec::new();

    for &(cpu_a, cpu_b) in pairs {
        let counter = Arc::new(AtomicU64::new(0));

        let state_a = WorkerState {
            counter: counter.clone(),
            running: running.clone(),
        };
        let state_b = WorkerState {
            counter: counter.clone(),
            running: running.clone(),
        };

        let handle_a = spawn_worker(cpu_a, state_a);
        let handle_b = spawn_worker(cpu_b, state_b);

        pair_data.push((cpu_a, cpu_b, counter, handle_a, handle_b));
    }

    // Start all measurements by setting counters to 1.
    for (_, _, counter, _, _) in &pair_data {
        counter.store(1, Ordering::Relaxed);
    }

    // Wait for measurement duration.
    thread::sleep(duration);

    // Stop all workers.
    running.store(false, Ordering::Relaxed);

    // Join all threads and collect results.
    for (cpu_a, cpu_b, counter, handle_a, handle_b) in pair_data {
        let _ = handle_a.join();
        let _ = handle_b.join();

        let speed = counter.load(Ordering::Relaxed);
        let key = if cpu_a < cpu_b {
            (cpu_a, cpu_b)
        } else {
            (cpu_b, cpu_a)
        };
        results.insert(key, speed);
    }

    results
}

/// Probe the system to measure pairwise CPU distances.
///
/// This measures cache coherence speed between pairs of CPUs by having them increment
/// a shared counter. CPUs that share more resources (hyperthreads, L3 cache)
/// will have faster cache line transfers and thus higher speeds.
///
/// Each pair is measured `config.iterations` times in randomized order, and the
/// median result is used.
///
/// # Arguments
/// * `system` - The system topology to probe
/// * `config` - Probing configuration
///
/// # Returns
/// A DistanceMatrix with normalized distances in [0.0, 1.0].
pub fn probe_distances(system: &System, config: &ProbeConfig) -> Result<DistanceMatrix> {
    let cpu_ids: Vec<u32> = system.logical_core_ids().into_iter().collect();
    let n = cpu_ids.len();

    if n < 2 {
        return Ok(DistanceMatrix::new(cpu_ids));
    }

    // Generate all unique pairs.
    let mut all_pairs: Vec<(u32, u32)> = Vec::new();
    for i in 0..n {
        for j in (i + 1)..n {
            all_pairs.push((cpu_ids[i], cpu_ids[j]));
        }
    }

    // Store all measurements: (cpu_a, cpu_b) -> Vec<speed>
    let mut all_measurements: HashMap<(u32, u32), Vec<u64>> = HashMap::new();
    for &pair in &all_pairs {
        all_measurements.insert(pair, Vec::with_capacity(config.iterations));
    }

    // We need n-1 batches to measure all pairs (each CPU used once per batch).
    let num_batches = n - 1;

    // Run config.iterations rounds, each with all batches in random order.
    for iteration in 0..config.iterations {
        eprintln!("Iteration {}/{}...", iteration + 1, config.iterations);

        // Generate batch order randomly.
        let mut batch_order: Vec<usize> = (0..num_batches).collect();
        shuffle(&mut batch_order);

        for &batch_idx in &batch_order {
            let pairs = generate_batch_pairs(&cpu_ids, batch_idx);

            // Filter to pairs that still need measurements in this iteration.
            let pairs_to_measure: Vec<(u32, u32)> = pairs
                .into_iter()
                .filter(|&(a, b)| {
                    let key = if a < b { (a, b) } else { (b, a) };
                    all_measurements.get(&key).map_or(false, |v| v.len() <= iteration)
                })
                .collect();

            if pairs_to_measure.is_empty() {
                continue;
            }

            let results = measure_batch(&pairs_to_measure, config.measurement_duration);

            for (key, speed) in results {
                if let Some(measurements) = all_measurements.get_mut(&key) {
                    measurements.push(speed);
                }
            }
        }
    }

    // Compute median speeds.
    let mut speeds: HashMap<(u32, u32), u64> = HashMap::new();
    for (key, mut measurements) in all_measurements {
        let med = median(&mut measurements);
        speeds.insert(key, med);
    }

    // Find max speed for normalization.
    let max_speed = speeds.values().copied().max().unwrap_or(1) as f64;

    // Build the distance matrix.
    let mut matrix = DistanceMatrix::new(cpu_ids.clone());

    for i in 0..n {
        for j in (i + 1)..n {
            let cpu_a = cpu_ids[i];
            let cpu_b = cpu_ids[j];
            let key = if cpu_a < cpu_b {
                (cpu_a, cpu_b)
            } else {
                (cpu_b, cpu_a)
            };

            let distance = if let Some(&speed) = speeds.get(&key) {
                // Higher speed = faster cache coherence = closer in hierarchy.
                // Lower speed = slower cache transfers = further apart.
                1.0 - (speed as f64 / max_speed)
            } else {
                1.0
            };

            matrix.set(cpu_a, cpu_b, distance);
        }
    }

    Ok(matrix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_batch_pairs() {
        let cpus = vec![0, 1, 2, 3];

        // With 4 CPUs, we need 3 batches to cover all 6 pairs.
        let batch0 = generate_batch_pairs(&cpus, 0);
        let batch1 = generate_batch_pairs(&cpus, 1);
        let batch2 = generate_batch_pairs(&cpus, 2);

        // Each batch should have 2 pairs.
        assert_eq!(batch0.len(), 2);
        assert_eq!(batch1.len(), 2);
        assert_eq!(batch2.len(), 2);

        // Collect all pairs and verify we have all 6 unique pairs.
        let mut all_pairs: Vec<(u32, u32)> = Vec::new();
        for batch in [batch0, batch1, batch2] {
            for (a, b) in batch {
                let key = if a < b { (a, b) } else { (b, a) };
                all_pairs.push(key);
            }
        }
        all_pairs.sort();
        all_pairs.dedup();

        // Should have 6 unique pairs: (0,1), (0,2), (0,3), (1,2), (1,3), (2,3)
        assert_eq!(all_pairs.len(), 6);
    }
}
