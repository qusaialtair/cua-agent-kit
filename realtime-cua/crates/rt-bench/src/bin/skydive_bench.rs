// SPDX-License-Identifier: MIT

//! `skydive-bench` — CLI for the Wave 3 live 12-task Open Skydive benchmark
//! harness (`image_url` vs native `video_url`).

use clap::Parser;
use rt_bench::live_runner::{
    format_markdown_report, run_live_benchmark, BenchConfig,
};
use rt_bench::skydive_suite::default_12_tasks;

#[derive(Parser, Debug)]
#[command(
    name = "skydive-bench",
    about = "Live 12-task Open Skydive benchmark: image_url vs native video_url",
    version
)]
struct Cli {
    /// Server host.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Server port.
    #[arg(long, default_value_t = 8080)]
    port: u16,

    /// Model name served at /v1/chat/completions.
    #[arg(long, default_value = "qwen4-35b-a3b-ud-q4_k_xl")]
    model: String,

    /// Repeated trials per task (enables pass^3 when >= 3).
    #[arg(long, default_value_t = 1)]
    trials: u8,

    /// Reasoning effort forwarded to the planner ("none", "low", "medium").
    #[arg(long, default_value = "none")]
    reasoning_effort: String,

    /// Disable native video_url for temporal tasks (force image_url).
    #[arg(long)]
    no_video: bool,

    /// Run ALL 12 tasks via native video_url micro-clips (for head-to-head comparison).
    #[arg(long)]
    all_video: bool,

    /// Only run tasks whose id/category/prompt contains this substring.
    #[arg(long)]
    task: Option<String>,

    /// Write the JSON report to this path.
    #[arg(long)]
    json_out: Option<String>,

    /// Write the Markdown report to this path.
    #[arg(long)]
    md_out: Option<String>,

    /// List all 12 tasks and exit (no network).
    #[arg(long)]
    list: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if cli.list {
        let tasks = default_12_tasks();
        for t in &tasks {
            println!(
                "{}\t{}\tconfirm={}\t{}",
                t.id, t.category, t.requires_confirmation, t.prompt
            );
        }
        println!("total={} tasks", tasks.len());
        return Ok(());
    }

    let cfg = BenchConfig {
        host: cli.host,
        port: cli.port,
        model: cli.model,
        trials: cli.trials,
        reasoning_effort: cli.reasoning_effort,
        include_video: !cli.no_video,
        video_all_tasks: cli.all_video,
        task_filter: cli.task,
    };

    let report = run_live_benchmark(&cfg).await?;
    let md = format_markdown_report(&report);

    if let Some(path) = &cli.md_out {
        std::fs::write(path, &md)?;
        eprintln!("wrote markdown report to {path}");
    }
    if let Some(path) = &cli.json_out {
        let json = serde_json::to_string_pretty(&report)?;
        std::fs::write(path, json)?;
        eprintln!("wrote JSON report to {path}");
    }

    println!("{md}");
    Ok(())
}