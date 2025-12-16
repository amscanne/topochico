//! Distance heatmap visualization.

use crate::probe::ProbeData;

/// Print a color-coded distance heatmap from probe data.
///
/// Shows cache distances as colored digits. If slowdown data is available,
/// displays slowdown values in the upper-right triangle.
pub fn print_heatmap(probe_data: &ProbeData) {
    let distances = match probe_data.cache_distances.as_ref() {
        Some(d) => d,
        None => {
            eprintln!("No cache distance data available");
            return;
        }
    };

    let cpu_ids = &probe_data.cpu_ids;
    let n = cpu_ids.len();

    const RESET: &str = "\x1b[0m";

    // Print matrix rows.
    for i in 0..n {
        for j in 0..n {
            if i == j {
                print!("\x1b[48;5;0m {}", RESET); // Black for diagonal.
            } else if i < j {
                // Upper triangle: show slowdown if available
                if let Some(ref slowdowns) = probe_data.hyperthread_slowdowns {
                    let slowdown = slowdowns[i * n + j];
                    if slowdown > 0.0 {
                        print_slowdown_cell(slowdown);
                    } else {
                        let dist = distances[i * n + j];
                        print_distance_cell(dist);
                    }
                } else {
                    let dist = distances[i * n + j];
                    print_distance_cell(dist);
                }
            } else {
                // Lower triangle: show distance
                let dist = distances[i * n + j];
                print_distance_cell(dist);
            }
        }
        println!();
    }
}

/// Print a single cell showing cache distance with matching color.
fn print_distance_cell(distance: f64) {
    let (color, digit) = distance_to_color_and_char(distance);
    print!("{}{}\x1b[0m", color, digit);
}

/// Print a single cell showing slowdown with matching color.
fn print_slowdown_cell(slowdown: f64) {
    let (color, letter) = slowdown_to_color_and_char(slowdown);
    print!("{}{}\x1b[0m", color, letter);
}

/// Map distance (0.0-1.0) to ANSI color code and character.
fn distance_to_color_and_char(d: f64) -> (&'static str, char) {
    // Distance buckets: 0 = closest (purple), 9 = furthest (red)
    let bucket = (d * 10.0).floor() as u32;
    let digit = char::from_digit(bucket.min(9), 10).unwrap_or('9');

    let color = if d < 0.1 {
        "\x1b[48;5;129m" // 0: Purple (closest)
    } else if d < 0.2 {
        "\x1b[48;5;63m" // 1: Blue-purple
    } else if d < 0.3 {
        "\x1b[48;5;27m" // 2: Blue
    } else if d < 0.4 {
        "\x1b[48;5;34m" // 3: Green
    } else if d < 0.5 {
        "\x1b[48;5;118m" // 4: Light green
    } else if d < 0.6 {
        "\x1b[48;5;226m" // 5: Yellow
    } else if d < 0.7 {
        "\x1b[48;5;214m" // 6: Orange-yellow
    } else if d < 0.8 {
        "\x1b[48;5;208m" // 7: Orange
    } else if d < 0.9 {
        "\x1b[48;5;202m" // 8: Red-orange
    } else {
        "\x1b[48;5;196m" // 9: Red (furthest)
    };

    (color, digit)
}

/// Map slowdown (1.0+) to ANSI color code and character.
fn slowdown_to_color_and_char(s: f64) -> (&'static str, char) {
    // Slowdown buckets: a = ~1.0 (no contention), k = 1.8+ (high contention)
    if s < 1.05 {
        ("\x1b[48;5;129m", 'a') // Purple (no slowdown)
    } else if s < 1.1 {
        ("\x1b[48;5;63m", 'b') // Blue-purple
    } else if s < 1.15 {
        ("\x1b[48;5;27m", 'c') // Blue
    } else if s < 1.2 {
        ("\x1b[48;5;34m", 'd') // Green
    } else if s < 1.25 {
        ("\x1b[48;5;118m", 'e') // Light green
    } else if s < 1.3 {
        ("\x1b[48;5;226m", 'f') // Yellow
    } else if s < 1.4 {
        ("\x1b[48;5;214m", 'g') // Orange-yellow
    } else if s < 1.5 {
        ("\x1b[48;5;208m", 'h') // Orange
    } else if s < 1.6 {
        ("\x1b[48;5;202m", 'i') // Red-orange
    } else if s < 1.8 {
        ("\x1b[48;5;196m", 'j') // Red
    } else {
        ("\x1b[48;5;196m", 'k') // Red (highest contention)
    }
}
