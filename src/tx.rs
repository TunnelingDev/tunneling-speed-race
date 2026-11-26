//! Builds the race transaction.
//!
//! Both sides of a race get the same instructions in the same order; only the
//! tip recipient differs (each side tips its own provider):
//!
//! 1. advance the durable nonce (must be first)
//! 2. set compute unit limit
//! 3. set compute unit price (priority fee)
//! 4. the payload, if any: with `PAYLOAD=pump`, create the token account (idempotent) and a small
//!    pump.fun buy (see `pump`); with `PAYLOAD=transfer`, nothing
//! 5. transfer `TIP_LAMPORTS` to the provider's tip account
//!
//! Because both copies use the same nonce, at most one of them can ever land.
//!
//! There is deliberately no memo or other marker: nothing in the transaction tells a provider
//! that it is handling a race rather than ordinary traffic.

use anyhow::Result;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use solana_hash::Hash;
use solana_instruction::Instruction;
use solana_keypair::Keypair;
use solana_message::VersionedMessage;
use solana_message::v0::Message;
use solana_pubkey::{Pubkey, pubkey};
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction::versioned::VersionedTransaction;

const COMPUTE_BUDGET: Pubkey = pubkey!("ComputeBudget111111111111111111111111111111");

#[derive(Clone)]
pub struct BuiltTx {
    pub signature: Signature,
    pub base64: String,
}

pub struct RaceTx<'a> {
    pub payer: &'a Keypair,
    pub nonce_authority: &'a Keypair,
    pub nonce_account: Pubkey,
    pub nonce: Hash,
    pub compute_unit_limit: u32,
    pub compute_unit_price: u64,
    pub tip_lamports: u64,
    /// Payload instructions placed between the compute budget and the tip.
    pub payload: Vec<Instruction>,
}

impl RaceTx<'_> {
    pub fn build(&self, tip_account: Pubkey) -> Result<BuiltTx> {
        let payer = self.payer.pubkey();
        let mut instructions = vec![
            solana_system_interface::instruction::advance_nonce_account(
                &self.nonce_account,
                &self.nonce_authority.pubkey(),
            ),
            set_compute_unit_limit(self.compute_unit_limit),
            set_compute_unit_price(self.compute_unit_price),
        ];
        instructions.extend(self.payload.iter().cloned());
        instructions.push(solana_system_interface::instruction::transfer(
            &payer,
            &tip_account,
            self.tip_lamports,
        ));
        let message = Message::try_compile(&payer, &instructions, &[], self.nonce.clone())?;
        let tx = if payer == self.nonce_authority.pubkey() {
            VersionedTransaction::try_new(VersionedMessage::V0(message), &[self.payer])?
        } else {
            VersionedTransaction::try_new(
                VersionedMessage::V0(message),
                &[self.payer, self.nonce_authority],
            )?
        };
        let raw = bincode::serialize(&tx)?;
        Ok(BuiltTx {
            signature: tx.signatures[0],
            base64: BASE64_STANDARD.encode(&raw),
        })
    }
}

fn set_compute_unit_limit(units: u32) -> Instruction {
    let mut data = vec![2u8];
    data.extend_from_slice(&units.to_le_bytes());
    Instruction::new_with_bytes(COMPUTE_BUDGET, &data, vec![])
}

fn set_compute_unit_price(micro_lamports: u64) -> Instruction {
    let mut data = vec![3u8];
    data.extend_from_slice(&micro_lamports.to_le_bytes());
    Instruction::new_with_bytes(COMPUTE_BUDGET, &data, vec![])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn race_transaction_has_four_instructions_and_no_marker() {
        let payer = Keypair::new();
        let tip = Pubkey::new_unique();
        let tx = RaceTx {
            payer: &payer,
            nonce_authority: &payer,
            nonce_account: Pubkey::new_unique(),
            nonce: Hash::new_from_array([7; 32]),
            compute_unit_limit: 60_000,
            compute_unit_price: 200_000,
            tip_lamports: 1_000_000,
            payload: vec![],
        }
        .build(tip)
        .unwrap();
        let raw = BASE64_STANDARD.decode(&tx.base64).unwrap();
        let decoded: VersionedTransaction = bincode::deserialize(&raw).unwrap();
        let msg = &decoded.message;
        assert_eq!(msg.instructions().len(), 4);
        let memo = pubkey!("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");
        assert!(!msg.static_account_keys().contains(&memo));
        assert!(msg.static_account_keys().contains(&tip));
    }

    #[test]
    fn pump_payload_sits_between_budget_and_tip() {
        let payer = Keypair::new();
        let tip = Pubkey::new_unique();
        let buy = crate::pump::PumpBuy {
            mint: Pubkey::new_unique(),
            base_token_program: crate::pump::TOKEN_2022_PROGRAM,
            spend_lamports: 1,
            min_tokens_out: 1,
            buyback_fee_recipient: crate::pump::BUYBACK_FEE_RECIPIENTS[0],
        };
        let tx = RaceTx {
            payer: &payer,
            nonce_authority: &payer,
            nonce_account: Pubkey::new_unique(),
            nonce: Hash::new_from_array([7; 32]),
            compute_unit_limit: 150_000,
            compute_unit_price: 200_000,
            tip_lamports: 1_000_000,
            payload: buy.instructions(&payer.pubkey()),
        }
        .build(tip)
        .unwrap();
        let raw = BASE64_STANDARD.decode(&tx.base64).unwrap();
        let decoded: VersionedTransaction = bincode::deserialize(&raw).unwrap();
        let msg = &decoded.message;
        let keys = msg.static_account_keys();
        let progs: Vec<Pubkey> = msg
            .instructions()
            .iter()
            .map(|i| keys[i.program_id_index as usize])
            .collect();
        assert_eq!(progs.len(), 6);
        assert_eq!(progs[4], crate::pump::PUMP_PROGRAM);
        assert_eq!(progs[5], solana_system_interface::program::ID);
        assert!(raw.len() <= 1232, "fits in a packet: {}", raw.len());
    }
}
