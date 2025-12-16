use clap::{Parser, Subcommand};
use std::path::PathBuf;
use topochico::{ProbeData, Prober};
use topochico::Result;

/// Expand tilde (~) in paths to home directory.
fn expand_path(path: PathBuf) -> PathBuf {
    if let Some(s) = path.to_str() {
        PathBuf::from(shellexpand::tilde(s).into_owned())
    } else {
        path
    }
}

#[derive(Parser)]
#[command(name = "topochico")]
#[command(about = "System topology tool")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Display the system topology.
    Show,

    /// Probe system topology and save the results.
    ///
    /// Loads existing probe file if present and only probes missing sections.
    Probe {
        /// Path to probe file (will be created or updated).
        #[arg(long, default_value = "~/.cache/topochico.json")]
        output: PathBuf,

        /// Number of iterations per measurement.
        #[arg(long, default_value = "100")]
        iters: u64,

        /// Batch size for measurements.
        #[arg(long, default_value = "10")]
        batch: u64,

        /// Force re-probe cache distances.
        #[arg(long)]
        caches: bool,

        /// Force re-probe hyperthread data.
        #[arg(long)]
        hyperthreads: bool,
    },

    /// Display a color-coded heatmap of CPU distances.
    Heatmap {
        /// Path to the probe file.
        #[arg(long, default_value = "~/.cache/topochico.json")]
        input: PathBuf,
    },

    /// Solve topology from probed data.
    Solve {
        /// Path to the probe file.
        #[arg(long, default_value = "~/.cache/topochico.json")]
        input: PathBuf,

        /// Slowdown threshold for identifying hyperthreads.
        #[arg(long, default_value = "1.3")]
        threshold: f64,
    },

    /// Manage sched_ext scheduler.
    ///
    /// Load, unload, or check status of the topology-aware sched_ext scheduler.
    /// Requires the 'sched' feature to be enabled at compile time.
    #[cfg(feature = "sched")]
    Sched {
        #[command(subcommand)]
        action: SchedAction,
    },
}

#[cfg(feature = "sched")]
#[derive(Subcommand)]
enum SchedAction {
    /// Load and enable the scheduler with detected topology.
    ///
    /// Detects system topology, populates BPF maps, attaches the scheduler,
    /// and pins it for persistence. The loader can exit after pinning.
    Load {
        /// Pin path for scheduler persistence.
        #[arg(long, default_value = "/sys/fs/bpf/topochico")]
        pin: PathBuf,

        /// Use probed topology instead of reading from system.
        ///
        /// When enabled, loads topology from probe data and solves it.
        #[arg(long)]
        probed: bool,

        /// Path to the probe file (only used with --probed).
        #[arg(long, default_value = "~/.cache/topochico.json")]
        input: PathBuf,
    },

    /// Unload the scheduler.
    ///
    /// Unpins the scheduler, causing it to detach and revert to CFS.
    Unload {
        /// Pin path of the scheduler to unload.
        #[arg(long, default_value = "/sys/fs/bpf/topochico")]
        pin: PathBuf,
    },

    /// Show scheduler status.
    ///
    /// Displays whether sched_ext is active and which scheduler is loaded.
    Status,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Show => {
            let system = topochico::system::read()?;
            print!("{}", system);
        }
        Commands::Probe {
            output,
            iters,
            batch,
            caches,
            hyperthreads,
        } => {
            let output = expand_path(output);
            run_probe(&output, iters, batch, caches, hyperthreads)?;
        }
        Commands::Heatmap { input } => {
            let input = expand_path(input);

            // Auto-probe if file doesn't exist.
            if !input.exists() {
                eprintln!("Probe file not found, running probe...");
                run_probe(&input, 100, 10, false, false)?;
            }

            let probe_data = ProbeData::load_from_file(&input)?;

            if !probe_data.has_cache_data() {
                return Err(anyhow::anyhow!("No cache distance data in probe file"));
            }

            topochico::print_heatmap(&probe_data);
        }
        Commands::Solve { input, threshold: _ } => {
            let input = expand_path(input);

            // Auto-probe if file doesn't exist.
            if !input.exists() {
                eprintln!("Probe file not found, running probe...");
                run_probe(&input, 100, 10, false, false)?;
            }

            let probe_data = ProbeData::load_from_file(&input)?;

            if !probe_data.has_cache_data() {
                return Err(anyhow::anyhow!("No cache distance data in probe file"));
            }

            // Detect HT from the data if available.
            let threads_per_core = if probe_data.has_hyperthread_data() { 2 } else { 1 };
            let config = topochico::graph::SolverConfig {
                threads_per_core,
                confidence_level: 0.99,
            };

            eprintln!("Solving topology...");
            let system = topochico::graph::solve(&probe_data, &config)?;
            print!("{}", system);
        }
        #[cfg(feature = "sched")]
        Commands::Sched { action } => {
            match action {
                SchedAction::Load { pin, probed, input } => {
                    let system = if probed {
                        // Use probed topology
                        let input = expand_path(input);

                        // Auto-probe if file doesn't exist
                        if !input.exists() {
                            eprintln!("Probe file not found, running probe...");
                            run_probe(&input, 100, 10, false, false)?;
                        }

                        let probe_data = ProbeData::load_from_file(&input)?;

                        if !probe_data.has_cache_data() {
                            return Err(anyhow::anyhow!("No cache distance data in probe file"));
                        }

                        let threads_per_core = if probe_data.has_hyperthread_data() { 2 } else { 1 };
                        let config = topochico::graph::SolverConfig {
                            threads_per_core,
                            confidence_level: 0.99,
                        };

                        eprintln!("Solving topology from probe data...");
                        topochico::graph::solve(&probe_data, &config)?
                    } else {
                        // Read from system
                        eprintln!("Reading topology from system...");
                        topochico::system::read()?
                    };

                    eprintln!(
                        "Detected topology: {} packages, {} NUMA nodes, {} CCXs, {} cores, {} CPUs",
                        system.packages.len(),
                        system.numa_node_count(),
                        system.complex_count(),
                        system.physical_core_count(),
                        system.logical_core_count()
                    );

                    // Load and configure the BPF scheduler
                    eprintln!("Loading BPF scheduler...");
                    let mut loader = topochico::SchedLoader::new()?;

                    eprintln!("Populating topology maps...");
                    loader.populate_topology(&system)?;

                    eprintln!("Attaching scheduler...");
                    loader.attach()?;

                    eprintln!("Pinning to {:?}...", pin);
                    loader.pin(&pin)?;

                    eprintln!();
                    eprintln!("Scheduler loaded and pinned successfully!");
                    eprintln!("The scheduler will persist after this process exits.");
                    eprintln!("To unload: topochico sched unload");
                }
                #[cfg(feature = "sched")]
                SchedAction::Unload { pin } => {
                    eprintln!("Unpinning scheduler from {:?}...", pin);
                    topochico::sched::unpin(&pin)?;
                    eprintln!("Scheduler unloaded. System reverted to default scheduler.");
                }
                SchedAction::Status => {
                    if let Some(state) = topochico::sched::get_state() {
                        println!("sched_ext state: {}", state);
                    } else {
                        println!("sched_ext: not available (kernel may not support it)");
                    }

                    if let Some(name) = topochico::sched::get_scheduler_name() {
                        println!("Active scheduler: {}", name);
                    }

                    if topochico::sched::is_active() {
                        println!("Status: ACTIVE");
                    } else {
                        println!("Status: INACTIVE");
                    }
                }
            }
        }
    }

    Ok(())
}

/// Run the probe and save to file.
fn run_probe(
    output: &std::path::Path,
    iters: u64,
    batch: u64,
    force_caches: bool,
    force_hyperthreads: bool,
) -> Result<()> {
    let system = topochico::system::read()?;
    let cpu_ids: Vec<u32> = system.logical_core_ids().into_iter().collect();

    // Load existing probe data if file exists.
    let mut probe_data = if output.exists() {
        eprintln!("Loading existing probe data from {:?}...", output);
        let loaded = ProbeData::load_from_file(output)?;

        // Verify CPU IDs match
        if loaded.cpu_ids != cpu_ids {
            eprintln!("Warning: CPU IDs in file don't match current system. Creating new probe data.");
            ProbeData::new(cpu_ids)
        } else {
            loaded
        }
    } else {
        eprintln!("Creating new probe data...");
        ProbeData::new(cpu_ids)
    };

    // Check what needs to be probed.
    let need_caches = force_caches || !probe_data.has_cache_data();
    let need_hyperthreads = force_hyperthreads || !probe_data.has_hyperthread_data();

    if !need_caches && !need_hyperthreads {
        eprintln!("All probe data already present. Use --caches or --hyperthreads to force re-probe.");
        return Ok(());
    }

    // Initialize prober if we need to probe anything.
    eprintln!("Creating prober...");
    let prober = Prober::new(&system)?;

    // Probe caches if needed.
    if need_caches {
        if force_caches {
            eprintln!("Re-probing caches (forced)...");
        } else {
            eprintln!("Probing caches...");
        }
        let distances = prober.probe_caches(iters, batch)?;
        probe_data.cache_distances = Some(distances);
    } else {
        eprintln!("Cache data already present, skipping.");
    }

    // Probe hyperthreads if needed.
    if need_hyperthreads {
        if force_hyperthreads {
            eprintln!("Re-probing hyperthreads (forced)...");
        } else {
            eprintln!("Probing hyperthreads...");
        }
        let slowdowns = prober.probe_hyperthreads(iters, batch)?;
        probe_data.hyperthread_slowdowns = Some(slowdowns);
    } else {
        eprintln!("Hyperthread data already present, skipping.");
    }

    // Save the updated probe data.
    eprintln!("Saving probe data...");
    probe_data.save_to_file(output)?;
    eprintln!("Saved to {:?}", output);

    Ok(())
}
