use std::path::PathBuf;
use std::process::Command;

use rustc_version::VersionMeta;

use crate::arg::*;
use crate::llvm::{LibCxx, LlvmTools};
use crate::setup::*;
use crate::util::*;
use crate::*;

const CARGO_SANITIZE_HELP: &str = r"Runs binary crates and tests with sanitizers.

Usage:
    cargo sanitize [mode] [<cargo options>...] [] [--] [<program/test suite options>...]

Subcommands:
    run, r                   Run binaries
    test, t                  Run tests
    nextest                  Run tests with nextest (requires `cargo-nextest` to be installed)
    setup                    Build an instrumented sysroot. 
                             Passing `--build-libcxx` will also builds an instrumented libc++.
    clean                    Clean the BorrowSanitizer cache & target directory

The cargo options are exactly the same as for `cargo run` and `cargo test`, respectively.

Examples:
    cargo sanitize address run
    cargo sanitize address test -- test-suite-filter

    cargo sanitize address setup --print-sysroot
        This will print the path to the generated sysroot (and nothing else) on stdout.
        stderr will still contain progress information about how the build is doing.
";

fn show_help() {
    println!("{CARGO_SANITIZE_HELP}");
}

fn show_version() {
    print!("cargo-sanitize {}", env!("CARGO_PKG_VERSION"));
    let version = format!("{} {}", env!("GIT_HASH"), env!("COMMIT_DATE"));
    if version.len() > 1 {
        print!(" ({version})");
    }
    println!();
}

pub fn phase_cargo_sanitize(mut args: impl Iterator<Item = String>) {
    if has_arg_flag("--help") || has_arg_flag("-h") {
        show_help();
        return;
    }

    if has_arg_flag("--version") || has_arg_flag("-V") {
        show_version();
        return;
    }

    let Some(subcommand) = args.next() else {
        show_error!("`cargo CS` needs to be called with a subcommand (e.g `run`, `test`, `clean`)");
    };

    let subcommand = match &*subcommand {
        "setup" => BsanCommand::Setup,
        "build" | "test" | "t" | "run" | "r" | "nextest" | "rustc" => {
            BsanCommand::Forward(subcommand)
        }
        "clean" => BsanCommand::Clean,
        _ => show_error!(
            "`cargo CS` supports the following subcommands: `run`, `build`, `test`, `nextest`, `clean`, and `setup`."
        ),
    };

    let env = EnvConfig::from_args();

    // Determine the involved architectures.
    let rustc_version = VersionMeta::for_command(rustc())
        .unwrap_or_else(|err| show_error!("Unknown `rustc` version: {err:?}"));

    let targets = get_arg_flag_values("--target").collect::<Vec<_>>();

    // We only allow specifying the host as a target.
    if targets.len() > 1 || targets.iter().any(|t| t != &rustc_version.host) {
        show_error!("Cross-compilation is not supported.");
    }
    let target_sysroot = Sysroot::target(&env);
    let host_sysroot = Sysroot::host(&env);

    // If cleaning the target directory & sysroot cache,
    // delete them then exit. There is no reason to setup a new
    // sysroot in this execution.
    if let BsanCommand::Clean = subcommand {
        clean_sysroot_dir(&target_sysroot);
        clean_target_dir();
        return;
    }

    let llvm_tools = LlvmTools::new(&rustc_version, &host_sysroot);
    let deps = Dependencies::setup(&rustc_version, &host_sysroot);

    setup_sysroot(
        &subcommand,
        &rustc_version,
        &deps,
        &llvm_tools,
        &target_sysroot,
        &env,
    );

    let cargo_cmd = match subcommand {
        BsanCommand::Forward(s) => s,
        BsanCommand::Clean => unreachable!(),
        BsanCommand::Setup => {
            if has_arg_flag("--build-libcxx") {
                LibCxx::build(&deps, &llvm_tools, &env);
            }
            return;
        }
    };

    let cargo_bsan_path = env::current_exe().expect("current executable path invalid");

    let mut cmd = Cargo::cmd();
    cmd.arg(&cargo_cmd);
    // In nextest we have to also forward the main `verb`.
    if cargo_cmd == "nextest" {
        cmd.arg(args.next().unwrap_or_else(|| {
            show_error!("`cargo sanitize nextest` expects a verb (e.g. `run`)")
        }));
    }

    cmd.arg("--target");
    cmd.arg(&rustc_version.host);

    // Set `--target-dir` to `bsan` inside the original target directory.
    let target_dir = match get_arg_flag_value("--target-dir") {
        Some(dir) => PathBuf::from(dir),
        None => Cargo::get_target_dir(),
    };
    cmd.arg("--target-dir").arg(&target_dir);

    // *After* we set all the flags that need setting, forward everything else. Make sure to skip
    // `--target-dir` (which would otherwise be set twice).
    for arg in
        ArgSplitFlagValue::from_string_iter(&mut args, "--target-dir").filter_map(Result::err)
    {
        if arg != "--nop" {
            cmd.arg(arg);
        }
    }
    cmd.args(args);

    if env::var_os("RUSTC_WRAPPER").is_some() {
        println!(
            "WARNING: Ignoring `RUSTC_WRAPPER` environment variable, BSAN does not support wrapping."
        );
    }
    cmd.env("RUSTC_WRAPPER", &cargo_bsan_path);

    let cc_wrapper = create_symlink(&cargo_bsan_path, "clang").unwrap();
    let cxx_wrapper = create_symlink(&cargo_bsan_path, "clang++").unwrap();

    cmd.env("CC", &cc_wrapper);
    cmd.env("CXX", &cxx_wrapper);

    cmd.env("CS_CC_WRAPPER", &cc_wrapper);
    cmd.env("CS_CXX_WRAPPER", &cxx_wrapper);

    if LibCxx::locate().is_some() {
        // Ensure that the `cc` crate uses LLVM's `libc++` instead of GNU `libstdc++`.
        cmd.env("CXXSTDLIB", "c++");
    }

    let mut target_out_dir = target_dir;
    target_out_dir.push(&rustc_version.host);
    cmd.env("CS_TARGET_OUT_DIR", target_out_dir);

    // If both RUSTC_WORKSPACE_WRAPPER and RUSTC_WRAPPER are set,
    // then both are executed in succession. Providing an independent
    // workspace-level wrapper is not supported, so we clear this variable.
    if env::var_os("RUSTC_WORKSPACE_WRAPPER").is_some() {
        println!(
            "WARNING: Ignoring `RUSTC_WORKSPACE_WRAPPER` environment variable, BSAN does not support wrapping."
        );
    }
    cmd.env_remove("RUSTC_WORKSPACE_WRAPPER");

    if env.verbose {
        cmd.env("CS_VERBOSE", env.verbose.to_string()); // This makes the other phases verbose.
    }

    if env.lto {
        cmd.env("CS_LTO", "1");
    }

    llvm_tools.populate_env(&mut cmd);
    deps.populate_env(&mut cmd);
    env.populate_env(&mut cmd);

    cmd.env("RUSTC", rustc_path());
    if let Some(orig_rustdoc) = env::var_os("RUSTDOC") {
        cmd.env("CS_ORIG_RUSTDOC", orig_rustdoc);
    }
    cmd.env("RUSTDOC", &cargo_bsan_path);

    cmd.env("CS_SYMBOLIZER", &llvm_tools.llvm_symbolizer);
    cmd.env("CS_SYSROOT", target_sysroot.as_os_str());

    debug_cmd("[cargo-sanitize rustc]", env.verbose, &cmd);
    exec(cmd)
}

// Determines if a command is being invoked to produce build output within
// Cargo's target output directory.
fn maybe_building_artifact() -> bool {
    // For rustc invocations, if the flag `--target` is *not* provided, then we do not
    // configure rustc to instrument its output. This lets us ignore anything for the
    // host (e.g. procedural macros and build scripts). For clang, there isn't a
    // similar heuristic, and our host and target are always going to be the same
    // (unless we end up supporting cross compilation).
    // Instead, we detect this by comparing the current value of `OUT_DIR`, set
    // by Cargo, against the expected target output directory for instrumented
    // artifacts (e.g. ./target/bsan/<target-triple>/ ) If `OUT_DIR` is within
    // this directory, then we enable instrumentation. Otherwise, we skip it.
    let build_output_root = expect_env("CS_TARGET_OUT_DIR");
    let build_output_root = PathBuf::from(build_output_root);
    env::var("OUT_DIR").is_ok_and(|dir| PathBuf::from(dir).starts_with(build_output_root))
}

/// Intercept an invocation of `clang`, providing flags that
/// enable BorrowSanitizer.
pub fn phase_cc(args: impl Iterator<Item = String>, is_cxx: bool) {
    let llvm_tools = LlvmTools::from_env();
    let env: EnvConfig = EnvConfig::from_env();
    let mut cmd = Command::new(&llvm_tools.clang);

    cmd.args(args);

    if is_cxx {
        cmd.arg("--driver-mode=g++");
    }

    if maybe_building_artifact() {
        // We pass the same flags to every invocation, regardless of whether clang
        // is compiling C or C++, or linking. Some of them will be unused, depending
        // on the invocation, so we tell clang not to warn about them.
        cmd.arg("--start-no-unused-arguments");
        if is_cxx && let Some(libcxx) = LibCxx::locate() {
            let headers = libcxx.join("include").join("c++").join("v1");
            cmd.args(["-stdlib++-isystem", &headers.display().to_string()]);
            cmd.arg("-stdlib=libc++");
            cmd.arg(format!("-L{}", libcxx.join("lib").display()));
        }
        cmd.arg("--end-no-unused-arguments");
    }

    debug_cmd("[clang]", env.verbose, &cmd);
    exec(cmd)
}

pub fn phase_rustc(args: impl Iterator<Item = String>, phase: RustcPhase) {
    /// Determines if we are being invoked (as rustc) to build a crate for
    /// the "target" architecture, in contrast to the "host" architecture.
    /// Host crates are for build scripts and proc macros and still need to
    /// be built like normal. Target crates need to be built with BorrowSanitizer
    /// instrumentation.
    ///
    /// Currently, we detect this by checking for "--target=", which is
    /// never set for host crates. This matches what rustc bootstrap does,
    /// which hopefully makes it "reliable enough". This relies on us always
    /// invoking cargo itself with `--target`, which `in_cargo_miri` ensures.
    fn is_target_crate() -> bool {
        get_arg_flag_value("--target").is_some()
    }

    let env = EnvConfig::from_env();

    let verbose = env::var("CS_VERBOSE").map_or(0, |verbose| {
        verbose.parse().expect("verbosity flag must be an integer")
    });

    let target_crate = is_target_crate();

    let mut cmd = rustc();

    // Arguments are treated very differently depending on whether this crate needs to be
    // instrumented by BorrowSanitizer or if it's for a build script / proc macro.
    if target_crate {
        if phase == RustcPhase::Build {
            // We only provide the sysroot when we are building an instrumented binary.
            // We don't have an existing sysroot during setup. The Rustdoc phase configures
            // its sysroot manually.
            cmd.arg("--sysroot").arg(expect_env("CS_SYSROOT"));
        }
        // During setup, configure libtest as if we were Miri. It has Miri-specific
        // configuration options.
        if phase == RustcPhase::Setup {
            if get_arg_flag_value("--crate-name").as_deref() == Some("test") {
                // We patch in `--cfg=miri` for libtest to prevent it from parsing
                // terminfo, which is slow. Miri does this using a confitional compilation
                // directive.
                cmd.arg("--cfg=miri");
            }
            if get_arg_flag_value("--crate-name").as_deref() == Some("panic_abort") {
                cmd.arg("-C").arg("panic=abort");
            }
        }
    }

    let in_rustdoc = phase == RustcPhase::Rustdoc;

    cmd.args(args);

    debug_cmd("[cargo-sanitize rustc]", env.verbose, &cmd);
    if in_rustdoc {
        if verbose > 0 {
            eprintln!("[cargo-sanitize rustc inside rustdoc]");
        }
        exec_with_pipe(cmd);
    } else {
        if verbose > 0 {
            eprintln!("[cargo-sanitize rustc] target_crate={target_crate}");
        }
        exec(cmd);
    }
}

pub fn phase_rustdoc(args: impl Iterator<Item = String>) {
    let config = EnvConfig::from_env();
    let mut cmd = rustdoc();
    cmd.args(args);

    // For each doctest, rustdoc starts two child processes: first the test is compiled,
    // then the produced executable is invoked. We want to reroute both of these to cargo-miri,
    // such that the first time we'll enter phase_cargo_rustc, and phase_cargo_runner second.
    //
    // rustdoc invokes the test-builder by forwarding most of its own arguments, which makes
    // it difficult to determine when phase_cargo_rustc should run instead of phase_cargo_rustdoc.
    // Furthermore, the test code is passed via stdin, rather than a temporary file, so we need
    // to let phase_cargo_rustc know to expect that. We'll use this environment variable as a flag:
    cmd.env("CS_CALLED_FROM_RUSTDOC", "1");

    // The `--test-builder` is an unstable rustdoc features,
    // which is disabled by default. We first need to enable them explicitly:
    cmd.arg("-Zunstable-options");

    // rustdoc needs to know the right sysroot.
    cmd.arg("--sysroot").arg(env::var_os("CS_SYSROOT").unwrap());

    // Make rustdoc call us back for the build.
    // (cargo already sets `--test-runtool` to us since we are the cargo test runner.)
    let cargo_sani_path = env::current_exe().expect("current executable path invalid");
    cmd.arg("--test-builder").arg(&cargo_sani_path); // invoked by forwarding most arguments

    debug_cmd("[cargo-sanitize rustdoc]", config.verbose, &cmd);
    exec(cmd)
}
