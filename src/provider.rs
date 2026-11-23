//! Each provider's documented submission API. Nothing provider-specific lives elsewhere.

use anyhow::{Result, bail};
use rand::seq::SliceRandom;
use serde::Serialize;
use serde_json::{Value, json};
use solana_pubkey::Pubkey;
use std::str::FromStr;
use std::time::{Duration, Instant};

use crate::config::{optional, parse_or, pubkey_list, required};
use crate::tx::BuiltTx;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Tunneling,
    Helius,
    Astralane,
    Nozomi,
}

impl Kind {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "tunneling" => Self::Tunneling,
            "helius" => Self::Helius,
            "astralane" => Self::Astralane,
            "nozomi" => Self::Nozomi,
            other => bail!("unknown provider {other:?} (tunneling, helius, astralane, nozomi)"),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Tunneling => "tunneling",
            Self::Helius => "helius",
            Self::Astralane => "astralane",
            Self::Nozomi => "nozomi",
        }
    }

    pub fn env_prefix(self) -> &'static str {
        match self {
            Self::Tunneling => "TUNNELING",
            Self::Helius => "HELIUS",
            Self::Astralane => "ASTRALANE",
            Self::Nozomi => "NOZOMI",
        }
    }

    /// Public tip accounts from each provider's documentation.
    fn default_tip_accounts(self) -> &'static [&'static str] {
        match self {
            Self::Tunneling => &[
                "TunbhuGuk97ThGzHDYb8HgW1BJFyA9aMKhbAKx5guJX",
                "TuneDSPVv4CSvpPp5xcmsREfgU6m8kYKW9x4XTdRAF6",
                "Tunk8FpnVhMApPDacGH8Pi8hRsB2v43WHVa3SP2zEvr",
                "Tunmhu367vwi4VPbtenVRmPpxPoPXNYJzKSDZQVw6eb",
                "TunsnDr5CnQ8JCobst4SmF78xJa1jnK87X8ctwuYRSb",
                "Tunw9fGMMpxzi9w2NbTXg3JB15N7c4jjfJDC9zK9Xad",
                "TunWoV4FhUiEFbTnYULwUAR2xynngwJSSjr5xgopY63",
                "TunzJveuPap781kZ4ZbF14LHG5JMLU2fjA2zEk2bPxB",
            ],
            Self::Helius => &[
                "4ACfpUFoaSD9bfPdeu6DBt89gB6ENTeHBXCAi87NhDEE",
                "D2L6yPZ2FmmmTKPgzaMKdhu6EWZcTpLy1Vhx8uvZe7NZ",
                "9bnz4RShgq1hAnLnZbP8kbgBg1kEmcJBYQq3gQbmnSta",
                "5VY91ws6B2hMmBFRsXkoAAdsPHBJwRfBht4DXox3xkwn",
                "2nyhqdwKcJZR2vcqCyrYsaPVdAnFoJjiksCXJ7hfEYgD",
                "2q5pghRs6arqVjRvT5gfgWfWcHWmw1ZuCzphgd5KfWGJ",
                "wyvPkWjVZz1M8fHQnMMCDTQDbkManefNNhweYk5WkcF",
                "3KCKozbAaF75qEU33jtzozcJ29yJuaLJTy2jFdzUY8bT",
                "4vieeGHPYPG2MmyPRcYjdiDmmhN3ww7hsFNap8pVN3Ey",
                "4TQLFNWK8AovT1gFvda5jfw2oJeRMKEmw7aH6MGBJ3or",
            ],
            Self::Astralane => &[
                "astrazznxsGUhWShqgNtAdfrzP2G83DzcWVJDxwV9bF",
                "astra4uejePWneqNaJKuFFA8oonqCE1sqF6b45kDMZm",
                "astra9xWY93QyfG6yM8zwsKsRodscjQ2uU2HKNL5prk",
                "astraRVUuTHjpwEVvNBeQEgwYx9w9CFyfxjYoobCZhL",
                "astraEJ2fEj8Xmy6KLG7B3VfbKfsHXhHrNdCQx7iGJK",
                "astraubkDw81n4LuutzSQ8uzHCv4BhPVhfvTcYv8SKC",
                "astraZW5GLFefxNPAatceHhYjfA1ciq9gvfEg2S47xk",
                "astrawVNP4xDBKT7rAdxrLYiTSTdqtUr63fSMduivXK",
                "AstrA1ejL4UeXC2SBP4cpeEmtcFPZVLxx3XGKXyCW6to",
                "AsTra79FET4aCKWspPqeSFvjJNyp96SvAnrmyAxqg5b7",
                "AstrABAu8CBTyuPXpV4eSCJ5fePEPnxN8NqBaPKQ9fHR",
                "AsTRADtvb6tTmrsqULQ9Wji9PigDMjhfEMza6zkynEvV",
                "AsTRAEoyMofR3vUPpf9k68Gsfb6ymTZttEtsAbv8Bk4d",
                "AStrAJv2RN2hKCHxwUMtqmSxgdcNZbihCwc1mCSnG83W",
                "Astran35aiQUF57XZsmkWMtNCtXGLzs8upfiqXxth2bz",
                "AStRAnpi6kFrKypragExgeRoJ1QnKH7pbSjLAKQVWUum",
                "ASTRaoF93eYt73TYvwtsv6fMWHWbGmMUZfVZPo3CRU9C",
            ],
            Self::Nozomi => &[
                "TEMPaMeCRFAS9EKF53Jd6KpHxgL47uWLcpFArU1Fanq",
                "noz3jAjPiHuBPqiSPkkugaJDkJscPuRhYnSpbi8UvC4",
                "noz3str9KXfpKknefHji8L1mPgimezaiUyCHYMDv1GE",
                "noz6uoYCDijhu1V7cutCpwxNiSovEwLdRHPwmgCGDNo",
                "noz9EPNcT7WH6Sou3sr3GGjHQYVkN3DNirpbvDkv9YJ",
                "nozc5yT15LazbLTFVZzoNZCwjh3yUtW86LoUyqsBu4L",
                "nozFrhfnNGoyqwVuwPAW4aaGqempx4PU6g6D9CJMv7Z",
                "nozievPk7HyK1Rqy1MPJwVQ7qQg2QoJGyP71oeDwbsu",
                "noznbgwYnBLDHu8wcQVCEw6kDrXkPdKkydGJGNXGvL7",
                "nozNVWs5N8mgzuD3qigrCG2UoKxZttxzZ85pvAQVrbP",
                "nozpEGbwx4BcGp6pvEdAh1JoC2CQGZdU6HbNP1v2p6P",
                "nozrhjhkCr3zXT3BiT4WCodYCUFeQvcdUkM7MqhKqge",
                "nozrwQtWhEdrA6W8dkbt9gnUaMs52PdAv5byipnadq3",
                "nozUacTVWub3cL4mJmGCYjKZTnE9RbdY5AP46iQgbPJ",
                "nozWCyTPppJjRuw2fpzDhhWbW355fzosWSzrrMYB1Qk",
                "nozWNju6dY353eMkMqURqwQEoM3SFgEKC6psLCSfUne",
                "nozxNBgWohjR75vdspfxR5H9ceC7XXH99xpxhVGt3Bb",
            ],
        }
    }
}

/// Result of handing a transaction to a provider. "Accepted" only means the
/// provider answered without an error; whether it lands is checked on-chain.
#[derive(Clone, Debug, Serialize)]
pub struct SendOutcome {
    pub accepted: bool,
    pub http_status: Option<u16>,
    pub response_ms: u64,
    pub error: Option<String>,
}

pub struct Provider {
    pub kind: Kind,
    /// Full URL including credentials. Never logged.
    url: String,
    api_key: Option<String>,
    /// Scheme and host only, safe to print.
    pub host: String,
    tip_accounts: Vec<Pubkey>,
    http: reqwest::Client,
}

impl Provider {
    pub fn from_env(kind: Kind) -> Result<Self> {
        let p = kind.env_prefix();
        let endpoint = required(&format!("{p}_ENDPOINT"))?;
        let api_key = optional(&format!("{p}_API_KEY"));
        let tip_accounts = match pubkey_list(&format!("{p}_TIP_ACCOUNTS"))? {
            Some(list) => list,
            None => kind
                .default_tip_accounts()
                .iter()
                .map(|s| Pubkey::from_str(s))
                .collect::<Result<_, _>>()?,
        };
        let url = match kind {
            // JSON-RPC with the key in a header.
            Kind::Tunneling => endpoint.clone(),
            // Key is optional (keyless = 1 req/s). swqos_only lowers the minimum tip but skips Jito.
            Kind::Helius => {
                let mut u = endpoint.clone();
                if let Some(k) = &api_key {
                    u = with_query(&u, "api-key", k);
                }
                if parse_or("HELIUS_SWQOS_ONLY", false)? {
                    u = with_query(&u, "swqos_only", "true");
                }
                u
            }
            // JSON-RPC on /iris.
            Kind::Astralane => {
                let base = endpoint.trim_end_matches('/');
                let base = if base.ends_with("/iris") {
                    base.to_string()
                } else {
                    format!("{base}/iris")
                };
                with_query(&base, "api-key", &required("ASTRALANE_API_KEY")?)
            }
            // API v2: base64 text body to /api/sendTransaction2 (empty 200 on success).
            Kind::Nozomi => with_query(&endpoint, "c", &required("NOZOMI_API_KEY")?),
        };
        let host = reqwest::Url::parse(&endpoint)
            .map(|u| format!("{}://{}", u.scheme(), u.host_str().unwrap_or("?")))
            .unwrap_or_else(|_| "?".into());
        let http = reqwest::Client::builder()
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(60))
            .timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            kind,
            url,
            api_key,
            host,
            tip_accounts,
            http,
        })
    }

    pub fn tip_account(&self) -> Pubkey {
        *self
            .tip_accounts
            .choose(&mut rand::thread_rng())
            .expect("tip account list is never empty")
    }

    /// Open the connection ahead of time so neither side pays for TCP/TLS setup in the race.
    pub async fn warm(&self) {
        let url = match self.kind {
            Kind::Helius => self.url.replacen("/fast", "/ping", 1),
            _ => self.host.clone(),
        };
        let _ = self.http.get(url).send().await;
    }

    pub async fn send(&self, tx: &BuiltTx) -> SendOutcome {
        let started = Instant::now();
        let request = match self.kind {
            Kind::Nozomi => self
                .http
                .post(&self.url)
                .header("content-type", "text/plain")
                .body(tx.base64.clone()),
            _ => {
                let mut params = vec![
                    json!(tx.base64),
                    json!({ "encoding": "base64", "skipPreflight": true, "maxRetries": 0 }),
                ];
                if self.kind == Kind::Astralane {
                    params.push(json!({ "mevProtect": false }));
                }
                let mut r = self
                    .http
                    .post(&self.url)
                    .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "sendTransaction", "params": params }));
                if self.kind == Kind::Tunneling
                    && let Some(k) = &self.api_key
                {
                    r = r.header("x-api-key", k);
                }
                r
            }
        };
        let (http_status, error) = match request.send().await {
            Err(e) => (None, Some(format!("request failed: {e}"))),
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                let rpc_error = serde_json::from_str::<Value>(&text).ok().and_then(|v| {
                    v.get("error")
                        .filter(|e| !e.is_null())
                        .map(ToString::to_string)
                });
                let error = if !status.is_success() {
                    Some(format!("HTTP {status}: {}", truncate(&text)))
                } else {
                    rpc_error
                };
                (Some(status.as_u16()), error)
            }
        };
        SendOutcome {
            accepted: error.is_none(),
            http_status,
            response_ms: started.elapsed().as_millis() as u64,
            error,
        }
    }
}

fn with_query(url: &str, key: &str, value: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}{key}={value}")
}

fn truncate(s: &str) -> String {
    s.chars().take(2000).collect()
}
