//! Settings come from environment variables (optionally loaded from `.env`).
//! See `.env.example` for every variable and its meaning.

use anyhow::{Context, Result, anyhow, bail};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signer::Signer;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use crate::provider::Kind;
use crate::secret::Secret;

pub struct Config {
    pub rpc_url: String,
    pub payer: Keypair,
    /// `None` means the payer is also the nonce authority.
    pub nonce_authority: Option<Keypair>,
    pub nonce_account: Pubkey,
    /// Set when NONCE_ACCOUNT is left empty: the nonce account is derived from the payer with
    /// this seed and created on first start (see `race::ensure_nonce_account`).
    pub nonce_seed: Option<String>,
    pub region: String,
    /// Tip range (inclusive). Each race draws one value, paid by both sides.
    pub tip_lamports: (u64, u64),
    /// Priority fee range, micro-lamports per compute unit. One draw per race, both sides.
    pub compute_unit_price: (u64, u64),
    /// Compute unit limit range. One draw per race, both sides.
    pub compute_unit_limit: (u32, u32),
    /// What the race transaction does besides advancing the nonce and tipping.
    pub payload: Payload,
    pub races_per_day: u32,
    /// Private randomness: send times, opponent order, public ids, proofs. See `secret`.
    pub secret: Secret,
    pub rivals: Vec<Kind>,
    pub landing_timeout: Duration,
    pub poll_interval: Duration,
    pub results_file: PathBuf,
    /// Public board data (signatures masked), rewritten after every race.
    pub public_file: PathBuf,
    /// Shell command run after `public_file` is rewritten, e.g. an scp to the website.
    pub publish_cmd: Option<String>,
}

/// `PAYLOAD=transfer` (default): the race transaction only advances the nonce and tips.
/// `PAYLOAD=pump`: it also makes a small pump.fun buy (see `pump`). Every pump setting is
/// required and has no default: which coins and amounts are used stays private.
pub enum Payload {
    Transfer,
    Pump(PumpSettings),
}

pub struct PumpSettings {
    /// Coins to buy. Each race picks one at random among those still on their bonding curve.
    pub mints: Vec<Pubkey>,
    /// SOL spent per race, lamports (inclusive range, one draw per race).
    pub spend_lamports: (u64, u64),
    /// Slippage floor: fewest tokens accepted (inclusive range, one draw per race).
    pub min_tokens_out: (u64, u64),
}

impl Payload {
    fn from_env() -> Result<Self> {
        match optional("PAYLOAD").as_deref().unwrap_or("transfer") {
            "transfer" => Ok(Payload::Transfer),
            "pump" => {
                let mints = pubkey_list("PUMP_MINTS")?
                    .filter(|m| !m.is_empty())
                    .context("PAYLOAD=pump needs PUMP_MINTS (see .env.example)")?;
                let spend_lamports = required_range("PUMP_SPEND_LAMPORTS")?;
                if spend_lamports.0 == 0 {
                    bail!("PUMP_SPEND_LAMPORTS must be above 0");
                }
                Ok(Payload::Pump(PumpSettings {
                    mints,
                    spend_lamports,
                    min_tokens_out: required_range("PUMP_MIN_TOKENS_OUT")?,
                }))
            }
            other => bail!("PAYLOAD must be transfer or pump, not {other}"),
        }
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let payer = keypair("PAYER_KEYPAIR")?;
        let nonce_authority = match optional("NONCE_AUTHORITY_KEYPAIR") {
            Some(_) => Some(keypair("NONCE_AUTHORITY_KEYPAIR")?),
            None => None,
        };
        let rivals = optional("RIVALS")
            .unwrap_or_else(|| "helius,astralane,nozomi".into())
            .split(',')
            .map(|s| Kind::parse(s.trim()))
            .collect::<Result<Vec<_>>>()?;
        if rivals.is_empty() || rivals.contains(&Kind::Tunneling) {
            bail!("RIVALS must list at least one competitor and must not include tunneling");
        }
        let races_per_day: u32 = parse_or("RACES_PER_DAY", 50)?;
        if races_per_day == 0 || 86_400_000 % races_per_day != 0 {
            bail!("RACES_PER_DAY must divide a day into whole milliseconds");
        }
        let secret = match optional("SECRET_SEED") {
            Some(s) => Secret::from_bytes(s.as_bytes()),
            // Unset: derive from the payer key, which is private anyway.
            None => Secret::from_bytes(&payer.to_bytes()),
        };
        let region = required("REGION")?;
        let (nonce_account, nonce_seed) = match optional("NONCE_ACCOUNT") {
            Some(_) => (pubkey("NONCE_ACCOUNT")?, None),
            None => {
                // One nonce account per region, derived from the payer: nothing else to configure.
                let seed = format!("speed-race-{region}");
                let base = payer.pubkey();
                let addr =
                    Pubkey::create_with_seed(&base, &seed, &solana_system_interface::program::ID)
                        .map_err(|e| anyhow!("derive nonce account: {e:?}"))?;
                (addr, Some(seed))
            }
        };
        let results_file: PathBuf = optional("RESULTS_FILE")
            .unwrap_or_else(|| "results/races.jsonl".into())
            .into();
        let public_file = optional("PUBLIC_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| results_file.with_file_name(format!("public-{region}.json")));
        Ok(Self {
            rpc_url: required("RPC_URL")?,
            payer,
            nonce_authority,
            nonce_account,
            nonce_seed,
            secret,
            region,
            tip_lamports: range("TIP_LAMPORTS", 1_000_000)?,
            compute_unit_price: range("COMPUTE_UNIT_PRICE", 200_000)?,
            compute_unit_limit: range("COMPUTE_UNIT_LIMIT", 60_000)?,
            payload: Payload::from_env()?,
            races_per_day,
            rivals,
            landing_timeout: Duration::from_millis(parse_or("LANDING_TIMEOUT_MS", 30_000)?),
            poll_interval: Duration::from_millis(parse_or("POLL_INTERVAL_MS", 250)?),
            results_file,
            public_file,
            publish_cmd: optional("PUBLISH_CMD"),
        })
    }

    /// Tip range for races against `kind`: `<PROVIDER>_TIP_LAMPORTS[_MIN|_MAX]` if set,
    /// else `TIP_LAMPORTS[_MIN|_MAX]`.
    pub fn tip_for(&self, kind: Kind) -> Result<(u64, u64)> {
        let p = format!("{}_TIP_LAMPORTS", kind.env_prefix());
        if optional(&p).is_none() && optional(&format!("{p}_MIN")).is_none() {
            return Ok(self.tip_lamports);
        }
        range(&p, self.tip_lamports.0)
    }

    pub fn nonce_authority(&self) -> &Keypair {
        self.nonce_authority.as_ref().unwrap_or(&self.payer)
    }
}

/// Value used in `.env` for a secret that has not been filled in yet.
pub const PLACEHOLDER: &str = "PLACEHOLDER";

/// True while `PAYER_KEYPAIR` is missing or still the placeholder.
pub fn payer_missing() -> bool {
    optional("PAYER_KEYPAIR").is_none_or(|v| v.eq_ignore_ascii_case(PLACEHOLDER))
}

/// Load `.env` from the working directory. Variables already set in the environment win.
pub fn load_dotenv() {
    load_dotenv_inner(false)
}

/// Re-read `.env`, overwriting what an earlier load set (used while waiting for the keypair).
pub fn reload_dotenv() {
    load_dotenv_inner(true)
}

fn load_dotenv_inner(overwrite: bool) {
    let Ok(text) = std::fs::read_to_string(".env") else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim().trim_matches('"'));
            if overwrite || std::env::var_os(k).is_none() {
                // SAFETY: only called while no other thread reads the environment.
                unsafe { std::env::set_var(k, v) };
            }
        }
    }
}

pub fn optional(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub fn required(name: &str) -> Result<String> {
    optional(name).with_context(|| format!("{name} is required (see .env.example)"))
}

pub fn parse_or<T: FromStr>(name: &str, default: T) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    match optional(name) {
        Some(v) => v.parse().map_err(|e| anyhow!("invalid {name}={v}: {e}")),
        None => Ok(default),
    }
}

pub fn pubkey(name: &str) -> Result<Pubkey> {
    let v = required(name)?;
    Pubkey::from_str(&v).with_context(|| format!("invalid {name}"))
}

pub fn pubkey_list(name: &str) -> Result<Option<Vec<Pubkey>>> {
    let Some(v) = optional(name) else {
        return Ok(None);
    };
    let list = v
        .split(',')
        .map(|s| {
            Pubkey::from_str(s.trim()).with_context(|| format!("invalid address in {name}: {s}"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(list))
}

/// Accepts a JSON byte array (`solana-keygen` file content) or a base58 string.
fn keypair(name: &str) -> Result<Keypair> {
    let raw = required(name)?;
    if raw.eq_ignore_ascii_case(PLACEHOLDER) {
        bail!(
            "{name} is still {PLACEHOLDER}: put the keypair in .env as a JSON byte array [12,34,...]"
        );
    }
    if raw.starts_with('[') {
        let bytes: Vec<u8> = serde_json::from_str(&raw)
            .with_context(|| format!("{name} is not a JSON byte array"))?;
        return Keypair::try_from(bytes.as_slice())
            .map_err(|e| anyhow!("{name} is not a valid keypair: {e}"));
    }
    Ok(Keypair::from_base58_string(&raw))
}

/// Like `range`, but one of `NAME` / `NAME_MIN` must be set: no built-in default.
fn required_range<T: FromStr + Copy + PartialOrd + Default>(name: &str) -> Result<(T, T)>
where
    T::Err: std::fmt::Display,
{
    if optional(name).is_none() && optional(&format!("{name}_MIN")).is_none() {
        bail!("{name} (or {name}_MIN / {name}_MAX) is required (see .env.example)");
    }
    range(name, T::default())
}

/// `NAME_MIN`..=`NAME_MAX` if set, else `NAME` for both ends, else `default`.
fn range<T: FromStr + Copy + PartialOrd>(name: &str, default: T) -> Result<(T, T)>
where
    T::Err: std::fmt::Display,
{
    let one: T = parse_or(name, default)?;
    let lo: T = parse_or(&format!("{name}_MIN"), one)?;
    let hi: T = parse_or(&format!("{name}_MAX"), lo.max_of(one))?;
    if hi < lo {
        bail!("{name}_MAX must not be below {name}_MIN");
    }
    Ok((lo, hi))
}

trait MaxOf {
    fn max_of(self, other: Self) -> Self;
}
impl<T: PartialOrd> MaxOf for T {
    fn max_of(self, other: Self) -> Self {
        if other > self { other } else { self }
    }
}

#[cfg(test)]
impl Config {
    pub fn for_tests(secret: Secret) -> Self {
        Self {
            rpc_url: String::new(),
            payer: Keypair::new(),
            nonce_authority: None,
            nonce_account: Pubkey::new_unique(),
            nonce_seed: None,
            region: "fra".into(),
            tip_lamports: (1_000_000, 1_000_000),
            compute_unit_price: (200_000, 200_000),
            compute_unit_limit: (60_000, 60_000),
            payload: Payload::Transfer,
            races_per_day: 50,
            secret,
            rivals: vec![Kind::Helius, Kind::Astralane, Kind::Nozomi],
            landing_timeout: Duration::from_secs(30),
            poll_interval: Duration::from_millis(250),
            results_file: "results/races.jsonl".into(),
            public_file: "results/public-fra.json".into(),
            publish_cmd: None,
        }
    }
}
