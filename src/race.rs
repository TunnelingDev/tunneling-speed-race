//! One race: two copies of the same transaction, same durable nonce, sent at the
//! same moment to Tunneling and to one competitor. Whichever lands consumed the
//! nonce, so the other copy can never land.

use anyhow::Result;
use chrono::Utc;
use rand::Rng;
use serde::Serialize;
use solana_signature::Signature;
use solana_signer::Signer;
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::config::{Config, Payload};
use crate::provider::{Kind, Provider, SendOutcome};
use crate::rpc::Rpc;
use crate::tx::{BuiltTx, RaceTx};

#[derive(Serialize)]
pub struct Side {
    pub provider: Kind,
    pub signature: String,
    pub tip_account: String,
    pub send: SendOutcome,
    pub landed_slot: Option<u64>,
    /// Leader of `landed_slot`.
    pub landed_leader: Option<String>,
    pub landed_err: Option<String>,
}

/// One leader's run of consecutive slots.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct LeaderRun {
    /// First slot of the run that falls inside the window.
    pub slot: u64,
    pub identity: String,
    /// Client the node reports in gossip (Agave, JitoLabs, AgaveBam, Firedancer, HarmonicAgave, …),
    /// looked up within the hour.
    pub client: Option<String>,
    /// Software version the node reports in gossip, looked up within the hour.
    pub version: Option<String>,
}

#[derive(Serialize)]
pub struct RaceRecord {
    pub race_id: String,
    pub region: String,
    /// Planned send time (UTC, ms). `None` for races started by hand.
    pub scheduled_at_ms: Option<i64>,
    pub sent_at_ms: i64,
    pub send_slot: u64,
    /// Leader of `send_slot`.
    pub send_leader: Option<String>,
    /// Leaders from `send_slot` through the winner's landing slot (or the end of the wait if
    /// nothing landed), one entry per run of slots.
    pub leader_path: Vec<LeaderRun>,
    pub nonce_account: String,
    pub nonce: String,
    pub tip_lamports: u64,
    pub compute_unit_price: u64,
    pub compute_unit_limit: u32,
    /// What the transaction did besides nonce and tip: "transfer" (nothing) or "pump" (a small
    /// pump.fun buy). Private: the board does not publish it.
    pub payload: String,
    /// The buy, when `payload` is "pump".
    pub pump: Option<PumpRecord>,
    /// Set when PAYLOAD=pump but this race fell back to a plain transfer, and why.
    pub payload_fallback: Option<String>,
    pub tunneling: Side,
    pub rival: Side,
    /// "tunneling", the competitor's name, or "none" if neither landed in time.
    pub winner: String,
    /// Counted on the board only if both providers accepted the transaction and one landed.
    pub valid: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct PumpRecord {
    pub mint: String,
    pub spend_lamports: u64,
    pub min_tokens_out: u64,
}

pub struct Ctx {
    pub cfg: Config,
    pub rpc: Rpc,
    pub tunneling: Arc<Provider>,
    pub rivals: Vec<Arc<Provider>>,
    /// Gossip versions by identity, with the time they were fetched (ms).
    pub versions: Mutex<(i64, HashMap<String, crate::rpc::NodeInfo>)>,
    /// Token program owning each pump mint (never changes, looked up once).
    pub mint_programs: Mutex<HashMap<solana_pubkey::Pubkey, solana_pubkey::Pubkey>>,
}

/// The payload chosen for one race (both sides use it).
pub struct Chosen {
    pub instructions: Vec<solana_instruction::Instruction>,
    pub name: &'static str,
    pub pump: Option<PumpRecord>,
    pub fallback: Option<String>,
}

impl Ctx {
    pub fn provider(&self, kind: Kind) -> Option<Arc<Provider>> {
        std::iter::once(&self.tunneling)
            .chain(&self.rivals)
            .find(|p| p.kind == kind)
            .cloned()
    }

    /// Draw this race's tip, priority fee and compute unit limit from the configured ranges.
    /// Both copies of a race use the same draw; the values change from race to race so the
    /// race transactions carry no fixed fingerprint.
    fn draw(&self, kind: Kind) -> Result<Fees> {
        let mut rng = rand::thread_rng();
        let (t, p, l) = (
            self.cfg.tip_for(kind)?,
            self.cfg.compute_unit_price,
            self.cfg.compute_unit_limit,
        );
        Ok(Fees {
            tip_lamports: rng.gen_range(t.0..=t.1),
            compute_unit_price: rng.gen_range(p.0..=p.1),
            compute_unit_limit: rng.gen_range(l.0..=l.1),
        })
    }

    /// Pick this race's payload. With PAYLOAD=pump: a random coin among those still on their
    /// bonding curve, a random amount and slippage floor from the private ranges, a random buyback
    /// fee recipient. If no coin qualifies (all migrated, RPC down…) the race still runs, as a
    /// plain transfer, and says why in `payload_fallback`.
    pub async fn choose_payload(&self) -> Chosen {
        let Payload::Pump(p) = &self.cfg.payload else {
            return Chosen {
                instructions: vec![],
                name: "transfer",
                pump: None,
                fallback: None,
            };
        };
        let mut mints = p.mints.clone();
        {
            use rand::seq::SliceRandom;
            mints.shuffle(&mut rand::thread_rng());
        }
        let mut why = Vec::new();
        for mint in mints {
            match self.pump_buy(&mint, p).await {
                Ok(buy) => {
                    let record = PumpRecord {
                        mint: mint.to_string(),
                        spend_lamports: buy.spend_lamports,
                        min_tokens_out: buy.min_tokens_out,
                    };
                    return Chosen {
                        instructions: buy.instructions(&self.cfg.payer.pubkey()),
                        name: "pump",
                        pump: Some(record),
                        fallback: None,
                    };
                }
                Err(e) => why.push(format!("{mint}: {e:#}")),
            }
        }
        Chosen {
            instructions: vec![],
            name: "transfer",
            pump: None,
            fallback: Some(why.join("; ")),
        }
    }

    async fn pump_buy(
        &self,
        mint: &solana_pubkey::Pubkey,
        p: &crate::config::PumpSettings,
    ) -> Result<crate::pump::PumpBuy> {
        let curve = self
            .rpc
            .account(&crate::pump::bonding_curve(mint))
            .await?
            .ok_or_else(|| anyhow::anyhow!("no bonding curve"))?;
        crate::pump::check_curve(&curve.1)?;
        let cached = self.mint_programs.lock().unwrap().get(mint).copied();
        let base_token_program = match cached {
            Some(tp) => tp,
            None => {
                let (owner, _) = self
                    .rpc
                    .account(mint)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("mint not found"))?;
                if owner != crate::pump::TOKEN_PROGRAM && owner != crate::pump::TOKEN_2022_PROGRAM {
                    anyhow::bail!("mint owned by {owner}, not a token program");
                }
                self.mint_programs.lock().unwrap().insert(*mint, owner);
                owner
            }
        };
        let mut rng = rand::thread_rng();
        let r = crate::pump::BUYBACK_FEE_RECIPIENTS;
        Ok(crate::pump::PumpBuy {
            mint: *mint,
            base_token_program,
            spend_lamports: rng.gen_range(p.spend_lamports.0..=p.spend_lamports.1),
            min_tokens_out: rng.gen_range(p.min_tokens_out.0..=p.min_tokens_out.1),
            buyback_fee_recipient: r[rng.gen_range(0..r.len())],
        })
    }

    fn race_tx<'a>(
        &'a self,
        nonce: solana_hash::Hash,
        fees: &Fees,
        payload: &Chosen,
    ) -> RaceTx<'a> {
        RaceTx {
            payer: &self.cfg.payer,
            nonce_authority: self.cfg.nonce_authority(),
            nonce_account: self.cfg.nonce_account,
            nonce,
            compute_unit_limit: fees.compute_unit_limit,
            compute_unit_price: fees.compute_unit_price,
            tip_lamports: fees.tip_lamports,
            payload: payload.instructions.clone(),
        }
    }
}

pub struct Fees {
    pub tip_lamports: u64,
    pub compute_unit_price: u64,
    pub compute_unit_limit: u32,
}

pub async fn run(
    ctx: &Ctx,
    rival: &Arc<Provider>,
    race_id: &str,
    scheduled_at_ms: Option<i64>,
) -> Result<RaceRecord> {
    let (nonce, _) = ctx.rpc.nonce(&ctx.cfg.nonce_account).await?;
    // Both sides pay the same tip: this competitor's override if set, else TIP_LAMPORTS.
    let fees = ctx.draw(rival.kind)?;
    let chosen = ctx.choose_payload().await;
    let build = ctx.race_tx(nonce.clone(), &fees, &chosen);
    let (ours_tip, rival_tip) = (ctx.tunneling.tip_account(), rival.tip_account());
    let ours_tx = build.build(ours_tip)?;
    let rival_tx = build.build(rival_tip)?;

    tokio::join!(ctx.tunneling.warm(), rival.warm());
    if let Some(at) = scheduled_at_ms {
        let wait = at - Utc::now().timestamp_millis();
        if wait > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(wait as u64)).await;
        }
    }
    let send_slot = ctx.rpc.slot().await.unwrap_or(0);
    let sent_at_ms = Utc::now().timestamp_millis();

    // Spawn both sends together, in random order, so neither side is always first.
    let spawn = |p: Arc<Provider>, tx: BuiltTx| tokio::spawn(async move { p.send(&tx).await });
    let (ours_send, rival_send) = if rand::thread_rng().gen_bool(0.5) {
        let a = spawn(ctx.tunneling.clone(), ours_tx.clone());
        let b = spawn(rival.clone(), rival_tx.clone());
        (a.await?, b.await?)
    } else {
        let b = spawn(rival.clone(), rival_tx.clone());
        let a = spawn(ctx.tunneling.clone(), ours_tx.clone());
        (a.await?, b.await?)
    };

    let landed = wait_for_first(ctx, &[ours_tx.signature, rival_tx.signature]).await?;
    let winner = match (&landed[0], &landed[1]) {
        (Some(_), _) => "tunneling".to_string(),
        (None, Some(_)) => rival.kind.name().to_string(),
        (None, None) => "none".to_string(),
    };
    let valid = ours_send.accepted && rival_send.accepted && winner != "none";
    let side =
        |kind, tx: &BuiltTx, tip: solana_pubkey::Pubkey, send, l: &Option<crate::rpc::Landed>| {
            Side {
                provider: kind,
                signature: tx.signature.to_string(),
                tip_account: tip.to_string(),
                send,
                landed_slot: l.as_ref().map(|l| l.slot),
                landed_leader: None,
                landed_err: l.as_ref().and_then(|l| l.err.clone()),
            }
        };
    let mut tunneling = side(Kind::Tunneling, &ours_tx, ours_tip, ours_send, &landed[0]);
    let mut rival_side = side(rival.kind, &rival_tx, rival_tip, rival_send, &landed[1]);
    let end = match (tunneling.landed_slot, rival_side.landed_slot) {
        (None, None) => ctx.rpc.slot().await.unwrap_or(send_slot),
        (a, b) => a.max(b).unwrap_or(send_slot),
    };
    let leader_path = leader_path(ctx, send_slot, end).await;
    let send_leader = leader_at(&leader_path, send_slot);
    tunneling.landed_leader = tunneling
        .landed_slot
        .and_then(|s| leader_at(&leader_path, s));
    rival_side.landed_leader = rival_side
        .landed_slot
        .and_then(|s| leader_at(&leader_path, s));
    Ok(RaceRecord {
        race_id: race_id.to_string(),
        region: ctx.cfg.region.clone(),
        scheduled_at_ms,
        sent_at_ms,
        send_slot,
        send_leader,
        leader_path,
        nonce_account: ctx.cfg.nonce_account.to_string(),
        nonce: nonce.to_string(),
        tip_lamports: fees.tip_lamports,
        compute_unit_price: fees.compute_unit_price,
        compute_unit_limit: fees.compute_unit_limit,
        payload: chosen.name.to_string(),
        pump: chosen.pump,
        payload_fallback: chosen.fallback,
        tunneling,
        rival: rival_side,
        winner,
        valid,
    })
}

/// Leaders of `[from, to]` as runs, with gossip versions. Empty if the RPC call fails: a missing
/// leader must never cost a race record.
pub async fn leader_path(ctx: &Ctx, from: u64, to: u64) -> Vec<LeaderRun> {
    if from == 0 || to < from {
        return Vec::new();
    }
    let Ok(leaders) = ctx.rpc.slot_leaders(from, to - from + 1).await else {
        return Vec::new();
    };
    let versions = versions(ctx).await;
    runs(from, &leaders, &versions)
}

fn runs(
    from: u64,
    leaders: &[String],
    versions: &HashMap<String, crate::rpc::NodeInfo>,
) -> Vec<LeaderRun> {
    let mut out: Vec<LeaderRun> = Vec::new();
    for (i, id) in leaders.iter().enumerate() {
        if out.last().is_some_and(|r| &r.identity == id) {
            continue;
        }
        out.push(LeaderRun {
            slot: from + i as u64,
            identity: id.clone(),
            client: versions.get(id).and_then(|n| n.client.clone()),
            version: versions.get(id).and_then(|n| n.version.clone()),
        });
    }
    out
}

/// Leader of `slot` according to a path that starts at or before it.
pub fn leader_at(path: &[LeaderRun], slot: u64) -> Option<String> {
    path.iter()
        .take_while(|r| r.slot <= slot)
        .last()
        .map(|r| r.identity.clone())
}

/// Gossip versions, refreshed at most once an hour (the call returns every node).
async fn versions(ctx: &Ctx) -> HashMap<String, crate::rpc::NodeInfo> {
    let now = Utc::now().timestamp_millis();
    {
        let g = ctx.versions.lock().unwrap();
        if now - g.0 < 3_600_000 && !g.1.is_empty() {
            return g.1.clone();
        }
    }
    match ctx.rpc.node_versions().await {
        Ok(v) => {
            *ctx.versions.lock().unwrap() = (now, v.clone());
            v
        }
        Err(_) => ctx.versions.lock().unwrap().1.clone(),
    }
}

/// Add leaders to records written before they were recorded. Versions are today's, so such
/// records are marked `leaders_backfilled`. Returns how many records were filled.
pub async fn backfill_leaders(ctx: &Ctx) -> Result<usize> {
    let path = &ctx.cfg.results_file;
    let Ok(f) = std::fs::File::open(path) else {
        return Ok(0);
    };
    let mut lines = Vec::new();
    let mut filled = 0;
    for line in std::io::BufReader::new(f).lines() {
        let line = line?;
        let mut r: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                lines.push(line);
                continue;
            }
        };
        let send_slot = r["send_slot"].as_u64().unwrap_or(0);
        // Recorded before the client name was: add it from today's gossip.
        if let Some(path) = r.get_mut("leader_path").and_then(|p| p.as_array_mut()) {
            if path.iter().any(|x| x.get("client").is_none()) {
                let v = versions(ctx).await;
                for x in path.iter_mut() {
                    let id = x["identity"].as_str().unwrap_or_default();
                    x["client"] = serde_json::json!(v.get(id).and_then(|n| n.client.clone()));
                }
                r["client_backfilled"] = serde_json::json!(true);
                lines.push(serde_json::to_string(&r)?);
                filled += 1;
                continue;
            }
        }
        if r.get("leader_path").is_some() || send_slot == 0 {
            lines.push(line);
            continue;
        }
        let landed = [&r["tunneling"]["landed_slot"], &r["rival"]["landed_slot"]]
            .iter()
            .filter_map(|v| v.as_u64())
            .max();
        // Nothing landed: cover the wait. Mainnet slots are about 0.21 s (Nov 2026); 0.2 s errs
        // on covering a little more.
        let end = landed.unwrap_or(send_slot + ctx.cfg.landing_timeout.as_millis() as u64 / 200);
        let lp = leader_path(ctx, send_slot, end).await;
        if lp.is_empty() {
            lines.push(line);
            continue;
        }
        r["send_leader"] = serde_json::json!(leader_at(&lp, send_slot));
        for side in ["tunneling", "rival"] {
            let l = r[side]["landed_slot"]
                .as_u64()
                .and_then(|s| leader_at(&lp, s));
            r[side]["landed_leader"] = serde_json::json!(l);
        }
        r["leader_path"] = serde_json::to_value(&lp)?;
        r["leaders_backfilled"] = serde_json::json!(true);
        lines.push(serde_json::to_string(&r)?);
        filled += 1;
    }
    if filled > 0 {
        let tmp = path.with_extension("jsonl.tmp");
        std::fs::write(&tmp, lines.join("\n") + "\n")?;
        std::fs::rename(&tmp, path)?;
    }
    Ok(filled)
}

/// Poll until one of the signatures lands or the timeout passes.
async fn wait_for_first(ctx: &Ctx, sigs: &[Signature]) -> Result<Vec<Option<crate::rpc::Landed>>> {
    let deadline = Instant::now() + ctx.cfg.landing_timeout;
    loop {
        let st = ctx
            .rpc
            .statuses(sigs)
            .await
            .unwrap_or_else(|_| vec![None; sigs.len()]);
        if st.iter().any(Option::is_some) || Instant::now() >= deadline {
            return Ok(st);
        }
        tokio::time::sleep(ctx.cfg.poll_interval).await;
    }
}

/// Probe: send one transaction to a single provider (no race) and see whether it
/// is accepted and lands. Used to check that a tip amount is honoured.
#[derive(Serialize)]
pub struct ProbeRecord {
    pub id: String,
    pub at_ms: i64,
    pub region: String,
    pub provider: Kind,
    pub tip_lamports: u64,
    pub signature: String,
    pub send: SendOutcome,
    pub send_slot: u64,
    pub landed_slot: Option<u64>,
    pub landed_err: Option<String>,
}

pub async fn probe(ctx: &Ctx, p: &Arc<Provider>, id: &str) -> Result<ProbeRecord> {
    let (nonce, _) = ctx.rpc.nonce(&ctx.cfg.nonce_account).await?;
    let fees = ctx.draw(p.kind)?;
    let tip_lamports = fees.tip_lamports;
    let chosen = ctx.choose_payload().await;
    let tx = ctx.race_tx(nonce, &fees, &chosen).build(p.tip_account())?;
    p.warm().await;
    let send_slot = ctx.rpc.slot().await.unwrap_or(0);
    let at_ms = Utc::now().timestamp_millis();
    let send = p.send(&tx).await;
    let landed = if send.accepted {
        wait_for_first(ctx, &[tx.signature]).await?.remove(0)
    } else {
        None
    };
    Ok(ProbeRecord {
        id: id.to_string(),
        at_ms,
        region: ctx.cfg.region.clone(),
        provider: p.kind,
        tip_lamports,
        signature: tx.signature.to_string(),
        send,
        send_slot,
        landed_slot: landed.as_ref().map(|l| l.slot),
        landed_err: landed.and_then(|l| l.err),
    })
}

pub fn append_jsonl<T: Serialize>(path: &std::path::Path, record: &T) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{}", serde_json::to_string(record)?)?;
    Ok(())
}

pub fn payer_line(ctx: &Ctx) -> String {
    format!(
        "payer={} nonce_account={}",
        ctx.cfg.payer.pubkey(),
        ctx.cfg.nonce_account
    )
}

/// Create the derived nonce account (NONCE_ACCOUNT left empty) if it does not exist yet.
/// Costs the rent-exempt minimum for 80 bytes (about 0.0015 SOL), paid once by the payer.
pub async fn ensure_nonce_account(ctx: &Ctx) -> Result<()> {
    let Some(seed) = &ctx.cfg.nonce_seed else {
        return Ok(());
    };
    if ctx.rpc.exists(&ctx.cfg.nonce_account).await? {
        return Ok(());
    }
    let payer = ctx.cfg.payer.pubkey();
    let lamports = ctx.rpc.rent_exempt_minimum(80).await?;
    let ixs = solana_system_interface::instruction::create_nonce_account_with_seed(
        &payer,
        &ctx.cfg.nonce_account,
        &payer,
        seed,
        &ctx.cfg.nonce_authority().pubkey(),
        lamports,
    );
    let blockhash = ctx.rpc.latest_blockhash().await?;
    let message = solana_message::v0::Message::try_compile(&payer, &ixs, &[], blockhash)?;
    let tx = solana_transaction::versioned::VersionedTransaction::try_new(
        solana_message::VersionedMessage::V0(message),
        &[&ctx.cfg.payer],
    )?;
    let raw = bincode::serialize(&tx)?;
    let sig = ctx
        .rpc
        .send_transaction(&base64::Engine::encode(
            &base64::prelude::BASE64_STANDARD,
            raw,
        ))
        .await?;
    println!(
        "creating nonce account {} (seed {seed:?}), tx {sig}",
        ctx.cfg.nonce_account
    );
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if ctx.rpc.nonce(&ctx.cfg.nonce_account).await.is_ok() {
            return Ok(());
        }
    }
    anyhow::bail!(
        "nonce account {} was not created within 60 s (tx {sig})",
        ctx.cfg.nonce_account
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaders_collapse_into_runs() {
        let ids: Vec<String> = ["A", "A", "B", "B", "B", "B", "C"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let v = HashMap::from([(
            "B".to_string(),
            crate::rpc::NodeInfo {
                client: Some("JitoLabs".into()),
                version: Some("4.4.1".into()),
            },
        )]);
        let p = runs(100, &ids, &v);
        assert_eq!(
            p.iter()
                .map(|r| (r.slot, r.identity.as_str()))
                .collect::<Vec<_>>(),
            [(100, "A"), (102, "B"), (106, "C")]
        );
        assert_eq!(p[1].client.as_deref(), Some("JitoLabs"));
        assert_eq!(p[1].version.as_deref(), Some("4.4.1"));
        assert_eq!(p[0].client, None);
        assert_eq!(leader_at(&p, 100).as_deref(), Some("A"));
        assert_eq!(leader_at(&p, 105).as_deref(), Some("B"));
        assert_eq!(leader_at(&p, 106).as_deref(), Some("C"));
        assert_eq!(leader_at(&p, 99), None);
    }
}

/// Build one race transaction with the current settings (Tunneling's tip account) and simulate
/// it, without sending anything. For checking a PAYLOAD / compute unit configuration.
pub async fn simulate(ctx: &Ctx) -> Result<serde_json::Value> {
    let (nonce, _) = ctx.rpc.nonce(&ctx.cfg.nonce_account).await?;
    let fees = ctx.draw(Kind::Tunneling)?;
    let chosen = ctx.choose_payload().await;
    let tx = ctx
        .race_tx(nonce, &fees, &chosen)
        .build(ctx.tunneling.tip_account())?;
    let (err, units, logs) = ctx.rpc.simulate(&tx.base64).await?;
    Ok(serde_json::json!({
        "payload": chosen.name,
        "pump": chosen.pump,
        "payload_fallback": chosen.fallback,
        "compute_unit_limit": fees.compute_unit_limit,
        "units_consumed": units,
        "err": err,
        "logs_tail": logs.iter().rev().take(8).rev().collect::<Vec<_>>(),
        "tx_bytes": base64::Engine::decode(&base64::prelude::BASE64_STANDARD, &tx.base64).map(|b| b.len()).unwrap_or(0),
    }))
}
