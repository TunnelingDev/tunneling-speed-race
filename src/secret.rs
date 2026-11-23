//! Everything that must not be predictable from the outside comes from one private seed
//! (`SECRET_SEED`, or derived from the payer key when unset):
//!
//! - **send times**: each race is sent at a random moment inside its slot of the day;
//! - **opponent order**: each day's opponents are a balanced list in a random order;
//! - **public race ids**: an opaque hash, so the id does not reveal the time of day;
//! - **proofs**: the public file shows `proof = sha256("<day key>:<signature>")` instead of any part
//!   of the signature. Nobody can match a proof to a transaction without that day's key. To prove
//!   a race later, publish its signature and `day_key` (see `prove`); anyone can recompute the
//!   proof with `printf '%s' "<day key>:<signature>" | sha256sum`. Each UTC day has its own
//!   key, so revealing one day reveals nothing about another.
//!
//! The code is public; only the seed is secret.

use rand::SeedableRng;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use sha2::{Digest, Sha256};

pub const DAY_MS: i64 = 86_400_000;
/// A race is always sent at least this long before the next slot starts.
const SLOT_MARGIN_MS: i64 = 180_000;

pub struct Secret {
    seed: [u8; 32],
}

impl Secret {
    pub fn new(seed: [u8; 32]) -> Self {
        Self { seed }
    }

    /// Derive a seed from arbitrary secret bytes (the `SECRET_SEED` text or the payer key).
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self::new(hash(&[b"tunneling-speed-race/seed", bytes]))
    }

    fn derive(&self, label: &str, parts: &[&[u8]]) -> [u8; 32] {
        let mut all: Vec<&[u8]> = vec![&self.seed, label.as_bytes()];
        all.extend_from_slice(parts);
        hash(&all)
    }

    /// Send time of race `k` (0-based) on the UTC day starting at `day` (ms).
    pub fn slot_time(&self, region: &str, races_per_day: u32, day: i64, k: i64) -> i64 {
        let gap = DAY_MS / races_per_day as i64;
        let room = (gap - SLOT_MARGIN_MS).max(1);
        let h = self.derive(
            "time",
            &[region.as_bytes(), &day.to_le_bytes(), &k.to_le_bytes()],
        );
        let jitter = u64::from_le_bytes(h[..8].try_into().unwrap()) % room as u64;
        day + k * gap + jitter as i64
    }

    /// Opponent index for race `k` on `day`: a balanced list for the day, shuffled.
    pub fn rival_index(
        &self,
        region: &str,
        races_per_day: u32,
        rivals: usize,
        day: i64,
        k: i64,
    ) -> usize {
        let day_no = day.div_euclid(DAY_MS);
        let mut list: Vec<usize> = (0..races_per_day as i64)
            .map(|i| (i + day_no).rem_euclid(rivals as i64) as usize)
            .collect();
        let mut rng =
            StdRng::from_seed(self.derive("rival", &[region.as_bytes(), &day.to_le_bytes()]));
        list.shuffle(&mut rng);
        list[k as usize]
    }

    /// Opaque public id for a private race id.
    pub fn public_id(&self, race_id: &str) -> String {
        hex(&self.derive("id", &[race_id.as_bytes()])[..6])
    }

    /// Key for the proofs of one UTC day (`day` = start of the day, ms). Safe to publish later.
    pub fn day_key(&self, day: i64) -> [u8; 32] {
        self.derive("proof", &[&day.to_le_bytes()])
    }
}

/// `sha256("<day key in hex>:<signature>")` in hex, so anyone can check it with standard tools:
/// `printf '%s' "<day key>:<signature>" | sha256sum`.
pub fn proof(day_key: &[u8; 32], signature: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("{}:{signature}", hex(day_key)).as_bytes());
    hex(&h.finalize())
}

/// How a proof is shown on the board: first and last four hex characters.
pub fn short(proof: &str) -> String {
    format!("{}…{}", &proof[..4], &proof[proof.len() - 4..])
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p);
    }
    h.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_stay_inside_their_slot_and_rivals_stay_balanced() {
        let s = Secret::from_bytes(b"test");
        let day = 20_000 * DAY_MS;
        let gap = DAY_MS / 50;
        let mut counts = [0; 3];
        for k in 0..50 {
            let t = s.slot_time("fra", 50, day, k);
            assert!(t >= day + k * gap && t < day + (k + 1) * gap - SLOT_MARGIN_MS);
            counts[s.rival_index("fra", 50, 3, day, k)] += 1;
        }
        assert!(counts.iter().all(|&c| c == 16 || c == 17), "{counts:?}");
        // Different seeds give different schedules.
        assert_ne!(
            s.slot_time("fra", 50, day, 0),
            Secret::from_bytes(b"other").slot_time("fra", 50, day, 0)
        );
    }

    #[test]
    fn proof_needs_the_day_key() {
        let s = Secret::from_bytes(b"test");
        let sig = "5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW";
        let p = proof(&s.day_key(0), sig);
        assert_eq!(p.len(), 64);
        assert_ne!(p, proof(&s.day_key(DAY_MS), sig));
        assert_eq!(short(&p).chars().count(), 9);
    }
}
