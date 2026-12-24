use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=scripts/lmbench_hello.c");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    for libc in ["glibc", "musl"] {
        let output = out.join(format!("lmbench-hello-{libc}"));
        let compiler = match (arch.as_str(), libc) {
            ("riscv64", "glibc") => "riscv64-linux-gnu-gcc",
            ("riscv64", "musl") => "riscv64-linux-musl-gcc",
            ("loongarch64", "glibc") => "loongarch64-linux-gnu-gcc",
            ("loongarch64", "musl") => "loongarch64-linux-musl-gcc",
            _ => {
                fs::write(output, []).unwrap();
                continue;
            }
        };
        // Keep glibc fully static, with a linker-generated unwind index.
        // GCC's -static selects crtbeginT, which scans the FDEs at startup.
        // Let the regular non-PIE CRT use PT_GNU_EH_FRAME for on-demand lookup.
        let link_flags: &[&str] = if libc == "glibc" {
            &[
                "-no-pie",
                "-static-libgcc",
                "-Wl,-Bstatic,--no-dynamic-linker,--eh-frame-hdr",
            ]
        } else {
            &["-static"]
        };
        let status = Command::new(compiler)
            .args(link_flags)
            .args([
                "-O2",
                "-s",
                "-ffunction-sections",
                "-fdata-sections",
                "-Wl,--gc-sections",
                "scripts/lmbench_hello.c",
                "-o",
            ])
            .arg(&output)
            .status()
            .unwrap_or_else(|err| panic!("cannot build lmbench hello with {compiler}: {err}"));
        assert!(status.success(), "{compiler} failed to build lmbench hello");
    }

    println!("cargo:rerun-if-changed=scripts/musl_sched_preload.c");
    let preload_out = out.join("musl-sched-preload.so");
    if arch == "loongarch64" {
        let status = Command::new("loongarch64-linux-musl-gcc")
            .args([
                "-O2",
                "-shared",
                "-fPIC",
                "-s",
                "scripts/musl_sched_preload.c",
                "-o",
            ])
            .arg(&preload_out)
            .status()
            .unwrap_or_else(|err| {
                panic!("cannot build musl sched preload with loongarch64-linux-musl-gcc: {err}")
            });
        assert!(
            status.success(),
            "loongarch64-linux-musl-gcc failed to build musl sched preload"
        );
    } else {
        fs::write(&preload_out, []).unwrap();
    }
}
