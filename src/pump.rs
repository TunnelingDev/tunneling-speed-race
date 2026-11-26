//! Optional race payload: a small pump.fun bonding-curve buy (`PAYLOAD=pump`).
//!
//! A plain transfer is not what most latency-sensitive Solana traffic looks like. With this
//! payload each race transaction also buys a small amount of a pump.fun coin with SOL, the way a
//! trading bot would, so the race measures delivery of a real trade:
//!
//! 1. create the buyer's token account for the coin if it does not exist yet (idempotent)
//! 2. `buy_exact_quote_in_v3`: spend an exact amount of SOL on the coin's bonding curve
//!
//! Both copies of a race carry the same two instructions; only the tip recipient differs.
//!
//! Which coins, how much SOL and the slippage limit are deliberately **not** in this code: they
//! are private settings (`PUMP_MINTS`, `PUMP_SPEND_LAMPORTS_*`, `PUMP_MIN_TOKENS_OUT_*`, see
//! `.env.example`) with no defaults, so nothing here narrows down which on-chain trades are races.
//!
//! Instruction layout follows the pump program IDL (`buy_exact_quote_in_v3`, 17 accounts):
//! https://github.com/pump-fun/pump-public-docs/blob/main/docs/instructions/TRADE_V3.md
//! Only SOL-paired coins still on their bonding curve qualify; cashback coins are skipped
//! because v3 trades reject them.

use anyhow::{Result, bail};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::{Pubkey, pubkey};

pub const PUMP_PROGRAM: Pubkey = pubkey!("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P");
const GLOBAL: Pubkey = pubkey!("4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf");
const EVENT_AUTHORITY: Pubkey = pubkey!("Ce6TQqeHC9p8KetsN6JsjHK7UTZk7nasjjnr7XxXp9F1");
const FEE_CONFIG: Pubkey = pubkey!("8Wf5TiAheLUqBrKXeYg2JtAFFMWtKdG2BSFgqUcPVwTt");
pub const WSOL: Pubkey = pubkey!("So11111111111111111111111111111111111111112");
pub const TOKEN_PROGRAM: Pubkey = pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
pub const TOKEN_2022_PROGRAM: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
const ATA_PROGRAM: Pubkey = pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const SYSTEM_PROGRAM: Pubkey = pubkey!("11111111111111111111111111111111");

/// Buyback fee recipients published by pump (docs/FEE_RECIPIENTS.md). A v3 trade on a
/// SOL-paired coin passes one of these wallets; any of them is accepted.
pub const BUYBACK_FEE_RECIPIENTS: [Pubkey; 8] = [
    pubkey!("5YxQFdt3Tr9zJLvkFccqXVUwhdTWJQc1fFg2YPbxvxeD"),
    pubkey!("9M4giFFMxmFGXtc3feFzRai56WbBqehoSeRE5GK7gf7"),
    pubkey!("GXPFM2caqTtQYC2cJ5yJRi9VDkpsYZXzYdwYpGnLmtDL"),
    pubkey!("3BpXnfJaUTiwXnJNe7Ej1rcbzqTTQUvLShZaWazebsVR"),
    pubkey!("5cjcW9wExnJJiqgLjq7DEG75Pm6JBgE1hNv4B2vHXUW6"),
    pubkey!("EHAAiTxcdDwQ3U4bU6YcMsQGaekdzLS3B5SmYo46kJtL"),
    pubkey!("5eHhjP8JaYkz83CWwvGU2uMUXefd3AazWGx4gpcuEEYD"),
    pubkey!("A7hAgCzFw14fejgCp387JUJRMNyz4j89JKnhtKU8piqW"),
];

const BUY_EXACT_QUOTE_IN_V3: [u8; 8] = [225, 247, 80, 30, 213, 179, 132, 136];
const BONDING_CURVE_DISCRIMINATOR: [u8; 8] = [23, 183, 248, 55, 96, 216, 172, 96];

/// One buy, fully decided: both copies of a race use the same value.
#[derive(Clone, Debug)]
pub struct PumpBuy {
    pub mint: Pubkey,
    /// Token program that owns the mint (Token-2022 for current coins, SPL Token for old ones).
    pub base_token_program: Pubkey,
    /// Exact SOL spent, fees included, in lamports.
    pub spend_lamports: u64,
    pub min_tokens_out: u64,
    pub buyback_fee_recipient: Pubkey,
}

impl PumpBuy {
    /// Create-token-account (idempotent) followed by the buy.
    pub fn instructions(&self, user: &Pubkey) -> Vec<Instruction> {
        let mint = &self.mint;
        let curve = bonding_curve(mint);
        let user_base = ata(user, mint, &self.base_token_program);
        let create_ata = Instruction::new_with_bytes(
            ATA_PROGRAM,
            &[1], // CreateIdempotent
            vec![
                AccountMeta::new(*user, true),
                AccountMeta::new(user_base, false),
                AccountMeta::new_readonly(*user, false),
                AccountMeta::new_readonly(*mint, false),
                AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
                AccountMeta::new_readonly(self.base_token_program, false),
            ],
        );
        let mut data = Vec::with_capacity(24);
        data.extend_from_slice(&BUY_EXACT_QUOTE_IN_V3);
        data.extend_from_slice(&self.spend_lamports.to_le_bytes());
        data.extend_from_slice(&self.min_tokens_out.to_le_bytes());
        let buy = Instruction::new_with_bytes(
            PUMP_PROGRAM,
            &data,
            vec![
                AccountMeta::new_readonly(GLOBAL, false),
                AccountMeta::new_readonly(*mint, false),
                AccountMeta::new_readonly(WSOL, false),
                AccountMeta::new_readonly(self.base_token_program, false),
                AccountMeta::new_readonly(TOKEN_PROGRAM, false),
                AccountMeta::new(curve, false),
                AccountMeta::new(ata(&curve, mint, &self.base_token_program), false),
                AccountMeta::new(ata(&curve, &WSOL, &TOKEN_PROGRAM), false),
                AccountMeta::new(*user, true),
                AccountMeta::new(user_base, false),
                AccountMeta::new(ata(user, &WSOL, &TOKEN_PROGRAM), false),
                AccountMeta::new(user_volume_accumulator(user), false),
                AccountMeta::new_readonly(FEE_CONFIG, false),
                AccountMeta::new(self.buyback_fee_recipient, false),
                AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
                AccountMeta::new_readonly(EVENT_AUTHORITY, false),
                AccountMeta::new_readonly(PUMP_PROGRAM, false),
            ],
        );
        vec![create_ata, buy]
    }
}

pub fn bonding_curve(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"bonding-curve", mint.as_ref()], &PUMP_PROGRAM).0
}

fn user_volume_accumulator(user: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"user_volume_accumulator", user.as_ref()], &PUMP_PROGRAM).0
}

pub fn ata(owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ATA_PROGRAM,
    )
    .0
}

/// Whether a bonding curve account can take a v3 SOL buy right now.
///
/// Layout after the 8-byte discriminator (pump IDL `BondingCurve`): five u64 reserves/supply,
/// `complete: bool` at 48, `creator` 49..81, `is_mayhem_mode` 81, `is_cashback_coin` 82,
/// `quote_mint` 83..115. Older, shorter accounts predate the later fields: those default to
/// false / SOL.
pub fn check_curve(data: &[u8]) -> Result<()> {
    if data.len() < 49 || data[..8] != BONDING_CURVE_DISCRIMINATOR {
        bail!("not a pump bonding curve");
    }
    if data[48] != 0 {
        bail!("curve complete (coin migrated)");
    }
    if data.get(82).copied().unwrap_or(0) != 0 {
        bail!("cashback coin (v3 trades not supported)");
    }
    if let Some(q) = data.get(83..115) {
        if q.iter().any(|&b| b != 0) && q != WSOL.as_ref() {
            bail!("not paired with SOL");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUMP_FEES_PROGRAM: Pubkey = pubkey!("pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ");

    #[test]
    fn fee_config_is_the_documented_pda() {
        let seed2 = PUMP_PROGRAM;
        let derived =
            Pubkey::find_program_address(&[b"fee_config", seed2.as_ref()], &PUMP_FEES_PROGRAM).0;
        assert_eq!(derived, FEE_CONFIG);
        let ev = Pubkey::find_program_address(&[b"__event_authority"], &PUMP_PROGRAM).0;
        assert_eq!(ev, EVENT_AUTHORITY);
        let g = Pubkey::find_program_address(&[b"global"], &PUMP_PROGRAM).0;
        assert_eq!(g, GLOBAL);
    }

    #[test]
    fn buy_has_documented_shape() {
        let user = Pubkey::new_unique();
        let b = PumpBuy {
            mint: Pubkey::new_unique(),
            base_token_program: TOKEN_2022_PROGRAM,
            spend_lamports: 12_345,
            min_tokens_out: 7,
            buyback_fee_recipient: BUYBACK_FEE_RECIPIENTS[3],
        };
        let ixs = b.instructions(&user);
        assert_eq!(ixs.len(), 2);
        assert_eq!(ixs[0].program_id, ATA_PROGRAM);
        let buy = &ixs[1];
        assert_eq!(buy.accounts.len(), 17);
        assert_eq!(buy.data.len(), 24);
        assert_eq!(&buy.data[..8], &BUY_EXACT_QUOTE_IN_V3);
        assert_eq!(
            u64::from_le_bytes(buy.data[8..16].try_into().unwrap()),
            12_345
        );
        assert_eq!(u64::from_le_bytes(buy.data[16..24].try_into().unwrap()), 7);
        // writable set matches the IDL: 6..=12 and 14 (1-based)
        let w: Vec<usize> = buy
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| a.is_writable)
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(w, vec![6, 7, 8, 9, 10, 11, 12, 14]);
        assert!(buy.accounts[8].is_signer && buy.accounts[8].pubkey == user);
    }

    #[test]
    fn curve_checks() {
        let mut d = vec![0u8; 115];
        d[..8].copy_from_slice(&BONDING_CURVE_DISCRIMINATOR);
        assert!(check_curve(&d).is_ok());
        assert!(check_curve(&d[..81]).is_ok()); // old short layout
        let mut c = d.clone();
        c[48] = 1;
        assert!(check_curve(&c).is_err());
        let mut c = d.clone();
        c[82] = 1;
        assert!(check_curve(&c).is_err());
        let mut c = d.clone();
        c[83] = 5;
        assert!(check_curve(&c).is_err());
        let mut c = d.clone();
        c[83..115].copy_from_slice(WSOL.as_ref());
        assert!(check_curve(&c).is_ok());
    }
}
