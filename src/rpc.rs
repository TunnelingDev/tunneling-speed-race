//! The handful of JSON-RPC calls the race needs, over plain HTTP.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde_json::{Value, json};
use solana_hash::Hash;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use std::collections::HashMap;
use std::time::Duration;

pub struct Rpc {
    url: String,
    http: reqwest::Client,
}

/// What a node reports about itself in gossip.
#[derive(Clone, Debug, Default)]
pub struct NodeInfo {
    /// e.g. Agave, JitoLabs, AgaveBam, Firedancer, HarmonicAgave.
    pub client: Option<String>,
    pub version: Option<String>,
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

    /// Owner program and data of an account at `confirmed`, or `None` if it does not exist.
    pub async fn account(&self, address: &Pubkey) -> Result<Option<(Pubkey, Vec<u8>)>> {
        let v = self
            .call(
                "getAccountInfo",
                json!([address.to_string(), { "encoding": "base64", "commitment": "confirmed" }]),
            )
            .await?;
        let value = &v["value"];
        if value.is_null() {
            return Ok(None);
        }
        let owner: Pubkey = value["owner"]
            .as_str()
            .ok_or_else(|| anyhow!("getAccountInfo: no owner"))?
            .parse()
            .map_err(|e| anyhow!("getAccountInfo: bad owner: {e:?}"))?;
        let data = value["data"][0]
            .as_str()
            .ok_or_else(|| anyhow!("getAccountInfo: no data"))?;
        Ok(Some((owner, BASE64_STANDARD.decode(data)?)))
    }

    /// Simulate a signed transaction (no signature check, current blockhash state). Returns the
    /// error, if any, the compute units used and the program logs.
    pub async fn simulate(
        &self,
        base64_tx: &str,
    ) -> Result<(Option<String>, Option<u64>, Vec<String>)> {
        let v = self
            .call(
                "simulateTransaction",
                json!([base64_tx, { "encoding": "base64", "sigVerify": false, "commitment": "confirmed" }]),
            )
            .await?;
        let value = &v["value"];
        let err = (!value["err"].is_null()).then(|| value["err"].to_string());
        let logs = value["logs"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|l| l.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok((err, value["unitsConsumed"].as_u64(), logs))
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

    /// Leader identity of each slot in `[start, start + limit)` (limit at most 5000).
    pub async fn slot_leaders(&self, start: u64, limit: u64) -> Result<Vec<String>> {
        let v = self
            .call("getSlotLeaders", json!([start, limit.clamp(1, 5000)]))
            .await?;
        let arr = v
            .as_array()
            .ok_or_else(|| anyhow!("getSlotLeaders: not an array"))?;
        Ok(arr
            .iter()
            .map(|x| x.as_str().unwrap_or_default().to_string())
            .collect())
    }

    /// Client name and software version reported in gossip for every node, by identity.
    pub async fn node_versions(&self) -> Result<HashMap<String, NodeInfo>> {
        let v = self.call("getClusterNodes", json!([])).await?;
        let arr = v
            .as_array()
            .ok_or_else(|| anyhow!("getClusterNodes: not an array"))?;
        Ok(arr
            .iter()
            .filter_map(|n| {
                let info = NodeInfo {
                    client: n["clientId"].as_str().map(str::to_string),
                    version: n["version"].as_str().map(str::to_string),
                };
                Some((n["pubkey"].as_str()?.to_string(), info))
            })
            .collect())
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
