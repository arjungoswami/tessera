//! `cargo run -p sim -- [--seed N] [--payments N] [--naive-retry]`

use sim::{run, SimConfig};
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut cfg = SimConfig::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--seed" => cfg.seed = args.next().and_then(|v| v.parse().ok()).unwrap_or(cfg.seed),
            "--payments" => {
                cfg.payments = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(cfg.payments)
            }
            "--naive-retry" => cfg.naive_retry = true,
            "-h" | "--help" => {
                println!("usage: sim [--seed N] [--payments N] [--naive-retry]");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::FAILURE;
            }
        }
    }

    let r = run(&cfg);
    println!("seed                 {}", cfg.seed);
    println!(
        "mode                 {}",
        if cfg.naive_retry {
            "NAIVE RETRY (broken on purpose)"
        } else {
            "correct"
        }
    );
    println!("inbound deposits     {}", r.deposits);
    println!("payments attempted   {}", r.attempted);
    println!("  accepted           {}", r.accepted);
    println!("  insufficient funds {}", r.insufficient_funds);
    println!("  completed          {}", r.completed);
    println!("  rejected by rail   {}", r.rejected_by_rail);
    println!("faults injected      {}", r.faults_injected());
    println!("  unknown outcomes   {}", r.unknown_outcomes);
    println!("  crashes after send {}", r.crashes);
    println!("  client API retries {}", r.idempotent_replays);
    println!("recovered by query   {}", r.recovered);
    println!("journals posted      {}", r.journals);
    println!("invariant violations {}", r.violations.len());
    for v in r.violations.iter().take(10) {
        println!("  ✗ {v}");
    }
    if r.violations.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
