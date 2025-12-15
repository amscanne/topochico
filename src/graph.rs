//! Graph-based topology solver.
//!
//! This module takes observed pairwise distances between logical cores and
//! builds a topology hierarchy bottom-up by detecting significant clusters.

use std::collections::BTreeSet;

use crate::info::{CoreComplex, Die, LogicalCore, NumaNode, Package, PhysicalCore, System};
use crate::Result;

/// A matrix of pairwise distances between logical cores.
///
/// Distances should be normalized (e.g., 0.0 = same core, 1.0 = max distance).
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

    /// Set the distance between two CPUs (symmetric).
    pub fn set(&mut self, cpu_a: u32, cpu_b: u32, distance: f64) {
        if let (Some(i), Some(j)) = (self.cpu_index(cpu_a), self.cpu_index(cpu_b)) {
            let n = self.cpu_ids.len();
            self.distances[i * n + j] = distance;
            self.distances[j * n + i] = distance;
        }
    }

    /// Get all distances from a set of CPUs to another set of CPUs (cross product).
    fn cross_distances(&self, set_a: &BTreeSet<u32>, set_b: &BTreeSet<u32>) -> Vec<f64> {
        let mut dists = Vec::new();
        for &a in set_a {
            for &b in set_b {
                if a != b {
                    if let Some(d) = self.get(a, b) {
                        dists.push(d);
                    }
                }
            }
        }
        dists
    }

    /// Get distances from a CPU to all CPUs in a set.
    fn distances_to_set(&self, cpu: u32, set: &BTreeSet<u32>) -> Vec<f64> {
        set.iter()
            .filter(|&&other| other != cpu)
            .filter_map(|&other| self.get(cpu, other))
            .collect()
    }

    /// Get distances from a CPU to all CPUs NOT in a set.
    fn distances_to_others(&self, cpu: u32, exclude: &BTreeSet<u32>) -> Vec<f64> {
        self.cpu_ids
            .iter()
            .filter(|&&other| other != cpu && !exclude.contains(&other))
            .filter_map(|&other| self.get(cpu, other))
            .collect()
    }
}

/// Configuration for the topology solver.
#[derive(Debug, Clone)]
pub struct SolverConfig {
    /// Number of threads per physical core (1 = no hyperthreading, 2 = SMT2, etc.).
    pub threads_per_core: usize,
    /// Confidence level for statistical significance (default: 0.99 for 99% confidence).
    pub confidence_level: f64,
}

impl SolverConfig {
    /// Returns true if hyperthreading is present.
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

/// Compute mean of a slice.
fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

/// Compute variance of a slice.
fn variance(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let m = mean(values);
    let sum_sq: f64 = values.iter().map(|&x| (x - m) * (x - m)).sum();
    sum_sq / (values.len() - 1) as f64
}

/// Perform Welch's t-test to compare two samples.
/// Returns true if sample_a is significantly LESS than sample_b at the given confidence level.
fn is_significantly_less(sample_a: &[f64], sample_b: &[f64], confidence: f64) -> bool {
    if sample_a.is_empty() || sample_b.is_empty() {
        return false;
    }

    let mean_a = mean(sample_a);
    let mean_b = mean(sample_b);

    // If mean_a >= mean_b, it's definitely not significantly less.
    if mean_a >= mean_b {
        return false;
    }

    let var_a = variance(sample_a);
    let var_b = variance(sample_b);
    let n_a = sample_a.len() as f64;
    let n_b = sample_b.len() as f64;

    // Welch's t-statistic.
    let se = (var_a / n_a + var_b / n_b).sqrt();
    if se < 1e-10 {
        // Very small SE means very tight distributions; if means differ, it's significant.
        return mean_a < mean_b;
    }

    let t = (mean_a - mean_b) / se;

    // Welch-Satterthwaite degrees of freedom.
    let num = (var_a / n_a + var_b / n_b).powi(2);
    let denom = (var_a / n_a).powi(2) / (n_a - 1.0) + (var_b / n_b).powi(2) / (n_b - 1.0);
    let df = if denom > 1e-10 { num / denom } else { 1.0 };

    // Approximate critical t-value for one-tailed test.
    // For high confidence (0.99) and reasonable df, t_crit is around 2.3-2.6.
    // Using a simple approximation for the inverse t-distribution.
    let t_crit = approximate_t_critical(confidence, df);

    // One-tailed test: t should be significantly negative (mean_a < mean_b).
    t < -t_crit
}

/// Approximate the critical t-value for a one-tailed test.
/// This is a rough approximation suitable for df > 2.
fn approximate_t_critical(confidence: f64, df: f64) -> f64 {
    // For 99% confidence, one-tailed, we need the 0.99 quantile.
    // Using approximation based on normal distribution for large df.
    let alpha = 1.0 - confidence;

    // Approximate inverse normal for common alpha values.
    let z = if alpha <= 0.001 {
        3.09
    } else if alpha <= 0.01 {
        2.33
    } else if alpha <= 0.05 {
        1.645
    } else {
        1.28
    };

    // Adjust for t-distribution (heavier tails for small df).
    if df > 30.0 {
        z
    } else {
        z * (1.0 + 1.0 / (4.0 * df))
    }
}

/// Cluster items bottom-up using statistical significance testing.
///
/// For each unclustered item, check if adding it to an existing cluster
/// results in statistically significantly lower within-cluster distances
/// compared to distances to items outside the cluster.
fn cluster_with_significance(
    items: &[BTreeSet<u32>],
    distances: &DistanceMatrix,
    config: &SolverConfig,
) -> Vec<Vec<BTreeSet<u32>>> {
    if items.is_empty() {
        return vec![];
    }

    if items.len() == 1 {
        return vec![items.to_vec()];
    }

    let mut clusters: Vec<Vec<BTreeSet<u32>>> = Vec::new();
    let mut unclustered: Vec<BTreeSet<u32>> = items.to_vec();

    while !unclustered.is_empty() {
        let item = unclustered.remove(0);

        // Find the best existing cluster for this item.
        let mut best_cluster_idx: Option<usize> = None;
        let mut best_significance = false;

        for (idx, cluster) in clusters.iter().enumerate() {
            // Compute distances from item to this cluster.
            let cluster_cpus: BTreeSet<u32> =
                cluster.iter().flat_map(|s| s.iter().copied()).collect();
            let item_cpus: BTreeSet<u32> = item.iter().copied().collect();

            let dists_to_cluster = distances.cross_distances(&item_cpus, &cluster_cpus);

            // Compute distances from item to everything else (not in this cluster).
            let mut other_cpus: BTreeSet<u32> = BTreeSet::new();
            for other_cluster in clusters.iter().enumerate().filter(|(i, _)| *i != idx) {
                for s in other_cluster.1 {
                    other_cpus.extend(s.iter().copied());
                }
            }
            for other_item in &unclustered {
                other_cpus.extend(other_item.iter().copied());
            }

            if other_cpus.is_empty() {
                // No other items to compare against; accept into cluster.
                best_cluster_idx = Some(idx);
                best_significance = true;
                break;
            }

            let dists_to_others = distances.cross_distances(&item_cpus, &other_cpus);

            // Test if distances to cluster are significantly less than to others.
            if is_significantly_less(&dists_to_cluster, &dists_to_others, config.confidence_level) {
                best_cluster_idx = Some(idx);
                best_significance = true;
                break;
            }
        }

        if best_significance {
            // Add to existing cluster.
            if let Some(idx) = best_cluster_idx {
                clusters[idx].push(item);
            }
        } else {
            // Start a new cluster.
            clusters.push(vec![item]);
        }
    }

    clusters
}

/// Detect hyperthread pairs using statistical significance.
///
/// For each CPU, test if its distances to one other CPU are significantly
/// lower than distances to all other CPUs.
fn detect_hyperthread_pairs(
    distances: &DistanceMatrix,
    config: &SolverConfig,
) -> Vec<BTreeSet<u32>> {
    let cpu_ids = &distances.cpu_ids;

    if !config.has_hyperthreading() || cpu_ids.len() < 2 {
        return cpu_ids.iter().map(|&id| [id].into_iter().collect()).collect();
    }

    let mut paired: BTreeSet<u32> = BTreeSet::new();
    let mut pairs: Vec<BTreeSet<u32>> = Vec::new();

    // For each CPU, find if it has a statistically significant closest neighbor.
    for &cpu in cpu_ids {
        if paired.contains(&cpu) {
            continue;
        }

        // Find the closest other CPU.
        let mut best_partner: Option<u32> = None;
        let mut best_dist = f64::MAX;

        for &other in cpu_ids {
            if other == cpu || paired.contains(&other) {
                continue;
            }
            if let Some(d) = distances.get(cpu, other) {
                if d < best_dist {
                    best_dist = d;
                    best_partner = Some(other);
                }
            }
        }

        if let Some(partner) = best_partner {
            // Test statistical significance.
            let partner_set: BTreeSet<u32> = [partner].into_iter().collect();
            let dists_to_partner = distances.distances_to_set(cpu, &partner_set);
            let dists_to_others = distances.distances_to_others(cpu, &partner_set);

            // Also check from partner's perspective.
            let cpu_set: BTreeSet<u32> = [cpu].into_iter().collect();
            let partner_dists_to_cpu = distances.distances_to_set(partner, &cpu_set);
            let partner_dists_to_others = distances.distances_to_others(partner, &cpu_set);

            let cpu_thinks_close =
                is_significantly_less(&dists_to_partner, &dists_to_others, config.confidence_level);
            let partner_thinks_close = is_significantly_less(
                &partner_dists_to_cpu,
                &partner_dists_to_others,
                config.confidence_level,
            );

            if cpu_thinks_close && partner_thinks_close {
                let mut pair = BTreeSet::new();
                pair.insert(cpu);
                pair.insert(partner);
                pairs.push(pair);
                paired.insert(cpu);
                paired.insert(partner);
            }
        }
    }

    // Remaining CPUs are solo.
    for &cpu in cpu_ids {
        if !paired.contains(&cpu) {
            pairs.push([cpu].into_iter().collect());
        }
    }

    pairs
}

/// Build a System topology from the clustered hierarchy.
fn build_topology(packages: Vec<Vec<Vec<BTreeSet<u32>>>>) -> System {
    let build_physical_core = |core_id: u32, cpu_ids: &BTreeSet<u32>| -> PhysicalCore {
        let logical_cores: Vec<LogicalCore> = cpu_ids
            .iter()
            .map(|&cpu_id| LogicalCore { id: cpu_id })
            .collect();

        PhysicalCore {
            id: core_id,
            logical_cores,
        }
    };

    let mut system_packages: Vec<Package> = Vec::new();

    for (pkg_idx, pkg_complexes) in packages.iter().enumerate() {
        let mut pkg_cores_by_complex: Vec<CoreComplex> = Vec::new();

        for (cx_idx, cx_cores) in pkg_complexes.iter().enumerate() {
            let mut cores: Vec<PhysicalCore> = Vec::new();

            for (core_idx, core_cpus) in cx_cores.iter().enumerate() {
                let core_id = (pkg_idx * 1000 + cx_idx * 100 + core_idx) as u32;
                cores.push(build_physical_core(core_id, core_cpus));
            }

            pkg_cores_by_complex.push(CoreComplex {
                id: cx_idx as u32,
                cores,
            });
        }

        let die = Die {
            id: 0,
            complexes: pkg_cores_by_complex,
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

/// Solve for a topology that best matches the observed distances.
///
/// Builds the hierarchy bottom-up using statistical significance testing:
/// 1. Detect hyperthread pairs (physical cores)
/// 2. Cluster physical cores into CCXs
/// 3. Cluster CCXs into packages
///
/// # Arguments
/// * `distances` - Observed pairwise distances between logical cores
/// * `config` - Solver configuration
///
/// # Returns
/// A new System topology that reflects the observed relationships.
pub fn solve(
    distances: &DistanceMatrix,
    config: &SolverConfig,
) -> Result<System> {
    let cpu_ids = &distances.cpu_ids;

    if cpu_ids.is_empty() {
        return Ok(System::default());
    }

    // Step 1: Detect hyperthread pairs (physical cores).
    let physical_cores = detect_hyperthread_pairs(distances, config);

    if physical_cores.len() <= 1 {
        let packages = vec![vec![physical_cores]];
        return Ok(build_topology(packages));
    }

    // Step 2: Cluster physical cores into CCXs using statistical significance.
    let ccx_clusters = cluster_with_significance(&physical_cores, distances, config);

    if ccx_clusters.len() <= 1 {
        let packages = vec![ccx_clusters];
        return Ok(build_topology(packages));
    }

    // Step 3: Cluster CCXs into packages.
    // Convert each CCX to a single set of CPUs for distance comparison.
    let ccx_as_sets: Vec<BTreeSet<u32>> = ccx_clusters
        .iter()
        .map(|ccx| ccx.iter().flat_map(|core| core.iter().copied()).collect())
        .collect();

    let package_clusters = cluster_with_significance(&ccx_as_sets, distances, config);

    // Map package clusters back to the full CCX structure.
    let packages: Vec<Vec<Vec<BTreeSet<u32>>>> = package_clusters
        .iter()
        .map(|pkg_ccx_sets| {
            pkg_ccx_sets
                .iter()
                .filter_map(|ccx_set| {
                    ccx_clusters.iter().find(|ccx| {
                        let ccx_flat: BTreeSet<u32> =
                            ccx.iter().flat_map(|c| c.iter().copied()).collect();
                        &ccx_flat == ccx_set
                    })
                })
                .cloned()
                .collect()
        })
        .collect();

    Ok(build_topology(packages))
}

/// Compute the expected distance between two CPUs based on the topology.
pub fn topology_distance(system: &System, cpu_a: u32, cpu_b: u32) -> f64 {
    if cpu_a == cpu_b {
        return 0.0;
    }

    for core in system.iter_physical_cores() {
        let ids: Vec<u32> = core.logical_cores.iter().map(|lc| lc.id).collect();
        if ids.contains(&cpu_a) && ids.contains(&cpu_b) {
            return 0.1;
        }
    }

    for complex in system.iter_complexes() {
        let ids = complex.logical_core_ids();
        if ids.contains(&cpu_a) && ids.contains(&cpu_b) {
            return 0.3;
        }
    }

    for die in system.iter_dies() {
        let ids = die.logical_core_ids();
        if ids.contains(&cpu_a) && ids.contains(&cpu_b) {
            return 0.5;
        }
    }

    for node in system.iter_numa_nodes() {
        let ids = node.logical_core_ids();
        if ids.contains(&cpu_a) && ids.contains(&cpu_b) {
            return 0.7;
        }
    }

    for pkg in system.iter_packages() {
        let ids = pkg.logical_core_ids();
        if ids.contains(&cpu_a) && ids.contains(&cpu_b) {
            return 0.9;
        }
    }

    1.0
}

/// Calculate the total divergence between observed and expected distances.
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

    #[test]
    fn test_welch_t_test() {
        // Clearly different distributions.
        let a = vec![0.1, 0.12, 0.11, 0.09, 0.1];
        let b = vec![0.5, 0.52, 0.48, 0.51, 0.49];

        assert!(is_significantly_less(&a, &b, 0.99));
        assert!(!is_significantly_less(&b, &a, 0.99));
    }

    #[test]
    fn test_detect_hyperthread_pairs() {
        let mut matrix = DistanceMatrix::new(vec![0, 1, 2, 3]);
        matrix.set(0, 1, 0.05);
        matrix.set(2, 3, 0.05);
        matrix.set(0, 2, 0.5);
        matrix.set(0, 3, 0.5);
        matrix.set(1, 2, 0.5);
        matrix.set(1, 3, 0.5);

        let config = SolverConfig {
            threads_per_core: 2,
            ..Default::default()
        };

        let pairs = detect_hyperthread_pairs(&matrix, &config);
        assert_eq!(pairs.len(), 2);

        let pair_01 = pairs.iter().any(|p| p.contains(&0) && p.contains(&1));
        let pair_23 = pairs.iter().any(|p| p.contains(&2) && p.contains(&3));
        assert!(pair_01);
        assert!(pair_23);
    }
}
