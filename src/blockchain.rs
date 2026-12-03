use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use num_bigint::BigUint;
use num_traits::Num;

use crate::block::Block;
use crate::transaction::{Transaction, TxOutput, block_reward};
use crate::wallet::Wallet;

const TARGET_BLOCK_TIME: u64 = 10;
const DIFFICULTY_ADJUSTMENT_INTERVAL: u64 = 10;
// shortcut: blocks dropped past these limits are only fetched again by a later sync; fine for a small LAN
const MAX_PENDING_BLOCKS: usize = 2_000;
const MAX_BUFFER_AHEAD: u32 = 10_000;
const MEDIAN_TIME_SPAN: usize = 11;                     // blocks in the median-time rule
const MAX_FUTURE_DRIFT_MS: u128 = 2 * 60 * 60 * 1000;   // how far ahead of our clock a block may be

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum AddBlockResult {
    Added,
    Buffered,
    Exists,
    Orphan(u32), // Returns index of the missing parent
    Fork,        // Block is at existing height but different hash
    Invalid,
}

// ─── UTXO Key: (transaction_id, output_index) ────────────────────────────────

/// An unspent output is uniquely identified by the transaction that created it
/// and which output index within that transaction.
pub type UtxoKey = (String, u32);

pub struct Blockchain {
    pub chain: Vec<Block>,
    pub mempool: Vec<Transaction>,
    pub pending_blocks: HashMap<u32, Block>,
    pub utxo_set: HashMap<UtxoKey, TxOutput>,
    pub file_path: String,
    /// How many blocks the chain file holds; 0 forces a full rewrite (new file or reorg)
    saved_len: usize,
}

/// Write a file through a temp file + rename, so a crash never leaves it half-written.
fn write_atomic(path: &str, write: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> std::io::Result<()>) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = format!("{}.tmp", path);
    let mut w = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
    write(&mut w)?;
    w.flush()?;
    w.get_ref().sync_all()?;
    std::fs::rename(&tmp, path)
}

impl Blockchain {
    pub fn new(file_path: &str) -> Self {
        if std::path::Path::new(file_path).exists() {
            // Never fall back to a fresh genesis here: that would overwrite the existing chain
            let loaded = Self::load_chain(file_path).unwrap_or_else(|e| {
                panic!("Cannot load chain from {}: {}. Fix or move the file; refusing to overwrite it.", file_path, e)
            });
            println!("📂 Blockchain loaded from {} (Height: {})", file_path, loaded.chain.len() - 1);
            return loaded;
        }

        println!("⚠️  No blockchain found at {}. Creating Genesis...", file_path);
        let mut blockchain = Blockchain {
            chain: Vec::new(),
            mempool: Vec::new(),
            pending_blocks: HashMap::new(),
            utxo_set: HashMap::new(),
            file_path: file_path.to_string(),
            saved_len: 0,
        };

        let genesis = Block::genesis();
        blockchain.chain.push(genesis);
        // Save genesis immediately
        blockchain.save_chain();
        blockchain
    }

    /// The chain file holds one JSON block per line. New blocks are appended, so saving costs
    /// only the new blocks; after a reorg the whole file is rewritten atomically.
    /// The mempool goes to `<file>.mempool` (absent when empty).
    pub fn save_chain(&mut self) {
        use std::io::Write;
        let write_blocks = |w: &mut dyn Write, blocks: &[Block]| -> std::io::Result<()> {
            for block in blocks {
                serde_json::to_writer(&mut *w, block)?;
                writeln!(w)?;
            }
            Ok(())
        };
        let result = if self.saved_len == 0 {
            write_atomic(&self.file_path, |w| write_blocks(w, &self.chain))
        } else {
            std::fs::OpenOptions::new().append(true).open(&self.file_path).and_then(|f| {
                let mut w = std::io::BufWriter::new(f);
                write_blocks(&mut w, &self.chain[self.saved_len..])?;
                w.flush()?;
                w.get_ref().sync_all()
            })
        };
        result.expect("Could not save chain");
        self.saved_len = self.chain.len();
        self.save_mempool();
    }

    /// Write the mempool to `<file>.mempool` (removed when empty). Called with every chain save,
    /// and after our own payments so they survive a restart before the next block.
    pub fn save_mempool(&self) {
        let mempool_path = format!("{}.mempool", self.file_path);
        if self.mempool.is_empty() {
            let _ = std::fs::remove_file(&mempool_path);
        } else {
            write_atomic(&mempool_path, |w| Ok(serde_json::to_writer(w, &self.mempool)?))
                .expect("Could not save mempool");
        }
    }

    pub fn load_chain(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let text = std::fs::read_to_string(path)?;
        let lines: Vec<&str> = text.lines().collect();
        let mut chain = Vec::with_capacity(lines.len());
        let mut torn = false;
        for (i, line) in lines.iter().enumerate() {
            match serde_json::from_str::<Block>(line) {
                Ok(block) => chain.push(block),
                // A crash mid-append can cut off the last line: drop that block, peers resend it
                Err(_) if i > 0 && i + 1 == lines.len() => torn = true,
                Err(e) => return Err(format!("line {}: {}", i + 1, e).into()),
            }
        }
        if chain.is_empty() {
            return Err("chain file is empty".into());
        }

        // The mempool is only a cache of pending transactions; a bad file is not fatal
        let mempool = match std::fs::read_to_string(format!("{}.mempool", path)) {
            Ok(t) => serde_json::from_str(&t).unwrap_or_else(|e| {
                println!("⚠️  Ignoring unreadable mempool file: {}", e);
                Vec::new()
            }),
            Err(_) => Vec::new(),
        };

        let mut blockchain = Blockchain {
            saved_len: if torn { 0 } else { chain.len() },
            chain,
            mempool,
            pending_blocks: HashMap::new(),
            utxo_set: HashMap::new(),
            file_path: path.to_string(),
        };
        // Rebuild UTXO set from scratch to ensure consistency
        blockchain.rebuild_utxo_set();
        blockchain.refresh_mempool();
        if torn {
            println!("⚠️  Dropped a half-written last block from {}", path);
            blockchain.save_chain();
        }
        Ok(blockchain)
    }

    // ─── UTXO Methods ─────────────────────────────────────────────────────

    /// Apply a block's transactions to the UTXO set.
    /// For each transaction: remove spent outputs, add new outputs.
    pub fn apply_block(&mut self, block: &Block) {
        Self::apply_to(&mut self.utxo_set, block);
    }

    fn apply_to(utxo_set: &mut HashMap<UtxoKey, TxOutput>, block: &Block) {
        for tx in &block.transactions {
            // Remove spent UTXOs (skip for coinbase — no inputs)
            for input in &tx.inputs {
                utxo_set.remove(&(input.txid.clone(), input.output_index));
            }
            // Add new UTXOs
            for (i, output) in tx.outputs.iter().enumerate() {
                utxo_set.insert(
                    (tx.id.clone(), i as u32),
                    output.clone(),
                );
            }
        }
    }

    /// Get the balance of a public key by summing all UTXOs they own.
    pub fn get_balance(&self, address: &str) -> u64 {
        self.utxo_set
            .values()
            .filter(|output| output.recipient == address)
            .map(|output| output.amount)
            .sum()
    }

    /// Find spendable UTXOs for an address, up to the requested amount.
    /// Skips coins already spent by a transaction waiting in the mempool.
    /// Returns (Vec of (txid, output_index, amount), total accumulated).
    pub fn find_spendable_outputs(&self, address: &str, amount: u64) -> (Vec<(String, u32, u64)>, u64) {
        let mut accumulated = 0;
        let mut unspent: Vec<(String, u32, u64)> = Vec::new();
        let pending: HashSet<(&str, u32)> = self.mempool.iter()
            .flat_map(|tx| tx.inputs.iter().map(|i| (i.txid.as_str(), i.output_index)))
            .collect();

        for ((txid, idx), output) in &self.utxo_set {
            if output.recipient == address && !pending.contains(&(txid.as_str(), *idx)) {
                accumulated += output.amount;
                unspent.push((txid.clone(), *idx, output.amount));
                if accumulated >= amount {
                    break;
                }
            }
        }

        (unspent, accumulated)
    }

    /// Validate a transaction against the current UTXO set.
    pub fn validate_transaction(&self, tx: &Transaction, block_height: u32) -> bool {
        Self::validate_tx(tx, block_height, &|k| self.utxo_set.get(k).cloned())
    }

    /// Validate a transaction against any UTXO view (`utxo` looks up an unspent output).
    /// - Coinbase: check reward ≤ block_reward(height)
    /// - Regular: check inputs exist and are distinct, signatures valid, inputs ≥ outputs
    fn validate_tx(tx: &Transaction, block_height: u32, utxo: &dyn Fn(&UtxoKey) -> Option<TxOutput>) -> bool {
        use crate::transaction::{MAX_INPUTS_PER_TX, MAX_OUTPUTS_PER_TX};

        // Id must match content (signatures cover the id), also for coinbase
        if tx.id != tx.calculate_hash() {
            println!("Transaction rejected: id does not match content");
            return false;
        }

        // Size limits
        if tx.inputs.len() > MAX_INPUTS_PER_TX {
            println!("Transaction rejected: {} inputs exceeds max {}", tx.inputs.len(), MAX_INPUTS_PER_TX);
            return false;
        }
        if tx.outputs.len() > MAX_OUTPUTS_PER_TX {
            println!("Transaction rejected: {} outputs exceeds max {}", tx.outputs.len(), MAX_OUTPUTS_PER_TX);
            return false;
        }

        // All outputs positive; the sum must not overflow (a wrapped sum would create money)
        if let Some(output) = tx.outputs.iter().find(|o| o.amount == 0) {
            println!("Transaction rejected: zero output amount to {}", output.recipient.get(..16).unwrap_or(&output.recipient));
            return false;
        }
        let Some(output_total) = tx.outputs.iter().try_fold(0u64, |sum, o| sum.checked_add(o.amount)) else {
            println!("Transaction rejected: output total overflows");
            return false;
        };

        // Coinbase validation
        if tx.is_coinbase() {
            if !tx.witnesses.is_empty() {
                println!("Coinbase rejected: has witnesses");
                return false;
            }
            if tx.height != Some(block_height) {
                println!("Coinbase rejected: height {:?} is not block height {}", tx.height, block_height);
                return false;
            }
            let max_reward = block_reward(block_height);
            if output_total > max_reward {
                println!("Coinbase rejected: output {} exceeds reward {}", output_total, max_reward);
                return false;
            }
            return true;
        }

        // Regular transaction validation
        if tx.height.is_some() {
            println!("Transaction rejected: only a coinbase carries a height");
            return false;
        }
        // 1. Verify signatures
        if !tx.verify_signatures() {
            println!("Transaction rejected: invalid signature");
            return false;
        }

        // 2. Check all inputs exist in UTXO set and are owned by the spender
        let mut input_total: u64 = 0;
        let mut seen = HashSet::new();
        for input in &tx.inputs {
            let key = (input.txid.clone(), input.output_index);
            if !seen.insert(key.clone()) {
                println!("Transaction rejected: input ({}, {}) used twice", input.txid, input.output_index);
                return false;
            }
            match utxo(&key) {
                Some(utxo) => {
                    // The input's public key must hash to the address that owns the UTXO
                    let owner_key = &tx.witnesses[input.witness as usize].pub_key; // index checked by verify_signatures
                    if Wallet::address_of(owner_key).as_deref() != Some(utxo.recipient.as_str()) {
                        println!("Transaction rejected: input pubkey doesn't match UTXO owner");
                        return false;
                    }
                    input_total = input_total.saturating_add(utxo.amount);
                }
                None => {
                    println!("Transaction rejected: UTXO ({}, {}) not found", input.txid, input.output_index);
                    return false;
                }
            }
        }

        // 3. Check inputs ≥ outputs (can't create money)
        if output_total > input_total {
            println!("Transaction rejected: outputs ({}) exceed inputs ({})", output_total, input_total);
            return false;
        }

        true
    }

    // ─── Block Operations ─────────────────────────────────────────────────

    pub fn add_block(&mut self, transactions: Vec<Transaction>) {
        let index = self.chain.len() as u32;
        let previous_hash = self.chain.last().unwrap().hash.clone();
        let difficulty = self.get_difficulty();

        println!("Mining Block {} with difficulty {}...", index, difficulty);
        let mut block = Block::new(index, transactions.clone(), previous_hash, difficulty);
        let stop_signal = std::sync::atomic::AtomicBool::new(false);
        block.mine_block(&stop_signal);
        // Apply UTXO changes
        self.apply_block(&block);
        self.chain.push(block);
        self.refresh_mempool();
        self.save_chain();
    }

    pub fn add_to_mempool(&mut self, transaction: Transaction) -> bool {
        // Coinbase only ever comes from the miner of a block
        if transaction.is_coinbase() {
            println!("Transaction rejected: coinbase not allowed in mempool");
            return false;
        }

        // Signatures, inputs and amounts
        if !self.validate_transaction(&transaction, self.chain.len() as u32) {
            return false;
        }

        // Check Mempool Capacity (DoS Protection)
        if self.mempool.len() >= 5000 {
            println!("Transaction rejected: Mempool full (max 5000)");
            return false;
        }

        // Check if already in mempool
        if self.mempool.iter().any(|tx| tx.id == transaction.id) {
            println!("Transaction already in mempool.");
            return false;
        }

        // Check for Double Spend in Mempool
        // We must ensure that none of the inputs in `transaction` are already spent 
        // by any other transaction currently in the mempool.
        for mem_tx in &self.mempool {
            for mem_input in &mem_tx.inputs {
                for new_input in &transaction.inputs {
                    if mem_input.txid == new_input.txid && mem_input.output_index == new_input.output_index {
                        println!("Transaction rejected: Input ({}, {}) already spent in mempool by {}",
                             new_input.txid, new_input.output_index, mem_tx.id);
                        return false;
                    }
                }
            }
        }

        self.mempool.push(transaction);
        true
    }

    pub fn get_difficulty(&self) -> String {
        Self::difficulty_for(&self.chain)
    }

    /// Target the next block on top of `chain` must meet.
    fn difficulty_for(chain: &[Block]) -> String {
        let last_block = chain.last().unwrap();
        
        // Initial target (match genesis)
        let initial_target = "0000ffff00000000000000000000000000000000000000000000000000000000".to_string();

        if chain.len() < DIFFICULTY_ADJUSTMENT_INTERVAL as usize {
             return initial_target;
        }
        
        if chain.len() % DIFFICULTY_ADJUSTMENT_INTERVAL as usize != 0 {
            return last_block.difficulty.clone();
        }

        // Retargeting
        let interval = DIFFICULTY_ADJUSTMENT_INTERVAL as usize;
        let first_block = chain.iter().rev().nth(interval - 1).unwrap();
        
        let actual_time_ms = last_block.timestamp.saturating_sub(first_block.timestamp);
        let actual_seconds = actual_time_ms / 1000;
        let expected_seconds = (DIFFICULTY_ADJUSTMENT_INTERVAL * TARGET_BLOCK_TIME) as u128;
        
        // Damping: Limit adjustment factor to 4x or 0.25x
        let adjusted_actual = if actual_seconds < expected_seconds / 4 {
             expected_seconds / 4
        } else if actual_seconds > expected_seconds * 4 {
             expected_seconds * 4
        } else {
             actual_seconds
        };

        let current_target = BigUint::from_str_radix(&last_block.difficulty, 16)
            .unwrap_or_else(|_| BigUint::from_str_radix(&initial_target, 16).unwrap());
            
        // Algorithm: New = Old * (Actual / Expected)
        // BigUint integer division implies floor, which is fine.
        let new_target = current_target * BigUint::from(adjusted_actual) / BigUint::from(expected_seconds);

        // Ensure we don't exceed max target (or some reasonable upper bound) or go to zero
        let max_target = BigUint::from_str_radix(&initial_target, 16).unwrap();
        
        let final_target = if new_target > max_target {
            max_target
        } else if new_target == BigUint::from(0u32) {
             BigUint::from(1u32) // Avoid zero target (impossible to mine)
        } else {
             new_target
        };

        // Format as 32-byte hex (64 chars), padded
        let mut hex = final_target.to_str_radix(16);
        while hex.len() < 64 {
            hex.insert(0, '0');
        }
        hex
    }

    /// Keep only mempool transactions that are still valid on the current tip and do not
    /// conflict with each other. Mined and double-spending ones drop out.
    fn refresh_mempool(&mut self) {
        let height = self.chain.len() as u32;
        let mut spent: HashSet<UtxoKey> = HashSet::new();
        for tx in std::mem::take(&mut self.mempool) {
            let keys: Vec<UtxoKey> = tx.inputs.iter().map(|i| (i.txid.clone(), i.output_index)).collect();
            if keys.iter().any(|k| spent.contains(k)) || !self.validate_transaction(&tx, height) {
                continue;
            }
            spent.extend(keys);
            self.mempool.push(tx);
        }
    }

    pub fn validate_chain(&self) -> bool {
        Self::is_chain_valid(&self.chain)
    }

    /// Replay the whole chain from genesis under the full block rules.
    fn is_chain_valid(chain: &[Block]) -> bool {
        let mut utxos = HashMap::new();
        for i in 1..chain.len() {
            if !Self::check_block(&chain[i], &chain[..i], &utxos) {
                return false;
            }
            Self::apply_to(&mut utxos, &chain[i]);
        }
        true
    }

    /// Every consensus rule for `block` on top of `chain`, checked against `utxos`
    /// (the unspent outputs before this block). Does not modify anything.
    fn check_block(block: &Block, chain: &[Block], utxos: &HashMap<UtxoKey, TxOutput>) -> bool {
        let prev = chain.last().unwrap();
        if block.index != prev.index + 1 || block.previous_hash != prev.hash {
            println!("Block {} is not linked to the previous block!", block.index);
            return false;
        }
        if block.hash != block.calculate_hash() {
            println!("Block {} hash does not match its header!", block.index);
            return false;
        }
        if block.merkle_root != Block::calculate_merkle_root(&block.transactions) {
            println!("Block {} has invalid Merkle Root!", block.index);
            return false;
        }
        // Timestamps drive difficulty: must move past the median of recent blocks, and not run ahead of real time
        let mut recent: Vec<u128> = chain.iter().rev().take(MEDIAN_TIME_SPAN).map(|b| b.timestamp).collect();
        recent.sort_unstable();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
        if block.timestamp <= recent[recent.len() / 2] || block.timestamp > now + MAX_FUTURE_DRIFT_MS {
            println!("Block {} has an invalid timestamp {}", block.index, block.timestamp);
            return false;
        }
        if !block.is_valid(&Self::difficulty_for(chain)) {
            println!("Block {} has invalid PoW", block.index);
            return false;
        }
        let size = serde_json::to_vec(block).map(|b| b.len()).unwrap_or(usize::MAX);
        if size > crate::block::MAX_BLOCK_SIZE {
            println!("Rejected block {}: size {} exceeds max {}", block.index, size, crate::block::MAX_BLOCK_SIZE);
            return false;
        }

        // Transactions in order; later ones may spend earlier ones' outputs, never the same input twice
        let mut spent: HashSet<UtxoKey> = HashSet::new();
        let mut created: HashMap<UtxoKey, TxOutput> = HashMap::new();
        for (i, tx) in block.transactions.iter().enumerate() {
            if tx.is_coinbase() && i != 0 {
                println!("Block {} has a coinbase that is not the first transaction", block.index);
                return false;
            }
            let lookup = |k: &UtxoKey| {
                if spent.contains(k) { None } else { created.get(k).or_else(|| utxos.get(k)).cloned() }
            };
            if !Self::validate_tx(tx, block.index, &lookup) {
                println!("Block {} contains invalid transaction (index {})", block.index, i);
                return false;
            }
            for input in &tx.inputs {
                spent.insert((input.txid.clone(), input.output_index));
            }
            for (j, output) in tx.outputs.iter().enumerate() {
                created.insert((tx.id.clone(), j as u32), output.clone());
            }
        }
        true
    }

    pub fn replace_chain(&mut self, new_chain: Vec<Block>) -> bool {
        if new_chain.len() <= self.chain.len() {
            println!("Received chain is not longer than current chain.");
            return false;
        }

        if !Self::is_chain_valid(&new_chain) {
            println!("Received chain is invalid.");
            return false;
        }

        println!("Replacing current chain with new longer chain (len {})", new_chain.len());
        self.chain = new_chain;
        // Rebuild UTXO set from scratch after chain replacement
        self.rebuild_utxo_set();
        self.refresh_mempool();
        self.saved_len = 0; // earlier blocks changed: rewrite the file
        self.save_chain();
        true
    }

    /// Create locator hashes: a list of block hashes from tip backwards.
    /// Used to find the common ancestor with a peer.
    pub fn create_locator_hashes(&self) -> Vec<String> {
        self.chain.iter().rev().take(50).map(|b| b.hash.clone()).collect()
    }

    /// Find the highest block index that we share with the locator list.
    pub fn find_common_ancestor(&self, locators: &[String]) -> Option<u32> {
        // Iterate through locators (which are from tip backwards)
        // The first one we recognize is the common ancestor (latest shared block)
        for hash in locators {
            if let Some(block) = self.chain.iter().find(|b| &b.hash == hash) {
                return Some(block.index);
            }
        }
        None
    }

    /// Rebuild the entire UTXO set by replaying all blocks.
    /// Used after chain replacement or initial sync.
    pub fn rebuild_utxo_set(&mut self) {
        self.utxo_set.clear();
        for block in &self.chain {
            Self::apply_to(&mut self.utxo_set, block);
        }
    }



    /// Try to add a single block received from the network
    pub fn try_add_block(&mut self, block: Block) -> AddBlockResult {
        let tip = self.chain.last().unwrap();

        // Already have this exact block?
        if self.chain.iter().any(|b| b.hash == block.hash) {
            return AddBlockResult::Exists;
        }

        // Direct link: block is the next in sequence
        if block.index == tip.index + 1 && block.previous_hash == tip.hash {
            if !Self::check_block(&block, &self.chain, &self.utxo_set) {
                return AddBlockResult::Invalid;
            }
            self.apply_block(&block);
            self.chain.push(block.clone());
            self.drain_pending();
            self.refresh_mempool();
            self.save_chain();
            return AddBlockResult::Added;
        }

        // Future block (gap) -> buffer it
        if block.index > tip.index + 1 {
            // Buffered blocks are not checked yet, so bound how many and how far ahead
            if block.index - tip.index > MAX_BUFFER_AHEAD || self.pending_blocks.len() >= MAX_PENDING_BLOCKS {
                println!("Ignoring future block {}: buffer full or too far ahead (tip is {})", block.index, tip.index);
                return AddBlockResult::Exists;
            }
            if !self.pending_blocks.contains_key(&block.index) {
                println!("📦 Buffering future block {} (tip is {})", block.index, tip.index);
                self.pending_blocks.insert(block.index, block);
                return AddBlockResult::Buffered;
            }
            return AddBlockResult::Exists;
        }

        // Fork or Orphan: block.index == tip.index + 1 BUT wrong parent
        if block.index == tip.index + 1 && block.previous_hash != tip.hash {
            println!("⚠️  Orphan Block {} detected (prev: {}). Requesting parent...", 
                block.index,
                block.previous_hash.get(..8).unwrap_or(&block.previous_hash)
            );
            // Buffet it so when parent arrives, we can process it
            self.pending_blocks.insert(block.index, block);
            // Return request for the parent (index - 1)
            return AddBlockResult::Orphan(tip.index); 
        }

        // Old/duplicate block or Fork
        if block.index <= tip.index {
            if let Some(existing) = self.chain.get(block.index as usize) {
                if existing.hash == block.hash {
                    return AddBlockResult::Exists;
                }
                // Different hash at existing height => FORK
                return AddBlockResult::Fork;
            }
        }
        
        AddBlockResult::Exists
    }

    /// Add a batch of blocks. Returns (count_added, failure_reason)
    pub fn try_add_block_batch(&mut self, blocks: Vec<Block>) -> (u32, Option<AddBlockResult>) {
        let mut added = 0u32;
        for (i, block) in blocks.iter().enumerate() {
            // Check if we can append normally
            let res = self.try_add_block(block.clone());
            match res {
                AddBlockResult::Added => added += 1,
                AddBlockResult::Buffered => {},
                AddBlockResult::Exists => {},
                // If we hit an Orphan or Fork, check if the BATCH itself contains the solution (Chain Reorg)
                AddBlockResult::Orphan(_) | AddBlockResult::Fork => {
                    println!("DEBUG: Fork/Orphan at block {}. Checking if batch allows reorg...", block.index);
                    // Does this block connect to a known ancestor?
                    if let Some(ancestor_idx) = self.chain.iter().position(|b| b.hash == block.previous_hash) {
                         println!("🔱 Potential Fork detected at height {}. Attempting reorg with batch...", ancestor_idx + 1);
                         
                         // Construct candidate chain: Genesis...Ancestor + Rest of Batch
                         // We use blocks[i..] to get the current block and all subsequent ones
                         let mut candidate = self.chain[0..=ancestor_idx].to_vec();
                         candidate.extend(blocks[i..].to_vec());
                         
                         if self.replace_chain(candidate) {
                             println!("DEBUG: Reorg successful via batch!");
                             // If reorg succeeds, we effectively "added" the whole batch (or the relevant part)
                             // and established a new main chain.
                             // We return success (None error).
                             return (blocks.len() as u32, None);
                         } else {
                             println!("DEBUG: Reorg failed verification.");
                         }
                    } else {
                        println!("DEBUG: Ancestor not found for reorg.");
                    }
                    
                    // If reorg failed or wasn't possible, return the error
                    return (added, Some(res));
                }
                AddBlockResult::Invalid => {
                    return (added, Some(res));
                }
            }
        }
        
        (added, None)
    }

    /// Drain pending_blocks that can now link to the chain tip
    /// The caller saves the chain afterwards.
    fn drain_pending(&mut self) {
        loop {
            let next_idx = self.chain.last().unwrap().index + 1;
            if let Some(block) = self.pending_blocks.remove(&next_idx) {
                if Self::check_block(&block, &self.chain, &self.utxo_set) {
                    println!("🔗 Linking buffered block {}", next_idx);
                    self.apply_block(&block);
                    self.chain.push(block);
                } else {
                    println!("Buffered block {} invalid, discarding.", next_idx);
                    break;
                }
            } else {
                break;
            }
        }
    }
}

impl std::fmt::Display for Blockchain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "\n⛓️  Blockchain:")?;
        for block in &self.chain {
            writeln!(f, "{:?}", block)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::Wallet;
    use crate::transaction::{COIN, TxInput};

    /// Helper: build a valid chain of `n` blocks on top of genesis.
    fn build_valid_chain(n: u32, filename: &str) -> Vec<Block> {
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        for _ in 0..n {
            bc.add_block(vec![]);
        }
        bc.chain.into_iter().skip(1).collect()
    }

    // ── Parallel Sync Tests ──────────────────────────────────────────────

    #[test]
    fn test_out_of_order_blocks_get_buffered_then_linked() {
        let filename = "test_chain_ooo.json";
        let _ = std::fs::remove_file(filename);
        let blocks = build_valid_chain(5, "test_chain_helper_ooo.json");
        let mut bc = Blockchain::new(filename);

        assert_eq!(bc.try_add_block(blocks[2].clone()), AddBlockResult::Buffered);
        assert_eq!(bc.try_add_block(blocks[3].clone()), AddBlockResult::Buffered);
        assert_eq!(bc.try_add_block(blocks[4].clone()), AddBlockResult::Buffered);
        assert_eq!(bc.chain.len(), 1);
        assert_eq!(bc.pending_blocks.len(), 3);

        assert_eq!(bc.try_add_block(blocks[0].clone()), AddBlockResult::Added);
        assert_eq!(bc.chain.len(), 2);

        assert_eq!(bc.try_add_block(blocks[1].clone()), AddBlockResult::Added);
        assert_eq!(bc.chain.len(), 6);
        assert_eq!(bc.pending_blocks.len(), 0);
        assert!(bc.validate_chain());
        
        let _ = std::fs::remove_file(filename);
        let _ = std::fs::remove_file("test_chain_helper_ooo.json");
    }

    #[test]
    fn test_in_order_batch_adds_immediately() {
        let filename = "test_chain_batch.json";
        let _ = std::fs::remove_file(filename);
        let blocks = build_valid_chain(5, "test_chain_helper_batch.json");
        let mut bc = Blockchain::new(filename);

        let (added, _) = bc.try_add_block_batch(blocks);
        // Should add all 5 immediately
        assert_eq!(added, 5);
        assert_eq!(bc.chain.len(), 6);
        assert_eq!(bc.pending_blocks.len(), 0);
        assert!(bc.validate_chain());

        let _ = std::fs::remove_file(filename);
        let _ = std::fs::remove_file("test_chain_helper_batch.json");
    }

    #[test]
    fn test_parallel_download_two_peers() {
        let filename = "test_chain_parallel.json";
        let _ = std::fs::remove_file(filename);
        let blocks = build_valid_chain(6, "test_chain_helper_parallel.json");
        let mut bc = Blockchain::new(filename);

        let batch_b = blocks[3..6].to_vec(); // 3,4,5 (future -> buffered)
        let (added_b, _) = bc.try_add_block_batch(batch_b);
        assert_eq!(added_b, 0); // 0 added to chain, 3 buffered
        assert_eq!(bc.pending_blocks.len(), 3);

        let b0 = blocks[0].clone();
        let b1 = blocks[1].clone();
        let b2 = blocks[2].clone();
        // Now process a batch from Peer 1 (suppose they send 0,1,2)
        let peer1_batch = vec![b0.clone(), b1.clone(), b2.clone()];
        let (added, _) = bc.try_add_block_batch(peer1_batch);
        assert_eq!(added, 3);
        assert_eq!(bc.chain.len(), 7);
        assert_eq!(bc.pending_blocks.len(), 0);
        assert!(bc.validate_chain());

        let _ = std::fs::remove_file(filename);
        let _ = std::fs::remove_file("test_chain_helper_parallel.json");
    }

    #[test]
    fn test_duplicate_blocks_rejected() {
        let filename = "test_chain_dup.json";
        let _ = std::fs::remove_file(filename);
        let blocks = build_valid_chain(3, "test_chain_helper_dup.json");
        let mut bc = Blockchain::new(filename);

        assert_eq!(bc.try_add_block(blocks[0].clone()), AddBlockResult::Added);
        assert_eq!(bc.try_add_block(blocks[0].clone()), AddBlockResult::Exists);
        assert_eq!(bc.chain.len(), 2);

        let _ = std::fs::remove_file(filename);
        let _ = std::fs::remove_file("test_chain_helper_dup.json");
    }

    #[test]
    fn test_three_peer_parallel_interleaved() {
        let filename = "test_chain_interleaved.json";
        let _ = std::fs::remove_file(filename);
        let blocks = build_valid_chain(9, "test_chain_helper_interleaved.json");
        let mut bc = Blockchain::new(filename);

        bc.try_add_block_batch(blocks[6..9].to_vec());
        assert_eq!(bc.chain.len(), 1);

        bc.try_add_block_batch(blocks[3..6].to_vec());
        assert_eq!(bc.chain.len(), 1);

        let (added, _) = bc.try_add_block_batch(blocks[0..3].to_vec());
        assert_eq!(added, 3);
        assert_eq!(bc.chain.len(), 10);
        assert_eq!(bc.pending_blocks.len(), 0);
        assert!(bc.validate_chain());

        let _ = std::fs::remove_file(filename);
        let _ = std::fs::remove_file("test_chain_helper_interleaved.json");
    }

    // ── UTXO Tests ───────────────────────────────────────────────────────

    #[test]
    fn test_coinbase_creates_utxo() {
        let filename = "test_chain_utxo.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let miner = Wallet::new();

        let coinbase = Transaction::new_coinbase(&miner.get_address(), 1);
        bc.add_block(vec![coinbase]);

        assert_eq!(bc.get_balance(&miner.get_address()), 50 * COIN);
        assert_eq!(bc.utxo_set.len(), 1);

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_spend_and_change() {
        let filename = "test_chain_spend.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        let bob = Wallet::new();

        // Mine a block to give Alice 50 coins
        let coinbase = Transaction::new_coinbase(&alice.get_address(), 1);
        bc.add_block(vec![coinbase]);
        assert_eq!(bc.get_balance(&alice.get_address()), 50 * COIN);

        // Alice sends 30 to Bob
        let (inputs, _total) = bc.find_spendable_outputs(&alice.get_address(), 30 * COIN);
        let tx = Transaction::new(inputs, &bob.get_address(), 30 * COIN, &alice);
        bc.add_block(vec![tx]);

        assert_eq!(bc.get_balance(&alice.get_address()), 20 * COIN);
        assert_eq!(bc.get_balance(&bob.get_address()), 30 * COIN);

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_double_spend_rejected() {
        let filename = "test_chain_ds.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        let bob = Wallet::new();

        // Mine a block to give Alice 50 coins
        let coinbase = Transaction::new_coinbase(&alice.get_address(), 1);
        bc.add_block(vec![coinbase]);

        // Alice creates a valid transaction
        let (inputs, _) = bc.find_spendable_outputs(&alice.get_address(), 50 * COIN);
        let tx = Transaction::new(inputs.clone(), &bob.get_address(), 50 * COIN, &alice);
        bc.add_block(vec![tx]);

        // Alice tries to spend the SAME UTXO again (double spend!)
        let tx2 = Transaction::new(inputs, &bob.get_address(), 50 * COIN, &alice);
        assert!(!bc.validate_transaction(&tx2, 3), "Double spend should be rejected");

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_insufficient_balance_rejected() {
        let filename = "test_chain_balance.json";
        let _ = std::fs::remove_file(filename);
        let bc = Blockchain::new(filename);
        let alice = Wallet::new();

        // Alice has 0 balance — no coinbase
        let (inputs, total) = bc.find_spendable_outputs(&alice.get_address(), 100 * COIN);
        assert_eq!(total, 0);
        assert!(inputs.is_empty(), "Should find no UTXOs");

        let _ = std::fs::remove_file(filename);
    }
    #[test]
    fn test_mempool_double_spend_rejected() {
        let filename = "test_chain_mempool_ds.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        let bob = Wallet::new();
        let charlie = Wallet::new();

        // 1. Mine coins for Alice
        let coinbase = Transaction::new_coinbase(&alice.get_address(), 1);
        bc.add_block(vec![coinbase]);

        // 2. Create TX1: Alice -> Bob
        let (inputs, _) = bc.find_spendable_outputs(&alice.get_address(), 50 * COIN);
        let tx1 = Transaction::new(inputs.clone(), &bob.get_address(), 50 * COIN, &alice);
        
        // 3. Create TX2: Alice -> Charlie (USING SAME INPUTS)
        let tx2 = Transaction::new(inputs, &charlie.get_address(), 50 * COIN, &alice);

        // 4. Add to mempool
        assert!(bc.add_to_mempool(tx1), "First TX should be accepted");
        
        // 5. THIS SHOULD FAIL (currently passes = valid bug)
        // If it returns TRUE, then assert!(!...) fails, meaning "Double spend NOT rejected".
        // If it returns FALSE, then assert!(!...) passes, meaning "Double spend rejected".
        assert!(!bc.add_to_mempool(tx2), "Second TX (double spend) should be REJECTED");

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_chain_reorg() {
        let filename = "test_chain_reorg.json";
        let _ = std::fs::remove_file(filename);

        // 1. Common chain (Genesis + 2 blocks)
        let common = build_valid_chain(2, "common.json");
        
        // 2. Chain A: Extend common by 1 block
        let mut chain_a = Blockchain::new(filename);
        // Add common blocks
        for b in &common { chain_a.try_add_block(b.clone()); }
        // Mine block 3A
        chain_a.add_block(vec![]); 
        let _block_3a = chain_a.chain.last().unwrap().clone();

        // 3. Chain B: Extend common by 3 blocks (longer)
        let filename_b = "test_chain_reorg_b.json";
        let _ = std::fs::remove_file(filename_b);
        let mut chain_b = Blockchain::new(filename_b);
        for b in &common { chain_b.try_add_block(b.clone()); }
        
        // Mine block 3B (make it different so hash differs)
        let alice = Wallet::new();
        let coinbase = Transaction::new_coinbase(&alice.get_address(), 3);
        chain_b.add_block(vec![coinbase]); 
        // Mine 4B, 5B
        chain_b.add_block(vec![]);
        chain_b.add_block(vec![]);
        
        // Get the new blocks from B (excluding common 0,1,2)
        // Chain B: 0, 1, 2, 3, 4, 5
        let new_blocks_b: Vec<Block> = chain_b.chain.iter().skip(3).cloned().collect(); 
        
        // 4. Try to add Chain B blocks to Chain A
        // `try_add_block_batch` should trigger reorg because 3,4,5 is longer than 3A
        let (result, _) = chain_a.try_add_block_batch(new_blocks_b);
        
        // Verified: It should switch to Chain B
        assert_eq!(result, 3); // 3 blocks added (reorg success)
        assert_eq!(chain_a.chain.len(), 6); // 0,1,2,3,4,5
        assert_eq!(chain_a.chain.last().unwrap().hash, chain_b.chain.last().unwrap().hash);
        
        // Cleanup
        let _ = std::fs::remove_file(filename);
        let _ = std::fs::remove_file(filename_b);
        let _ = std::fs::remove_file("common.json");
    }

    // ── Consensus Hole Tests ─────────────────────────────────────────────

    /// A block on top of genesis paying `amount` to `to`, optionally mined.
    fn block_paying(bc: &Blockchain, to: &str, amount: u64, mine: bool) -> Block {
        let mut coinbase = Transaction::new_coinbase(to, 1);
        coinbase.outputs[0].amount = amount;
        coinbase.id = coinbase.calculate_hash();
        let tip = bc.chain.last().unwrap();
        let mut block = Block::new(1, vec![coinbase], tip.hash.clone(), bc.get_difficulty());
        if mine {
            block.mine_block(&std::sync::atomic::AtomicBool::new(false));
        }
        block
    }

    #[test]
    fn test_forged_blocks_rejected() {
        let filename = "test_chain_forged.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let eve = Wallet::new();

        // Fake hash, no mining work
        let mut fake = block_paying(&bc, &eve.get_address(), 50 * COIN, false);
        fake.hash = format!("{:064x}", 1);
        assert_eq!(bc.try_add_block(fake), AddBlockResult::Invalid);

        // Real work, but the coinbase pays far more than the reward
        let greedy = block_paying(&bc, &eve.get_address(), 1_000_000 * COIN, true);
        assert_eq!(bc.try_add_block(greedy), AddBlockResult::Invalid);

        // Same block with an honest reward is accepted
        let honest = block_paying(&bc, &eve.get_address(), 50 * COIN, true);
        assert_eq!(bc.try_add_block(honest), AddBlockResult::Added);

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_duplicate_input_rejected() {
        let filename = "test_chain_dup_input.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        let bob = Wallet::new();

        bc.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        let (inputs, _) = bc.find_spendable_outputs(&alice.get_address(), 50 * COIN);
        let doubled = vec![inputs[0].clone(), inputs[0].clone()];
        let tx = Transaction::new(doubled, &bob.get_address(), 100 * COIN, &alice);

        assert!(!bc.add_to_mempool(tx), "Same coin counted twice must be rejected");

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_coinbase_rejected_from_mempool() {
        let filename = "test_chain_cb_mempool.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let eve = Wallet::new();

        let mut coinbase = Transaction::new_coinbase(&eve.get_address(), 1);
        coinbase.outputs[0].amount = 1_000_000_000 * COIN;
        coinbase.id = coinbase.calculate_hash();

        assert!(!bc.add_to_mempool(coinbase));

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_corrupt_chain_file_is_not_overwritten() {
        let filename = "test_chain_corrupt.json";
        std::fs::write(filename, b"{\"chain\": [").unwrap();

        let result = std::panic::catch_unwind(|| Blockchain::new(filename));

        assert!(result.is_err(), "Loading a corrupt chain must stop, not start over");
        assert_eq!(std::fs::read(filename).unwrap(), b"{\"chain\": [");
        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_mempool_drops_tx_spent_by_other_block() {
        let filename = "test_chain_mempool_refresh.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        let bob = Wallet::new();
        let charlie = Wallet::new();

        bc.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        let (inputs, _) = bc.find_spendable_outputs(&alice.get_address(), 50 * COIN);

        // X waits in our mempool; another block spends the same coin with Y
        let x = Transaction::new(inputs.clone(), &bob.get_address(), 50 * COIN, &alice);
        let y = Transaction::new(inputs, &charlie.get_address(), 50 * COIN, &alice);
        assert!(bc.add_to_mempool(x));
        bc.add_block(vec![y]);

        assert!(bc.mempool.is_empty(), "X now double-spends and must leave the mempool");

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_bad_timestamps_rejected() {
        let filename = "test_chain_timestamps.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let tip = bc.chain.last().unwrap().hash.clone();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();

        for timestamp in [0, now + 3 * 60 * 60 * 1000] {
            let mut block = Block::new(1, vec![], tip.clone(), bc.get_difficulty());
            block.timestamp = timestamp;
            block.mine_block(&std::sync::atomic::AtomicBool::new(false));
            assert_eq!(bc.try_add_block(block), AddBlockResult::Invalid, "timestamp {timestamp} should be rejected");
        }

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_chain_file_appends_and_survives_torn_write() {
        let filename = "test_chain_append.json";
        let _ = std::fs::remove_file(filename);
        let lines = || std::fs::read_to_string(filename).unwrap().lines().count();

        let mut bc = Blockchain::new(filename);
        bc.add_block(vec![]);
        bc.add_block(vec![]);
        assert_eq!(lines(), 3, "one line per block, appended");
        let tip = bc.chain.last().unwrap().hash.clone();

        // Simulate a crash halfway through appending block 3
        let mut f = std::fs::OpenOptions::new().append(true).open(filename).unwrap();
        std::io::Write::write_all(&mut f, b"{\"index\":3,\"times").unwrap();

        let mut reloaded = Blockchain::new(filename);
        assert_eq!(reloaded.chain.len(), 3);
        assert_eq!(reloaded.chain.last().unwrap().hash, tip);
        assert_eq!(lines(), 3, "torn line removed from the file");

        reloaded.add_block(vec![]);
        assert_eq!(Blockchain::new(filename).chain.len(), 4);

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_reorg_to_longer_chain_with_bad_block_rejected() {
        let file_a = "test_chain_badreorg_a.json";
        let file_b = "test_chain_badreorg_b.json";
        let _ = std::fs::remove_file(file_a);
        let _ = std::fs::remove_file(file_b);
        let common = build_valid_chain(2, "test_chain_badreorg_common.json");

        let mut chain_a = Blockchain::new(file_a);
        for b in &common { chain_a.try_add_block(b.clone()); }
        chain_a.add_block(vec![]);
        let tip_a = chain_a.chain.last().unwrap().hash.clone();

        // Longer fork whose first block pays its miner far more than the reward
        // (add_block mines locally without checking, so it can build this)
        let eve = Wallet::new();
        let mut greedy = Transaction::new_coinbase(&eve.get_address(), 3);
        greedy.outputs[0].amount = 1_000_000 * COIN;
        greedy.id = greedy.calculate_hash();
        let mut chain_b = Blockchain::new(file_b);
        for b in &common { chain_b.try_add_block(b.clone()); }
        chain_b.add_block(vec![greedy]);
        chain_b.add_block(vec![]);
        chain_b.add_block(vec![]);
        let fork: Vec<Block> = chain_b.chain.iter().skip(3).cloned().collect();

        chain_a.try_add_block_batch(fork);

        assert_eq!(chain_a.chain.last().unwrap().hash, tip_a, "Must keep the honest chain");
        assert_eq!(chain_a.get_balance(&eve.get_address()), 0);

        let _ = std::fs::remove_file(file_a);
        let _ = std::fs::remove_file(file_b);
        let _ = std::fs::remove_file("test_chain_badreorg_common.json");
    }

    // ── Witness Tests ────────────────────────────────────────────────────

    /// Recompute the id and have each wallet re-sign its witness (same order as `signers`).
    fn resign(tx: &mut Transaction, signers: &[&Wallet]) {
        tx.id = tx.calculate_hash();
        for (w, signer) in tx.witnesses.iter_mut().zip(signers) {
            w.signature = signer.sign(tx.id.as_bytes());
        }
    }

    #[test]
    fn test_one_witness_covers_many_inputs() {
        let filename = "test_chain_one_witness.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        let bob = Wallet::new();
        for h in 1..=3 {
            bc.add_block(vec![Transaction::new_coinbase(&alice.get_address(), h)]);
        }

        let (inputs, _) = bc.find_spendable_outputs(&alice.get_address(), 150 * COIN);
        let tx = Transaction::new(inputs, &bob.get_address(), 120 * COIN, &alice);

        assert_eq!((tx.inputs.len(), tx.witnesses.len()), (3, 1), "3 coins, 1 key + signature");
        assert!(bc.add_to_mempool(tx));

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_two_owners_in_one_transaction() {
        use crate::transaction::{TxInput, Witness};
        let filename = "test_chain_two_owners.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let (alice, bob, carol) = (Wallet::new(), Wallet::new(), Wallet::new());
        bc.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        bc.add_block(vec![Transaction::new_coinbase(&bob.get_address(), 2)]);
        let (a_in, _) = bc.find_spendable_outputs(&alice.get_address(), 50 * COIN);
        let (b_in, _) = bc.find_spendable_outputs(&bob.get_address(), 50 * COIN);

        // Alice and Bob pay Carol together: one witness each
        let mut tx = Transaction {
            id: String::new(),
            inputs: vec![
                TxInput { txid: a_in[0].0.clone(), output_index: a_in[0].1, witness: 0 },
                TxInput { txid: b_in[0].0.clone(), output_index: b_in[0].1, witness: 1 },
            ],
            outputs: vec![TxOutput { amount: 100 * COIN, recipient: carol.get_address() }],
            timestamp: 1,
            height: None,
            witnesses: vec![
                Witness { pub_key: alice.get_public_key(), signature: String::new() },
                Witness { pub_key: bob.get_public_key(), signature: String::new() },
            ],
        };
        resign(&mut tx, &[&alice, &bob]);
        assert!(bc.validate_transaction(&tx, 3));

        // Bob's witness claiming Alice's coin must fail, even with valid signatures
        let mut stolen = tx.clone();
        stolen.witnesses.remove(0);
        stolen.inputs[0].witness = 0;
        stolen.inputs[1].witness = 0;
        resign(&mut stolen, &[&bob]);
        assert!(stolen.verify_signatures(), "well-formed and validly signed by Bob");
        assert!(!bc.validate_transaction(&stolen, 3), "but Bob does not own Alice's coin");

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_malformed_witnesses_rejected() {
        use crate::transaction::Witness;
        let (alice, bob) = (Wallet::new(), Wallet::new());
        let base = Transaction::new(vec![("aaa".into(), 0, 50 * COIN)], &bob.get_address(), 50 * COIN, &alice);
        assert!(base.verify_signatures());

        // Input points past the witness list
        let mut tx = base.clone();
        tx.inputs[0].witness = 1;
        resign(&mut tx, &[&alice]);
        assert!(!tx.verify_signatures(), "missing witness");

        // Extra witness no input uses
        let mut tx = base.clone();
        tx.witnesses.push(Witness { pub_key: bob.get_public_key(), signature: String::new() });
        resign(&mut tx, &[&alice, &bob]);
        assert!(!tx.verify_signatures(), "unused witness");

        // Same key twice
        let mut tx = base.clone();
        tx.inputs.push(TxInput { txid: "bbb".into(), output_index: 0, witness: 1 });
        tx.witnesses.push(tx.witnesses[0].clone());
        resign(&mut tx, &[&alice, &alice]);
        assert!(!tx.verify_signatures(), "duplicate key");

        // Coinbase carrying a witness
        let mut cb = Transaction::new_coinbase(&alice.get_address(), 1);
        cb.witnesses.push(base.witnesses[0].clone());
        cb.id = cb.calculate_hash();
        assert!(!cb.verify_signatures());
        assert!(!Blockchain::validate_tx(&cb, 1, &|_| None));
    }

    #[test]
    fn test_back_to_back_payments_use_different_coins() {
        let filename = "test_chain_back_to_back.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        let bob = Wallet::new();
        for h in 1..=3 {
            bc.add_block(vec![Transaction::new_coinbase(&alice.get_address(), h)]);
        }

        // Each payment must pick a coin the previous (still unmined) one did not spend
        for _ in 0..3 {
            let (inputs, total) = bc.find_spendable_outputs(&alice.get_address(), COIN);
            assert!(total >= COIN, "a free coin must remain");
            assert!(bc.add_to_mempool(Transaction::new(inputs, &bob.get_address(), COIN, &alice)));
        }
        let (_, total) = bc.find_spendable_outputs(&alice.get_address(), COIN);
        assert_eq!(total, 0, "all three coins are pending");

        let _ = std::fs::remove_file(filename);
    }

    #[test]
    fn test_rewards_in_the_same_millisecond_stay_distinct() {
        let filename = "test_chain_same_ms.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let miner = Wallet::new();

        // Same miner, amount and timestamp: only the height tells them apart
        let mut cb1 = Transaction::new_coinbase(&miner.get_address(), 1);
        let mut cb2 = Transaction::new_coinbase(&miner.get_address(), 2);
        cb2.timestamp = cb1.timestamp;
        cb2.id = cb2.calculate_hash();
        assert_ne!(cb1.id, cb2.id);
        bc.add_block(vec![cb1.clone()]);
        bc.add_block(vec![cb2]);
        assert_eq!(bc.get_balance(&miner.get_address()), 100 * COIN, "both rewards must count");

        // A reward must name its own block's height
        assert!(!bc.validate_transaction(&cb1, 3), "height 1 reward in block 3");
        cb1.height = None;
        cb1.id = cb1.calculate_hash();
        assert!(!bc.validate_transaction(&cb1, 1), "reward without height");

        let _ = std::fs::remove_file(filename);
    }
}
