use crate::info::{CoreComplex, Die, LogicalCore, NumaNode, Package, PhysicalCore, System};
use crate::Result;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::info::parse_cpu_list;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::Path;

    const SYSFS_CPU_PATH: &str = "/sys/devices/system/cpu";
    const SYSFS_NODE_PATH: &str = "/sys/devices/system/node";

    /// Intermediate CPU data collected from sysfs.
    #[derive(Debug)]
    struct CpuData {
        id: u32,
        core_id: u32,
        package_id: u32,
        die_id: u32,
        numa_node_id: u32,
        l3_id: Option<u32>,
        cluster_id: Option<u32>,
    }

    fn read_sysfs_file(path: &Path) -> Result<String> {
        Ok(fs::read_to_string(path)?.trim().to_string())
    }

    fn read_sysfs_u32(path: &Path) -> Result<u32> {
        read_sysfs_file(path)?
            .parse()
            .map_err(|e| anyhow::anyhow!("failed to parse {:?}: {}", path, e))
    }

    fn read_sysfs_cpu_list(path: &Path) -> Result<BTreeSet<u32>> {
        Ok(parse_cpu_list(&read_sysfs_file(path)?))
    }

    fn enumerate_cpus() -> Result<Vec<u32>> {
        let online_path = Path::new(SYSFS_CPU_PATH).join("online");
        if online_path.exists() {
            let cpus = read_sysfs_cpu_list(&online_path)?;
            return Ok(cpus.into_iter().collect());
        }

        let mut cpus = Vec::new();
        for entry in fs::read_dir(SYSFS_CPU_PATH)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("cpu")
                && name[3..].chars().next().map_or(false, |c| c.is_ascii_digit())
            {
                if let Ok(id) = name[3..].parse::<u32>() {
                    let online_file = entry.path().join("online");
                    if !online_file.exists() || read_sysfs_file(&online_file)? == "1" {
                        cpus.push(id);
                    }
                }
            }
        }
        cpus.sort();
        Ok(cpus)
    }

    fn find_numa_node_for_cpu(cpu_id: u32) -> Result<u32> {
        let node_path = Path::new(SYSFS_NODE_PATH);
        if !node_path.exists() {
            return Ok(0);
        }

        for entry in fs::read_dir(node_path)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("node") {
                if let Ok(node_id) = name[4..].parse::<u32>() {
                    let cpulist_path = entry.path().join("cpulist");
                    if cpulist_path.exists() {
                        let cpus = read_sysfs_cpu_list(&cpulist_path)?;
                        if cpus.contains(&cpu_id) {
                            return Ok(node_id);
                        }
                    }
                }
            }
        }
        Ok(0)
    }

    fn read_l3_id(cpu_id: u32) -> Option<u32> {
        let cache_path = Path::new(SYSFS_CPU_PATH)
            .join(format!("cpu{}", cpu_id))
            .join("cache");

        if !cache_path.exists() {
            return None;
        }

        for entry in fs::read_dir(&cache_path).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("index") {
                let index_path = entry.path();
                let level = read_sysfs_u32(&index_path.join("level")).ok()?;
                if level == 3 {
                    return read_sysfs_u32(&index_path.join("id")).ok();
                }
            }
        }
        None
    }

    fn read_cpu_data(cpu_id: u32) -> Result<CpuData> {
        let cpu_path = Path::new(SYSFS_CPU_PATH).join(format!("cpu{}", cpu_id));
        let topo_path = cpu_path.join("topology");

        let core_id = read_sysfs_u32(&topo_path.join("core_id")).unwrap_or(0);
        let package_id = read_sysfs_u32(&topo_path.join("physical_package_id")).unwrap_or(0);
        let die_id = read_sysfs_u32(&topo_path.join("die_id")).unwrap_or(0);
        let cluster_id = read_sysfs_u32(&topo_path.join("cluster_id")).ok();

        let numa_node_id = find_numa_node_for_cpu(cpu_id).unwrap_or(0);
        let l3_id = read_l3_id(cpu_id);

        Ok(CpuData {
            id: cpu_id,
            core_id,
            package_id,
            die_id,
            numa_node_id,
            l3_id,
            cluster_id,
        })
    }

    fn read_numa_distances(node_id: u32) -> Vec<u32> {
        let distance_path = Path::new(SYSFS_NODE_PATH)
            .join(format!("node{}", node_id))
            .join("distance");

        if distance_path.exists() {
            read_sysfs_file(&distance_path)
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(|s| s.parse::<u32>().ok())
                .collect()
        } else {
            Vec::new()
        }
    }

    fn build_system(cpu_data: Vec<CpuData>) -> System {
        let mut packages: BTreeMap<
            u32,
            BTreeMap<u32, BTreeMap<u32, BTreeMap<u32, BTreeMap<u32, Vec<&CpuData>>>>>,
        > = BTreeMap::new();

        for cpu in &cpu_data {
            let complex_id = cpu.l3_id.or(cpu.cluster_id).unwrap_or(0);

            packages
                .entry(cpu.package_id)
                .or_default()
                .entry(cpu.numa_node_id)
                .or_default()
                .entry(cpu.die_id)
                .or_default()
                .entry(complex_id)
                .or_default()
                .entry(cpu.core_id)
                .or_default()
                .push(cpu);
        }

        let mut system_packages = Vec::new();

        for (pkg_id, numa_nodes) in packages {
            let mut pkg_numa_nodes = Vec::new();

            for (numa_id, dies) in numa_nodes {
                let mut numa_dies = Vec::new();

                for (die_id, complexes) in dies {
                    let mut die_complexes = Vec::new();

                    for (complex_id, cores) in complexes {
                        let mut complex_cores = Vec::new();

                        for (core_id, logical_cores) in cores {
                            let mut phys_core_logical = Vec::new();

                            for cpu in logical_cores {
                                phys_core_logical.push(LogicalCore { id: cpu.id });
                            }

                            phys_core_logical.sort_by_key(|lc| lc.id);

                            complex_cores.push(PhysicalCore {
                                id: core_id,
                                logical_cores: phys_core_logical,
                            });
                        }

                        complex_cores.sort_by_key(|c| c.id);

                        die_complexes.push(CoreComplex {
                            id: complex_id,
                            cores: complex_cores,
                        });
                    }

                    die_complexes.sort_by_key(|c| c.id);

                    numa_dies.push(Die {
                        id: die_id,
                        complexes: die_complexes,
                    });
                }

                numa_dies.sort_by_key(|d| d.id);

                let distances = read_numa_distances(numa_id);

                pkg_numa_nodes.push(NumaNode {
                    id: numa_id,
                    dies: numa_dies,
                    distances,
                });
            }

            pkg_numa_nodes.sort_by_key(|n| n.id);

            system_packages.push(Package {
                id: pkg_id,
                numa_nodes: pkg_numa_nodes,
            });
        }

        system_packages.sort_by_key(|p| p.id);

        System {
            packages: system_packages,
        }
    }

    pub fn read() -> Result<System> {
        let cpu_ids = enumerate_cpus()?;

        let mut cpu_data = Vec::with_capacity(cpu_ids.len());
        for cpu_id in cpu_ids {
            cpu_data.push(read_cpu_data(cpu_id)?);
        }

        Ok(build_system(cpu_data))
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::mem;
    use std::ptr;

    fn sysctl_u32(name: &str) -> Option<u32> {
        sysctl_u64(name).map(|v| v as u32)
    }

    fn sysctl_u64(name: &str) -> Option<u64> {
        let c_name = std::ffi::CString::new(name).ok()?;
        let mut value: u64 = 0;
        let mut size = mem::size_of::<u64>();

        let ret = unsafe {
            libc::sysctlbyname(
                c_name.as_ptr(),
                &mut value as *mut u64 as *mut libc::c_void,
                &mut size,
                ptr::null_mut(),
                0,
            )
        };

        if ret == 0 {
            Some(value)
        } else {
            None
        }
    }

    pub fn read() -> Result<System> {
        let logical_cpus = sysctl_u32("hw.logicalcpu").unwrap_or(1);
        let physical_cpus = sysctl_u32("hw.physicalcpu").unwrap_or(1);
        let threads_per_core = if physical_cpus > 0 {
            logical_cpus / physical_cpus
        } else {
            1
        };

        // Build a flat topology.
        let mut cores = Vec::new();
        let mut cpu_id = 0u32;

        for core_id in 0..physical_cpus {
            let mut logical_cores = Vec::new();
            for _ in 0..threads_per_core {
                logical_cores.push(LogicalCore { id: cpu_id });
                cpu_id += 1;
            }

            cores.push(PhysicalCore {
                id: core_id,
                logical_cores,
            });
        }

        // All cores in a single complex.
        let complex = CoreComplex { id: 0, cores };

        let die = Die {
            id: 0,
            complexes: vec![complex],
        };

        let numa_node = NumaNode {
            id: 0,
            dies: vec![die],
            distances: vec![10],
        };

        let package = Package {
            id: 0,
            numa_nodes: vec![numa_node],
        };

        Ok(System {
            packages: vec![package],
        })
    }
}

/// Read the system topology from OS-specific sources.
#[cfg(target_os = "linux")]
pub fn read() -> Result<System> {
    linux::read()
}

#[cfg(target_os = "macos")]
pub fn read() -> Result<System> {
    macos::read()
}
