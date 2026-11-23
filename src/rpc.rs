//! The handful of JSON-RPC calls the race needs, over plain HTTP.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde_json::{Value, json};
use solana_hash::Hash;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use std::time::Duration;

pub struct Rpc {
    url: String,
    http: reqwest::Client,
}

#[derive(Clone, Debug)]
pub struct Landed {
    pub slot: u64,
    /// Transaction error, if it landed but failed. It still consumed the nonce.
    pub err: Option<String>,
}

impl Rpc {
    pub fn new(url: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self { url, http })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let resp: Value = self
            .http
            .post(&self.url)
            .json(&body)
            .send()
            .await?
            .json()
            .await
            .with_context(|| format!("{method}: bad response"))?;
        if let Some(e) = resp.get("error") {
            bail!("{method}: {e}");
        }
        resp.get("result")
            .cloned()
            .ok_or_else(|| anyhow!("{method}: no result"))
    }

    pub async fn slot(&self) -> Result<u64> {
        let v = self
            .call("getSlot", json!([{ "commitment": "processed" }]))
            .await?;
        v.as_u64().ok_or_else(|| anyhow!("getSlot: not a number"))
    }

    pub async fn balance(&self, address: &Pubkey) -> Result<u64> {
        let v = self
            .call(
                "getBalance",
                json!([address.to_string(), { "commitment": "confirmed" }]),
            )
            .await?;
        v["value"]
            .as_u64()
            .ok_or_else(|| anyhow!("getBalance: not a number"))
    }

    pub async fn latest_blockhash(&self) -> Result<Hash> {
        let v = self
            .call("getLatestBlockhash", json!([{ "commitment": "confirmed" }]))
            .await?;
        let s = v["value"]["blockhash"]
            .as_str()
            .ok_or_else(|| anyhow!("getLatestBlockhash: no blockhash"))?;
        s.parse()
            .map_err(|_| anyhow!("getLatestBlockhash: bad hash {s}"))
    }

    pub async fn rent_exempt_minimum(&self, size: usize) -> Result<u64> {
        let v = self
            .call("getMinimumBalanceForRentExemption", json!([size]))
            .await?;
        v.as_u64()
            .ok_or_else(|| anyhow!("getMinimumBalanceForRentExemption: not a number"))
    }

    /// Whether an account exists (has lamports) at `confirmed`.
    pub async fn exists(&self, address: &Pubkey) -> Result<bool> {
        let v = self
            .call(
                "getAccountInfo",
                json!([address.to_string(), { "encoding": "base64", "commitment": "confirmed" }]),
            )
            .await?;
        Ok(!v["value"].is_null())
    }

    pub async fn send_transaction(&self, base64_tx: &str) -> Result<String> {
        let v = self
            .call(
                "sendTransaction",
                json!([base64_tx, { "encoding": "base64", "preflightCommitment": "confirmed" }]),
            )
            .await?;
        v.as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("sendTransaction: no signature"))
    }

    /// Current durable nonce stored in a nonce account, plus its authority.
    ///
    /// Account layout: u32 version, u32 state (1 = initialized), 32-byte authority,
    /// 32-byte durable nonce, u64 fee calculator.
    pub async fn nonce(&self, account: &Pubkey) -> Result<(Hash, Pubkey)> {
        let v = self
            .call(
                "getAccountInfo",
                json!([account.to_string(), { "encoding": "base64", "commitment": "confirmed" }]),
            )
            .await?;
        let data = v["value"]["data"][0]
            .as_str()
            .ok_or_else(|| anyhow!("nonce account {account} not found"))?;
        let bytes = BASE64_STANDARD.decode(data)?;
        if bytes.len() < 72 || bytes[4..8] != [1, 0, 0, 0] {
            bail!("{account} is not an initialized nonce account");
        }
        let authority = Pubkey::try_from(&bytes[8..40]).map_err(|_| anyhow!("bad authority"))?;
        let hash = Hash::new_from_array(bytes[40..72].try_into()?);
        Ok((hash, authority))
    }

    /// Status of each signature, `None` while it has not landed.
    pub async fn statuses(&self, sigs: &[Signature]) -> Result<Vec<Option<Landed>>> {
        let list: Vec<String> = sigs.iter().map(ToString::to_string).collect();
        let v = self
            .call(
                "getSignatureStatuses",
                json!([list, { "searchTransactionHistory": false }]),
            )
            .await?;
        let arr = v["value"]
            .as_array()
            .ok_or_else(|| anyhow!("getSignatureStatuses: no value"))?;
        Ok(arr
            .iter()
            .map(|s| {
                (!s.is_null()).then(|| Landed {
                    slot: s["slot"].as_u64().unwrap_or(0),
                    err: (!s["err"].is_null()).then(|| s["err"].to_string()),
                })
            })
            .collect())
    }
}
