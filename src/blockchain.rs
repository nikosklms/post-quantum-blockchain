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
    fn drain_pending(&mut self) {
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
    fn blocks_from(&self, start: u32) -> Vec<Block> {
        (start..=self.height()).map(|i| self.block(i).unwrap()).collect()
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
        bc.blocks_from(1)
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
        assert_eq!((bc.height() + 1), 1);
        assert_eq!(bc.pending_blocks.len(), 3);

        assert_eq!(bc.try_add_block(blocks[0].clone()), AddBlockResult::Added);
        assert_eq!((bc.height() + 1), 2);

        assert_eq!(bc.try_add_block(blocks[1].clone()), AddBlockResult::Added);
        assert_eq!((bc.height() + 1), 6);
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
        assert_eq!((bc.height() + 1), 6);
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
        assert_eq!((bc.height() + 1), 7);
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
        assert_eq!((bc.height() + 1), 2);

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
        assert_eq!((bc.height() + 1), 1);

        bc.try_add_block_batch(blocks[3..6].to_vec());
        assert_eq!((bc.height() + 1), 1);

        let (added, _) = bc.try_add_block_batch(blocks[0..3].to_vec());
        assert_eq!(added, 3);
        assert_eq!((bc.height() + 1), 10);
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
        let _block_3a = chain_a.tip().clone();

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
        let new_blocks_b: Vec<Block> = chain_b.blocks_from(3); 
        
        // 4. Try to add Chain B blocks to Chain A
        // `try_add_block_batch` should trigger reorg because 3,4,5 is longer than 3A
        let (result, _) = chain_a.try_add_block_batch(new_blocks_b);
        
        // Verified: It should switch to Chain B
        assert_eq!(result, 3); // 3 blocks added (reorg success)
        assert_eq!((chain_a.height() + 1), 6); // 0,1,2,3,4,5
        assert_eq!(chain_a.tip().hash, chain_b.tip().hash);
        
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
        let tip = bc.tip();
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
        let tip = bc.tip().hash.clone();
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
        let tip = bc.tip().hash.clone();

        // Simulate a crash halfway through appending block 3
        let mut f = std::fs::OpenOptions::new().append(true).open(filename).unwrap();
        std::io::Write::write_all(&mut f, b"{\"index\":3,\"times").unwrap();

        let mut reloaded = Blockchain::new(filename);
        assert_eq!((reloaded.height() + 1), 3);
        assert_eq!(reloaded.tip().hash, tip);
        assert_eq!(lines(), 3, "torn line removed from the file");

        reloaded.add_block(vec![]);
        assert_eq!((Blockchain::new(filename).height() + 1), 4);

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
        let tip_a = chain_a.tip().hash.clone();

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
        let fork: Vec<Block> = chain_b.blocks_from(3);

        chain_a.try_add_block_batch(fork);

        assert_eq!(chain_a.tip().hash, tip_a, "Must keep the honest chain");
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

    /// Replace a block holding payments (one spends an output made in the same block) with a
    /// longer branch. The UTXO set must match the other node's, and a fresh load of the file.
    fn reorg_restores_utxos(replay_from_disk: bool) {
        let fa = format!("test_reorg_undo_{replay_from_disk}_a.json");
        let fb = format!("test_reorg_undo_{replay_from_disk}_b.json");
        for f in [&fa, &fb] {
            let _ = std::fs::remove_file(f);
            let _ = std::fs::remove_file(format!("{f}.mempool"));
        }
        let (alice, bob, carol) = (Wallet::new(), Wallet::new(), Wallet::new());

        let mut a = Blockchain::new(&fa);
        let mut b = Blockchain::new(&fb);
        a.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        assert_eq!(b.try_add_block(a.block(1).unwrap()), AddBlockResult::Added);

        // a's block 2: alice pays bob, bob pays carol out of that same payment
        let (inputs, _) = a.find_spendable_outputs(&alice.get_address(), 30 * COIN);
        let pay = Transaction::new(inputs, &bob.get_address(), 30 * COIN, &alice);
        let pay_on = Transaction::new(vec![(pay.id.clone(), 0, 30 * COIN)], &carol.get_address(), 10 * COIN, &bob);
        a.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 2), pay, pay_on]);
        assert_eq!(a.get_balance(&carol.get_address()), 10 * COIN);

        // b's longer branch from block 1
        b.add_block(vec![Transaction::new_coinbase(&carol.get_address(), 2)]);
        b.add_block(vec![Transaction::new_coinbase(&carol.get_address(), 3)]);

        if replay_from_disk {
            a.undo.clear(); // as if block 2 were deeper than the undo we keep
        }
        let (added, failure) = a.try_add_block_batch(b.blocks_from(2));
        assert_eq!((added, failure), (2, None));
        assert_eq!(a.tip().hash, b.tip().hash);
        assert_eq!(a.utxo_set, b.utxo_set, "undo must restore exactly the outputs block 2 spent");
        assert_eq!(a.get_balance(&alice.get_address()), 50 * COIN);
        assert_eq!(a.get_balance(&bob.get_address()), 0);
        let reloaded = Blockchain::new(&fa);
        assert_eq!(reloaded.tip().hash, b.tip().hash, "chain file holds the new branch");
        assert_eq!(reloaded.utxo_set, a.utxo_set);

        for f in [&fa, &fb] {
            let _ = std::fs::remove_file(f);
            let _ = std::fs::remove_file(format!("{f}.mempool"));
        }
    }

    #[test]
    fn test_reorg_undoes_blocks_in_memory() {
        reorg_restores_utxos(false);
    }

    #[test]
    fn test_reorg_deeper_than_undo_replays_from_disk() {
        reorg_restores_utxos(true);
    }

    #[test]
    fn test_blocks_are_read_back_from_disk() {
        let filename = "test_chain_read_back.json";
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        bc.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        bc.add_block(vec![]);
        let reloaded = Blockchain::new(filename);
        for i in 0..=2 {
            let (x, y) = (bc.block(i).unwrap(), reloaded.block(i).unwrap());
            assert_eq!((x.hash, x.transactions.len()), (y.hash.clone(), y.transactions.len()));
            assert_eq!(y.hash, y.calculate_hash());
        }
        assert!(bc.block(3).is_none());
        assert!(reloaded.validate_chain());
        let _ = std::fs::remove_file(filename);
    }
}
