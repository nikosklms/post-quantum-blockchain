mod transaction;
mod block;
mod blockchain;
mod network;
mod wallet;
mod sync;
#[cfg(test)]
mod sync_tests;

#[cfg(test)]
mod debug_exploit;

use transaction::{Transaction, parse_amount, format_amount};
use blockchain::Blockchain;
use wallet::Wallet;

use futures::stream::StreamExt;
use tokio::io::{self, AsyncBufReadExt};
use tokio::select;
use tokio::time::{interval, Duration};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Parse CLI arguments
    let args: Vec<String> = std::env::args().collect();
    
    // Default data directory is current directory
    let mut data_dir = std::path::PathBuf::from(".");

    // Check for --datadir
    if let Some(idx) = args.iter().position(|r| r == "--datadir") {
        if idx + 1 < args.len() {
            data_dir = std::path::PathBuf::from(&args[idx + 1]);
        }
    }
    
    // Create data directory if it doesn't exist
    if data_dir != std::path::PathBuf::from(".") {
        std::fs::create_dir_all(&data_dir)?;
    }
    
    // Default file paths within data directory
    let mut wallet_path = data_dir.join("wallet.json");
    let mut chain_path = data_dir.join("blockchain_data.json");
    
    // Allow overrides via --wallet and --chain flags
    if let Some(idx) = args.iter().position(|r| r == "--wallet") {
        if idx + 1 < args.len() {
            wallet_path = std::path::PathBuf::from(&args[idx + 1]);
        }
    }
    if let Some(idx) = args.iter().position(|r| r == "--chain") {
        if idx + 1 < args.len() {
            chain_path = std::path::PathBuf::from(&args[idx + 1]);
        }
    }

    // Initialize blockchain
    let mut blockchain = Blockchain::new(chain_path.to_str().unwrap());

    // Load or create wallet
    let wallet = Wallet::new_from_file(wallet_path.to_str().unwrap())?;
    
    let address = wallet.get_address();
    println!("Address: {}", address);
    println!("(Start mining to earn coins!)");

    // Create and configure the P2P swarm
    let node_key = network::load_or_create_node_key(&data_dir.join("node_key"))?;
    let mut swarm = network::create_swarm(node_key, !args.iter().any(|a| a == "--no-mdns"))?;

    // Create peer health tracker
    let mut peer_tracker = network::PeerHealthTracker::new(
        Duration::from_secs(5),  // ping interval
        3                         // timeout multiplier
    );

    // Create sync manager for parallel direct sync
    let mut sync_manager = network::SyncManager::new();
    
    // Check for stale peers every 1 second
    let mut check_interval = interval(Duration::from_secs(1));

    // Ask peers for their height every 30 seconds, so a missed block broadcast or a stale
    // height reply cannot leave this node behind until the next block.
    // shortcut: every peer answers every poll (n^2 messages); fine on a LAN, needs per-peer
    // status exchange before a large public network.
    let mut status_interval = interval(Duration::from_secs(30));

    // Subscribe to the blocks topic
    let topic = network::get_topic();
    swarm.behaviour_mut().gossipsub.subscribe(&topic)?;

    // Listen on all interfaces; a public node needs a fixed --port others can reach
    let port = match args.iter().position(|a| a == "--port") {
        Some(idx) => args.get(idx + 1).and_then(|p| p.parse::<u16>().ok()).ok_or("--port needs a number")?,
        None => 0,
    };
    swarm.listen_on(format!("/ip4/0.0.0.0/tcp/{port}").parse()?)?;
    println!("Peer ID: {}", swarm.local_peer_id());

    // Join the network through the bootstrap nodes and any --peer <multiaddr>; the DHT finds the rest
    let extra_peers = args.windows(2).filter(|w| w[0] == "--peer").map(|w| w[1].as_str());
    let bootstrap: Vec<libp2p::Multiaddr> = network::BOOTSTRAP_PEERS.iter().copied().chain(extra_peers)
        .filter_map(|addr| addr.parse().map_err(|e| println!("Bad peer address {addr}: {e}")).ok())
        .collect();
    network::dial_missing(&mut swarm, &bootstrap);

    println!("\nBlockchain P2P Node Started!");
    println!("Commands:");
    println!("  sendtoaddress <addr> <amount>  - Send coins to one recipient");
    println!("  sendmany <a1>,<a2> <v1>,<v2>   - Send coins to multiple recipients");
    println!("  mine                           - Mine a new block (earns reward!)");
    println!("  mine_batch <count>             - Mine N blocks (for testing sync)");
    println!("  mine_local                     - Mine a new block LOCALLY only (for conflicts)");
    println!("  balance                        - Show your wallet balance");
    println!("  utxos                          - Print all unspent transaction outputs");
    println!("  chain                          - Print the blockchain");
    println!("  validate                       - Validate the chain");
    println!("  sync                           - Request missing blocks from peers");
    println!("  peers                          - List connected peers\n");

    // Read lines from stdin
    let mut stdin = io::BufReader::new(io::stdin()).lines();

    // Channel for receiving mined blocks from the mining thread
    let (mining_sender, mut mining_receiver) = tokio::sync::mpsc::channel::<block::Block>(10);
    
    // Cancellation token for the active mining thread
    let mut current_mining_cancellation_token: Option<std::sync::Arc<std::sync::atomic::AtomicBool>> = None;
    let mut mining_batch_remaining: u32 = 0;

    // Main event loop
    loop {
        select! {
            // Handle mined block from the background thread
            Some(mined_block) = mining_receiver.recv() => {
                // A job cancelled just as it finished can still deliver a block for an old tip; the
                // job that replaced it is still running, so leave its token and the batch count alone
                if mined_block.previous_hash != blockchain.chain.last().unwrap().hash {
                    println!("Discarding mined block {}: the chain moved on", mined_block.index);
                    continue;
                }
                current_mining_cancellation_token = None;
                println!("⛏️  Block mined successfully! Hash: {}", mined_block.hash);
                match blockchain.try_add_block(mined_block.clone()) {
                    blockchain::AddBlockResult::Added => {
                        let balance = blockchain.get_balance(&address);
                        println!("Block published to network. Your balance: {} coins", format_amount(balance));
                        network::publish(&mut swarm, &network::NetworkMessage::Block { block: mined_block, request_id: network::random_id() });
                    }
                    other => println!("⚠️  Our own block was not accepted ({:?}); not publishing it.", other),
                }

                // If executing a batch, start the next one immediately
                if mining_batch_remaining > 0 {
                    mining_batch_remaining -= 1;
                    start_mining_job(
                        &blockchain, 
                        &address, 
                        mining_sender.clone(), 
                        &mut current_mining_cancellation_token
                    );
                }
            }
            
            // Handle user input from stdin
            Ok(Some(line)) = stdin.next_line() => {
                let parts: Vec<&str> = line.trim().split_whitespace().collect();
                if parts.is_empty() {
                    continue;
                }

                match parts[0] {
                    "sendtoaddress" => {
                        if parts.len() < 3 {
                            println!("Usage: sendtoaddress <receiver> <amount>");
                            continue;
                        }
                        if !Wallet::is_valid_address(parts[1]) {
                            println!("Invalid address: {}", parts[1]);
                            continue;
                        }

                        let amount = match parse_amount(parts[2]) {
                            Some(a) if a > 0 => a,
                            _ => {
                                println!("Invalid amount (use coins, up to 8 decimals).");
                                continue;
                            }
                        };

                        let (inputs, total) = blockchain.find_spendable_outputs(&address, amount);
                        if total < amount {
                            println!("Insufficient balance! Have {}, need {}", format_amount(total), format_amount(amount));
                            continue;
                        }

                        let tx = Transaction::new(inputs, parts[1], amount, &wallet);

                        let change = total - amount;
                        if change > 0 {
                            println!("Transaction: {} → {} (change: {})", format_amount(amount), parts[1], format_amount(change));
                        } else {
                            println!("Transaction: {} → {}", format_amount(amount), parts[1]);
                        }

                        if blockchain.add_to_mempool(tx.clone()) {
                            blockchain.save_mempool();
                            network::publish(&mut swarm, &network::NetworkMessage::Transaction(tx));
                            println!("Broadcasted to network.");
                        } else {
                            println!("Transaction not sent.");
                        }
                    }

                    "sendmany" => {
                        // Usage: sendmany addr1,addr2,addr3 10,20,30
                        if parts.len() < 3 {
                            println!("Usage: sendmany <addr1>,<addr2> <amount1>,<amount2>");
                            continue;
                        }

                        let addrs: Vec<&str> = parts[1].split(',').collect();
                        let amounts: Vec<&str> = parts[2].split(',').collect();

                        if addrs.len() != amounts.len() {
                            println!("Mismatch: {} addresses but {} amounts", addrs.len(), amounts.len());
                            continue;
                        }
                        if let Some(bad) = addrs.iter().find(|a| !Wallet::is_valid_address(a)) {
                            println!("Invalid address: {}", bad);
                            continue;
                        }

                        let mut recipients: Vec<(&str, u64)> = Vec::new();
                        let mut total_needed: u64 = 0;
                        let mut parse_error = false;

                        for (addr, amt_str) in addrs.iter().zip(amounts.iter()) {
                            match parse_amount(amt_str).filter(|&a| a > 0) {
                                Some(amt) if total_needed.checked_add(amt).is_some() => {
                                    recipients.push((addr, amt));
                                    total_needed += amt;
                                }
                                _ => {
                                    println!("Invalid amount: {}", amt_str);
                                    parse_error = true;
                                    break;
                                }
                            }
                        }
                        if parse_error { continue; }

                        let (inputs, total) = blockchain.find_spendable_outputs(&address, total_needed);
                        if total < total_needed {
                            println!("Insufficient balance! Have {}, need {}", format_amount(total), format_amount(total_needed));
                            continue;
                        }

                        let tx = Transaction::new_multi(inputs, recipients.clone(), &wallet);

                        println!("sendmany ({} recipients, total: {}):", recipients.len(), format_amount(total_needed));
                        for (addr, amt) in &recipients {
                            println!("  {} → {}", format_amount(*amt), &addr[..std::cmp::min(16, addr.len())]);
                        }
                        let change = total - total_needed;
                        if change > 0 {
                            println!("  {} → you (change)", format_amount(change));
                        }

                        if blockchain.add_to_mempool(tx.clone()) {
                            blockchain.save_mempool();
                            network::publish(&mut swarm, &network::NetworkMessage::Transaction(tx));
                            println!("Broadcasted to network.");
                        } else {
                            println!("Transaction not sent.");
                        }
                    }

                    "mine" => {
                        // Check if already mining
                        if current_mining_cancellation_token.is_some() {
                            println!("⚠️  Already mining! Wait for the current block.");
                            continue;
                        }

                        // Stop any batch mining if single mine is called (though usually batch runs)
                        mining_batch_remaining = 0;
                        
                        start_mining_job(
                            &blockchain, 
                            &address, 
                            mining_sender.clone(), 
                            &mut current_mining_cancellation_token
                        );
                    }

                    "mine_batch" => {
                        // Check if already mining
                        if current_mining_cancellation_token.is_some() {
                            println!("⚠️  Already mining! Wait for the current block.");
                            continue;
                        }

                        let count: u32 = match parts.get(1) {
                            Some(s) => s.parse().unwrap_or(1),
                            None => 1,
                        };
                        println!("Starting batch mining of {} blocks...", count);
                        
                        if count > 0 {
                            mining_batch_remaining = count - 1;
                            start_mining_job(
                                &blockchain, 
                                &address, 
                                mining_sender.clone(), 
                                &mut current_mining_cancellation_token
                            );
                        }
                    }

                    "mine_local" => {
                        // Mine a local block with coinbase only (for testing conflicts)
                        let index = blockchain.chain.len() as u32;
                        let coinbase = Transaction::new_coinbase(&address, index);
                        blockchain.add_block(vec![coinbase]);
                        let block = blockchain.chain.last().unwrap();
                        println!("Local Block mined (hidden from peers)! Hash: {}", block.hash);
                        println!("Your balance: {} coins", format_amount(blockchain.get_balance(&address)));
                    }

                    "balance" => {
                        let balance = blockchain.get_balance(&address);
                        println!("Wallet: {}", address);
                        println!("Balance: {} coins", format_amount(balance));
                        println!("UTXOs: {}", blockchain.utxo_set.len());
                    }

                    "utxos" => {
                        if blockchain.utxo_set.is_empty() {
                            println!("No UTXOs. Mine a block first!");
                        } else {
                            println!("\n📦 UTXO Set ({} entries):", blockchain.utxo_set.len());
                            for ((txid, idx), output) in &blockchain.utxo_set {
                                println!("  ({}, {}) → {} coins → {}",
                                    &txid[..8], idx, format_amount(output.amount), &output.recipient[..16]);
                            }
                        }
                    }

                    "chain" => {
                        println!("{}", blockchain);
                    }

                    "validate" => {
                        if blockchain.validate_chain() {
                            println!("Blockchain is valid!");
                        } else {
                            println!("Blockchain is NOT valid!");
                        }
                    }

                    "sync" => {
                        println!("Requesting chain status from peers...");
                        // Just send RequestChain — tick() will do the work
                        network::publish(&mut swarm, &network::NetworkMessage::RequestChain { request_id: network::random_id() });
                        println!("Sync scheduler active ({})", sync_manager.status());
                    }

                    "peers" => {
                        let peers: Vec<_> = swarm.connected_peers().collect();
                        println!("Connected peers ({}):", peers.len());
                        for peer in peers {
                            println!("  - {peer}");
                        }
                    }

                    _ => {
                        println!("Unknown command. Try: mine, mine_batch, sendtoaddress, sendmany, balance, utxos, chain, validate, sync, peers");
                    }
                }
            }

            // Handle swarm events (peer discovery, incoming blocks)
            event = swarm.select_next_some() => {
                if network::handle_swarm_event(event, &mut swarm, &mut blockchain, &mut peer_tracker, &mut sync_manager) {
                    // The tip changed: the running job is mining on an old block. Restart it on the
                    // new tip, since the block the user asked for (mine or mine_batch) is not mined yet
                    if let Some(token) = current_mining_cancellation_token.take() {
                        println!("⚡ New block received! Restarting mining on the new tip...");
                        token.store(true, std::sync::atomic::Ordering::Relaxed);
                        start_mining_job(
                            &blockchain, 
                            &address, 
                            mining_sender.clone(), 
                            &mut current_mining_cancellation_token
                        );
                    }
                }
            }

            // Periodic tick: stale peer cleanup + sync scheduler
            _ = check_interval.tick() => {
                network::check_and_disconnect_stale_peers(&mut swarm, &mut peer_tracker);
                // Drive the sync work-queue scheduler
                let my_height = blockchain.chain.last().unwrap().index;
                sync_manager.tick(&mut swarm, my_height);
            }

            _ = status_interval.tick() => {
                // Reconnect to a bootstrap node that restarted, or we would stay cut off from it
                network::dial_missing(&mut swarm, &bootstrap);
                network::publish(&mut swarm, &network::NetworkMessage::RequestChain { request_id: network::random_id() });
            }
        }
    }
}
// Helper function to start mining a single block
fn start_mining_job(
    blockchain: &Blockchain, 
    address: &str, 
    mining_sender: tokio::sync::mpsc::Sender<block::Block>,
    cancellation_token_store: &mut Option<std::sync::Arc<std::sync::atomic::AtomicBool>>
) {
    // Prepare block data
    let index = blockchain.chain.len() as u32;
    let previous_hash = blockchain.chain.last().unwrap().hash.clone();

    // Build transaction list: coinbase first, then mempool
    let coinbase = Transaction::new_coinbase(address, index);
    let reward = transaction::block_reward(index);
    let mut txs: Vec<Transaction> = vec![coinbase];
    let mempool_txs: Vec<Transaction> = blockchain.mempool.iter().take(2000).cloned().collect();
    txs.extend(mempool_txs);

    // Get current difficulty
    let difficulty = blockchain.get_difficulty();
    println!("Mining block {} ({} txs, reward: {} coins, difficulty: {})...",
        index, txs.len(), format_amount(reward), difficulty);

    let txs_clone = txs.clone();

    // Create cancellation token
    let stop_signal = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    *cancellation_token_store = Some(stop_signal.clone());

    let tx_mining = mining_sender;
    let stop_signal_thread = stop_signal.clone();

    // Spawn mining on a separate thread
    let mut block = block::Block::new(index, txs_clone, previous_hash, difficulty);

    tokio::task::spawn_blocking(move || {
        block.mine_block(&stop_signal_thread);
        if !stop_signal_thread.load(std::sync::atomic::Ordering::Relaxed) {
            if let Err(e) = tx_mining.blocking_send(block) {
                println!("Error sending mined block: {}", e);
            }
        }
    });

    println!("Mining started in background...");
}
