//! tunneling-speed-race
//!
//!   run                 race on the (private, randomised) daily schedule, forever
//!   once <competitor>   one race right now
//!   probe <provider> [n] send n solo transactions to one provider and report whether they land
//!   schedule            print today's send times for this region (private: do not share)
//!   simulate [n]        build n race transactions with the current settings and simulate them
//!   publish             rebuild the public board file and run PUBLISH_CMD
//!   prove <public id>   print what is needed to verify one race's proof (reveals that day's key)
//!
//! Settings: see `.env.example`.

mod config;
mod provider;
mod public;
mod pump;
mod race;
mod rpc;
mod secret;
mod tx;

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use solana_signer::Signer;
use std::sync::Arc;

use config::Config;
use provider::{Kind, Provider};
use race::Ctx;

use secret::DAY_MS;

#[tokio::main]
async fn main() -> Result<()> {
    config::load_dotenv();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    if cmd == "help" || cmd == "-h" || cmd == "--help" {
        println!(
            "usage: tunneling-speed-race run | once <competitor> | probe <provider> [count] | schedule | simulate [n] | publish | prove <public id>"
        );
        return Ok(());
    }

    // `run` is meant to sit under a supervisor before the wallet is funded and filled in:
    // instead of crash-looping on PAYER_KEYPAIR=PLACEHOLDER, wait and re-read .env.
    if cmd == "run" && config::payer_missing() {
        println!(
            "{} PAYER_KEYPAIR is not set yet (PLACEHOLDER); re-reading .env every 30 s",
            fmt(Utc::now().timestamp_millis())
        );
        while config::payer_missing() {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            config::reload_dotenv();
        }
        println!(
            "{} PAYER_KEYPAIR found, starting",
            fmt(Utc::now().timestamp_millis())
        );
    }

    let cfg = Config::from_env()?;
    let rpc = rpc::Rpc::new(cfg.rpc_url.clone())?;
    let tunneling = Arc::new(Provider::from_env(Kind::Tunneling)?);
    let rivals = cfg
        .rivals
        .iter()
        .map(|k| Provider::from_env(*k).map(Arc::new))
        .collect::<Result<Vec<_>>>()?;
    let ctx = Ctx {
        cfg,
        rpc,
        tunneling,
        rivals,
        versions: Default::default(),
        mint_programs: Default::default(),
    };

    match cmd {
        "schedule" => {
            let today = Utc::now().timestamp_millis().div_euclid(DAY_MS) * DAY_MS;
            for k in 0..ctx.cfg.races_per_day as i64 {
                let at = slot_time(&ctx, today, k);
                println!(
                    "{}  #{k:02}  vs {}",
                    fmt(at),
                    rival_for(&ctx, today, k).kind.name()
                );
            }
        }
        "simulate" => {
            // Build race transactions with the current settings and simulate them (nothing is sent).
            let n: usize = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(1);
            for _ in 0..n {
                println!("{}", race::simulate(&ctx).await?);
            }
        }
        "publish" => {
            public::publish(&ctx.cfg, Utc::now().timestamp_millis()).await?;
            println!("wrote {}", ctx.cfg.public_file.display());
        }
        "prove" => {
            let want = args.get(1).map(String::as_str).unwrap_or("");
            prove(&ctx, want)?;
        }
        "once" => {
            let kind = Kind::parse(args.get(1).map(String::as_str).unwrap_or(""))?;
            let rival = ctx
                .rivals
                .iter()
                .find(|p| p.kind == kind)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{} is not in RIVALS", kind.name()))?;
            check_setup(&ctx).await?;
            let id = format!(
                "{}-manual-{}",
                ctx.cfg.region,
                Utc::now().timestamp_millis()
            );
            let rec = race::run(&ctx, &rival, &id, None).await?;
            race::append_jsonl(&ctx.cfg.results_file, &rec)?;
            println!("{}", serde_json::to_string_pretty(&rec)?);
        }
        "probe" => {
            let kind = Kind::parse(args.get(1).map(String::as_str).unwrap_or(""))?;
            let n: usize = args.get(2).map(|s| s.parse()).transpose()?.unwrap_or(1);
            let p = ctx
                .provider(kind)
                .ok_or_else(|| anyhow::anyhow!("{} is not configured", kind.name()))?;
            check_setup(&ctx).await?;
            let path = ctx.cfg.results_file.with_file_name("probes.jsonl");
            for i in 0..n {
                let id = format!(
                    "{}-{}-{}",
                    ctx.cfg.region,
                    kind.name(),
                    Utc::now().timestamp_millis()
                );
                let rec = race::probe(&ctx, &p, &id).await?;
                race::append_jsonl(&path, &rec)?;
                println!(
                    "probe {}/{n} {} tip={} accepted={} http={:?} {}ms landed={} err={}",
                    i + 1,
                    kind.name(),
                    rec.tip_lamports,
                    rec.send.accepted,
                    rec.send.http_status,
                    rec.send.response_ms,
                    rec.landed_slot
                        .map(|s| format!("slot {s} (+{})", s.saturating_sub(rec.send_slot)))
                        .unwrap_or("no".into()),
                    rec.send
                        .error
                        .as_deref()
                        .or(rec.landed_err.as_deref())
                        .unwrap_or("-"),
                );
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
        "run" => {
            check_setup(&ctx).await?;
            match race::backfill_leaders(&ctx).await {
                Ok(0) => {}
                Ok(n) => println!(
                    "{} added leaders to {n} earlier races",
                    fmt(Utc::now().timestamp_millis())
                ),
                Err(e) => println!(
                    "{} leader backfill failed: {e:#}",
                    fmt(Utc::now().timestamp_millis())
                ),
            }
            // The public file changes only at six-hour boundaries (see `public`), never right after
            // a race, so the moment it changes says nothing about when a race was sent.
            let now = Utc::now().timestamp_millis();
            if let Err(e) = public::publish(&ctx.cfg, now).await {
                println!("{} publish failed: {e:#}", fmt(now));
            }
            let mut next_batch = public::batch_cutoff(now) + public::BATCH_MS;
            loop {
                let now = Utc::now().timestamp_millis();
                let (day, k, at) = next_slot(&ctx, now + 10_000);
                let rival = rival_for(&ctx, day, k);
                println!(
                    "{} next race #{k:02} at {} vs {}",
                    fmt(now),
                    fmt(at),
                    rival.kind.name()
                );
                // Wake a few seconds early to read the nonce, sign and warm both connections.
                // Publish batches that fall due before then.
                while next_batch <= at - 4_000 {
                    let d = next_batch + 5_000 - Utc::now().timestamp_millis();
                    if d > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(d as u64)).await;
                    }
                    let now = Utc::now().timestamp_millis();
                    if let Err(e) = public::publish(&ctx.cfg, now).await {
                        println!("{} publish failed: {e:#}", fmt(now));
                    }
                    next_batch += public::BATCH_MS;
                }
                let wake = at - 4_000 - Utc::now().timestamp_millis();
                if wake > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(wake as u64)).await;
                }
                // An empty wallet would make both sides fail and record a void race; skip instead.
                let need = ctx.cfg.tip_for(rival.kind)?.1 + 100_000;
                match ctx.rpc.balance(&ctx.cfg.payer.pubkey()).await {
                    Ok(b) if b < need => {
                        println!(
                            "{} skip race #{k:02}: payer balance {:.6} SOL is below {:.6} SOL",
                            fmt(Utc::now().timestamp_millis()),
                            b as f64 / 1e9,
                            need as f64 / 1e9
                        );
                        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                        continue;
                    }
                    _ => {}
                }
                let id = format!(
                    "{}-{}-{k:02}",
                    ctx.cfg.region,
                    DateTime::from_timestamp_millis(day)
                        .unwrap()
                        .format("%Y%m%d")
                );
                match race::run(&ctx, &rival, &id, Some(at)).await {
                    Ok(rec) => {
                        println!(
                            "{} race {id} vs {} winner={} valid={} ours={:?} rival={:?}",
                            fmt(Utc::now().timestamp_millis()),
                            rival.kind.name(),
                            rec.winner,
                            rec.valid,
                            rec.tunneling.send.error,
                            rec.rival.send.error
                        );
                        race::append_jsonl(&ctx.cfg.results_file, &rec)?;
                    }
                    Err(e) => println!(
                        "{} race {id} failed: {e:#}",
                        fmt(Utc::now().timestamp_millis())
                    ),
                }
            }
        }
        other => bail!("unknown command {other:?}; try help"),
    }
    Ok(())
}

/// Send time of race `k` on the UTC day starting at `day` (ms): a private random moment
/// inside the race's slot (see `secret`).
fn slot_time(ctx: &Ctx, day: i64, k: i64) -> i64 {
    ctx.cfg
        .secret
        .slot_time(&ctx.cfg.region, ctx.cfg.races_per_day, day, k)
}

/// First scheduled race at or after `t`: (day start, index within day, send time).
fn next_slot(ctx: &Ctx, t: i64) -> (i64, i64, i64) {
    let day = t.div_euclid(DAY_MS) * DAY_MS;
    for k in 0..ctx.cfg.races_per_day as i64 {
        let at = slot_time(ctx, day, k);
        if at >= t {
            return (day, k, at);
        }
    }
    (day + DAY_MS, 0, slot_time(ctx, day + DAY_MS, 0))
}

/// Each day's opponents: a balanced list in a private random order.
fn rival_for(ctx: &Ctx, day: i64, k: i64) -> Arc<Provider> {
    let i = ctx.cfg.secret.rival_index(
        &ctx.cfg.region,
        ctx.cfg.races_per_day,
        ctx.rivals.len(),
        day,
        k,
    );
    ctx.rivals[i].clone()
}

/// Print everything needed to check one public proof. Publishing this output reveals that
/// race's signature and the proof key of its UTC day (and so lets anyone match that day's other
/// proofs), but nothing about other days.
fn prove(ctx: &Ctx, public_id: &str) -> Result<()> {
    use std::io::BufRead;
    let f = std::fs::File::open(&ctx.cfg.results_file)?;
    for line in std::io::BufReader::new(f).lines() {
        let line = line?;
        let Ok(r) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let race_id = r["race_id"].as_str().unwrap_or_default();
        if ctx.cfg.secret.public_id(race_id) != public_id {
            continue;
        }
        let at = r["scheduled_at_ms"].as_i64().unwrap_or_default();
        let day = at.div_euclid(DAY_MS) * DAY_MS;
        let winner = if r["rival"]["landed_slot"].is_u64() {
            &r["rival"]
        } else {
            &r["tunneling"]
        };
        let sig = winner["signature"].as_str().unwrap_or_default();
        let key = secret::hex(&ctx.cfg.secret.day_key(day));
        let proof = secret::proof(&ctx.cfg.secret.day_key(day), sig);
        println!("public id   {public_id}");
        println!("sent        {}", fmt(at));
        println!("winner      {}", winner["provider"].as_str().unwrap_or("?"));
        println!("signature   {sig}");
        println!(
            "day key     {key}   (reveals every proof of {})",
            &fmt(day)[..10]
        );
        println!(
            "proof       {proof}   (board shows {})",
            secret::short(&proof)
        );
        println!("check       printf '%s' '{key}:{sig}' | sha256sum");
        return Ok(());
    }
    bail!(
        "no race with public id {public_id:?} in {}",
        ctx.cfg.results_file.display()
    )
}

async fn check_setup(ctx: &Ctx) -> Result<()> {
    race::ensure_nonce_account(ctx).await?;
    let (_, authority) = ctx.rpc.nonce(&ctx.cfg.nonce_account).await?;
    if authority != ctx.cfg.nonce_authority().pubkey() {
        bail!(
            "nonce authority on chain is {authority}, but the configured key is {}",
            ctx.cfg.nonce_authority().pubkey()
        );
    }
    let balance = ctx.rpc.balance(&ctx.cfg.payer.pubkey()).await?;
    println!(
        "{} region={} balance={:.6} SOL tip={:?} lamports cu_price={:?} cu_limit={:?} tunneling={} competitors={}",
        race::payer_line(ctx),
        ctx.cfg.region,
        balance as f64 / 1e9,
        ctx.cfg.tip_lamports,
        ctx.cfg.compute_unit_price,
        ctx.cfg.compute_unit_limit,
        ctx.tunneling.host,
        ctx.rivals
            .iter()
            .map(|p| format!("{}@{}", p.kind.name(), p.host))
            .collect::<Vec<_>>()
            .join(","),
    );
    Ok(())
}

fn fmt(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_default()
}
