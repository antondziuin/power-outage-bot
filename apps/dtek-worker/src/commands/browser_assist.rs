//! `--dtek-browser-assist` CLI stub (ADR-002).
//!
//! Direct DTEK Chrome scraping is intentionally not ported in the Rust rewrite;
//! `dtek-net` exposes pluggable `ScheduleCollector` and `AddressCollector` traits
//! so direct scraping can be plugged in later if ever needed.

use std::io::Write;

/// Executes `--dtek-browser-assist`, writing operator guidance and returning exit code `0` for
/// `--help`/`-h` or `1` otherwise.
pub fn run(args: &[String], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        let _ = writeln!(
            stdout,
            "dtek-worker --dtek-browser-assist [--data-directory <dir>] [--source-url <url>]"
        );
        let _ = writeln!(
            stdout,
            "Note (ADR-002): Direct DTEK browser scraping is disabled in the Rust worker; \
             schedules and addresses are served via DTEK Data API and Mykolaiv REST API \
             behind pluggable ScheduleCollector/AddressCollector traits."
        );
        return 0;
    }

    let _ = writeln!(
        stderr,
        "Direct DTEK browser assistance (--dtek-browser-assist) is not enabled in this build (ADR-002): \
         direct DTEK scraping is left as a future pluggable collector hook. Use DTEK Data API or Mykolaiv HTTP."
    );
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_exits_zero_and_run_exits_one() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                &["--dtek-browser-assist".into(), "--help".into()],
                &mut out,
                &mut err
            ),
            0
        );
        assert!(String::from_utf8_lossy(&out).contains("ADR-002"));

        out.clear();
        err.clear();
        assert_eq!(
            run(&["--dtek-browser-assist".into()], &mut out, &mut err),
            1
        );
        assert!(String::from_utf8_lossy(&err).contains("ADR-002"));
    }
}
