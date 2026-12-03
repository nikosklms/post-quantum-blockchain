use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Read, Seek, Write};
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
// Reorgs up to this deep are undone in memory; deeper ones replay the chain from disk
const MAX_UNDO_BLOCKS: usize = 1_000;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum AddBlockResult {
    Added,
    Buffered,
    Exists,
    Orphan(u32), // Returns index of the missing parent
    Fork,        // Block is at existing height but different hash
    NeedsReorg,  // Chains have fully diverged; need full chain from peer
    Invalid,
}

// ─── UTXO Key: (transaction_id, output_index) ────────────────────────────────

/// An unspent output is uniquely identified by the transaction that created it
/// and which output index within that transaction.
pub type UtxoKey = (String, u32);

/// What the node keeps in memory per block. The full block stays in the chain file.
#[derive(Debug, Clone)]
pub struct Header {
    pub index: u32,
    pub hash: String,
    pub timestamp: u128,
    pub difficulty: String,
    offset: u64, // where the block's line starts in the chain file
    len: u32,    // the line's length without the newline
}

impl Header {
    fn new(block: &Block, offset: u64, len: usize) -> Self {
        Header {
            index: block.index,
            hash: block.hash.clone(),
            timestamp: block.timestamp,
            difficulty: block.difficulty.clone(),
            offset,
            len: len as u32,
        }
    }
}

/// The outputs a block spent, per transaction, so a reorg can put them back.
type Undo = Vec<Vec<(UtxoKey, TxOutput)>>;

fn push_undo(undo: &mut VecDeque<Undo>, block_undo: Undo) {
    undo.push_back(block_undo);
    if undo.len() > MAX_UNDO_BLOCKS {
        undo.pop_front();
    }
}

pub struct Blockchain {
    headers: Vec<Header>,
    pub mempool: Vec<Transaction>,
    pub pending_blocks: HashMap<u32, Block>,
    pub utxo_set: HashMap<UtxoKey, TxOutput>,
    /// Undo data of the last MAX_UNDO_BLOCKS blocks, newest at the back
    undo: VecDeque<Undo>,
    pub file_path: String,
}

/// Write a file through a temp file + rename, so a crash never leaves it half-written.
fn write_atomic(path: &str, write: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> std::io::Result<()>) -> std::io::Result<()> {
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
            println!("📂 Blockchain loaded from {} (Height: {})", file_path, loaded.height());
            return loaded;
        }

        println!("⚠️  No blockchain found at {}. Creating Genesis...", file_path);
        std::fs::File::create(file_path).expect("Could not create chain file");
        let mut blockchain = Blockchain {
            headers: Vec::new(),
            mempool: Vec::new(),
            pending_blocks: HashMap::new(),
            utxo_set: HashMap::new(),
            undo: VecDeque::new(),
            file_path: file_path.to_string(),
        };
        blockchain.connect(&Block::genesis());
        blockchain
    }

    // ─── Chain storage ────────────────────────────────────────────────────
    // The chain file holds one JSON block per line, only ever appended to (or cut back in a
    // reorg). Memory holds a Header per block; full blocks are read from the file when needed.

    pub fn height(&self) -> u32 {
        self.headers.len() as u32 - 1
    }

    pub fn tip(&self) -> &Header {
        self.headers.last().unwrap()
    }

    /// Read block `index` of the main chain from the chain file.
    pub fn block(&self, index: u32) -> Option<Block> {
        let h = self.headers.get(index as usize)?;
        let mut f = std::fs::File::open(&self.file_path).expect("Could not read chain file");
        f.seek(std::io::SeekFrom::Start(h.offset)).expect("Could not read chain file");
        let mut buf = vec![0; h.len as usize];
        f.read_exact(&mut buf).expect("Could not read chain file");
        Some(serde_json::from_slice(&buf).expect("Chain file changed while running"))
    }

    /// Headers of the last blocks: all that the timestamp and difficulty rules look at.
    fn recent(&self) -> &[Header] {
        &self.headers[self.headers.len().saturating_sub(MEDIAN_TIME_SPAN)..]
    }

    /// Append a block to the chain file and the header list. Does not check it.
    fn append_block(&mut self, block: &Block) {
        let offset = self.headers.last().map_or(0, |h| h.offset + h.len as u64 + 1);
        let mut line = serde_json::to_string(block).expect("Could not serialize block");
        let len = line.len();
        line.push('\n');
        let mut f = std::fs::OpenOptions::new().append(true).open(&self.file_path).expect("Could not save chain");
        f.write_all(line.as_bytes()).and_then(|_| f.sync_all()).expect("Could not save chain");
        self.headers.push(Header::new(block, offset, len));
    }

    /// Drop every block above `height` from the chain file and the header list.
    fn truncate_after(&mut self, height: u32) {
        if let Some(first_dropped) = self.headers.get(height as usize + 1) {
            let f = std::fs::OpenOptions::new().write(true).open(&self.file_path).expect("Could not save chain");
            f.set_len(first_dropped.offset).and_then(|_| f.sync_all()).expect("Could not save chain");
            self.headers.truncate(height as usize + 1);
        }
    }

    /// Put a checked block on top of the chain: UTXO set, undo data, chain file.
    fn connect(&mut self, block: &Block) {
        push_undo(&mut self.undo, Self::apply_to(&mut self.utxo_set, block));
        self.append_block(block);
    }

    /// Write the mempool to `<file>.mempool` (removed when empty). Called after every chain change,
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

    /// Read the chain file line by line, rebuilding headers and the UTXO set; blocks are not kept.
    pub fn load_chain(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
        let mut blockchain = Blockchain {
            headers: Vec::new(),
            mempool: Vec::new(),
            pending_blocks: HashMap::new(),
            utxo_set: HashMap::new(),
            undo: VecDeque::new(),
            file_path: path.to_string(),
        };
        let mut line = String::new();
        let mut offset = 0u64;
        let mut torn = false;
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            // A crash mid-append can cut off the last line: drop that block, peers resend it
            let Some(json) = line.strip_suffix('\n') else {
                torn = true;
                break;
            };
            match serde_json::from_str::<Block>(json) {
                Ok(block) => {
                    push_undo(&mut blockchain.undo, Self::apply_to(&mut blockchain.utxo_set, &block));
                    blockchain.headers.push(Header::new(&block, offset, json.len()));
                }
                Err(_) if !blockchain.headers.is_empty() && reader.fill_buf()?.is_empty() => {
                    torn = true;
                    break;
                }
                Err(e) => return Err(format!("line {}: {}", blockchain.headers.len() + 1, e).into()),
            }
            offset += n as u64;
        }
        if blockchain.headers.is_empty() {
            return Err("chain file is empty".into());
        }
        if torn {
            println!("⚠️  Dropped a half-written last block from {}", path);
            let f = std::fs::OpenOptions::new().write(true).open(path)?;
            f.set_len(offset)?;
            f.sync_all()?;
        }

        // The mempool is only a cache of pending transactions; a bad file is not fatal
        blockchain.mempool = match std::fs::read_to_string(format!("{}.mempool", path)) {
            Ok(t) => serde_json::from_str(&t).unwrap_or_else(|e| {
                println!("⚠️  Ignoring unreadable mempool file: {}", e);
                Vec::new()
            }),
            Err(_) => Vec::new(),
        };
        blockchain.refresh_mempool();
        Ok(blockchain)
    }

    // ─── UTXO Methods ─────────────────────────────────────────────────────

    /// Apply a block's transactions to the UTXO set: remove spent outputs, add new ones.
    /// Returns what each transaction spent, to undo the block later.
    fn apply_to(utxo_set: &mut HashMap<UtxoKey, TxOutput>, block: &Block) -> Undo {
        block.transactions.iter().map(|tx| {
            // Coinbase has no inputs
            let spent = tx.inputs.iter()
                .filter_map(|input| {
                    let key = (input.txid.clone(), input.output_index);
                    utxo_set.remove(&key).map(|output| (key, output))
                })
                .collect();
            for (i, output) in tx.outputs.iter().enumerate() {
                utxo_set.insert((tx.id.clone(), i as u32), output.clone());
            }
            spent
        }).collect()
    }

    /// Reverse `apply_to`: transactions last to first, so outputs spent within the block come back right.
    fn disconnect(utxo_set: &mut HashMap<UtxoKey, TxOutput>, block: &Block, undo: &Undo) {
        for (tx, spent) in block.transactions.iter().zip(undo).rev() {
            for i in 0..tx.outputs.len() {
                utxo_set.remove(&(tx.id.clone(), i as u32));
            }
            for (key, output) in spent.iter().rev() {
                utxo_set.insert(key.clone(), output.clone());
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
    pub(crate) fn validate_tx(tx: &Transaction, block_height: u32, utxo: &dyn Fn(&UtxoKey) -> Option<TxOutput>) -> bool {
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
        let index = self.height() + 1;
        let previous_hash = self.tip().hash.clone();
        let difficulty = self.get_difficulty();

        println!("Mining Block {} with difficulty {}...", index, difficulty);
        let mut block = Block::new(index, transactions.clone(), previous_hash, difficulty);
        let stop_signal = std::sync::atomic::AtomicBool::new(false);
        block.mine_block(&stop_signal);
        self.connect(&block);
        self.refresh_mempool();
        self.save_mempool();
    }

    pub fn add_to_mempool(&mut self, transaction: Transaction) -> bool {
        // Coinbase only ever comes from the miner of a block
        if transaction.is_coinbase() {
            println!("Transaction rejected: coinbase not allowed in mempool");
            return false;
        }

        // Signatures, inputs and amounts
        if !self.validate_transaction(&transaction, self.height() + 1) {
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
        Self::difficulty_for(self.recent())
    }

    /// Target the next block must meet, from the headers of the last blocks below it.
    fn difficulty_for(recent: &[Header]) -> String {
        let last_block = recent.last().unwrap();
        let chain_len = last_block.index as usize + 1;
        
        // Initial target (match genesis)
        let initial_target = "0000ffff00000000000000000000000000000000000000000000000000000000".to_string();

        if chain_len < DIFFICULTY_ADJUSTMENT_INTERVAL as usize {
             return initial_target;
        }
        
        if chain_len % DIFFICULTY_ADJUSTMENT_INTERVAL as usize != 0 {
            return last_block.difficulty.clone();
        }

        // Retargeting
        let interval = DIFFICULTY_ADJUSTMENT_INTERVAL as usize;
        let first_block = recent.iter().rev().nth(interval - 1).unwrap();
        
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
        let height = self.height() + 1;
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

    /// Replay the whole chain from genesis under the full block rules, reading blocks from disk.
    pub fn validate_chain(&self) -> bool {
        let mut utxos = HashMap::new();
        for i in 1..=self.height() {
            let block = self.block(i).unwrap();
            let window = &self.headers[(i as usize).saturating_sub(MEDIAN_TIME_SPAN)..i as usize];
            if !Self::check_block(&block, window, &utxos) {
                return false;
            }
            Self::apply_to(&mut utxos, &block);
        }
        true
    }

    /// Every consensus rule for `block` on top of the block whose header ends `recent`
    /// (the last MEDIAN_TIME_SPAN headers), checked against `utxos` (the unspent outputs
    /// before this block). Does not modify anything.
    fn check_block(block: &Block, recent: &[Header], utxos: &HashMap<UtxoKey, TxOutput>) -> bool {
        let prev = recent.last().unwrap();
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
        let mut times: Vec<u128> = recent.iter().rev().take(MEDIAN_TIME_SPAN).map(|h| h.timestamp).collect();
        times.sort_unstable();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
        if block.timestamp <= times[times.len() / 2] || block.timestamp > now + MAX_FUTURE_DRIFT_MS {
            println!("Block {} has an invalid timestamp {}", block.index, block.timestamp);
            return false;
        }
        if !block.is_valid(&Self::difficulty_for(recent)) {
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

    /// Switch to `blocks`, a branch that forks off right after block `ancestor`, if it makes the
    /// chain longer and every block is valid. On failure nothing changes.
    fn reorg(&mut self, ancestor: u32, blocks: &[Block]) -> bool {
        let tip = self.height();
        if ancestor + blocks.len() as u32 <= tip {
            println!("Received chain is not longer than current chain.");
            return false;
        }

        // Unspent outputs as of `ancestor`: undo our blocks above it, or replay from genesis
        let depth = (tip - ancestor) as usize;
        let (mut utxos, mut undo) = if depth <= self.undo.len() {
            // shortcut: copies the UTXO set per reorg; fine while it fits in memory twice
            let (mut utxos, mut undo) = (self.utxo_set.clone(), self.undo.clone());
            for height in (ancestor + 1..=tip).rev() {
                Self::disconnect(&mut utxos, &self.block(height).unwrap(), &undo.pop_back().unwrap());
            }
            (utxos, undo)
        } else {
            println!("Reorg deeper than {} blocks: replaying the chain from disk", self.undo.len());
            let (mut utxos, mut undo) = (HashMap::new(), VecDeque::new());
            for height in 0..=ancestor {
                push_undo(&mut undo, Self::apply_to(&mut utxos, &self.block(height).unwrap()));
            }
            (utxos, undo)
        };

        // Check the new branch on top of `ancestor` before touching anything
        let mut window = self.headers[(ancestor as usize + 1).saturating_sub(MEDIAN_TIME_SPAN)..=ancestor as usize].to_vec();
        for block in blocks {
            if !Self::check_block(block, &window, &utxos) {
                println!("Received chain is invalid.");
                return false;
            }
            push_undo(&mut undo, Self::apply_to(&mut utxos, block));
            window.push(Header::new(block, 0, 0));
            if window.len() > MEDIAN_TIME_SPAN {
                window.remove(0);
            }
        }

        println!("Reorg: replacing {} blocks above height {} with {} new ones", depth, ancestor, blocks.len());
        self.truncate_after(ancestor);
        for block in blocks {
            self.append_block(block);
        }
        self.utxo_set = utxos;
        self.undo = undo;
        self.refresh_mempool();
        self.save_mempool();
        true
    }

    /// Create locator hashes: a list of block hashes from tip backwards.
    /// Used to find the common ancestor with a peer.
    pub fn create_locator_hashes(&self) -> Vec<String> {
        self.headers.iter().rev().take(50).map(|h| h.hash.clone()).collect()
    }

    /// Our highest block that is in the locator list (the peer's last blocks).
    /// Looks only near our tip, so a peer cannot make us walk the whole chain.
    pub fn find_common_ancestor(&self, locators: &[String]) -> Option<u32> {
        self.headers.iter().rev()
            .take(MAX_UNDO_BLOCKS + locators.len())
            .find(|h| locators.contains(&h.hash))
            .map(|h| h.index)
    }

    /// Try to add a single block received from the network
    pub fn try_add_block(&mut self, block: Block) -> AddBlockResult {
        // Already have this exact block?
        if self.headers.get(block.index as usize).is_some_and(|h| h.hash == block.hash) {
            return AddBlockResult::Exists;
        }

        let tip = self.tip().clone();
        // Direct link: block is the next in sequence
        if block.index == tip.index + 1 && block.previous_hash == tip.hash {
            if !Self::check_block(&block, self.recent(), &self.utxo_set) {
                return AddBlockResult::Invalid;
            }
            self.connect(&block);
            self.drain_pending();
            self.refresh_mempool();
            self.save_mempool();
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

        // Different hash at a height we have => FORK (same hash returned Exists above)
        if block.index <= tip.index {
            return AddBlockResult::Fork;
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
                    let ancestor = block.index.checked_sub(1)
                        .filter(|&a| self.headers.get(a as usize).is_some_and(|h| h.hash == block.previous_hash));
                    if let Some(ancestor_idx) = ancestor {
                         println!("🔱 Potential Fork detected at height {}. Attempting reorg with batch...", ancestor_idx + 1);
                         if self.reorg(ancestor_idx, &blocks[i..]) {
                             println!("DEBUG: Reorg successful via batch!");
                             // The batch from here on is now our main chain
                             return (blocks.len() as u32, None);
                         } else {
                             println!("DEBUG: Reorg failed verification.");
                         }
                    } else {
                        // Chains diverged below our current blocks — need full resync
                        println!("DEBUG: Ancestor not found. Chains fully diverged. Need full reorg.");
                        return (added, Some(AddBlockResult::NeedsReorg));
                    }
                    
                    // If reorg failed, return the error
                    return (added, Some(res));
                }
                AddBlockResult::Invalid | AddBlockResult::NeedsReorg => {
                    return (added, Some(res));
                }
            }
        }
        
        (added, None)
    }

    /// Drain pending_blocks that can now link to the chain tip
    pub(crate) fn drain_pending(&mut self) {
        loop {
            let next_idx = self.height() + 1;
            if let Some(block) = self.pending_blocks.remove(&next_idx) {
                if Self::check_block(&block, self.recent(), &self.utxo_set) {
                    println!("🔗 Linking buffered block {}", next_idx);
                    self.connect(&block);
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

#[cfg(test)]
impl Blockchain {
    pub(crate) fn blocks_from(&self, start: u32) -> Vec<Block> {
        (start..=self.height()).map(|i| self.block(i).unwrap()).collect()
    }

    /// As if every block were deeper than the undo data we keep
    pub(crate) fn forget_undo(&mut self) {
        self.undo.clear();
    }
}

impl std::fmt::Display for Blockchain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "\n⛓️  Blockchain:")?;
        for i in 0..=self.height() {
            writeln!(f, "{:?}", self.block(i).unwrap())?;
        }
        Ok(())
    }
}
