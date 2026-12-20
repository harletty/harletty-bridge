//! `bridge_bench_dts`: `bridge_bench` for the DTS plugin, timing the
//! bridge this library gives a host. The bench itself, its usage and its
//! output are `bridge_testkit::bench`'s, the same for every plugin.

fn main() -> std::process::ExitCode {
    bridge_testkit::bench::run(
        harletty_dts_bridge::new_bridge,
        harletty_dts_bridge::set_log_sink,
    )
}
