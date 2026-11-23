//! One race: two copies of the same transaction, same durable nonce, sent at the
//! same moment to Tunneling and to one competitor. Whichever lands consumed the
//! nonce, so the other copy can never land.

use anyhow::Result;
use chrono::Utc;
use rand::Rng;
use serde::Serialize;
use solana_signature::Signature;
use solana_signer::Signer;
use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use crate::config::Config;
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
    pub landed_err: Option<String>,
}

#[derive(Serialize)]
pub struct RaceRecord {
    pub race_id: String,
    pub region: String,
    /// Planned send time (UTC, ms). `None` for races started by hand.
    pub scheduled_at_ms: Option<i64>,
    pub sent_at_ms: i64,
    pub send_slot: u64,
    pub nonce_account: String,
    pub nonce: String,
    pub tip_lamports: u64,
    pub compute_unit_price: u64,
    pub compute_unit_limit: u32,
    pub tunneling: Side,
    pub rival: Side,
    /// "tunneling", the competitor's name, or "none" if neither landed in time.
    pub winner: String,
    /// Counted on the board only if both providers accepted the transaction and one landed.
    pub valid: bool,
}

pub struct Ctx {
    pub cfg: Config,
    pub rpc: Rpc,
    pub tunneling: Arc<Provider>,
    pub rivals: Vec<Arc<Provider>>,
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

    fn race_tx<'a>(&'a self, nonce: solana_hash::Hash, fees: &Fees) -> RaceTx<'a> {
        RaceTx {
            payer: &self.cfg.payer,
            nonce_authority: self.cfg.nonce_authority(),
            nonce_account: self.cfg.nonce_account,
            nonce,
            compute_unit_limit: fees.compute_unit_limit,
            compute_unit_price: fees.compute_unit_price,
            tip_lamports: fees.tip_lamports,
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
    let build = ctx.race_tx(nonce.clone(), &fees);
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
                landed_err: l.as_ref().and_then(|l| l.err.clone()),
            }
        };
    Ok(RaceRecord {
        race_id: race_id.to_string(),
        region: ctx.cfg.region.clone(),
        scheduled_at_ms,
        sent_at_ms,
        send_slot,
        nonce_account: ctx.cfg.nonce_account.to_string(),
        nonce: nonce.to_string(),
        tip_lamports: fees.tip_lamports,
        compute_unit_price: fees.compute_unit_price,
        compute_unit_limit: fees.compute_unit_limit,
        tunneling: side(Kind::Tunneling, &ours_tx, ours_tip, ours_send, &landed[0]),
        rival: side(rival.kind, &rival_tx, rival_tip, rival_send, &landed[1]),
        winner,
        valid,
    })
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
    let tx = ctx.race_tx(nonce, &fees).build(p.tip_account())?;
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
