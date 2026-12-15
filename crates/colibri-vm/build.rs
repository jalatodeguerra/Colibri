//! Decides whether the native tier is compiled in: the cfg `native_tier` is set when the `native`
//! feature is on and Cranelift supports the target (x86_64 and aarch64, but not wasm, Windows on
//! aarch64 or macOS on x86_64, which CI does not cover). Cargo features cannot depend on the
//! target, and the `colibri` command turns `native` on by default, so on any other target the
//! feature is accepted and the tier is simply not built (`NATIVE_AVAILABLE` is false).
//! `colibri-runtime/build.rs` makes the same decision for its tests: keep the two in step.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(native_tier)");
    println!("cargo::rustc-check-cfg=cfg(aot_tier)");
    println!("cargo::rustc-check-cfg=cfg(colibri_tsan)");
    println!("cargo::rerun-if-changed=build.rs");
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let (arch, os, family, width) = (
        var("CARGO_CFG_TARGET_ARCH"),
        var("CARGO_CFG_TARGET_OS"),
        var("CARGO_CFG_TARGET_FAMILY"),
        var("CARGO_CFG_TARGET_POINTER_WIDTH"),
    );
    // 64-bit pointers only: x86_64 and aarch64 also have 32-bit ABIs (`gnux32`, `ilp32`).
    let supported = matches!(arch.as_str(), "x86_64" | "aarch64")
        && width == "64"
        && !family.split(',').any(|f| f == "wasm")
        && !(os == "windows" && arch == "aarch64")
        && !(os == "macos" && arch == "x86_64");
    if supported && std::env::var_os("CARGO_FEATURE_NATIVE").is_some() {
        println!("cargo::rustc-cfg=native_tier");
    }
    // The same targets for the ahead-of-time compiler (`aot`): its Cranelift dependencies are
    // only there on them.
    if supported && std::env::var_os("CARGO_FEATURE_AOT").is_some() {
        println!("cargo::rustc-cfg=aot_tier");
    }
    // The tests of the TSan hook mode (`aot/tests_tsan_run.rs`) link the sanitizer's own
    // `__tsan_*` functions, which only a build with `-Z sanitizer=thread` has: `colibri_tsan` is
    // set when the flags of this build name it, so that the CI step needs no flag of its own and
    // shares its build with the other ThreadSanitizer steps. `CARGO_ENCODED_RUSTFLAGS` is the
    // flags cargo gives rustc, `\x1f`-separated (`-Z`, `sanitizer=thread` or `-Zsanitizer=thread`).
    let flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    let tsan = flags
        .split('\x1f')
        .any(|f| f.trim_start_matches("-Z").trim() == "sanitizer=thread");
    if tsan && arch == "x86_64" && os == "linux" && std::env::var_os("CARGO_FEATURE_AOT").is_some()
    {
        println!("cargo::rustc-cfg=colibri_tsan");
    }
    println!("cargo::rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
}
