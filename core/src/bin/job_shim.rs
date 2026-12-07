//! Nothing but diffui's job shim ([`diffui_core::job_shim`]), for the
//! integration tests: their own binary is libtest's, which can't stand in for
//! git or a signer. Built only with the test-only `fault-injection` feature.

fn main() {
    std::process::exit(diffui_core::job_shim::run_if_shim().unwrap_or_else(|| {
        eprintln!("diffui-job-shim: not started as a shim");
        2
    }));
}
