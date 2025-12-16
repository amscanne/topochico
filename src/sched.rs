//! sched_ext scheduler loader for topochico
//!
//! Loads the BPF scheduler, populates topology maps from the detected System,
//! and pins the scheduler for persistence after the loader exits.

use crate::{info::System, Result};
use std::fs;
use std::path::Path;

#[cfg(feature = "sched")]
use libbpf_rs::{Link, MapCore, MapFlags, Object, ObjectBuilder};

/// Default pin path for the scheduler.
pub const DEFAULT_PIN_PATH: &str = "/sys/fs/bpf/topochico";

/// sched_ext state file.
const SCHED_EXT_STATE: &str = "/sys/kernel/sched_ext/state";

/// Embedded BPF object (compiled by build.rs).
#[cfg(feature = "sched")]
const BPF_OBJ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sched.bpf.o"));

/// CCX mask structure matching BPF side (4 x u64 = 256 bits).
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct CcxMask {
    bits: [u64; 4],
}

impl CcxMask {
    fn set_cpu(&mut self, cpu: u32) {
        if cpu < 256 {
            let word = (cpu / 64) as usize;
            let bit = cpu % 64;
            self.bits[word] |= 1u64 << bit;
        }
    }

    fn as_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                self as *const CcxMask as *const u8,
                std::mem::size_of::<CcxMask>(),
            )
        }
    }
}

/// BPF scheduler loader.
#[cfg(feature = "sched")]
pub struct SchedLoader {
    obj: Object,
    link: Option<Link>,
}

#[cfg(feature = "sched")]
impl SchedLoader {
    /// Create a new loader with the embedded BPF object.
    pub fn new() -> Result<Self> {
        let obj = ObjectBuilder::default()
            .open_memory(BPF_OBJ)?
            .load()?;

        Ok(Self { obj, link: None })
    }

    /// Populate topology maps from detected System.
    pub fn populate_topology(&mut self, system: &System) -> Result<()> {
        // Get map references by iterating through maps
        let cpu_to_ccx = self.obj.maps()
            .find(|m| m.name() == "cpu_to_ccx")
            .ok_or_else(|| anyhow::anyhow!("Map 'cpu_to_ccx' not found"))?;
        let cpu_smt_sibling = self.obj.maps()
            .find(|m| m.name() == "cpu_smt_sibling")
            .ok_or_else(|| anyhow::anyhow!("Map 'cpu_smt_sibling' not found"))?;
        let ccx_cpumask = self.obj.maps()
            .find(|m| m.name() == "ccx_cpumask")
            .ok_or_else(|| anyhow::anyhow!("Map 'ccx_cpumask' not found"))?;
        let config_nr_ccxs = self.obj.maps()
            .find(|m| m.name() == "config_nr_ccxs")
            .ok_or_else(|| anyhow::anyhow!("Map 'config_nr_ccxs' not found"))?;
        let config_nr_cpus = self.obj.maps()
            .find(|m| m.name() == "config_nr_cpus")
            .ok_or_else(|| anyhow::anyhow!("Map 'config_nr_cpus' not found"))?;

        // Initialize all SMT siblings to -1 (no sibling).
        for cpu in 0..256u32 {
            let neg: i32 = -1;
            let _ = cpu_smt_sibling.update(
                &cpu.to_ne_bytes(),
                &neg.to_ne_bytes(),
                MapFlags::ANY,
            );
        }

        let mut ccx_idx: u32 = 0;
        let mut max_cpu: u32 = 0;

        for ccx in system.iter_complexes() {
            let mut mask = CcxMask::default();

            for core in &ccx.cores {
                // Filter out ghost CPUs - they don't exist in the real system
                let cpus: Vec<u32> = core.logical_cores
                    .iter()
                    .map(|c| c.id)
                    .filter(|&id| !crate::is_ghost_cpu(id))
                    .collect();

                if cpus.is_empty() {
                    continue;
                }

                for &cpu in &cpus {
                    // Track max CPU ID.
                    max_cpu = max_cpu.max(cpu);

                    // Set bit in CCX mask.
                    mask.set_cpu(cpu);

                    // Map CPU -> CCX.
                    cpu_to_ccx.update(
                        &cpu.to_ne_bytes(),
                        &ccx_idx.to_ne_bytes(),
                        MapFlags::ANY,
                    )?;
                }

                // Map SMT siblings (2-way SMT).
                if cpus.len() >= 2 {
                    // For 2-way SMT, map each to the other.
                    let a = cpus[0] as i32;
                    let b = cpus[1] as i32;
                    cpu_smt_sibling.update(
                        &cpus[0].to_ne_bytes(),
                        &b.to_ne_bytes(),
                        MapFlags::ANY,
                    )?;
                    cpu_smt_sibling.update(
                        &cpus[1].to_ne_bytes(),
                        &a.to_ne_bytes(),
                        MapFlags::ANY,
                    )?;
                }
            }

            // Store CCX mask.
            ccx_cpumask.update(
                &ccx_idx.to_ne_bytes(),
                mask.as_bytes(),
                MapFlags::ANY,
            )?;

            ccx_idx += 1;
        }

        // Set configuration values.
        let key = 0u32;
        config_nr_ccxs.update(
            &key.to_ne_bytes(),
            &ccx_idx.to_ne_bytes(),
            MapFlags::ANY,
        )?;
        config_nr_cpus.update(
            &key.to_ne_bytes(),
            &(max_cpu + 1).to_ne_bytes(),
            MapFlags::ANY,
        )?;

        Ok(())
    }

    /// Attach the scheduler.
    pub fn attach(&mut self) -> Result<()> {
        // Find and attach the struct_ops map.
        let mut map = self.obj.maps_mut()
            .find(|m| m.name() == "topo_ops")
            .ok_or_else(|| anyhow::anyhow!("Map 'topo_ops' not found. Is the BPF program compiled correctly?"))?;

        let link = map.attach_struct_ops()?;
        self.link = Some(link);

        Ok(())
    }

    /// Pin the scheduler link for persistence.
    pub fn pin<P: AsRef<Path>>(&mut self, path: P) -> Result<()> {
        let link = self.link.as_mut()
            .ok_or_else(|| anyhow::anyhow!("Scheduler not attached. Call attach() first."))?;

        // Create parent directories if needed
        if let Some(parent) = path.as_ref().parent() {
            fs::create_dir_all(parent)?;
        }

        link.pin(path.as_ref())?;
        Ok(())
    }

    /// Detach the scheduler.
    pub fn detach(&mut self) {
        self.link = None;
    }
}

/// Unpin a previously pinned scheduler.
pub fn unpin<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    if path.exists() {
        fs::remove_file(path)?;
        Ok(())
    } else {
        Err(anyhow::anyhow!("Pin path does not exist: {:?}", path))
    }
}

/// Check if sched_ext is currently active.
pub fn is_active() -> bool {
    if let Ok(state) = fs::read_to_string(SCHED_EXT_STATE) {
        state.trim() == "enabled"
    } else {
        false
    }
}

/// Get the current sched_ext state.
pub fn get_state() -> Option<String> {
    fs::read_to_string(SCHED_EXT_STATE)
        .ok()
        .map(|s| s.trim().to_string())
}

/// Get the current sched_ext scheduler name.
pub fn get_scheduler_name() -> Option<String> {
    fs::read_to_string("/sys/kernel/sched_ext/root/ops")
        .ok()
        .map(|s| s.trim().to_string())
}
