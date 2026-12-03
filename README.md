# Post-Quantum Blockchain

A quantum-resistant PoW blockchain implementation in Rust, featuring:

- **Post-Quantum Cryptography**: Uses **ML-DSA-65** signatures (NIST FIPS 204, via AWS's `aws-lc-rs`) for transaction security, resistant to Shor's algorithm.
- **Nakamoto Consensus**: Longest Chain Rule with readjusting difficulty.
- **P2P Networking**: `libp2p` with mDNS on the local network and a Kademlia DHT over the internet.
- **Fork Resolution**: Robust chain reorganization to resolve forks and maintain consensus.
- **UTXO Model**: Unspent Transaction Output model for tracking balances.
- **Disk-backed chain**: full blocks stay in the chain file; memory holds a small header per block (about 34 MB for 100,000 blocks), and reorgs up to 1,000 blocks deep are undone in memory.

This is a complete **Full Node** implementation featuring **Quantum Resistance** by replacing standard ECDSA with **ML-DSA-65** signatures. It protects against future quantum computer attacks while providing a fully functional P2P node with wallet, mempool, and blockchain management.

Every public key, signature, address and wallet file starts with a one-byte **algorithm ID** (`1` = ML-DSA-65), so another signature scheme can be added later without breaking existing keys.

Coins are sent to an **address**: the algorithm ID plus the SHA-256 hash of the public key, 44 characters in URL-safe base64. The full public key only appears on-chain when its coins are first spent.

> [!NOTE]
> **FIPS-certified build**: `aws-lc-rs` can be built against AWS-LC's FIPS 140-3 validated module with its `fips` feature (requires Go and CMake at build time). Check that the module version you build against holds an active NIST CMVP certificate covering ML-DSA.

### Running a Node
To run a node (e.g., node1), specify its data directory:
```bash
cargo run --release -- --datadir node1
```

### Joining over the internet
Nodes on the same network find each other automatically (mDNS). Over the internet, a new node needs the address of one node that is already running; the DHT then finds the rest.

**Run a public node** (a server with a public IP, or a home PC with the TCP port forwarded on the router):
```bash
cargo run --release -- --datadir node1 --port 4001
```
It prints `Peer ID: 12D3KooW...`. Its address is `/ip4/<public IP>/tcp/4001/p2p/<Peer ID>`, or `/dns4/<domain>/tcp/4001/p2p/<Peer ID>`. The peer ID is kept in `<datadir>/node_key`, so the address stays the same across restarts.

**Join from anywhere:**
```bash
cargo run --release -- --datadir node1 --peer /ip4/203.0.113.7/tcp/4001/p2p/12D3KooW...
```
`--peer` can be given several times. To make fresh clones join with no flags, add public node addresses to `BOOTSTRAP_PEERS` in `src/network.rs`.

Nodes test whether they can be reached from outside (AutoNAT: peers try to dial them back). Only reachable nodes are handed out to others by the DHT. With port forwarding, or when the node is the first public one, say so directly with `--external /ip4/<public IP>/tcp/4001`.

A node behind a home router without port forwarding can still mine and sync: it connects out to public nodes, but others cannot connect to it. `--no-mdns` turns off local discovery (useful on a server).

**At scale:** new blocks and transactions spread through gossipsub, and each node checks a message before passing it on, so invalid data stops at the first honest node. Peers that send invalid data lose score and are then ignored. Heights and pending transactions are asked from directly connected peers only (at most 100), so a node's traffic does not grow with the size of the network.

