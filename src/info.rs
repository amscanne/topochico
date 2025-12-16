use std::collections::BTreeSet;
use std::fmt;

/// A logical CPU (hardware thread).
#[derive(Debug, Clone)]
pub struct LogicalCore {
    /// Logical CPU ID.
    pub id: u32,
}

/// A physical core containing one or more logical cores (hyperthreads).
#[derive(Debug, Clone)]
pub struct PhysicalCore {
    /// Core ID (unique within package).
    pub id: u32,
    /// Logical cores (hyperthreads) on this physical core.
    pub logical_cores: Vec<LogicalCore>,
}

/// A core complex (CCX) - a group of cores sharing L3 cache.
#[derive(Debug, Clone)]
pub struct CoreComplex {
    /// Complex ID (derived from L3 cache ID or cluster ID).
    pub id: u32,
    /// Physical cores in this complex.
    pub cores: Vec<PhysicalCore>,
}

/// A die within a package.
#[derive(Debug, Clone)]
pub struct Die {
    /// Die ID.
    pub id: u32,
    /// Core complexes on this die.
    pub complexes: Vec<CoreComplex>,
}

/// A NUMA node.
#[derive(Debug, Clone)]
pub struct NumaNode {
    /// NUMA node ID.
    pub id: u32,
    /// Dies in this NUMA node.
    pub dies: Vec<Die>,
    /// Distances to other NUMA nodes (indexed by node ID).
    pub distances: Vec<u32>,
}

/// A physical package (socket).
#[derive(Debug, Clone)]
pub struct Package {
    /// Package ID.
    pub id: u32,
    /// NUMA nodes in this package.
    pub numa_nodes: Vec<NumaNode>,
}

/// The complete system topology as a hierarchical graph.
#[derive(Debug, Clone, Default)]
pub struct System {
    /// Physical packages (sockets) in the system.
    pub packages: Vec<Package>,
}

impl System {
    /// Returns total number of logical CPUs.
    pub fn logical_core_count(&self) -> usize {
        self.iter_logical_cores().count()
    }

    /// Returns total number of physical cores.
    pub fn physical_core_count(&self) -> usize {
        self.iter_physical_cores().count()
    }

    /// Returns total number of core complexes.
    pub fn complex_count(&self) -> usize {
        self.iter_complexes().count()
    }

    /// Returns total number of NUMA nodes.
    pub fn numa_node_count(&self) -> usize {
        self.iter_numa_nodes().count()
    }

    /// Returns true if hyperthreading is enabled.
    pub fn has_hyperthreading(&self) -> bool {
        self.iter_physical_cores()
            .any(|c| c.logical_cores.len() > 1)
    }

    /// Returns the number of threads per core.
    pub fn threads_per_core(&self) -> usize {
        self.iter_physical_cores()
            .map(|c| c.logical_cores.len())
            .max()
            .unwrap_or(1)
    }

    /// Iterate over all packages.
    pub fn iter_packages(&self) -> impl Iterator<Item = &Package> {
        self.packages.iter()
    }

    /// Iterate over all NUMA nodes.
    pub fn iter_numa_nodes(&self) -> impl Iterator<Item = &NumaNode> {
        self.packages.iter().flat_map(|p| p.numa_nodes.iter())
    }

    /// Iterate over all dies.
    pub fn iter_dies(&self) -> impl Iterator<Item = &Die> {
        self.iter_numa_nodes().flat_map(|n| n.dies.iter())
    }

    /// Iterate over all core complexes.
    pub fn iter_complexes(&self) -> impl Iterator<Item = &CoreComplex> {
        self.iter_dies().flat_map(|d| d.complexes.iter())
    }

    /// Iterate over all physical cores.
    pub fn iter_physical_cores(&self) -> impl Iterator<Item = &PhysicalCore> {
        self.iter_complexes().flat_map(|c| c.cores.iter())
    }

    /// Iterate over all logical cores.
    pub fn iter_logical_cores(&self) -> impl Iterator<Item = &LogicalCore> {
        self.iter_physical_cores()
            .flat_map(|c| c.logical_cores.iter())
    }

    /// Get all logical core IDs as a sorted set.
    pub fn logical_core_ids(&self) -> BTreeSet<u32> {
        self.iter_logical_cores().map(|c| c.id).collect()
    }

    /// Find the hyperthread sibling(s) for a given logical core.
    pub fn hyperthread_siblings(&self, cpu_id: u32) -> Vec<u32> {
        for core in self.iter_physical_cores() {
            if core.logical_cores.iter().any(|lc| lc.id == cpu_id) {
                return core
                    .logical_cores
                    .iter()
                    .filter(|lc| lc.id != cpu_id)
                    .map(|lc| lc.id)
                    .collect();
            }
        }
        Vec::new()
    }
}

impl PhysicalCore {
    /// Get logical core IDs on this physical core.
    pub fn logical_core_ids(&self) -> BTreeSet<u32> {
        self.logical_cores.iter().map(|c| c.id).collect()
    }
}

impl CoreComplex {
    /// Get all logical core IDs in this complex.
    pub fn logical_core_ids(&self) -> BTreeSet<u32> {
        self.cores
            .iter()
            .flat_map(|c| c.logical_cores.iter().map(|lc| lc.id))
            .collect()
    }
}

impl Die {
    /// Get all logical core IDs on this die.
    pub fn logical_core_ids(&self) -> BTreeSet<u32> {
        self.complexes
            .iter()
            .flat_map(|c| c.logical_core_ids())
            .collect()
    }
}

impl NumaNode {
    /// Get all logical core IDs in this NUMA node.
    pub fn logical_core_ids(&self) -> BTreeSet<u32> {
        self.dies.iter().flat_map(|d| d.logical_core_ids()).collect()
    }
}

impl Package {
    /// Get all logical core IDs in this package.
    pub fn logical_core_ids(&self) -> BTreeSet<u32> {
        self.numa_nodes
            .iter()
            .flat_map(|n| n.logical_core_ids())
            .collect()
    }
}

impl fmt::Display for System {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.display_tree())
    }
}

impl System {
    /// Display the topology hierarchy as a visual tree.
    ///
    /// Flattens NUMA and Die levels when they have only one element.
    /// Always shows Package and CCX levels.
    /// Shows physical cores as hyperthread pairs (e.g., "0/40").
    pub fn display_tree(&self) -> String {
        let mut out = String::new();

        for (pkg_idx, pkg) in self.packages.iter().enumerate() {
            let is_last_pkg = pkg_idx == self.packages.len() - 1;

            // Always print package header.
            out.push_str(&format!("Package {}\n", pkg.id));

            // Determine if we should show NUMA level (more than one NUMA node).
            let show_numa = pkg.numa_nodes.len() > 1;

            // Determine if we should show Die level (any NUMA has more than one die).
            let show_die = pkg.numa_nodes.iter().any(|n| n.dies.len() > 1);

            for (numa_idx, numa) in pkg.numa_nodes.iter().enumerate() {
                let is_last_numa = numa_idx == pkg.numa_nodes.len() - 1;

                if show_numa {
                    let numa_branch = if is_last_numa && !show_die { "└── " } else { "├── " };
                    out.push_str(&format!("{}NUMA {}\n", numa_branch, numa.id));
                }

                for (die_idx, die) in numa.dies.iter().enumerate() {
                    let is_last_die = die_idx == numa.dies.len() - 1;

                    if show_die {
                        let mut prefix = String::new();
                        if show_numa {
                            prefix.push_str(if is_last_numa { "    " } else { "│   " });
                        }
                        let die_branch = if is_last_die { "└── " } else { "├── " };
                        out.push_str(&format!("{}{}Die {}\n", prefix, die_branch, die.id));
                    }

                    for (ccx_idx, ccx) in die.complexes.iter().enumerate() {
                        let is_last_ccx = ccx_idx == die.complexes.len() - 1;

                        // Build prefix based on parent levels.
                        let mut prefix = String::new();
                        if show_numa {
                            prefix.push_str(if is_last_numa { "    " } else { "│   " });
                        }
                        if show_die {
                            prefix.push_str(if is_last_die { "    " } else { "│   " });
                        }

                        let ccx_branch = if is_last_ccx { "└── " } else { "├── " };

                        // Format cores as hyperthread pairs.
                        let cores_str: Vec<String> = ccx
                            .cores
                            .iter()
                            .map(|core| {
                                let ids: Vec<String> =
                                    core.logical_cores.iter().map(|lc| lc.id.to_string()).collect();
                                if ids.len() > 1 {
                                    ids.join("/")
                                } else {
                                    ids.into_iter().next().unwrap_or_default()
                                }
                            })
                            .collect();

                        // Use "CCX" when showing individual complexes.
                        // Show "Die" label only when we're actually displaying separate dies.
                        let level_name = "CCX";

                        out.push_str(&format!(
                            "{}{}{} {}: {}\n",
                            prefix,
                            ccx_branch,
                            level_name,
                            ccx.id,
                            cores_str.join(" ")
                        ));
                    }
                }
            }

            // Add blank line between packages.
            if !is_last_pkg {
                out.push('\n');
            }
        }

        out
    }
}

/// Format a set of CPU IDs as a compact range list (e.g., "0-3,8-11").
pub fn format_cpu_list(cpus: &BTreeSet<u32>) -> String {
    if cpus.is_empty() {
        return String::new();
    }

    let mut result = Vec::new();
    let mut iter = cpus.iter().copied();
    let mut range_start = iter.next().unwrap();
    let mut range_end = range_start;

    for cpu in iter {
        if cpu == range_end + 1 {
            range_end = cpu;
        } else {
            if range_start == range_end {
                result.push(format!("{}", range_start));
            } else {
                result.push(format!("{}-{}", range_start, range_end));
            }
            range_start = cpu;
            range_end = cpu;
        }
    }

    if range_start == range_end {
        result.push(format!("{}", range_start));
    } else {
        result.push(format!("{}-{}", range_start, range_end));
    }

    result.join(",")
}

/// Parse a CPU list string (e.g., "0-3,8-11") into a set of CPU IDs.
pub fn parse_cpu_list(s: &str) -> BTreeSet<u32> {
    let mut result = BTreeSet::new();
    let s = s.trim();
    if s.is_empty() {
        return result;
    }

    for part in s.split(',') {
        let part = part.trim();
        if part.contains('-') {
            let mut split = part.splitn(2, '-');
            if let (Some(start), Some(end)) = (split.next(), split.next()) {
                if let (Ok(start), Ok(end)) = (start.parse::<u32>(), end.parse::<u32>()) {
                    for i in start..=end {
                        result.insert(i);
                    }
                }
            }
        } else if let Ok(cpu) = part.parse::<u32>() {
            result.insert(cpu);
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cpu_list() {
        assert_eq!(parse_cpu_list("0-3"), [0, 1, 2, 3].into_iter().collect());
        assert_eq!(parse_cpu_list("0,2,4"), [0, 2, 4].into_iter().collect());
        assert_eq!(
            parse_cpu_list("0-2,8-10"),
            [0, 1, 2, 8, 9, 10].into_iter().collect()
        );
    }

    #[test]
    fn test_format_cpu_list() {
        assert_eq!(format_cpu_list(&[0, 1, 2, 3].into_iter().collect()), "0-3");
        assert_eq!(format_cpu_list(&[0, 2, 4].into_iter().collect()), "0,2,4");
        assert_eq!(
            format_cpu_list(&[0, 1, 2, 8, 9, 10].into_iter().collect()),
            "0-2,8-10"
        );
    }
}
