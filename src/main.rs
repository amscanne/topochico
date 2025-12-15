use clap::{Parser, Subcommand};
use topochico::graph::SolverConfig;
use topochico::probe::ProbeConfig;
use topochico::Result;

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
    /// Measure and display pairwise CPU distances.
    Distances,
    /// Probe and display inferred topology.
    Solve,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Show => {
            let system = topochico::system::read()?;
            print!("{}", system);
        }
        Commands::Solve => {
            let system = topochico::system::read()?;
            let probe_config = ProbeConfig::default();

            eprintln!("Probing {} CPUs...", system.logical_core_count());
            let distances = topochico::probe::probe_distances(&system, &probe_config)?;

            eprintln!("Solving topology...");
            let solver_config = SolverConfig {
                threads_per_core: system.threads_per_core(),
                confidence_level: 0.95,
            };

            let inferred = topochico::graph::solve(&distances, &solver_config)?;
            print!("{}", inferred);
        }
        Commands::Distances => {
            let system = topochico::system::read()?;
            let config = ProbeConfig::default();

            eprintln!("Probing {} CPUs...", system.logical_core_count());
            let distances = topochico::probe::probe_distances(&system, &config)?;

            // Print as a compact color-coded matrix.
            let cpu_ids = &distances.cpu_ids;
            let n = cpu_ids.len();

            // Using ANSI 256-color codes for background.
            fn distance_to_color(d: f64) -> &'static str {
                if d < 0.1 {
                    "\x1b[48;5;129m" // Purple (closest)
                } else if d < 0.2 {
                    "\x1b[48;5;63m" // Blue-purple
                } else if d < 0.3 {
                    "\x1b[48;5;27m" // Blue
                } else if d < 0.4 {
                    "\x1b[48;5;34m" // Green
                } else if d < 0.5 {
                    "\x1b[48;5;118m" // Light green
                } else if d < 0.6 {
                    "\x1b[48;5;226m" // Yellow
                } else if d < 0.7 {
                    "\x1b[48;5;214m" // Orange-yellow
                } else if d < 0.8 {
                    "\x1b[48;5;208m" // Orange
                } else if d < 0.9 {
                    "\x1b[48;5;202m" // Red-orange
                } else {
                    "\x1b[48;5;196m" // Red (furthest)
                }
            }

            fn distance_to_digit(d: f64) -> char {
                let bucket = (d * 10.0).floor() as u32;
                char::from_digit(bucket.min(9), 10).unwrap_or('9')
            }

            const RESET: &str = "\x1b[0m";

            // Print matrix rows.
            for i in 0..n {
                for j in 0..n {
                    if i == j {
                        print!("\x1b[48;5;0m {}", RESET); // Black for diagonal
                    } else {
                        let dist = distances.get(cpu_ids[i], cpu_ids[j]).unwrap_or(1.0);
                        print!("{}{}{}", distance_to_color(dist), distance_to_digit(dist), RESET);
                    }
                }
                println!();
            }
        }
    }

    Ok(())
}
