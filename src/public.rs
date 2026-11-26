//! Public board data: what the speed board on tunneling.trade reads.
//!
//! Written to `PUBLIC_FILE` (default `results/public-<region>.json`), then `PUBLISH_CMD`, if set,
//! runs with `PUBLIC_FILE` and `REGION` in its environment, e.g.
//!
//! ```text
//! PUBLISH_CMD=cp "$PUBLIC_FILE" /var/www/board/"$REGION".json
//! ```
//!
//! The file is built so that nobody, including the competitors themselves, can pick out an
//! individual race transaction from it:
//!
//! - it changes only every six hours (`BATCH_MS`), at fixed UTC times, and holds only races from
//!   finished six-hour blocks, so neither its contents nor the moment it changes reveal when a race
//!   was sent;
//! - times are rounded down to the hour;
//! - race ids are opaque hashes (the private id contains the race number of the day);
//! - no signature, slot, tip or fee appears. Instead each landed race carries a *proof*,
//!   `sha256("<day key>:<winner signature>")`, shown as its first and last four hex characters.
//!   It can only be matched to a transaction by someone who has that day's key; see `prove`.
//!
//! Counting is deliberately strict against Tunneling:
//!   - `won`  — our copy landed and the competitor had accepted its copy;
//!   - `lost` — the competitor's copy landed, whatever happened on our side;
//!   - `void` — not counted: the competitor rejected its copy (it never got to race),
//!     or neither copy landed. The reason is published with the race.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

use crate::config::Config;
use crate::secret::{self, DAY_MS};

const KEEP_MS: i64 = 35 * DAY_MS;
const HOUR_MS: i64 = 3_600_000;
/// Publication period and block size.
pub const BATCH_MS: i64 = 6 * HOUR_MS;

/// Start of the current publication block: races before it are public.
pub fn batch_cutoff(now: i64) -> i64 {
    now.div_euclid(BATCH_MS) * BATCH_MS
}

/// Rewrite the public file, then run PUBLISH_CMD.
pub async fn publish(cfg: &Config, now: i64) -> Result<()> {
    let doc = build(cfg, now)?;
    write_atomic(&cfg.public_file, &serde_json::to_vec(&doc)?)?;
    let Some(cmd) = &cfg.publish_cmd else {
        return Ok(());
    };
    let mut child = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .env("PUBLIC_FILE", &cfg.public_file)
        .env("REGION", &cfg.region)
        .kill_on_drop(true)
        .spawn()
        .context("start PUBLISH_CMD")?;
    match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => anyhow::bail!("PUBLISH_CMD exited with {status}"),
        Ok(Err(e)) => Err(e).context("PUBLISH_CMD"),
        Err(_) => anyhow::bail!("PUBLISH_CMD timed out after 60 s"),
    }
}

fn build(cfg: &Config, now: i64) -> Result<Value> {
    let cutoff = batch_cutoff(now);
    let mut races = Vec::new();
    if let Ok(f) = std::fs::File::open(&cfg.results_file) {
        for line in BufReader::new(f).lines() {
            let line = line?;
            let Ok(r) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(at) = r["scheduled_at_ms"].as_i64() else {
                continue;
            };
            if at < cutoff - KEEP_MS
                || at >= cutoff
                || r["region"].as_str() != Some(cfg.region.as_str())
            {
                continue;
            }
            races.push(public_race(cfg, &r, at));
        }
    }
    // Newest hour first; inside an hour the opaque id gives an order unrelated to send time.
    races.sort_by(|a, b| {
        b["hour"]
            .as_i64()
            .cmp(&a["hour"].as_i64())
            .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
    });
    races.dedup_by(|a, b| a["id"] == b["id"]);
    Ok(json!({
        "version": 2,
        "region": cfg.region,
        "published_through": cutoff,
        "next_batch_at": cutoff + BATCH_MS,
        "races_per_day": cfg.races_per_day,
        "races": races,
    }))
}

fn public_race(cfg: &Config, r: &Value, at: i64) -> Value {
    let ours = &r["tunneling"];
    let rival = &r["rival"];
    let accepted = |side: &Value| side["send"]["accepted"].as_bool().unwrap_or(false);
    let landed = |side: &Value| side["landed_slot"].as_u64();
    let (result, reason, winner) = match (landed(ours), landed(rival)) {
        (_, Some(_)) => ("lost", None, rival),
        (Some(_), None) if accepted(rival) => ("won", None, ours),
        (Some(_), None) => ("void", Some("rival_rejected"), ours),
        (None, None) if !accepted(ours) => ("void", Some("tunneling_rejected"), ours),
        (None, None) if !accepted(rival) => ("void", Some("rival_rejected"), ours),
        (None, None) => ("void", Some("none_landed"), ours),
    };
    let day = at.div_euclid(DAY_MS) * DAY_MS;
    let proof = landed(winner)
        .and(winner["signature"].as_str())
        .map(|sig| secret::short(&secret::proof(&cfg.secret.day_key(day), sig)));
    json!({
        "id": cfg.secret.public_id(r["race_id"].as_str().unwrap_or_default()),
        "hour": at.div_euclid(HOUR_MS) * HOUR_MS,
        "rival": rival["provider"],
        "result": result,
        "reason": reason,
        "proof": proof,
    })
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::Secret;

    fn rec(
        id: &str,
        at: i64,
        ours_ok: bool,
        ours_slot: Option<u64>,
        rival_ok: bool,
        rival_slot: Option<u64>,
    ) -> Value {
        json!({
            "race_id": id, "region": "fra", "scheduled_at_ms": at, "send_slot": 100, "tip_lamports": 1_234_567,
            "compute_unit_price": 211_000, "compute_unit_limit": 55_000,
            "tunneling": { "signature": "AAAA1111111111111111111111111111BBBB", "send": { "accepted": ours_ok }, "landed_slot": ours_slot, "landed_leader": "LEADER1111" },
            "rival": { "provider": "helius", "signature": "CCCC2222222222222222222222222222DDDD", "send": { "accepted": rival_ok }, "landed_slot": rival_slot },
        })
    }

    fn cfg() -> Config {
        Config::for_tests(Secret::from_bytes(b"test"))
    }

    #[test]
    fn counting_is_strict_against_us() {
        let c = cfg();
        let at = 20_000 * DAY_MS + 5 * HOUR_MS + 1_234_567;
        let won = public_race(&c, &rec("fra-x-01", at, true, Some(101), true, None), at);
        assert_eq!(won["result"], "won");
        // Our rejection does not void a race the competitor landed.
        assert_eq!(
            public_race(&c, &rec("x", at, false, None, true, Some(102)), at)["result"],
            "lost"
        );
        // A competitor that rejected never raced: not counted, even though we landed.
        let void = public_race(&c, &rec("x", at, true, Some(101), false, None), at);
        assert_eq!(
            (void["result"].as_str(), void["reason"].as_str()),
            (Some("void"), Some("rival_rejected"))
        );
        let none = public_race(&c, &rec("x", at, true, None, true, None), at);
        assert_eq!(
            (none["reason"].as_str(), none["proof"].is_null()),
            (Some("none_landed"), true)
        );
    }

    #[test]
    fn nothing_traceable_is_published() {
        let c = cfg();
        let at = 20_000 * DAY_MS + 5 * HOUR_MS + 1_234_567;
        let p = public_race(
            &c,
            &rec("fra-20261123-07", at, true, Some(101), true, None),
            at,
        );
        let text = p.to_string();
        // Hour only, opaque id, no signature fragment, no slot, no fee.
        assert_eq!(p["hour"].as_i64(), Some(20_000 * DAY_MS + 5 * HOUR_MS));
        assert!(!text.contains("20261123") && !text.contains("AAAA") && !text.contains("BBBB"));
        assert!(!text.contains("LEADER"), "leaders must not be public");
        for k in [
            "slot",
            "slots",
            "sig",
            "tip",
            "fee",
            "compute",
            "send_slot",
            "landed_slot",
            "leader",
            "send_leader",
            "leader_path",
            "at",
        ] {
            assert!(p.get(k).is_none(), "{k} must not be public");
        }
        let proof = p["proof"].as_str().unwrap();
        let full = secret::proof(
            &c.secret.day_key(20_000 * DAY_MS),
            "AAAA1111111111111111111111111111BBBB",
        );
        assert_eq!(proof, secret::short(&full));
    }

    #[test]
    fn only_finished_six_hour_blocks_are_published() {
        let now = 20_000 * DAY_MS + 13 * HOUR_MS;
        assert_eq!(batch_cutoff(now), 20_000 * DAY_MS + 12 * HOUR_MS);
        assert_eq!(
            batch_cutoff(20_000 * DAY_MS + 12 * HOUR_MS),
            20_000 * DAY_MS + 12 * HOUR_MS
        );
    }
}
