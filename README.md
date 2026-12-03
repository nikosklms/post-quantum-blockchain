# Post-Quantum Blockchain

A quantum-resistant PoW blockchain implementation in Rust, featuring:

- **Post-Quantum Cryptography**: Uses **ML-DSA-65** signatures (NIST FIPS 204, via AWS's `aws-lc-rs`) for transaction security, resistant to Shor's algorithm.
- **Nakamoto Consensus**: Longest Chain Rule with readjusting difficulty.
- **P2P Networking (Local)**: Decentralized peer discovery via `libp2p`.
- **Fork Resolution**: Robust chain reorganization to resolve forks and maintain consensus.
- **UTXO Model**: Unspent Transaction Output model for tracking balances.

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

