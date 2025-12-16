//! Graph-based topology solver.
//!
//! Discovers CPU topology by analyzing cache coherence distances and
//! hyperthread contention patterns. Uses distance threshold clustering
//! to identify CCXs and stride pattern matching for hyperthread pairing.

use std::collections::BTreeSet;

use crate::info::{CoreComplex, Die, LogicalCore, NumaNode, Package, PhysicalCore, System};
use crate::probe::ProbeData;
use crate::Result;

/// Pairwise distance matrix between logical cores.
///
/// Distances are normalized 0.0-1.0 where 0.0 indicates same-core
/// proximity and 1.0 indicates maximum distance.
#[derive(Debug, Clone)]
pub struct DistanceMatrix {
    /// CPU IDs in order.
    pub cpu_ids: Vec<u32>,
    /// Distance values, indexed as [i * n + j] for CPU i to CPU j.
    pub distances: Vec<f64>,
}

impl DistanceMatrix {
    /// Create a new distance matrix for the given CPUs.
    pub fn new(cpu_ids: Vec<u32>) -> Self {
        let n = cpu_ids.len();
        Self {
            cpu_ids,
            distances: vec![0.0; n * n],
        }
    }

    /// Get the index for a CPU ID.
    fn cpu_index(&self, cpu_id: u32) -> Option<usize> {
        self.cpu_ids.iter().position(|&id| id == cpu_id)
    }

    /// Get the distance between two CPUs.
    pub fn get(&self, cpu_a: u32, cpu_b: u32) -> Option<f64> {
        let i = self.cpu_index(cpu_a)?;
        let j = self.cpu_index(cpu_b)?;
        let n = self.cpu_ids.len();
        Some(self.distances[i * n + j])
    }

    /// Set the distance between two CPUs symmetrically.
    pub fn set(&mut self, cpu_a: u32, cpu_b: u32, distance: f64) {
        if let (Some(i), Some(j)) = (self.cpu_index(cpu_a), self.cpu_index(cpu_b)) {
            let n = self.cpu_ids.len();
            self.distances[i * n + j] = distance;
            self.distances[j * n + i] = distance;
        }
    }
}

/// Configuration for the topology solver.
#[derive(Debug, Clone)]
pub struct SolverConfig {
    /// Number of threads per physical core (1 = no HT, 2 = SMT2).
    pub threads_per_core: usize,
    /// Confidence level for statistical significance (unused in current algorithm).
    pub confidence_level: f64,
}

impl SolverConfig {
    /// Returns true if hyperthreading is configured.
    pub fn has_hyperthreading(&self) -> bool {
        self.threads_per_core > 1
    }
}

impl Default for SolverConfig {
    fn default() -> Self {
        Self {
            threads_per_core: 1,
            confidence_level: 0.99,
        }
    }
}

/// Check if a CPU ID is a ghost (placeholder for alignment).
pub fn is_ghost_cpu(cpu_id: u32) -> bool {
    cpu_id >= u32::MAX - 10000
}

/// Find the next power of two >= n.
fn next_power_of_two(n: usize) -> usize {
    if n == 0 {
        return 1;
    }
    let mut p = 1;
    while p < n {
        p *= 2;
    }
    p
}

/// Find the distance threshold that separates close (same CCX) from far (different CCX).
///
/// Identifies the largest gap in the sorted distance distribution,
/// which typically represents the CCX boundary.
fn find_distance_threshold(distances: &DistanceMatrix) -> f64 {
    let n = distances.cpu_ids.len();
    let mut all_dists = Vec::new();

    for i in 0..n {
        for j in (i + 1)..n {
            all_dists.push(distances.distances[i * n + j]);
        }
    }

    if all_dists.is_empty() {
        return 0.5;
    }

    all_dists.sort_by(|a, b| a.partial_cmp(b).unwrap());

    let mut max_gap = 0.0;
    let mut threshold = 0.5;

    for i in 0..(all_dists.len() - 1) {
        let gap = all_dists[i + 1] - all_dists[i];
        if gap > max_gap {
            max_gap = gap;
            threshold = (all_dists[i] + all_dists[i + 1]) / 2.0;
        }
    }

    threshold
}

/// Cluster CPUs into CCX groups where all members are within the distance threshold.
fn cluster_into_ccxs(distances: &DistanceMatrix, threshold: f64) -> Vec<BTreeSet<u32>> {
    let n = distances.cpu_ids.len();
    let mut clusters: Vec<BTreeSet<u32>> = Vec::new();
    let mut assigned: BTreeSet<u32> = BTreeSet::new();

    for i in 0..n {
        let cpu = distances.cpu_ids[i];
        if assigned.contains(&cpu) {
            continue;
        }

        let mut cluster = BTreeSet::new();
        cluster.insert(cpu);
        assigned.insert(cpu);

        // Add all CPUs that are close to every member of the cluster.
        for j in 0..n {
            let other = distances.cpu_ids[j];
            if assigned.contains(&other) {
                continue;
            }

            let mut all_close = true;
            for &member in &cluster {
                if let Some(dist) = distances.get(other, member) {
                    if dist >= threshold {
                        all_close = false;
                        break;
                    }
                }
            }

            if all_close {
                cluster.insert(other);
                assigned.insert(other);
            }
        }

        clusters.push(cluster);
    }

    clusters
}

/// Normalize all CCXs to the same power-of-two size by adding ghost CPUs.
///
/// Ghost CPUs (ID >= u32::MAX - 10000) are placeholders used to satisfy
/// size constraints and are filtered out before final topology construction.
fn normalize_ccx_sizes(ccx_groups: &mut Vec<BTreeSet<u32>>) {
    if ccx_groups.is_empty() {
        return;
    }

    let max_size = ccx_groups.iter().map(|ccx| ccx.len()).max().unwrap_or(0);
    let target_size = next_power_of_two(max_size);

    eprintln!("Normalizing all CCXs to size {} (power-of-two)", target_size);

    let mut ghost_id = u32::MAX;

    for ccx in ccx_groups.iter_mut() {
        while ccx.len() < target_size {
            ccx.insert(ghost_id);
            ghost_id -= 1;
        }
    }
}

/// Check if hyperthread pairing was successful across all CCXs.
///
/// Returns true if at least 75% of real CPUs were successfully paired.
fn is_hyperthread_pairing_successful(
    ccx_with_cores: &[Vec<BTreeSet<u32>>],
    _total_real_cpus: usize,
) -> bool {
    let mut paired_count = 0;
    let mut total_count = 0;

    for ccx in ccx_with_cores {
        for core in ccx {
            let real_cpus: Vec<u32> = core.iter().copied().filter(|&id| !is_ghost_cpu(id)).collect();
            total_count += real_cpus.len();
            if real_cpus.len() == 2 {
                paired_count += 2;
            }
        }
    }

    if total_count == 0 {
        return false;
    }

    let success_rate = paired_count as f64 / total_count as f64;
    eprintln!("Hyperthread pairing success rate: {:.1}% ({}/{})",
              success_rate * 100.0, paired_count, total_count);

    success_rate >= 0.75
}

/// Detect the most common stride pattern from existing hyperthread pairs.
///
/// Returns Some(stride) if at least 30% of pairs follow the pattern (N, N+stride).
fn detect_stranding_pattern(ccxs: &[Vec<BTreeSet<u32>>]) -> Option<u32> {
    let mut stride_counts: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();

    for ccx in ccxs {
        for core in ccx {
            let real_cpus: Vec<u32> = core.iter().copied().filter(|&id| !is_ghost_cpu(id)).collect();

            if real_cpus.len() == 2 {
                let mut ids = real_cpus;
                ids.sort();
                let stride = ids[1] - ids[0];
                *stride_counts.entry(stride).or_insert(0) += 1;
            }
        }
    }

    if stride_counts.is_empty() {
        return None;
    }

    let (&most_common_stride, &count) = stride_counts.iter().max_by_key(|(_, c)| *c)?;

    let total_pairs: usize = ccxs.iter().map(|ccx| {
        ccx.iter().filter(|c| {
            let real_cpus: Vec<u32> = c.iter().copied().filter(|&id| !is_ghost_cpu(id)).collect();
            real_cpus.len() == 2
        }).count()
    }).sum();

    eprintln!("  Stride {} appears in {}/{} pairs", most_common_stride, count, total_pairs);

    if total_pairs == 0 {
        return detect_stride_from_all_cpus(ccxs);
    }

    // Accept stride if it appears in at least 30% of pairs.
    if count * 10 >= total_pairs * 3 {
        Some(most_common_stride)
    } else {
        None
    }
}

/// Detect stride by analyzing all CPUs, testing common stride values.
///
/// Used as fallback when no pairs were formed by initial matching.
/// Tests strides 1, 2, 4, 8, 16, 32, 64, 128 and returns the first
/// that can pair at least 50% of CPUs.
fn detect_stride_from_all_cpus(ccxs: &[Vec<BTreeSet<u32>>]) -> Option<u32> {
    let mut all_cpus: Vec<u32> = ccxs
        .iter()
        .flat_map(|ccx| ccx.iter().flat_map(|core| core.iter().copied()))
        .filter(|&id| !is_ghost_cpu(id))
        .collect();
    all_cpus.sort();
    all_cpus.dedup();

    if all_cpus.len() < 2 {
        return None;
    }

    let common_strides = [1, 2, 4, 8, 16, 32, 64, 128];

    for &stride in &common_strides {
        let mut pair_count = 0;
        let mut used = std::collections::HashSet::new();

        for &cpu in &all_cpus {
            if used.contains(&cpu) {
                continue;
            }

            let partner = cpu + stride;
            if all_cpus.contains(&partner) && !used.contains(&partner) {
                pair_count += 1;
                used.insert(cpu);
                used.insert(partner);
            }
        }

        // Accept if we can pair at least 50% of CPUs with this stride.
        if pair_count * 2 >= all_cpus.len() / 2 {
            eprintln!("  Detected stride {} from CPU analysis ({} pairs possible)", stride, pair_count);
            return Some(stride);
        }
    }

    None
}

/// Re-pair all CPUs in each CCX according to the detected stride pattern.
///
/// Unconditionally pairs CPUs by the stride pattern without validating slowdown.
/// The pattern detection already validated that this stride is correct for most pairs.
fn apply_stranding_pattern(
    ccxs: &mut [Vec<BTreeSet<u32>>],
    stride: u32,
    _slowdowns: &Option<Vec<f64>>,
    _cpu_index_map: &std::collections::HashMap<u32, usize>,
    _n: usize,
) {
    for ccx in ccxs.iter_mut() {
        let mut all_cpus: Vec<u32> = ccx
            .iter()
            .flat_map(|core| core.iter().copied())
            .filter(|&id| !is_ghost_cpu(id))
            .collect();
        all_cpus.sort();

        if all_cpus.len() < 2 {
            continue;
        }

        let mut new_cores: Vec<BTreeSet<u32>> = Vec::new();
        let mut used: BTreeSet<u32> = BTreeSet::new();

        for &cpu_a in &all_cpus {
            if used.contains(&cpu_a) {
                continue;
            }

            let cpu_b = cpu_a + stride;

            // Trust the pattern unconditionally - pair if partner exists.
            if all_cpus.contains(&cpu_b) && !used.contains(&cpu_b) {
                let mut pair = BTreeSet::new();
                pair.insert(cpu_a);
                pair.insert(cpu_b);
                new_cores.push(pair);
                used.insert(cpu_a);
                used.insert(cpu_b);
                continue;
            }

            // CPU has no partner following the pattern - create solo core.
            let mut solo = BTreeSet::new();
            solo.insert(cpu_a);
            new_cores.push(solo);
            used.insert(cpu_a);
        }

        *ccx = new_cores;
    }
}

/// Perform k-means clustering (k=2) on slowdown data to separate
/// high-interference pairs (likely hyperthreads) from low-interference pairs.
fn kmeans_hyperthread_clustering(
    cpus: &BTreeSet<u32>,
    slowdowns: &Option<Vec<f64>>,
    cpu_index_map: &std::collections::HashMap<u32, usize>,
    n: usize,
) -> (Vec<(u32, u32, f64)>, Vec<(u32, u32, f64)>) {
    let slowdowns = match slowdowns {
        Some(s) => s,
        None => return (Vec::new(), Vec::new()),
    };

    let mut pairs: Vec<(u32, u32, f64)> = Vec::new();

    for &cpu_a in cpus {
        for &cpu_b in cpus {
            if cpu_a >= cpu_b {
                continue;
            }

            if let (Some(&i), Some(&j)) = (cpu_index_map.get(&cpu_a), cpu_index_map.get(&cpu_b)) {
                let slowdown = slowdowns[i * n + j];
                if slowdown > 0.0 {
                    pairs.push((cpu_a, cpu_b, slowdown));
                }
            }
        }
    }

    if pairs.is_empty() {
        return (Vec::new(), Vec::new());
    }

    pairs.sort_by(|a, b| a.2.partial_cmp(&b.2).unwrap());
    let mid = pairs.len() / 2;

    let high_interference = pairs[mid..].to_vec();
    let low_interference = pairs[..mid].to_vec();

    (high_interference, low_interference)
}

/// Match CPUs within a CCX into hyperthread pairs using greedy matching
/// on high-interference pairs from k-means clustering.
fn match_hyperthread_pairs(
    cpus: &BTreeSet<u32>,
    slowdowns: &Option<Vec<f64>>,
    cpu_index_map: &std::collections::HashMap<u32, usize>,
    n: usize,
) -> Vec<BTreeSet<u32>> {
    let (high_interference, _low_interference) =
        kmeans_hyperthread_clustering(cpus, slowdowns, cpu_index_map, n);

    if high_interference.is_empty() {
        return cpus.iter().map(|&cpu| {
            let mut set = BTreeSet::new();
            set.insert(cpu);
            set
        }).collect();
    }

    let mut matched: BTreeSet<u32> = BTreeSet::new();
    let mut pairs: Vec<BTreeSet<u32>> = Vec::new();

    // Greedy matching: pair highest interference first.
    for (cpu_a, cpu_b, _slowdown) in high_interference.iter().rev() {
        if !matched.contains(cpu_a) && !matched.contains(cpu_b) {
            let mut pair = BTreeSet::new();
            pair.insert(*cpu_a);
            pair.insert(*cpu_b);
            pairs.push(pair);
            matched.insert(*cpu_a);
            matched.insert(*cpu_b);
        }
    }

    // Remaining CPUs become solo cores.
    for &cpu in cpus {
        if !matched.contains(&cpu) {
            let mut solo = BTreeSet::new();
            solo.insert(cpu);
            pairs.push(solo);
        }
    }

    pairs
}

/// Build final System topology from hierarchical structure, filtering out ghost CPUs.
///
/// Input structure: packages -> CCXs -> cores (physical cores with logical cores).
/// All cores, CCXs, and their contents are sorted by CPU ID.
fn build_topology(packages: Vec<Vec<Vec<BTreeSet<u32>>>>) -> System {
    let build_physical_core = |core_id: u32, cpu_ids: &BTreeSet<u32>| -> Option<PhysicalCore> {
        let mut logical_cores: Vec<LogicalCore> = cpu_ids
            .iter()
            .copied()
            .filter(|&id| !is_ghost_cpu(id))
            .map(|cpu_id| LogicalCore { id: cpu_id })
            .collect();

        if logical_cores.is_empty() {
            return None;
        }

        logical_cores.sort_by_key(|lc| lc.id);

        Some(PhysicalCore {
            id: core_id,
            logical_cores,
        })
    };

    let mut system_packages: Vec<Package> = Vec::new();

    for (pkg_idx, pkg_ccxs) in packages.iter().enumerate() {
        let mut complexes: Vec<CoreComplex> = Vec::new();

        for (cx_idx, ccx_cores) in pkg_ccxs.iter().enumerate() {
            let mut cores: Vec<PhysicalCore> = Vec::new();

            for (core_idx, core_cpus) in ccx_cores.iter().enumerate() {
                let core_id = (pkg_idx * 1000 + cx_idx * 100 + core_idx) as u32;
                if let Some(core) = build_physical_core(core_id, core_cpus) {
                    cores.push(core);
                }
            }

            if cores.is_empty() {
                continue;
            }

            cores.sort_by_key(|core| core.logical_cores.first().map(|lc| lc.id).unwrap_or(u32::MAX));

            complexes.push(CoreComplex {
                id: cx_idx as u32,
                cores,
            });
        }

        if complexes.is_empty() {
            continue;
        }

        complexes.sort_by_key(|cx| {
            cx.cores
                .first()
                .and_then(|core| core.logical_cores.first())
                .map(|lc| lc.id)
                .unwrap_or(u32::MAX)
        });

        let die = Die {
            id: 0,
            complexes,
        };

        let numa_node = NumaNode {
            id: pkg_idx as u32,
            dies: vec![die],
            distances: vec![10],
        };

        system_packages.push(Package {
            id: pkg_idx as u32,
            numa_nodes: vec![numa_node],
        });
    }

    System {
        packages: system_packages,
    }
}

/// Solve for system topology from probe data.
///
/// Algorithm:
/// 1. Partition CPUs into CCXs by distance threshold (largest gap in distribution).
/// 2. Normalize all CCXs to same power-of-two size with ghost CPUs.
/// 3. Within each CCX, k-means cluster into hyperthread pairs by interference.
/// 4. Validate pairing success (≥75% paired) - if failed, disable hyperthreading.
/// 5. Detect stranding pattern (most common stride across pairs).
/// 6. Apply pattern to re-pair all CPUs consistently.
///
/// Returns a System with one package containing one die with multiple CCXs.
pub fn solve(
    probe_data: &ProbeData,
    config: &SolverConfig,
) -> Result<System> {
    let distances_vec = probe_data.cache_distances.as_ref()
        .ok_or_else(|| anyhow::anyhow!("No cache distance data available"))?;

    let distances = DistanceMatrix {
        cpu_ids: probe_data.cpu_ids.clone(),
        distances: distances_vec.clone(),
    };

    let cpu_ids = &distances.cpu_ids;
    let n = cpu_ids.len();

    if cpu_ids.is_empty() {
        return Ok(System::default());
    }

    // Step 1: Partition into CCXs based on distance threshold.
    let threshold = find_distance_threshold(&distances);
    eprintln!("Distance threshold for CCX clustering: {:.3}", threshold);

    let mut ccx_groups = cluster_into_ccxs(&distances, threshold);
    eprintln!("Found {} CCX groups", ccx_groups.len());

    for (i, ccx) in ccx_groups.iter().enumerate() {
        eprintln!("  CCX {}: {} CPUs", i, ccx.len());
    }

    let total_real_cpus = cpu_ids.len();

    // Step 2: Normalize CCX sizes to power-of-two with ghost cores.
    normalize_ccx_sizes(&mut ccx_groups);

    // Step 3: Match hyperthread pairs within each CCX.
    let cpu_index_map: std::collections::HashMap<u32, usize> =
        cpu_ids.iter().enumerate().map(|(i, &cpu)| (cpu, i)).collect();

    let mut ccx_with_cores: Vec<Vec<BTreeSet<u32>>> = Vec::new();
    let mut ht_enabled = false;

    if config.has_hyperthreading() && probe_data.has_hyperthread_data() {
        eprintln!("Attempting hyperthread pairing within CCXs...");

        for ccx_cpus in &ccx_groups {
            let pairs = match_hyperthread_pairs(
                ccx_cpus,
                &probe_data.hyperthread_slowdowns,
                &cpu_index_map,
                n,
            );
            ccx_with_cores.push(pairs);
        }

        // Step 4: Validate hyperthread pairing success.
        if is_hyperthread_pairing_successful(&ccx_with_cores, total_real_cpus) {
            eprintln!("Hyperthread pairing successful - HT enabled");
            ht_enabled = true;
        } else {
            eprintln!("Hyperthread pairing failed - disabling HT, treating all CPUs as solo cores");
            ccx_with_cores.clear();
        }
    }

    if !ht_enabled {
        eprintln!("Treating each CPU as a solo core");

        for ccx_cpus in &ccx_groups {
            let cores: Vec<BTreeSet<u32>> = ccx_cpus.iter().map(|&cpu| {
                let mut set = BTreeSet::new();
                set.insert(cpu);
                set
            }).collect();
            ccx_with_cores.push(cores);
        }
    }

    // Step 5: Detect stranding pattern (only if HT is enabled).
    if ht_enabled {
        if let Some(stride) = detect_stranding_pattern(&ccx_with_cores) {
            eprintln!("Detected stranding pattern: stride = {}", stride);

            // Step 6: Apply pattern to re-pair all CCXs consistently.
            apply_stranding_pattern(
                &mut ccx_with_cores,
                stride,
                &probe_data.hyperthread_slowdowns,
                &cpu_index_map,
                n,
            );
            eprintln!("Applied stranding pattern to all CCXs");
        } else {
            eprintln!("No consistent stranding pattern detected");
        }
    }

    let packages = vec![ccx_with_cores];

    Ok(build_topology(packages))
}

/// Compute expected distance between two CPUs based on topology hierarchy.
///
/// Used for calculating divergence between observed and expected distances.
pub fn topology_distance(system: &System, cpu_a: u32, cpu_b: u32) -> f64 {
    if cpu_a == cpu_b {
        return 0.0;
    }

    // Same physical core (hyperthreads).
    for core in system.iter_physical_cores() {
        let ids: Vec<u32> = core.logical_cores.iter().map(|lc| lc.id).collect();
        if ids.contains(&cpu_a) && ids.contains(&cpu_b) {
            return 0.1;
        }
    }

    // Same CCX.
    for complex in system.iter_complexes() {
        let ids = complex.logical_core_ids();
        if ids.contains(&cpu_a) && ids.contains(&cpu_b) {
            return 0.3;
        }
    }

    // Same die.
    for die in system.iter_dies() {
        let ids = die.logical_core_ids();
        if ids.contains(&cpu_a) && ids.contains(&cpu_b) {
            return 0.5;
        }
    }

    // Same NUMA node.
    for node in system.iter_numa_nodes() {
        let ids = node.logical_core_ids();
        if ids.contains(&cpu_a) && ids.contains(&cpu_b) {
            return 0.7;
        }
    }

    // Same package.
    for pkg in system.iter_packages() {
        let ids = pkg.logical_core_ids();
        if ids.contains(&cpu_a) && ids.contains(&cpu_b) {
            return 0.9;
        }
    }

    1.0
}

/// Calculate total squared divergence between observed and expected distances.
pub fn calculate_divergence(system: &System, observed: &DistanceMatrix) -> f64 {
    let mut total = 0.0;
    let n = observed.cpu_ids.len();

    for i in 0..n {
        for j in (i + 1)..n {
            let cpu_a = observed.cpu_ids[i];
            let cpu_b = observed.cpu_ids[j];
            let expected = topology_distance(system, cpu_a, cpu_b);
            let obs = observed.distances[i * n + j];
            let diff = expected - obs;
            total += diff * diff;
        }
    }

    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_distance_matrix() {
        let mut matrix = DistanceMatrix::new(vec![0, 1, 2, 3]);
        matrix.set(0, 1, 0.1);
        matrix.set(0, 2, 0.5);
        matrix.set(0, 3, 0.5);
        matrix.set(1, 2, 0.5);
        matrix.set(1, 3, 0.5);
        matrix.set(2, 3, 0.1);

        assert_eq!(matrix.get(0, 1), Some(0.1));
        assert_eq!(matrix.get(1, 0), Some(0.1));
        assert_eq!(matrix.get(2, 3), Some(0.1));
    }
}
