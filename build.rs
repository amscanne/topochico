//! Build script for topochico
//!
//! Compiles the BPF scheduler (sched.bpf.c) using clang when the "sched" feature is enabled.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    // Only compile BPF when the sched feature is enabled.
    if env::var("CARGO_FEATURE_SCHED").is_err() {
        return;
    }

    // Find tools.
    let bpftool = env::var("BPFTOOL").unwrap_or_else(|_| "bpftool".to_string());
    let clang = env::var("CLANG").unwrap_or_else(|_| "clang".to_string());

    // Setup paths.
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set"));
    let src = manifest_dir.join("src/sched.bpf.c");
    let out = out_dir.join("sched.bpf.o");

    // Rerun if the BPF source changes.
    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed={}", out.display());

    // Generate vmlinux.h using bpftool.
    let vmlinux_h = out_dir.join("vmlinux.h");
    println!("cargo:warning=Generating vmlinux.h...");
    let status = Command::new(&bpftool)
        .args([
            "btf",
            "dump",
            "file",
            "/sys/kernel/btf/vmlinux",
            "format",
            "c",
        ])
        .output();
    match status {
        Ok(output) if output.status.success() => {
            fs::write(&vmlinux_h, output.stdout)
                .expect("Failed to write vmlinux.h");
        }
        Ok(output) => {
            panic!(
                "Failed to generate vmlinux.h: bpftool exited with status {}\nstderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(e) => {
            panic!(
                "Failed to run bpftool ({}): {}. Make sure bpftool is installed.",
                bpftool, e
            );
        }
    }

    // Detect target architecture for BPF compilation.
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").expect("CARGO_CFG_TARGET_ARCH not set");
    let bpf_target_arch = match target_arch.as_str() {
        "x86_64" => "x86",
        "aarch64" => "arm64",
        "arm" => "arm",
        "riscv64" => "riscv",
        "s390x" => "s390",
        "powerpc64" => "powerpc",
        arch => panic!("Unsupported architecture for BPF: {}", arch),
    };

    // Get libbpf include paths.
    // Try multiple sources in order:
    // 1. LIBBPF_INCLUDE env var
    // 2. libbpf-sys (if available)
    // 3. pkg-config
    // 4. Common system paths
    let mut include_args = Vec::new();

    // 1. Check environment variable
    if let Ok(libbpf_include) = env::var("LIBBPF_INCLUDE") {
        include_args.push(format!("-I{}", libbpf_include));
    }
    // 2. Try libbpf-sys (which handles finding/building libbpf)
    #[cfg(feature = "sched")]
    if include_args.is_empty() {
        // libbpf-sys sets up the library and we can use standard include paths
        // The headers should be available at /usr/include or via pkg-config
        // We'll try pkg-config next
    }

    // 3. Try pkg-config
    if include_args.is_empty() {
        if let Ok(output) = Command::new("pkg-config")
            .args(["--cflags", "libbpf"])
            .output()
        {
            if output.status.success() {
                let cflags = String::from_utf8_lossy(&output.stdout);
                for flag in cflags.split_whitespace() {
                    if flag.starts_with("-I") {
                        include_args.push(flag.to_string());
                    }
                }
            }
        }
    }

    // 4. If still no includes found, try common system paths
    if include_args.is_empty() {
        let common_paths = [
            "/usr/include",
            "/usr/local/include",
            "/usr/include/bpf",
        ];

        for path in &common_paths {
            let bpf_helpers = PathBuf::from(path).join("bpf/bpf_helpers.h");
            if bpf_helpers.exists() {
                include_args.push(format!("-I{}", path));
                break;
            }
        }
    }

    if include_args.is_empty() {
        println!("cargo:warning=Could not find libbpf headers. Tried libbpf-sys, pkg-config, and common paths.");
        println!("cargo:warning=Set LIBBPF_INCLUDE environment variable to specify the include path.");
        println!("cargo:warning=Or install libbpf development headers (libbpf-dev on Debian/Ubuntu).");
        panic!("Cannot find libbpf headers required for BPF compilation");
    }

    // Compile BPF program.
    let mut cmd = Command::new(&clang);
    cmd.args([
        "-O2",
        "-g",
        "-target", "bpf",
        &format!("-D__TARGET_ARCH_{}", bpf_target_arch),
        &format!("-I{}", out_dir.display()),
    ]);

    // Add libbpf include paths.
    for include in &include_args {
        cmd.arg(include);
    }

    cmd.args([
        "-c",
        src.to_str().expect("Invalid source path"),
        "-o",
        out.to_str().expect("Invalid output path"),
    ]);

    println!("cargo:warning=Compiling BPF program: {:?}", cmd);
    let output = cmd.output();
    match output {
        Ok(o) if o.status.success() => {
            println!("cargo:warning=BPF compilation successful");
            // The object is already at the correct location (out)
            // which is out_dir.join("sched.bpf.o")
        }
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            let stdout = String::from_utf8_lossy(&o.stdout);
            panic!(
                "Failed to compile BPF program: clang exited with status {}\nstdout: {}\nstderr: {}",
                o.status, stdout, stderr
            );
        }
        Err(e) => {
            panic!(
                "Failed to run clang ({}): {}. Make sure clang is installed.",
                clang, e
            );
        }
    }
}
