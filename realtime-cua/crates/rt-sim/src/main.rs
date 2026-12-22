// SPDX-License-Identifier: MIT

use rt_bench::skydive_suite::default_12_tasks;
use rt_sim::run_all_scenarios;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    println!(
        "=== CUA+ Open Skydive — Full-Stack Simulation ({}) ===\n",
        std::env::consts::OS
    );

    let reports = run_all_scenarios().await?;
    let mut passed_count = 0usize;

    for r in &reports {
        let badge = if r.passed { "PASS" } else { "FAIL" };
        if r.passed {
            passed_count += 1;
        }
        println!("[{badge}] {} ({:.1} ms)", r.name, r.total_ms);
        println!("       {}", r.detail);
        if r.frames_sent > 0 || r.ttfa_ms.is_some() {
            let ttfa = r
                .ttfa_ms
                .map(|v| format!("{v:.1} ms"))
                .unwrap_or_else(|| "n/a".into());
            println!(
                "       TTFA={ttfa} | frames_sent={} | gate_dropped={} | avg_jpeg={} B | ok={} denied={} confirm={} nacks={}",
                r.frames_sent,
                r.frames_dropped_by_gate,
                r.avg_jpeg_bytes,
                r.commands_ok,
                r.commands_denied,
                r.commands_confirm,
                r.input_nacks
            );
        }
    }

    let suite = default_12_tasks();
    println!(
        "\nBenchmark suite catalog: {} tasks registered",
        suite.len()
    );
    println!(
        "\nSummary: {}/{} end-to-end Open Skydive scenarios PASSED",
        passed_count,
        reports.len()
    );

    if passed_count != reports.len() {
        std::process::exit(1);
    }
    Ok(())
}
