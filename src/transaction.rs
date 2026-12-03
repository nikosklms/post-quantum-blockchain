use serde::{Deserialize, Serialize};
use crate::wallet::Wallet;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

// ─── UTXO Transaction Model ──────────────────────────────────────────────────

/// A reference to a specific output from a previous transaction being spent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxInput {
    pub txid: String,        // Hash of the transaction that created the UTXO
    pub output_index: u32,   // Which output of that transaction (0, 1, 2...)
    pub witness: u32,        // Index into Transaction::witnesses of the key that owns this UTXO
}

/// One owner's proof: their public key and one signature over the transaction id.
/// All inputs of the same owner share it, so a key and signature appear once per owner, not per input.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Witness {
    pub pub_key: String,     // Owner's public key; its address must own every input that points here
    pub signature: String,   // Signature over the transaction id
}

/// A new coin created by a transaction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TxOutput {
    pub amount: u64,         // Value of this coin, in units (1 coin = COIN units)
    pub recipient: String,   // Owner's address (hash of their public key, see Wallet::address_of)
}

/// A UTXO-based transaction: destroys old coins (inputs) and creates new ones (outputs).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transaction {
    pub id: String,                // SHA-256 hash of (inputs + outputs + timestamp)
    pub inputs: Vec<TxInput>,      // Coins being spent (destroyed)
    pub outputs: Vec<TxOutput>,    // Coins being created
    pub timestamp: u128,
    pub witnesses: Vec<Witness>,   // One per owner of the inputs; empty for coinbase
    /// Coinbase only: the height of its block. Part of the id, so two rewards are never identical
    /// (same miner, amount and millisecond would otherwise give the same id and overwrite each other).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

// ─── Block Reward with Halving ────────────────────────────────────────────────

/// Smallest units per coin. Amounts are whole units so sums are exact.
pub const COIN: u64 = 100_000_000;
const INITIAL_REWARD: u64 = 50 * COIN;
const HALVING_INTERVAL: u32 = 1000;  // halves every 1000 blocks (fast for testing)
pub const MAX_OUTPUTS_PER_TX: usize = 256;
pub const MAX_INPUTS_PER_TX: usize = 256;

/// Calculate the mining reward for a given block height.
pub fn block_reward(height: u32) -> u64 {
    let halvings = height / HALVING_INTERVAL;
    if halvings >= 64 {
        return 0; // reward vanishes after 64 halvings
    }
    INITIAL_REWARD >> halvings
}

/// Parse a user amount in coins ("1.5") into units. At most 8 decimals; no sign, no exponent.
pub fn parse_amount(s: &str) -> Option<u64> {
    let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
    let digits = |p: &str| p.bytes().all(|b| b.is_ascii_digit());
    if (whole.is_empty() && frac.is_empty()) || frac.len() > 8 || !digits(whole) || !digits(frac) {
        return None;
    }
    let whole: u64 = if whole.is_empty() { 0 } else { whole.parse().ok()? };
    let frac: u64 = if frac.is_empty() { 0 } else { format!("{:0<8}", frac).parse().ok()? };
    whole.checked_mul(COIN)?.checked_add(frac)
}

/// Show units as coins, e.g. 150000000 -> "1.5".
pub fn format_amount(units: u64) -> String {
    let frac = units % COIN;
    if frac == 0 {
        return (units / COIN).to_string();
    }
    format!("{}.{}", units / COIN, format!("{:08}", frac).trim_end_matches('0'))
}

// ─── Transaction Implementation ──────────────────────────────────────────────

impl Transaction {
    /// Create a coinbase transaction (mining reward — coins from nothing).
    /// Has no inputs; a single output to the miner.
    pub fn new_coinbase(to: &str, block_height: u32) -> Self {
        let reward = block_reward(block_height);
        let outputs = vec![TxOutput {
            amount: reward,
            recipient: to.to_string(),
        }];

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis();

        let mut tx = Transaction {
            id: String::new(),
            inputs: vec![],  // no inputs — coinbase
            outputs,
            timestamp,
            witnesses: vec![],
            height: Some(block_height),
        };
        tx.id = tx.calculate_hash();
        tx
    }

    /// Create a regular transaction that spends existing UTXOs.
    ///
    /// `utxo_inputs`: the UTXOs being spent  — Vec<(txid, output_index, amount)>
    /// Automatically creates a change output if inputs > amount.
    pub fn new(utxo_inputs: Vec<(String, u32, u64)>, to: &str, amount: u64, wallet: &Wallet) -> Self {
        Self::new_multi(utxo_inputs, vec![(to, amount)], wallet)
    }

    /// Create a transaction with multiple recipients (like Bitcoin's sendmany).
    ///
    /// `utxo_inputs`: UTXOs being spent — Vec<(txid, output_index, amount)>
    /// `recipients`: list of (recipient_address, amount)
    /// `wallet`: sender's wallet (for signing)
    pub fn new_multi(
        utxo_inputs: Vec<(String, u32, u64)>,
        recipients: Vec<(&str, u64)>,
        wallet: &Wallet,
    ) -> Self {
        let sender_key = wallet.get_public_key();
        let sender_address = wallet.get_address();
        let input_total: u64 = utxo_inputs.iter().map(|(_, _, a)| a).sum();
        let output_total: u64 = recipients.iter().map(|(_, a)| a).sum();

        // Build recipient outputs
        let mut outputs: Vec<TxOutput> = recipients
            .iter()
            .map(|(to, amt)| TxOutput {
                amount: *amt,
                recipient: to.to_string(),
            })
            .collect();

        // Change back to sender
        let change = input_total.saturating_sub(output_total);
        if change > 0 {
            outputs.push(TxOutput {
                amount: change,
                recipient: sender_address,
            });
        }

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis();

        let inputs: Vec<TxInput> = utxo_inputs
            .iter()
            .map(|(txid, idx, _)| TxInput {
                txid: txid.clone(),
                output_index: *idx,
                witness: 0,
            })
            .collect();

        let mut tx = Transaction {
            id: String::new(),
            inputs,
            outputs,
            timestamp,
            witnesses: vec![],
            height: None,
        };
        tx.id = tx.calculate_hash();
        // One signature covers every input: they all belong to this wallet
        tx.witnesses.push(Witness { pub_key: sender_key, signature: wallet.sign(tx.id.as_bytes()) });

        tx
    }

    /// Compute the transaction ID (hash of inputs + outputs + timestamp).
    pub fn calculate_hash(&self) -> String {
        let mut hasher = Sha256::new();

        // Hash inputs (txid + index + which witness owns it)
        for inp in &self.inputs {
            hasher.update(inp.txid.as_bytes());
            hasher.update(inp.output_index.to_le_bytes());
            hasher.update(inp.witness.to_le_bytes());
        }

        // Hash outputs (amount + recipient)
        for out in &self.outputs {
            hasher.update(out.amount.to_le_bytes());
            hasher.update(out.recipient.as_bytes());
        }

        hasher.update(self.timestamp.to_le_bytes());
        if let Some(height) = self.height {
            hasher.update(height.to_le_bytes());
        }

        format!("{:x}", hasher.finalize())
    }

    /// Check if this is a coinbase transaction (no inputs = mining reward).
    pub fn is_coinbase(&self) -> bool {
        self.inputs.is_empty()
    }

    /// Verify the id matches the content and the witnesses are well-formed and valid:
    /// every input points to an existing witness, every witness is used, no key appears twice,
    /// and each witness's signature over the id verifies. Coinbase has no witnesses.
    /// Whether a witness's key owns the inputs is checked against the UTXO set by the caller.
    pub fn verify_signatures(&self) -> bool {
        // Signatures cover the id, so the id must be bound to the content
        if self.id != self.calculate_hash() {
            return false;
        }
        if self.is_coinbase() {
            return self.witnesses.is_empty();
        }

        let mut used = vec![false; self.witnesses.len()];
        for input in &self.inputs {
            match used.get_mut(input.witness as usize) {
                Some(u) => *u = true,
                None => return false,
            }
        }
        // Unused or repeated witnesses would only pad the transaction
        let distinct: std::collections::HashSet<&str> = self.witnesses.iter().map(|w| w.pub_key.as_str()).collect();
        if used.contains(&false) || distinct.len() != self.witnesses.len() {
            return false;
        }

        self.witnesses.iter().all(|w| Wallet::verify(self.id.as_bytes(), &w.signature, &w.pub_key))
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::Wallet;

    #[test]
    fn test_coinbase_transaction() {
        let wallet = Wallet::new();
        let coinbase = Transaction::new_coinbase(&wallet.get_address(), 0);

        assert!(coinbase.is_coinbase());
        assert_eq!(coinbase.outputs.len(), 1);
        assert_eq!(coinbase.outputs[0].amount, 50 * COIN);
        assert!(coinbase.verify_signatures());
    }

    #[test]
    fn test_block_reward_halving() {
        assert_eq!(block_reward(0), 50 * COIN);
        assert_eq!(block_reward(999), 50 * COIN);
        assert_eq!(block_reward(1000), 25 * COIN);
        assert_eq!(block_reward(2000), 1_250_000_000);
        assert_eq!(block_reward(3000), 625_000_000);
        assert_eq!(block_reward(64_000), 0);
    }

    #[test]
    fn test_regular_transaction_with_change() {
        let alice = Wallet::new();
        let bob = Wallet::new();

        // Simulate Alice having a 50-coin UTXO with txid "aaa"
        let utxo_inputs = vec![("aaa".to_string(), 0, 50 * COIN)];
        let tx = Transaction::new(utxo_inputs, &bob.get_address(), 30 * COIN, &alice);

        // Should have 2 outputs: 30 to Bob, 20 change to Alice
        assert_eq!(tx.outputs.len(), 2);
        assert_eq!(tx.outputs[0].amount, 30 * COIN);
        assert_eq!(tx.outputs[0].recipient, bob.get_address());
        assert_eq!(tx.outputs[1].amount, 20 * COIN);
        assert_eq!(tx.outputs[1].recipient, alice.get_address());

        // Signatures should verify
        assert!(tx.verify_signatures());
    }

    #[test]
    fn test_tampered_transaction_fails() {
        let alice = Wallet::new();
        let bob = Wallet::new();

        let utxo_inputs = vec![("aaa".to_string(), 0, 50 * COIN)];
        let mut tx = Transaction::new(utxo_inputs, &bob.get_address(), 30 * COIN, &alice);

        // Tamper: change the amount after signing
        tx.outputs[0].amount = 1000 * COIN;

        // Re-compute the id (attacker would need to)
        tx.id = tx.calculate_hash();

        // Signatures should now fail (signed with original id)
        assert!(!tx.verify_signatures());
    }

    #[test]
    fn test_redirected_outputs_with_old_id_fail() {
        let alice = Wallet::new();
        let bob = Wallet::new();
        let eve = Wallet::new();

        let utxo_inputs = vec![("aaa".to_string(), 0, 50 * COIN)];
        let mut tx = Transaction::new(utxo_inputs, &bob.get_address(), 30 * COIN, &alice);

        // Eve redirects the payment but keeps the signed id
        tx.outputs[0].recipient = eve.get_address();

        assert!(!tx.verify_signatures());
    }

    #[test]
    fn test_forged_signature_fails() {
        let alice = Wallet::new();
        let eve = Wallet::new();
        let bob = Wallet::new();

        // Eve tries to spend Alice's UTXO
        let utxo_inputs = vec![("aaa".to_string(), 0, 50 * COIN)];
        let mut tx = Transaction::new(utxo_inputs, &bob.get_address(), 50 * COIN, &eve);

        // Eve signs with her key, but claims Alice's pubkey
        tx.witnesses[0].pub_key = alice.get_public_key();

        // Should fail: eve's signature doesn't match alice's pubkey
        assert!(!tx.verify_signatures());
    }

    #[test]
    fn test_amount_parse_and_format() {
        assert_eq!(parse_amount("1.5"), Some(150_000_000));
        assert_eq!(parse_amount("0.1"), Some(10_000_000));
        assert_eq!(parse_amount(".00000001"), Some(1));
        assert_eq!(parse_amount("42"), Some(42 * COIN));
        for bad in ["", ".", "-1", "1e3", "0.123456789", "NaN", "inf", "1.2.3", "99999999999999999999"] {
            assert_eq!(parse_amount(bad), None, "{bad} should be rejected");
        }
        assert_eq!(format_amount(150_000_000), "1.5");
        assert_eq!(format_amount(1), "0.00000001");
        assert_eq!(format_amount(30 * COIN), "30");
    }
}
