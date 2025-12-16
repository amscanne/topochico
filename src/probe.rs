//! CPU topology probing via custom pair-wise measurements.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::collections::HashMap;

use crate::info::System;
use crate::Result;

/// Unified probe data containing all measurements.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProbeData {
    /// CPU IDs in order (shared across all measurements).
    pub cpu_ids: Vec<u32>,

    /// Pairwise CPU cache distances (normalized 0.0-1.0).
    ///
    /// Stored as flat vector indexed as [i * n + j] for CPU i to CPU j.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_distances: Option<Vec<f64>>,

    /// Pairwise CPU slowdown measurements.
    ///
    /// Stored as flat vector indexed as [i * n + j] for CPU i to CPU j.
    ///
    /// Only upper triangle (i < j) is populated; rest are 0.0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hyperthread_slowdowns: Option<Vec<f64>>,
}

impl ProbeData {
    /// Create a new ProbeData for the given CPU IDs.
    pub fn new(cpu_ids: Vec<u32>) -> Self {
        Self {
            cpu_ids,
            cache_distances: None,
            hyperthread_slowdowns: None,
        }
    }

    /// Get the number of CPUs.
    pub fn num_cpus(&self) -> usize {
        self.cpu_ids.len()
    }

    /// Get the index for a CPU ID.
    pub fn cpu_index(&self, cpu_id: u32) -> Option<usize> {
        self.cpu_ids.iter().position(|&id| id == cpu_id)
    }

    /// Get cache distance between two CPUs.
    pub fn get_cache_distance(&self, cpu_a: u32, cpu_b: u32) -> Option<f64> {
        let distances = self.cache_distances.as_ref()?;
        let i = self.cpu_index(cpu_a)?;
        let j = self.cpu_index(cpu_b)?;
        let n = self.num_cpus();
        Some(distances[i * n + j])
    }

    /// Set cache distance between two CPUs (symmetric).
    pub fn set_cache_distance(&mut self, cpu_a: u32, cpu_b: u32, distance: f64) {
        if let (Some(i), Some(j)) = (self.cpu_index(cpu_a), self.cpu_index(cpu_b)) {
            let n = self.num_cpus();
            if let Some(ref mut distances) = self.cache_distances {
                distances[i * n + j] = distance;
                distances[j * n + i] = distance;
            }
        }
    }

    /// Get hyperthread slowdown between two CPUs.
    pub fn get_hyperthread_slowdown(&self, cpu_a: u32, cpu_b: u32) -> Option<f64> {
        let slowdowns = self.hyperthread_slowdowns.as_ref()?;
        let i = self.cpu_index(cpu_a)?;
        let j = self.cpu_index(cpu_b)?;
        let n = self.num_cpus();
        // Return from upper triangle
        if i < j {
            Some(slowdowns[i * n + j])
        } else if i > j {
            Some(slowdowns[j * n + i])
        } else {
            Some(0.0) // Diagonal
        }
    }

    /// Set hyperthread slowdown between two CPUs.
    pub fn set_hyperthread_slowdown(&mut self, cpu_a: u32, cpu_b: u32, slowdown: f64) {
        if let (Some(i), Some(j)) = (self.cpu_index(cpu_a), self.cpu_index(cpu_b)) {
            let n = self.num_cpus();
            if let Some(ref mut slowdowns) = self.hyperthread_slowdowns {
                // Store in upper triangle only
                if i < j {
                    slowdowns[i * n + j] = slowdown;
                } else if i > j {
                    slowdowns[j * n + i] = slowdown;
                }
            }
        }
    }

    /// Check if cache distances have been probed.
    pub fn has_cache_data(&self) -> bool {
        self.cache_distances.is_some()
    }

    /// Check if hyperthread data has been probed.
    pub fn has_hyperthread_data(&self) -> bool {
        self.hyperthread_slowdowns.is_some()
    }

    /// Save to a JSON file.
    pub fn save_to_file(&self, path: &std::path::Path) -> crate::Result<()> {
        let file = std::fs::File::create(path)?;
        serde_json::to_writer_pretty(file, self)?;
        Ok(())
    }

    /// Load from a JSON file.
    pub fn load_from_file(path: &std::path::Path) -> crate::Result<Self> {
        let file = std::fs::File::open(path)?;
        let data = serde_json::from_reader(file)?;
        Ok(data)
    }
}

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

/// Read the CPU timestamp counter (TSC).
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn rdtsc() -> u64 {
    unsafe {
        #[cfg(target_arch = "x86_64")]
        {
            std::arch::x86_64::_rdtsc()
        }
        #[cfg(target_arch = "x86")]
        {
            std::arch::x86::_rdtsc()
        }
    }
}

#[cfg(target_arch = "aarch64")]
fn rdtsc() -> u64 {
    unsafe {
        let mut val: u64;
        // Read the virtual counter register (CNTVCT_EL0).
        std::arch::asm!("mrs {}, cntvct_el0", out(reg) val);
        val
    }
}

/// A job to be executed by a worker thread.
enum WorkerJob {
    /// Measure round-trip time with a partner CPU.
    ///
    /// This job measures the time to update some memory value and co-operatively
    /// increment by "burst_size". If in a shared cache domain (e.g. L3), this will
    /// be much lower than when they are not in a shared cache domain. This can be
    /// used to reliably detect CCX clusters.
    MeasureRTT(Arc<AtomicU64>),
    /// Compute Fibonacci and measure cycles.
    ///
    /// This job is used to do co-ordinated starts of compute-heavy workloads and
    /// determine if two threads are sharing a physical core (i.e. hyperthreads).
    Fibonacci,
    /// Terminate the worker thread.
    Shutdown,
}

/// A job with startup metadata.
struct WorkerJobMeta {
    job: WorkerJob,
    iters: u64,
    batch: u64,
    total: u64,
    ready: Arc<AtomicU64>,
    result: mpsc::Sender<u64>,
}

/// A persistent worker thread bound to a specific CPU.
struct Worker {
    sender: mpsc::Sender<WorkerJobMeta>,
    handle: Option<JoinHandle<()>>,
}

impl Worker {
    fn new(cpu: u32) -> Self {
        let (sender, receiver): (mpsc::Sender<WorkerJobMeta>, mpsc::Receiver<WorkerJobMeta>) = mpsc::channel();

        let handle = thread::spawn(move || {
            pin_to_cpu(cpu);

            loop {
                let meta = receiver.recv().unwrap();

                // Check for shutdown before processing iterations.
                if matches!(meta.job, WorkerJob::Shutdown) {
                    let _ = meta.result.send(0);
                    break;
                }

                let mut times = Vec::new();

                for iter in 0..(meta.iters) {
                    // Mark ourselves ready for this iteration.
                    meta.ready.fetch_add(1, Ordering::SeqCst);
                    // Wait for all workers to be ready for this iteration.
                    let expected = (iter + 1) * meta.total;
                    while meta.ready.load(Ordering::SeqCst) < expected {};
                    // Track the time for the actual job.
                    let start_time = rdtsc();

                    match meta.job {
                        WorkerJob::MeasureRTT(ref counter) => {
                            let mut start_value = counter.fetch_add(1, Ordering::Relaxed) + meta.total;
                            let mut next_value = start_value + 1;

                            // Perform a burst of increments. Both co-operating CPUs will
                            // measure the time required to perform each burst, so this
                            // should converge to a reasonable approximation.
                            for _ in 0..(meta.batch) {
                                while counter.load(Ordering::Relaxed) != start_value {};
                                counter.store(next_value, Ordering::Relaxed);
                                start_value += meta.total;
                                next_value += meta.total;
                            }

                            // Prevent optimization.
                            std::hint::black_box(start_value);
                        }
                        WorkerJob::Fibonacci => {
                            // Compute fibonacci.
                            let mut a = 0u64;
                            let mut b = 1u64;
                            for _ in 0..(meta.batch * 10) {
                                let temp = a.wrapping_add(b);
                                a = b;
                                b = temp;
                            }

                            // Prevent optimization.
                            std::hint::black_box(a);
                            std::hint::black_box(b);
                        }
                        WorkerJob::Shutdown => unreachable!(),
                    }

                    // Measure time for full roundtrip.
                    let end_time = rdtsc();
                    times.push(end_time - start_time);
                }

                // Return the median time as the result.
                times.sort();
                let median = times.get(times.len() / 2).copied().unwrap_or(0);
                let _ = meta.result.send(median);
            }
        });

        Self {
            sender,
            handle: Some(handle),
        }
    }

    fn dispatch(&self, job: WorkerJob, iters: u64, batch: u64, total: u64, ready: Arc<AtomicU64>) -> mpsc::Receiver<u64> {
        let (result, rx) = mpsc::channel();
        self.sender.send(WorkerJobMeta{
            job,
            iters,
            batch,
            total,
            ready,
            result,
        }).unwrap();
        rx
    }

    fn shutdown(mut self) {
        let rx = self.dispatch(WorkerJob::Shutdown, 1, 1, 1, Arc::new(AtomicU64::new(0)));
        let _ = rx.recv(); // Wait for shutdown to complete
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Persistent thread pool prober with one thread per logical CPU.
pub struct Prober {
    workers: Vec<Worker>,
    cpu_ids: Vec<u32>,
}

impl Prober {
    /// Create a new prober and measure all distances using RDTSC-based RTT.
    pub fn new(system: &System) -> Result<Self> {
        let cpu_ids: Vec<u32> = system.logical_core_ids().into_iter().collect();
        let n = cpu_ids.len();

        eprintln!("Initializing thread pool with {} workers...", n);
        let workers: Vec<Worker> = cpu_ids.iter().map(|&cpu| Worker::new(cpu)).collect();

        Ok(Self { workers, cpu_ids })
    }

    /// Measure hyperthread contention for all CPU pairs.
    /// Returns a flat vector of slowdowns indexed as [i * n + j].
    pub fn probe_hyperthreads(&self, iters: u64, batch: u64) -> Result<Vec<f64>> {
        let n = self.cpu_ids.len();

        eprintln!("Measuring hyperthread contention...");

        // Collect baselines for all CPUs.
        eprintln!("  Measuring solo baselines for {} CPUs...", n);
        let mut baselines = HashMap::new();
        for i in 0..n {
            let ready = Arc::new(AtomicU64::new(0));
            let rx = self.workers[i].dispatch(WorkerJob::Fibonacci, iters, batch, 1, ready.clone());
            if let Some(baseline) = rx.recv().ok() {
                baselines.insert(i, baseline);
            }
        }

        // Measure all pairwise slowdowns.
        eprintln!("  Measuring pairwise slowdowns...");
        let mut slowdowns = vec![0.0; n * n];

        for i in 0..n {
            eprintln!("  CPU {} / {}...", i + 1, n);
            for j in (i + 1)..n {
                let ready = Arc::new(AtomicU64::new(0));
                let rx_a = self.workers[i].dispatch(WorkerJob::Fibonacci, iters, batch, 2, ready.clone());
                let rx_b = self.workers[j].dispatch(WorkerJob::Fibonacci, iters, batch, 2, ready.clone());

                if let (Some(cycles_a), Some(cycles_b)) = (rx_a.recv().ok(), rx_b.recv().ok()) {
                    let concurrent_avg = (cycles_a + cycles_b) as f64 / 2.0;
                    let baseline_avg = (baselines[&i] + baselines[&j]) as f64 / 2.0;
                    let slowdown = concurrent_avg / baseline_avg;

                    // Store in upper triangle
                    slowdowns[i * n + j] = slowdown;
                }
            }
        }

        eprintln!("Measured {} pairs", n * (n - 1) / 2);
        Ok(slowdowns)
    }

    /// Measure pairwise cache distances between all CPUs.
    /// Returns a flat vector of distances indexed as [i * n + j].
    pub fn probe_caches(&self, iters: u64, batch: u64) -> Result<Vec<f64>> {
        let n = self.cpu_ids.len();

        eprintln!("Measuring {} pairwise distances...", n * (n - 1) / 2);
        let mut all_rtts = Vec::new();

        for i in 0..n {
            eprintln!("  CPU {} / {}...", i + 1, n);
            for j in (i + 1)..n {
                let cpu_a = self.cpu_ids[i];
                let cpu_b = self.cpu_ids[j];

                let counter = Arc::new(AtomicU64::new(0));
                let ready = Arc::new(AtomicU64::new(0));

                // Dispatch jobs to both workers.
                let rx_a = self.workers[i].dispatch(
                    WorkerJob::MeasureRTT(counter.clone()),
                    iters,
                    batch,
                    2,
                    ready.clone()
                );
                let rx_b = self.workers[j].dispatch(
                    WorkerJob::MeasureRTT(counter.clone()),
                    iters,
                    batch,
                    2,
                    ready.clone()
                );

                // Wait for both to complete.
                if let (Some(time_a), Some(time_b)) = (rx_a.recv().ok(), rx_b.recv().ok()) {
                    // Average of both measurements.
                    let avg_time = (time_a + time_b) / 2;
                    all_rtts.push((cpu_a, cpu_b, avg_time));
                }
            }
        }

        // Normalize distances.
        let min_rtt = all_rtts.iter().map(|(_, _, rtt)| *rtt).min().unwrap_or(1) as f64;
        let max_rtt = all_rtts.iter().map(|(_, _, rtt)| *rtt).max().unwrap_or(1) as f64;

        let log_min = min_rtt.log2();
        let log_max = max_rtt.log2();

        eprintln!("RTT range: {} to {} cycles (log2: {:.2} to {:.2})", min_rtt, max_rtt, log_min, log_max);

        let mut distances = vec![0.0; n * n];
        for (cpu_a, cpu_b, rtt) in all_rtts {
            let log_rtt = (rtt as f64).log2();
            let distance = (log_rtt - log_min) / (log_max - log_min);

            let i = self.cpu_ids.iter().position(|&id| id == cpu_a).unwrap();
            let j = self.cpu_ids.iter().position(|&id| id == cpu_b).unwrap();

            distances[i * n + j] = distance;
            distances[j * n + i] = distance;
        }

        Ok(distances)
    }
}

impl Drop for Prober {
    fn drop(&mut self) {
        eprintln!("Shutting down {} workers...", self.workers.len());
        let workers = std::mem::take(&mut self.workers);
        for (i, worker) in workers.into_iter().enumerate() {
            eprintln!("  Shutting down worker {}...", i);
            worker.shutdown();
            eprintln!("  Worker {} shut down", i);
        }
        eprintln!("All workers shut down");
    }
}
