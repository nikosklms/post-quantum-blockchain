use serde::{Deserialize, Serialize};
use crate::block::Block;

/// Direct sync request: ask a specific peer for blocks in a height range
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncRequest {
    pub start_height: u32,
    pub end_height: u32,
    pub locators: Option<Vec<String>>,
}

/// Direct sync response: a batch of blocks
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResponse {
    pub blocks: Vec<Block>,
}

/// Direct question to one connected peer (instead of a broadcast to the whole network)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PeerRequest {
    Status,
    Mempool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PeerResponse {
    Status { height: u32 },
    Mempool(Vec<crate::transaction::Transaction>),
}
