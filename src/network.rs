use serde::{Deserialize, Serialize};
use std::collections::{hash_map::DefaultHasher, HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};
use libp2p::{
    autonat, connection_limits, gossipsub, identify, identity, kad, mdns, noise, PeerId,
    swarm::{behaviour::toggle::Toggle, NetworkBehaviour, SwarmEvent},
    tcp, yamux, Swarm, ping,
    request_response, Multiaddr, StreamProtocol, multiaddr::Protocol,
};
use crate::block::Block;
use crate::blockchain::Blockchain;
use crate::transaction::Transaction;
use crate::sync::{PeerRequest, PeerResponse, SyncRequest, SyncResponse};

const TOPIC: &str = "blocks";
// Our own protocol names, so we never join another network's DHT (e.g. IPFS)
const KAD_PROTOCOL: StreamProtocol = StreamProtocol::new("/blockchain/kad/1.0.0");
const IDENTIFY_PROTOCOL: &str = "/blockchain/id/1.0.0";
const MAX_CONNECTIONS: u32 = 100;
// Stay under request-response's 10 MB response limit
const MAX_MEMPOOL_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Public nodes a fresh clone dials on start to join the network, e.g.
/// "/dns4/seed.example.com/tcp/4001/p2p/12D3KooW...". Add yours once one runs with a fixed --port.
pub const BOOTSTRAP_PEERS: &[&str] = &[];
const PING_INTERVAL: Duration = Duration::from_secs(5);
const SYNC_CHUNK_SIZE: u32 = 50;           // blocks per request
const MAX_SYNC_AHEAD: u32 = 10_000;        // max blocks scheduled past our tip at once
// shortcut: caps by count, not bytes; the codec still drops responses over 10 MB. Reorgs deeper than this fail.
const MAX_BLOCKS_PER_RESPONSE: u32 = 500;
pub const MAX_IN_FLIGHT_PER_PEER: usize = 2;   // concurrent requests per peer
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

// ─── Combined Behaviour ───────────────────────────────────────────────────────

#[derive(NetworkBehaviour)]
pub struct BlockchainBehaviour {
    pub limits: connection_limits::Behaviour,
    pub gossipsub: gossipsub::Behaviour,
    pub mdns: Toggle<mdns::tokio::Behaviour>,
    pub identify: identify::Behaviour,
    pub kad: kad::Behaviour<kad::store::MemoryStore>,
    pub autonat: autonat::Behaviour,
    pub ping: ping::Behaviour,
    pub direct_sync: request_response::cbor::Behaviour<SyncRequest, SyncResponse>,
    pub peer_info: request_response::cbor::Behaviour<PeerRequest, PeerResponse>,
}

// ─── Peer Health Tracker ──────────────────────────────────────────────────────

pub struct PeerHealthTracker {
    last_pong: HashMap<PeerId, Instant>,
    timeout: Duration,
}

impl PeerHealthTracker {
    pub fn new(ping_interval: Duration, multiplier: u32) -> Self {
        Self {
            last_pong: HashMap::new(),
            timeout: ping_interval * multiplier,
        }
    }

    pub fn record_pong(&mut self, peer_id: PeerId) {
        self.last_pong.insert(peer_id, Instant::now());
    }

    pub fn add_peer(&mut self, peer_id: PeerId) {
        self.last_pong.insert(peer_id, Instant::now());
    }

    pub fn remove_peer(&mut self, peer_id: &PeerId) {
        self.last_pong.remove(peer_id);
    }

    pub fn check_stale_peers(&self) -> Vec<PeerId> {
        let now = Instant::now();
        self.last_pong
            .iter()
            .filter(|(_, last_time)| now.duration_since(**last_time) > self.timeout)
            .map(|(peer_id, _)| *peer_id)
            .collect()
    }
}

// ─── Sync Manager (Work-Queue Scheduler) ──────────────────────────────────────

/// A request that is currently in-flight to a peer
struct InFlightRequest {
    start_height: u32,
    end_height: u32,
    sent_at: Instant,
}

pub struct SyncManager {
    /// Heights reported by peers via ChainParams
    pub peer_heights: HashMap<PeerId, u32>,
    /// Peers whose mempool we already fetched (once per connection, after catching up to them)
    pub mempool_fetched: std::collections::HashSet<PeerId>,
    /// Global work queue: chunks (start, end) we still need to fetch
    pub work_queue: VecDeque<(u32, u32)>,
    /// Per-peer in-flight requests
    in_flight: HashMap<PeerId, Vec<InFlightRequest>>,
    /// Highest height we've generated work for (avoids duplicate chunks)
    scheduled_up_to: u32,
}

impl SyncManager {
    pub fn new() -> Self {
        Self {
            peer_heights: HashMap::new(),
            mempool_fetched: std::collections::HashSet::new(),
            work_queue: VecDeque::new(),
            in_flight: HashMap::new(),
            scheduled_up_to: 0,
        }
    }

    /// Record a peer's chain height. If new target is higher, generate new work.
    pub fn record_peer_height(&mut self, peer_id: PeerId, height: u32, my_height: u32) {
        self.peer_heights.insert(peer_id, height);
        self.ensure_work_generated(my_height);
    }

    /// Remove a peer and re-queue any of its in-flight work
    pub fn remove_peer(&mut self, peer_id: &PeerId) {
        self.peer_heights.remove(peer_id);
        self.mempool_fetched.remove(peer_id);
        if let Some(requests) = self.in_flight.remove(peer_id) {
            for req in requests {
                println!("♻️  Re-queuing blocks {}-{} (peer disconnected)", req.start_height, req.end_height);
                self.work_queue.push_front((req.start_height, req.end_height));
            }
        }
    }

    /// Called when a response arrives from a peer — clears in-flight entry
    pub fn on_response(&mut self, peer: &PeerId, blocks_start: u32, blocks_end: u32) {
        if let Some(reqs) = self.in_flight.get_mut(peer) {
            reqs.retain(|r| !(r.start_height == blocks_start && r.end_height == blocks_end));
        }
    }

    /// Generate work chunks up to the max known peer height
    fn ensure_work_generated(&mut self, my_height: u32) {
        // Peer heights are unverified claims: never plan more than MAX_SYNC_AHEAD past our tip
        let target = self.peer_heights.values().max().copied().unwrap_or(0)
            .min(my_height.saturating_add(MAX_SYNC_AHEAD));
        // Start from whichever is higher: our chain tip or what we've already scheduled
        let start_from = std::cmp::max(my_height, self.scheduled_up_to).saturating_add(1);

        if target < start_from {
            return;
        }

        let mut s = start_from;
        loop {
            let e = s.saturating_add(SYNC_CHUNK_SIZE - 1).min(target);
            self.work_queue.push_back((s, e));
            if e == target {
                break;
            }
            s = e + 1;
        }
        self.scheduled_up_to = target;
    }

    /// Periodic tick: assign work to peers with capacity, retry timed-out requests.
    /// Call this every ~1s from the main loop.
    pub fn tick(
        &mut self,
        swarm: &mut Swarm<BlockchainBehaviour>,
        my_height: u32,
    ) {
        let assignments = self.plan_assignments(my_height);
        for (peer, s, e) in assignments {
            println!("  📡 Requesting blocks {}-{} from {}", s, e, peer);
            let request = SyncRequest { start_height: s, end_height: e, locators: None };
            swarm.behaviour_mut().direct_sync.send_request(&peer, request);
        }
    }

    /// Pure scheduling logic: decides which chunks to assign to which peers.
    /// Returns Vec<(peer, start_height, end_height)> — the assignments for this tick.
    /// Separated from tick() so it can be unit-tested without a Swarm.
    pub fn plan_assignments(&mut self, my_height: u32) -> Vec<(PeerId, u32, u32)> {
        // 1. Re-generate work if our chain advanced or new peers appeared
        self.ensure_work_generated(my_height);

        // 2. Check for timed-out requests → re-queue
        let mut timed_out: Vec<(PeerId, u32, u32)> = Vec::new();
        for (&peer, reqs) in &self.in_flight {
            for req in reqs {
                if req.sent_at.elapsed() > REQUEST_TIMEOUT {
                    timed_out.push((peer, req.start_height, req.end_height));
                }
            }
        }
        for (peer, s, e) in timed_out {
            println!("⏰ Request {}-{} to {} timed out, re-queuing", s, e, peer);
            if let Some(reqs) = self.in_flight.get_mut(&peer) {
                reqs.retain(|r| !(r.start_height == s && r.end_height == e));
            }
            self.work_queue.push_front((s, e));
        }

        // 3. Remove work that we already have (chain advanced past it)
        while let Some(&(s, _e)) = self.work_queue.front() {
            if s <= my_height {
                self.work_queue.pop_front();
            } else {
                break;
            }
        }

        // 4. Assign work to peers with capacity
        let eligible: Vec<PeerId> = self.peer_heights
            .iter()
            .filter(|&(_, &h)| h > my_height)
            .map(|(&pid, _)| pid)
            .collect();

        let mut assignments = Vec::new();

        for peer in eligible {
            let current = self.in_flight.entry(peer).or_insert_with(Vec::new);
            while current.len() < MAX_IN_FLIGHT_PER_PEER {
                if let Some((s, e)) = self.work_queue.pop_front() {
                    if s <= my_height {
                        continue;
                    }
                    assignments.push((peer, s, e));
                    current.push(InFlightRequest {
                        start_height: s,
                        end_height: e,
                        sent_at: Instant::now(),
                    });
                } else {
                    break;
                }
            }
        }

        assignments
    }

    /// Is the sync fully complete? (no work left, nothing in flight)
    pub fn is_idle(&self) -> bool {
        self.work_queue.is_empty()
            && self.in_flight.values().all(|v| v.is_empty())
    }

    /// Status summary for logging
    pub fn status(&self) -> String {
        let in_flight_total: usize = self.in_flight.values().map(|v| v.len()).sum();
        format!("queue={}, in_flight={}, peers={}",
                self.work_queue.len(), in_flight_total, self.peer_heights.len())
    }

    /// Number of items remaining in the work queue
    #[allow(dead_code)]
    pub fn work_queue_len(&self) -> usize {
        self.work_queue.len()
    }

    /// Number of in-flight requests for a specific peer
    #[allow(dead_code)]
    pub fn in_flight_count(&self, peer: &PeerId) -> usize {
        self.in_flight.get(peer).map_or(0, |v| v.len())
    }
}

// ─── Swarm Construction ───────────────────────────────────────────────────────

/// The node's libp2p identity, kept in a file so its peer id (part of its address) survives restarts.
pub fn load_or_create_node_key(path: &std::path::Path) -> std::io::Result<identity::Keypair> {
    match std::fs::read(path) {
        Ok(bytes) => identity::Keypair::from_protobuf_encoding(&bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("bad node key {}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = identity::Keypair::generate_ed25519();
            let bytes = key.to_protobuf_encoding().map_err(std::io::Error::other)?;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            std::io::Write::write_all(&mut opts.open(path)?, &bytes)?;
            Ok(key)
        }
        Err(e) => Err(e),
    }
}

/// Dial each address whose peer we are not connected to (addresses without /p2p/<id> are always dialed).
pub fn dial_missing(swarm: &mut Swarm<BlockchainBehaviour>, addrs: &[Multiaddr]) {
    for addr in addrs {
        let peer = addr.iter().find_map(|p| match p { Protocol::P2p(id) => Some(id), _ => None });
        if peer.is_none_or(|id| !swarm.is_connected(&id)) {
            if let Err(e) = swarm.dial(addr.clone()) {
                println!("Cannot dial {addr}: {e}");
            }
        }
    }
}

pub fn create_swarm(key: identity::Keypair, use_mdns: bool) -> Result<Swarm<BlockchainBehaviour>, Box<dyn std::error::Error>> {
    let swarm = libp2p::SwarmBuilder::with_existing_identity(key)
        .with_tokio()
        .with_tcp(
            tcp::Config::default(),
            noise::Config::new,
            yamux::Config::default,
        )?
        .with_dns()?
        .with_behaviour(|key| {
            let message_id_fn = |message: &gossipsub::Message| {
                let mut s = DefaultHasher::new();
                message.data.hash(&mut s);
                gossipsub::MessageId::from(s.finish().to_string())
            };

            let gossipsub_config = gossipsub::ConfigBuilder::default()
                .heartbeat_interval(Duration::from_secs(1))
                // Default is 64 KB; a block of ~20 transactions (ML-DSA keys and signatures) is larger
                .max_transmit_size(crate::block::MAX_BLOCK_SIZE + 64 * 1024)
                .validation_mode(gossipsub::ValidationMode::Strict)
                .validate_messages()
                .message_id_fn(message_id_fn)
                .build()
                .map_err(std::io::Error::other)?;

            let mut gossipsub = gossipsub::Behaviour::new(
                gossipsub::MessageAuthenticity::Signed(key.clone()),
                gossipsub_config,
            )?;
            // Peer scoring: each rejected message costs a peer score; at -80 its messages are ignored.
            // Delivery-rate penalties are off: a quiet network (a block every ~10s) would punish honest peers.
            let topic_score = gossipsub::TopicScoreParams {
                topic_weight: 1.0,
                mesh_message_deliveries_weight: 0.0,
                mesh_failure_penalty_weight: 0.0,
                invalid_message_deliveries_weight: -20.0,
                invalid_message_deliveries_decay: 0.99,
                ..Default::default()
            };
            let mut score = gossipsub::PeerScoreParams::default();
            score.topics.insert(get_topic().hash(), topic_score);
            gossipsub.with_peer_score(score, gossipsub::PeerScoreThresholds::default())?;

            let peer_id = key.public().to_peer_id();
            let mdns = Toggle::from(if use_mdns {
                Some(mdns::tokio::Behaviour::new(mdns::Config::default(), peer_id)?)
            } else {
                None
            });
            let identify = identify::Behaviour::new(identify::Config::new(IDENTIFY_PROTOCOL.into(), key.public()));
            let kad = kad::Behaviour::with_config(
                peer_id, kad::store::MemoryStore::new(peer_id), kad::Config::new(KAD_PROTOCOL));
            // The DHT starts as a client and serves others only once AutoNAT (peers dialing us back)
            // or --external confirms a public address, so unreachable nodes are not handed out
            let autonat = autonat::Behaviour::new(peer_id, autonat::Config::default());
            // No per-peer cap: mDNS dials every LAN address of a peer, and denied extras dropped whole links
            let limits = connection_limits::Behaviour::new(connection_limits::ConnectionLimits::default()
                .with_max_established(Some(MAX_CONNECTIONS)));

            let ping = ping::Behaviour::new(ping::Config::new().with_interval(PING_INTERVAL));

            // Direct sync: request-response with CBOR codec
            let direct_sync = request_response::cbor::Behaviour::new(
                [(
                    libp2p::StreamProtocol::new("/blockchain/sync/1.0.0"),
                    request_response::ProtocolSupport::Full,
                )],
                request_response::Config::default(),
            );
            let peer_info = request_response::cbor::Behaviour::new(
                [(StreamProtocol::new("/blockchain/status/1.0.0"), request_response::ProtocolSupport::Full)],
                request_response::Config::default(),
            );

            Ok(BlockchainBehaviour { limits, gossipsub, mdns, identify, kad, autonat, ping, direct_sync, peer_info })
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(60)))
        .build();

    Ok(swarm)
}

// ─── GossipSub Messages (reduced: only new blocks, txs, discovery) ───────────

pub fn get_topic() -> gossipsub::IdentTopic {
    gossipsub::IdentTopic::new(TOPIC)
}

/// Messages that still travel over GossipSub (broadcast)
#[derive(Debug, Serialize, Deserialize)]
pub enum NetworkMessage {
    /// A newly mined block (broadcast to all)
    Block { block: Block, request_id: String },
    /// A new transaction (broadcast to all)
    Transaction(Transaction),
}

/// Serialize and broadcast a message on the topic; failures are only logged.
pub fn publish(swarm: &mut Swarm<BlockchainBehaviour>, msg: &NetworkMessage) {
    let json = serde_json::to_string(msg).expect("Failed to serialize message");
    if let Err(e) = swarm.behaviour_mut().gossipsub.publish(get_topic(), json.as_bytes()) {
        println!("Failed to publish message: {:?}", e);
    }
}

/// Ask every connected peer for its height. Costs one message per peer, not one per node in the network.
pub fn request_status(swarm: &mut Swarm<BlockchainBehaviour>) {
    let peers: Vec<PeerId> = swarm.connected_peers().copied().collect();
    for peer in peers {
        swarm.behaviour_mut().peer_info.send_request(&peer, PeerRequest::Status);
    }
}

/// Random id so repeated requests are not dropped as gossip duplicates.
pub fn random_id() -> String {
    rand::random::<u64>().to_string()
}

// ─── Event Handling ───────────────────────────────────────────────────────────

pub fn handle_swarm_event(
    event: SwarmEvent<BlockchainBehaviourEvent>,
    swarm: &mut Swarm<BlockchainBehaviour>,
    blockchain: &mut Blockchain,
    peer_tracker: &mut PeerHealthTracker,
    sync_manager: &mut SyncManager,
) -> bool {
    match event {
        // ── mDNS: peer discovered ──
        SwarmEvent::Behaviour(BlockchainBehaviourEvent::Mdns(mdns::Event::Discovered(list))) => {
            for (peer_id, multiaddr) in list {
                if let Err(e) = swarm.dial(multiaddr.clone()) {
                    println!("Failed to dial peer {}: {:?}", peer_id, e);
                }
                println!("mDNS discovered a new peer: {peer_id} at {multiaddr}");
                swarm.behaviour_mut().gossipsub.add_explicit_peer(&peer_id);
            }
            false
        }

        // ── mDNS: peer expired ──
        SwarmEvent::Behaviour(BlockchainBehaviourEvent::Mdns(mdns::Event::Expired(list))) => {
            for (peer_id, multiaddr) in list {
                println!("mDNS peer expired: {peer_id} at {multiaddr}");
                swarm.behaviour_mut().gossipsub.remove_explicit_peer(&peer_id);
                peer_tracker.remove_peer(&peer_id);
                sync_manager.remove_peer(&peer_id);
            }
            false
        }

        // ── Identify: learn a peer's listen addresses, so the DHT can hand them to others ──
        SwarmEvent::Behaviour(BlockchainBehaviourEvent::Identify(identify::Event::Received { peer_id, info, .. })) => {
            if info.protocols.contains(&KAD_PROTOCOL) {
                for addr in info.listen_addrs {
                    swarm.behaviour_mut().kad.add_address(&peer_id, addr);
                }
            }
            false
        }

        // ── DHT: a peer we did not know yet; connect so blocks reach us from more than one peer ──
        SwarmEvent::Behaviour(BlockchainBehaviourEvent::Kad(kad::Event::RoutingUpdated { peer, is_new_peer: true, .. })) => {
            if !swarm.is_connected(&peer) {
                let _ = swarm.dial(peer);
            }
            false
        }

        SwarmEvent::Behaviour(BlockchainBehaviourEvent::Kad(kad::Event::ModeChanged { new_mode })) => {
            println!("DHT mode: {new_mode}");
            false
        }
        SwarmEvent::Behaviour(BlockchainBehaviourEvent::Autonat(autonat::Event::StatusChanged { new, .. })) => {
            println!("Reachability: {new:?}");
            false
        }

        // ── Ping ──
        SwarmEvent::Behaviour(BlockchainBehaviourEvent::Ping(ping::Event {
            peer,
            result: Ok(_),
            ..
        })) => {
            peer_tracker.record_pong(peer);
            false
        }

        SwarmEvent::Behaviour(BlockchainBehaviourEvent::Ping(ping::Event {
            peer,
            result: Err(e),
            ..
        })) => {
            println!("❌ PING failed to {}: {:?}", peer, e);
            false
        }

        // ── Direct Sync (request-response) ──
        SwarmEvent::Behaviour(BlockchainBehaviourEvent::DirectSync(event)) => {
            match event {
                request_response::Event::Message { peer, message, .. } => {
                    match message {
                        // INCOMING REQUEST: peer wants blocks from us
                        request_response::Message::Request { request, channel, .. } => {
                            println!("📥 Sync request from {}: blocks {}-{} (locators: {})",
                                     peer, request.start_height, request.end_height, request.locators.is_some());

                            let start_height = if let Some(locators) = &request.locators {
                                if let Some(ancestor) = blockchain.find_common_ancestor(locators) {
                                     println!("🔱 Common ancestor found at {}", ancestor);
                                     ancestor + 1
                                } else {
                                     request.start_height
                                }
                            } else {
                                request.start_height
                            };

                            // The range comes from the peer: clamp it to our tip and a max batch
                            let tip = blockchain.height();
                            let end_height = request.end_height
                                .min(tip)
                                .min(start_height.saturating_add(MAX_BLOCKS_PER_RESPONSE - 1));
                            let blocks: Vec<Block> = (start_height..=end_height)
                                .filter_map(|i| blockchain.block(i))
                                .collect();

                            println!("📤 Sending {} blocks to {}", blocks.len(), peer);
                            let response = SyncResponse { blocks };
                            if let Err(e) = swarm.behaviour_mut().direct_sync.send_response(channel, response) {
                                println!("Failed to send sync response: {:?}", e);
                            }
                            false
                        }

                        // INCOMING RESPONSE: we received blocks we asked for
                        request_response::Message::Response { response, .. } => {
                            let count = response.blocks.len();
                            if count > 0 {
                                let first = response.blocks.first().unwrap().index;
                                let last = response.blocks.last().unwrap().index;
                                println!("📥 Received {} blocks ({}-{}) from {}", count, first, last, peer);
                                // Clear from in-flight
                                sync_manager.on_response(&peer, first, last);
                                let (added, failure) = blockchain.try_add_block_batch(response.blocks);
                                
                                if added > 0 {
                                    println!("✅ Added {} blocks. Chain height: {}", added, blockchain.height());
                                    if sync_manager.is_idle() {
                                        println!("🎉 Sync complete! Height: {}", blockchain.height());
                                        // Caught up: the status answers now trigger the mempool fetch
                                        request_status(swarm);
                                    }
                                }
                                
                                if let Some(fail) = failure {
                                    match fail {
                                        crate::blockchain::AddBlockResult::Orphan(parent_idx) => {
                                            println!("🔍 Batch hit orphan at parent {}. Requesting from {}...", parent_idx, peer);
                                            request_block(swarm, &peer, parent_idx);
                                        }
                                        crate::blockchain::AddBlockResult::Fork => {
                                            println!("🔱 Batch detected fork from peer {}. Triggering reorg sync...", peer);
                                            let peer_height = sync_manager.peer_heights.get(&peer).copied().unwrap_or(last);
                                            let locators = blockchain.create_locator_hashes();
                                            let req = crate::sync::SyncRequest {
                                                start_height: 1, 
                                                end_height: peer_height, 
                                                locators: Some(locators),
                                            };
                                            let _ = swarm.behaviour_mut().direct_sync.send_request(&peer, req);
                                        }
                                        crate::blockchain::AddBlockResult::NeedsReorg => {
                                            println!("🔄 Chains fully diverged with peer {}. Requesting full chain...", peer);
                                            let peer_height = sync_manager.peer_heights.get(&peer).copied().unwrap_or(last);
                                            let locators = blockchain.create_locator_hashes();
                                            let req = crate::sync::SyncRequest {
                                                start_height: 1, 
                                                end_height: peer_height, 
                                                locators: Some(locators),
                                            };
                                            let _ = swarm.behaviour_mut().direct_sync.send_request(&peer, req);
                                        }
                                        _ => println!("⚠️ Batch processing stopped due to {:?}", fail),
                                    }
                                }
                                
                                if added > 0 {
                                    true // signal: chain changed
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        }
                    }
                }
                request_response::Event::OutboundFailure { peer, error, .. } => {
                    println!("⚠️  Sync request to {} failed: {:?}", peer, error);
                    // Re-queue any work assigned to this peer
                    sync_manager.remove_peer(&peer);
                    false
                }
                request_response::Event::InboundFailure { peer, error, .. } => {
                    println!("⚠️  Sync response to {} failed: {:?}", peer, error);
                    false
                }
                _ => false,
            }
        }

        // ── Peer info (request-response): height and mempool, one peer at a time ──
        SwarmEvent::Behaviour(BlockchainBehaviourEvent::PeerInfo(event)) => {
            match event {
                request_response::Event::Message { peer, message: request_response::Message::Request { request, channel, .. }, .. } => {
                    let response = match request {
                        PeerRequest::Status => PeerResponse::Status { height: blockchain.height() },
                        PeerRequest::Mempool => {
                            let mut size = 0;
                            PeerResponse::Mempool(blockchain.mempool.iter()
                                .take_while(|tx| {
                                    size += serde_json::to_vec(tx).map_or(usize::MAX, |b| b.len());
                                    size <= MAX_MEMPOOL_RESPONSE_BYTES
                                })
                                .cloned().collect())
                        }
                    };
                    if swarm.behaviour_mut().peer_info.send_response(channel, response).is_err() {
                        println!("Failed to answer {} (connection closed)", peer);
                    }
                    false
                }
                request_response::Event::Message { peer, message: request_response::Message::Response { response, .. }, .. } => {
                    match response {
                        PeerResponse::Status { height } => {
                            println!("Peer {} is at height {}", peer, height);
                            let my_height = blockchain.height();
                            sync_manager.record_peer_height(peer, height, my_height);
                            // Its pending transactions spend coins from its chain: fetch them only once we have that chain
                            if height <= my_height && sync_manager.mempool_fetched.insert(peer) {
                                swarm.behaviour_mut().peer_info.send_request(&peer, PeerRequest::Mempool);
                            }
                        }
                        PeerResponse::Mempool(transactions) => {
                            let added = transactions.into_iter().filter(|tx| blockchain.add_to_mempool(tx.clone())).count();
                            if added > 0 {
                                println!("📥 Received {} new mempool transactions", added);
                            }
                        }
                    }
                    false
                }
                request_response::Event::OutboundFailure { peer, error, .. } => {
                    println!("⚠️  Status request to {} failed: {:?}", peer, error);
                    false
                }
                _ => false,
            }
        }

        // ── GossipSub (broadcasts: new blocks and transactions) ──
        SwarmEvent::Behaviour(BlockchainBehaviourEvent::Gossipsub(event)) => {
            match event {
                gossipsub::Event::Message { propagation_source: peer_id, message_id, message } => {
                    use crate::blockchain::AddBlockResult;
                    use gossipsub::MessageAcceptance::{Accept, Ignore, Reject};
                    // Messages are held until we report on them: only what we checked travels on,
                    // and peers that send invalid data lose score until they are ignored.
                    let (chain_changed, acceptance) = match serde_json::from_slice::<NetworkMessage>(&message.data) {
                        // New mined block (gossip broadcast)
                        Ok(NetworkMessage::Block { block, request_id: _ }) => {
                            // Peer definitely has this block, so they are at least at this height
                            let my_height = blockchain.height() + 1;
                            sync_manager.record_peer_height(peer_id, block.index, my_height);

                            match blockchain.try_add_block(block.clone()) {
                                AddBlockResult::Added => {
                                    println!("\n⛏️  New block {} from peer {}", block.index, peer_id);
                                    println!("Chain height: {}", blockchain.height());
                                    (true, Accept)
                                }
                                AddBlockResult::Buffered => {
                                    let my_height = blockchain.height() + 1;
                                    if block.index > my_height {
                                        println!("📦 Buffered future block {}. Triggering priority sync for {}-{}...", 
                                            block.index, my_height, block.index - 1);
                                        // Force re-request of the start of the missing gap
                                        let gap_end = (block.index - 1).min(my_height.saturating_add(SYNC_CHUNK_SIZE - 1));
                                        sync_manager.work_queue.push_front((my_height, gap_end));
                                    }
                                    (false, Ignore)
                                },
                                AddBlockResult::Exists => (false, Ignore),
                                // Blocks we cannot check yet are not forwarded; nodes further away
                                // catch up through the 30s status poll and sync instead
                                AddBlockResult::Orphan(parent_idx) => {
                                    println!("🔍 Asking {} for parent block {}", peer_id, parent_idx);
                                    request_block(swarm, &peer_id, parent_idx);
                                    (false, Ignore)
                                }
                                AddBlockResult::Fork => {
                                    println!("🔱 Fork detected from peer {}. Triggering reorg sync...", peer_id);
                                    let peer_height = sync_manager.peer_heights.get(&peer_id).copied().unwrap_or(block.index);
                                    let locators = blockchain.create_locator_hashes();
                                    let req = crate::sync::SyncRequest {
                                        start_height: 1, 
                                        end_height: peer_height, 
                                        locators: Some(locators),
                                    };
                                    let _ = swarm.behaviour_mut().direct_sync.send_request(&peer_id, req);
                                    (false, Ignore)
                                }
                                AddBlockResult::Invalid => {
                                    println!("Block {} from {} rejected.", block.index, peer_id);
                                    (false, Reject)
                                }
                                // Only a batch reports this, never a single block
                                AddBlockResult::NeedsReorg => (false, Ignore),
                            }
                        }

                        // Transaction; a refused one may only conflict with a tx we saw first, so it is not punished
                        Ok(NetworkMessage::Transaction(tx)) => {
                            if blockchain.add_to_mempool(tx) {
                                println!("Transaction received and added to mempool.");
                                (false, Accept)
                            } else {
                                (false, Ignore)
                            }
                        }

                        Err(e) => {
                            println!("Failed to deserialize gossip from {}: {}", peer_id, e);
                            (false, Reject)
                        }
                    };
                    let _ = swarm.behaviour_mut().gossipsub.report_message_validation_result(&message_id, &peer_id, acceptance);
                    chain_changed
                }

                _ => false,
            }
        }

        // ── Connection lifecycle ──
        SwarmEvent::NewListenAddr { address, .. } => {
            println!("Listening on {address}");
            false
        }
        SwarmEvent::ConnectionEstablished { peer_id, num_established, .. } => {
            println!("Connection established with {}", peer_id);
            peer_tracker.add_peer(peer_id);
            // A new peer: ask it (only it) for its height; its mempool follows once we caught up
            if num_established.get() == 1 {
                swarm.behaviour_mut().peer_info.send_request(&peer_id, PeerRequest::Status);
            }
            false
        }
        SwarmEvent::ConnectionClosed { peer_id, cause, num_established, .. } => {
            if num_established > 0 {
                return false;
            }
            println!("Connection closed with {}: {:?}", peer_id, cause);
            peer_tracker.remove_peer(&peer_id);
            sync_manager.remove_peer(&peer_id);
            false
        }
        SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
            println!("Outgoing connection error to {:?}: {:?}", peer_id, error);
            false
        }
        _ => false,
    }
}

// ─── Stale Peer Cleanup ──────────────────────────────────────────────────────

pub fn check_and_disconnect_stale_peers(
    swarm: &mut Swarm<BlockchainBehaviour>,
    peer_tracker: &mut PeerHealthTracker,
) {
    let stale_peers = peer_tracker.check_stale_peers();

    for peer_id in stale_peers {
        println!("⚠️  Peer {} is stale, disconnecting...", peer_id);

        if let Err(e) = swarm.disconnect_peer_id(peer_id) {
            println!("Failed to disconnect peer {}: {:?}", peer_id, e);
        } else {
            peer_tracker.remove_peer(&peer_id);
        }
    }
}
// Helper to request a single block from a peer
pub fn request_block(
    swarm: &mut Swarm<BlockchainBehaviour>,
    peer: &PeerId,
    height: u32
) {
    let request = SyncRequest { start_height: height, end_height: height, locators: None };
    swarm.behaviour_mut().direct_sync.send_request(peer, request);
    println!("📡 Requesting orphan parent block {} from {}", height, peer);
}
