#[cfg(test)]
mod tests {
    use crate::blockchain::{AddBlockResult, Blockchain};
    use crate::block::Block;
    use crate::transaction::*;
    use crate::wallet::*;
    use crate::network::{SyncManager, MAX_IN_FLIGHT_PER_PEER};
    use libp2p::PeerId;
    use std::collections::HashMap;
    use std::fs;
    use aws_lc_rs::encoding::AsRawBytes;
    use aws_lc_rs::signature::{KeyPair, PqdsaKeyPair, ML_DSA_65_SIGNING};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
    use sha2::{Digest, Sha256};

    // ═══════════════════════════════════════════════════════════════════════
    //  Helpers
    // ═══════════════════════════════════════════════════════════════════════

    /// Helper: build a valid chain of `n` blocks on top of genesis.
    fn build_valid_chain(n: u32, filename: &str) -> Vec<Block> {
        let _ = std::fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        for _ in 0..n {
            bc.add_block(vec![]);
        }
        bc.blocks_from(1)
    }

    /// Create N distinct fake PeerIds
    fn fake_peers(n: usize) -> Vec<PeerId> {
        (0..n).map(|_| PeerId::random()).collect()
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Transaction Tests
    // ═══════════════════════════════════════════════════════════════════════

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

    // ═══════════════════════════════════════════════════════════════════════
    //  Wallet Tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn test_unreadable_wallet_is_not_overwritten() {
        let path = "test_wallet_short.bin";
        let _ = fs::remove_file(path);
        fs::write(path, b"truncated").unwrap();

        assert!(Wallet::new_from_file(path).is_err());
        assert_eq!(fs::read(path).unwrap(), b"truncated", "Existing file must be left alone");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn test_missing_wallet_is_created_and_reloads() {
        let path = "test_wallet_new.bin";
        let _ = fs::remove_file(path);

        let created = Wallet::new_from_file(path).unwrap();
        let loaded = Wallet::new_from_file(path).unwrap();
        assert_eq!(created.get_public_key(), loaded.get_public_key());

        let _ = fs::remove_file(path);
    }

    #[test]
    fn test_sign_and_verify_round_trip() {
        let alice = Wallet::new();
        let bob = Wallet::new();
        let sig = alice.sign(b"pay bob 5");

        assert!(Wallet::verify(b"pay bob 5", &sig, &alice.get_public_key()));
        assert!(!Wallet::verify(b"pay bob 6", &sig, &alice.get_public_key()), "other message");
        assert!(!Wallet::verify(b"pay bob 5", &sig, &bob.get_public_key()), "other key");
    }

    #[test]
    fn test_only_canonical_encoding_verifies() {
        let alice = Wallet::new();
        let sig = B64.decode(alice.sign(b"msg")).unwrap();
        let pk = B64.decode(alice.get_public_key()).unwrap();
        let check = |sig: &[u8], pk: &[u8]| Wallet::verify(b"msg", &B64.encode(sig), &B64.encode(pk));
        let with = |bytes: &[u8], f: &dyn Fn(&mut Vec<u8>)| { let mut b = bytes.to_vec(); f(&mut b); b };

        assert!(check(&sig, &pk));
        // Unknown algorithm ID on the key or the signature
        assert!(!check(&sig, &with(&pk, &|b| b[0] = 2)));
        assert!(!check(&with(&sig, &|b| b[0] = 2), &pk));
        // Extra or missing bytes
        assert!(!check(&sig, &with(&pk, &|b| b.push(0))));
        assert!(!check(&with(&sig, &|b| b.push(0)), &pk));
        assert!(!check(&with(&sig, &|b| { b.pop(); }), &pk));
        // Same bytes in a non-canonical text form (padding, standard alphabet)
        assert!(!Wallet::verify(b"msg", &format!("{}=", B64.encode(&sig)), &B64.encode(&pk)));
        // Sizes: 1 ID byte + ML-DSA-65 key (1952) and signature (3309)
        assert_eq!((pk.len(), sig.len()), (1 + 1952, 1 + 3309));
    }

    #[test]
    fn test_address_is_short_hash_of_key() {
        let alice = Wallet::new();
        let address = alice.get_address();

        assert_eq!(address.len(), 44, "1 ID byte + 32-byte hash in base64");
        assert!(Wallet::is_valid_address(&address));
        assert_eq!(Wallet::address_of(&alice.get_public_key()), Some(address.clone()));
        assert_ne!(Wallet::new().get_address(), address);
        assert!(!Wallet::is_valid_address(&alice.get_public_key()), "a public key is not an address");
        assert!(!Wallet::is_valid_address("not-an-address"));
    }

    /// NIST ACVP known-answer tests: proves aws-lc-rs computes ML-DSA-65 exactly as FIPS 204 says.
    #[test]
    fn test_nist_ml_dsa_65_vectors() {

        let doc: serde_json::Value =
            serde_json::from_str(include_str!("test_vectors/ml_dsa_65_nist.json")).unwrap();
        let unhex = |v: &serde_json::Value| hex::decode(v.as_str().unwrap()).unwrap();
        let sha = |b: &[u8]| hex::encode(Sha256::digest(b));

        // keyGen: the same seed must give exactly NIST's public and private key
        let keygen = doc["keygen"].as_array().unwrap();
        assert_eq!(keygen.len(), 25);
        for case in keygen {
            let kp = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &unhex(&case["seed"])).unwrap();
            let sk = kp.private_key().as_raw_bytes().unwrap();
            assert_eq!(sha(kp.public_key().as_ref()), case["pk_sha256"].as_str().unwrap().to_lowercase(), "pk, tcId {}", case["tcId"]);
            assert_eq!(sha(sk.as_ref()), case["sk_sha256"].as_str().unwrap().to_lowercase(), "sk, tcId {}", case["tcId"]);
        }

        // sigVer: verification must give NIST's verdict, also through our encoding
        for case in doc["sigver"].as_array().unwrap() {
            let encode = |field: &str| B64.encode([vec![ALG_ML_DSA_65], unhex(&case[field])].concat());
            let ok = Wallet::verify(&unhex(&case["message"]), &encode("signature"), &encode("pk"));
            assert_eq!(ok, case["testPassed"].as_bool().unwrap(), "sigVer tcId {}", case["tcId"]);
        }
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Blockchain Tests
    // ═══════════════════════════════════════════════════════════════════════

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
            a.forget_undo(); // as if block 2 were deeper than the undo we keep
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

    // ═══════════════════════════════════════════════════════════════════════
    //  Exploit Tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn test_overflowing_output_sum_exploit() {
        let filename = "test_exploit_overflow.json";
        let _ = fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        let bob = Wallet::new();

        let coinbase = Transaction::new_coinbase(&alice.get_address(), 1);
        bc.add_block(vec![coinbase]);

        // Alice adds an output of u64::MAX: a wrapping sum would come out below her 50-coin input
        let (inputs, _) = bc.find_spendable_outputs(&alice.get_address(), 50 * COIN);
        let mut tx = Transaction::new(inputs, &bob.get_address(), 1, &alice);
        tx.outputs.push(TxOutput { amount: u64::MAX, recipient: bob.get_address() });
        tx.id = tx.calculate_hash();
        tx.witnesses[0].signature = alice.sign(tx.id.as_bytes());

        assert!(!bc.add_to_mempool(tx), "VULNERABILITY: overflowing output sum was accepted!");

        let _ = fs::remove_file(filename);
    }

    #[test]
    fn test_zero_amount_output_rejected() {
        let filename = "test_exploit_zero.json";
        let _ = fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        let bob = Wallet::new();

        let coinbase = Transaction::new_coinbase(&alice.get_address(), 1);
        bc.add_block(vec![coinbase]);

        let (inputs, _) = bc.find_spendable_outputs(&alice.get_address(), 50 * COIN);
        let mut tx = Transaction::new(inputs, &bob.get_address(), 50 * COIN, &alice);
        tx.outputs[0].amount = 0;
        tx.id = tx.calculate_hash();
        tx.witnesses[0].signature = alice.sign(tx.id.as_bytes());

        assert!(!bc.add_to_mempool(tx), "Zero-amount output was accepted!");

        let _ = fs::remove_file(filename);
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Sync Manager Tests
    // ═══════════════════════════════════════════════════════════════════════


    #[test]
    fn test_single_peer_gets_limited_work() {
        // With 1 peer and 1000 blocks, only MAX_IN_FLIGHT_PER_PEER chunks assigned per tick
        let mut sm = SyncManager::new();
        let peers = fake_peers(1);

        sm.record_peer_height(peers[0], 1000, 0);
        let assignments = sm.plan_assignments(0);

        // Should only get MAX_IN_FLIGHT_PER_PEER (2) assignments, not all 20 chunks
        assert_eq!(assignments.len(), MAX_IN_FLIGHT_PER_PEER,
            "Single peer should only get {} requests per tick", MAX_IN_FLIGHT_PER_PEER);

        // Work queue should still have remaining chunks
        assert!(sm.work_queue_len() > 0,
            "Remaining work should stay in queue for next tick");
    }

    #[test]
    fn test_work_distributed_across_three_peers() {
        // With 3 peers and 1000 blocks, work should spread across all peers
        let mut sm = SyncManager::new();
        let peers = fake_peers(3);

        for &p in &peers {
            sm.record_peer_height(p, 1000, 0);
        }

        let assignments = sm.plan_assignments(0);

        // Each peer should get MAX_IN_FLIGHT_PER_PEER assignments
        // Total: 3 peers × 2 = 6 assignments per tick
        assert_eq!(assignments.len(), 3 * MAX_IN_FLIGHT_PER_PEER);

        // Verify EACH peer got work (not all to one peer)
        for &p in &peers {
            let peer_assignments: Vec<_> = assignments.iter().filter(|(pid, _, _)| *pid == p).collect();
            assert_eq!(peer_assignments.len(), MAX_IN_FLIGHT_PER_PEER,
                "Each peer should get exactly {} chunks", MAX_IN_FLIGHT_PER_PEER);
        }
    }

    #[test]
    fn test_late_peer_gets_work_on_next_tick() {
        // Tick 1: only Peer A known → gets 2 chunks
        // Peer B joins
        // Tick 2: both A and B get chunks → B was not left out
        let mut sm = SyncManager::new();
        let peers = fake_peers(2);

        // Only Peer A at first
        sm.record_peer_height(peers[0], 1000, 0);
        let tick1 = sm.plan_assignments(0);
        assert_eq!(tick1.len(), MAX_IN_FLIGHT_PER_PEER);
        assert!(tick1.iter().all(|(p, _, _)| *p == peers[0]), "Tick 1: only Peer A");

        // Peer B joins late
        sm.record_peer_height(peers[1], 1000, 0);

        // Simulate Peer A completing its requests
        for (_, s, e) in &tick1 {
            sm.on_response(&peers[0], *s, *e);
        }

        let tick2 = sm.plan_assignments(0);

        // Both peers should get work now
        let a_work: Vec<_> = tick2.iter().filter(|(p, _, _)| *p == peers[0]).collect();
        let b_work: Vec<_> = tick2.iter().filter(|(p, _, _)| *p == peers[1]).collect();
        assert!(!a_work.is_empty(), "Peer A should get more work");
        assert!(!b_work.is_empty(), "Late Peer B should also get work");
    }

    #[test]
    fn test_peer_disconnect_requeues_work() {
        let mut sm = SyncManager::new();
        let peers = fake_peers(2);

        sm.record_peer_height(peers[0], 500, 0);
        sm.record_peer_height(peers[1], 500, 0);

        // Tick: both get work
        let _tick1 = sm.plan_assignments(0);
        let initial_queue = sm.work_queue_len();

        // Peer 0 disconnects
        let a_in_flight = sm.in_flight_count(&peers[0]);
        assert!(a_in_flight > 0, "Peer A should have in-flight requests");

        sm.remove_peer(&peers[0]);

        // Peer A's work should be re-queued
        let queue_after = sm.work_queue_len();
        assert_eq!(queue_after, initial_queue + a_in_flight,
            "Disconnected peer's in-flight work should be re-queued");

        // Next tick: only Peer B gets work (including re-queued chunks)
        let tick2 = sm.plan_assignments(0);
        assert!(tick2.iter().all(|(p, _, _)| *p == peers[1]),
            "After disconnect, only Peer B should receive work");
    }

    #[test]
    fn test_full_sync_1000_blocks_parallel_drain() {
        // Simulate a complete sync of 1000 blocks across 4 peers
        // Prove all work gets assigned and drained across multiple ticks
        let mut sm = SyncManager::new();
        let peers = fake_peers(4);

        for &p in &peers {
            sm.record_peer_height(p, 1000, 0);
        }

        let mut total_assigned: Vec<(PeerId, u32, u32)> = Vec::new();
        let mut tick_count = 0;

        // Simulate tick loop: assign, "complete" all requests, repeat
        loop {
            let assignments = sm.plan_assignments(0);
            if assignments.is_empty() && sm.is_idle() {
                break;
            }

            // Record all assignments
            for &(p, s, e) in &assignments {
                total_assigned.push((p, s, e));
                // Simulate instant completion
                sm.on_response(&p, s, e);
            }

            tick_count += 1;
            assert!(tick_count < 100, "Sync should complete in reasonable ticks");
        }

        // Verify: all 1000 blocks were covered
        let mut covered: Vec<bool> = vec![false; 1001]; // index 0 unused
        for (_, s, e) in &total_assigned {
            for h in *s..=*e {
                assert!(!covered[h as usize], "Block {} assigned twice!", h);
                covered[h as usize] = true;
            }
        }
        for h in 1..=1000 {
            assert!(covered[h], "Block {} was never assigned!", h);
        }

        // Verify: work was distributed, not all to one peer
        let mut per_peer_blocks: HashMap<PeerId, u32> = HashMap::new();
        for (p, s, e) in &total_assigned {
            *per_peer_blocks.entry(*p).or_insert(0) += e - s + 1;
        }

        println!("\n📊 Sync distribution across {} ticks:", tick_count);
        for (p, count) in &per_peer_blocks {
            println!("  Peer {}: {} blocks", p, count);
        }
        assert_eq!(per_peer_blocks.len(), 4, "All 4 peers should have participated");

        // Each peer should have a fair share — not all work on one peer
        // With 4 peers, no peer should have more than 40% of total work
        // (In the OLD design, 1 peer would have 100%)
        let total: u32 = per_peer_blocks.values().sum();
        assert_eq!(total, 1000, "All 1000 blocks should be assigned");
        for (&p, &count) in &per_peer_blocks {
            let share = (count as f64 / total as f64) * 100.0;
            println!("  Peer {} share: {:.1}%", p, share);
            assert!(count >= 100, "Each peer should have at least 100 blocks (got {})", count);
            assert!(count <= 400, "No peer should have more than 400 blocks (got {})", count);
        }
    }

    #[test]
    fn test_partial_sync_skips_known_blocks() {
        let mut sm = SyncManager::new();
        let peers = fake_peers(1);
        let peer = peers[0];

        // Scenario: 
        // My Height: 100 (I have blocks 0-100)
        // Peer Height: 105 (Peer has 0-105)
        // Expected: Request blocks 101-105.
        // NOT 0-105.

        sm.record_peer_height(peer, 105, 100);
        let assignments = sm.plan_assignments(100);

        assert_eq!(assignments.len(), 1, "Should generate exactly 1 request chunk");
        let (p, start, end) = assignments[0];
        assert_eq!(p, peer);
        assert_eq!(start, 101, "Should start requesting from 101 (my_height + 1)");
        assert_eq!(end, 105, "Should end at peer height");
    }

    #[test]
    fn test_huge_claimed_height_is_capped() {
        // A peer claiming u32::MAX used to loop forever (or panic) while filling memory
        let mut sm = SyncManager::new();
        let peer = fake_peers(1)[0];

        sm.record_peer_height(peer, u32::MAX, 0);

        assert_eq!(sm.work_queue_len(), 200, "Only 10_000 blocks (200 chunks of 50) should be planned");
        assert_eq!(sm.work_queue.back().copied(), Some((9_951, 10_000)));
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Chain Divergence and Reorg Tests
    // ═══════════════════════════════════════════════════════════════════════

    /// Remove a test's chain file and its mempool file.
    fn remove_chain(filename: &str) {
        let _ = fs::remove_file(filename);
        let _ = fs::remove_file(format!("{filename}.mempool"));
    }

    #[test]
    fn test_full_chain_divergence_reorg() {
        // Two chains from the same genesis but different blocks from height 1.
        let (filename_a, filename_b) = ("test_diverge_a.json", "test_diverge_b.json");
        remove_chain(filename_a);
        remove_chain(filename_b);

        let mut chain_a = Blockchain::new(filename_a);
        for _ in 0..3 {
            chain_a.add_block(vec![]);
        }
        let mut chain_b = Blockchain::new(filename_b);
        let alice = Wallet::new();
        chain_b.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        for _ in 0..5 {
            chain_b.add_block(vec![]);
        }
        assert_ne!(chain_a.block(1).unwrap().hash, chain_b.block(1).unwrap().hash);

        // Step 1: A receives blocks above its height → NeedsReorg
        let (added, failure) = chain_a.try_add_block_batch(chain_b.blocks_from(4));
        assert_eq!(added, 0);
        assert!(matches!(failure, Some(AddBlockResult::NeedsReorg)));

        // Step 2: A receives the full chain from the peer → successful reorg
        let (added, failure) = chain_a.try_add_block_batch(chain_b.blocks_from(1));
        assert!(failure.is_none(), "Reorg should succeed, got: {:?}", failure);
        assert_eq!(added, 6);
        assert_eq!(chain_a.tip().hash, chain_b.tip().hash);
        assert!(chain_a.validate_chain());

        remove_chain(filename_a);
        remove_chain(filename_b);
    }

    #[test]
    fn test_different_genesis_rejected() {
        // A longer chain whose block 1 builds on another network's genesis never replaces ours.
        let (filename_a, filename_b) = ("test_diff_genesis_a.json", "test_diff_genesis_b.json");
        remove_chain(filename_a);
        remove_chain(filename_b);

        let mut chain_a = Blockchain::new(filename_a);
        chain_a.add_block(vec![]);
        chain_a.add_block(vec![]);
        let tip = chain_a.tip().hash.clone();

        let mut chain_b = Blockchain::new(filename_b);
        let alice = Wallet::new();
        for i in 0..6 {
            chain_b.add_block(vec![Transaction::new_coinbase(&alice.get_address(), i + 1)]);
        }
        let mut foreign = chain_b.blocks_from(1);
        foreign[0].previous_hash = "FOREIGN_GENESIS_HASH".to_string();

        let (added, failure) = chain_a.try_add_block_batch(foreign);
        assert_eq!(added, 0);
        assert!(matches!(failure, Some(AddBlockResult::NeedsReorg)));
        assert_eq!(chain_a.tip().hash, tip, "our chain must be untouched");

        remove_chain(filename_a);
        remove_chain(filename_b);
    }

    #[test]
    fn test_reorg_rejects_equal_length() {
        let (filename_a, filename_b) = ("test_replace_eq_a.json", "test_replace_eq_b.json");
        remove_chain(filename_a);
        remove_chain(filename_b);

        let mut chain_a = Blockchain::new(filename_a);
        chain_a.add_block(vec![]);
        chain_a.add_block(vec![]);
        let tip = chain_a.tip().hash.clone();

        let mut chain_b = Blockchain::new(filename_b);
        let alice = Wallet::new();
        chain_b.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        chain_b.add_block(vec![]);
        assert_eq!(chain_a.height(), chain_b.height());

        let (added, failure) = chain_a.try_add_block_batch(chain_b.blocks_from(1));
        assert_eq!(added, 0);
        assert!(failure.is_some(), "a branch of equal length must not replace ours");
        assert_eq!(chain_a.tip().hash, tip);

        remove_chain(filename_a);
        remove_chain(filename_b);
    }

    #[test]
    fn test_reorg_rejects_shorter() {
        let (filename_a, filename_b) = ("test_replace_short_a.json", "test_replace_short_b.json");
        remove_chain(filename_a);
        remove_chain(filename_b);

        let mut chain_a = Blockchain::new(filename_a);
        for _ in 0..5 {
            chain_a.add_block(vec![]);
        }
        let tip = chain_a.tip().hash.clone();
        let mut chain_b = Blockchain::new(filename_b);
        chain_b.add_block(vec![]);

        let (added, failure) = chain_a.try_add_block_batch(chain_b.blocks_from(1));
        assert_eq!(added, 0);
        assert!(failure.is_some(), "a shorter branch must not replace ours");
        assert_eq!(chain_a.tip().hash, tip);

        remove_chain(filename_a);
        remove_chain(filename_b);
    }

    #[test]
    fn test_reorg_rejects_invalid_chain() {
        let filename = "test_replace_invalid.json";
        remove_chain(filename);
        let mut bc = Blockchain::new(filename);
        bc.add_block(vec![]);
        bc.add_block(vec![]);
        let tip = bc.tip().hash.clone();

        // A longer branch from block 1 whose blocks have no valid proof of work
        let mut fake: Vec<Block> = Vec::new();
        let mut prev = bc.block(1).unwrap().hash;
        for i in 2..6 {
            let mut block = Block::new(i, vec![], prev, bc.get_difficulty());
            block.hash = format!("fake_hash_{}", i);
            prev = block.hash.clone();
            fake.push(block);
        }

        let (added, failure) = bc.try_add_block_batch(fake);
        assert_eq!(added, 0);
        assert!(failure.is_some(), "a branch with invalid blocks must be refused");
        assert_eq!(bc.tip().hash, tip, "original chain should be untouched");
        assert_eq!(bc.height(), 2);

        remove_chain(filename);
    }

    #[test]
    fn test_utxo_set_correct_after_reorg_with_transactions() {
        let (filename_a, filename_b) = ("test_utxo_reorg_a.json", "test_utxo_reorg_b.json");
        remove_chain(filename_a);
        remove_chain(filename_b);
        let (alice, bob) = (Wallet::new(), Wallet::new());

        // Chain A: coinbase to Alice + 1 empty block
        let mut chain_a = Blockchain::new(filename_a);
        chain_a.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        chain_a.add_block(vec![]);
        assert_eq!(chain_a.get_balance(&alice.get_address()), 50 * COIN);

        // Chain B: coinbase to Bob + 3 more blocks (longer)
        let mut chain_b = Blockchain::new(filename_b);
        chain_b.add_block(vec![Transaction::new_coinbase(&bob.get_address(), 1)]);
        for _ in 0..3 {
            chain_b.add_block(vec![]);
        }

        let (added, failure) = chain_a.try_add_block_batch(chain_b.blocks_from(1));
        assert!(failure.is_none(), "Reorg should succeed");
        assert_eq!(added, 4);
        assert_eq!(chain_a.get_balance(&alice.get_address()), 0, "Alice's coinbase should be gone after reorg");
        assert_eq!(chain_a.get_balance(&bob.get_address()), 50 * COIN, "Bob's coinbase should be present after reorg");

        remove_chain(filename_a);
        remove_chain(filename_b);
    }

    #[test]
    fn test_multiple_sequential_reorgs() {
        // A adopts B, then adopts C (even longer)
        let (fa, fb, fc) = ("test_multi_reorg_a.json", "test_multi_reorg_b.json", "test_multi_reorg_c.json");
        for f in [fa, fb, fc] {
            remove_chain(f);
        }
        let (alice, bob) = (Wallet::new(), Wallet::new());

        let mut chain_a = Blockchain::new(fa);
        chain_a.add_block(vec![]);
        chain_a.add_block(vec![]);

        let mut chain_b = Blockchain::new(fb);
        chain_b.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        for _ in 0..3 {
            chain_b.add_block(vec![]);
        }
        let (_, failure) = chain_a.try_add_block_batch(chain_b.blocks_from(1));
        assert!(failure.is_none(), "First reorg should succeed");
        assert_eq!(chain_a.height(), 4);
        assert_eq!(chain_a.get_balance(&alice.get_address()), 50 * COIN);

        let mut chain_c = Blockchain::new(fc);
        chain_c.add_block(vec![Transaction::new_coinbase(&bob.get_address(), 1)]);
        for _ in 0..6 {
            chain_c.add_block(vec![]);
        }
        let (_, failure) = chain_a.try_add_block_batch(chain_c.blocks_from(1));
        assert!(failure.is_none(), "Second reorg should succeed");
        assert_eq!(chain_a.height(), 7);
        assert_eq!(chain_a.get_balance(&alice.get_address()), 0, "chain B's coinbase is gone");
        assert_eq!(chain_a.get_balance(&bob.get_address()), 50 * COIN, "chain C's coinbase is active");
        assert!(chain_a.validate_chain());

        for f in [fa, fb, fc] {
            remove_chain(f);
        }
    }

    #[test]
    fn test_drain_pending_discards_invalid_buffered_block() {
        let filename = "test_drain_invalid.json";
        remove_chain(filename);
        let blocks = build_valid_chain(3, "test_drain_helper.json");
        let mut bc = Blockchain::new(filename);

        bc.try_add_block(blocks[0].clone());
        assert_eq!(bc.height(), 1);

        // A buffered block 2 with a wrong parent: drain_pending must discard it
        let mut bad_block = blocks[1].clone();
        bad_block.previous_hash = "INVALID_PARENT_HASH".to_string();
        bad_block.hash = bad_block.calculate_hash();
        bc.pending_blocks.insert(2, bad_block);
        bc.drain_pending();

        assert_eq!(bc.height(), 1);
        assert!(bc.pending_blocks.is_empty(), "Invalid buffered block should be discarded");

        remove_chain(filename);
        remove_chain("test_drain_helper.json");
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Locator / Common Ancestor Tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn test_create_locator_hashes() {
        let filename = "test_locators.json";
        let _ = fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        for _ in 0..5 {
            bc.add_block(vec![]);
        }

        let locators = bc.create_locator_hashes();
        assert_eq!(locators.len(), 6); // genesis + 5 blocks, tip first
        assert_eq!(locators[0], bc.tip().hash);
        assert_eq!(*locators.last().unwrap(), bc.block(0).unwrap().hash);

        let _ = fs::remove_file(filename);
    }

    #[test]
    fn test_find_common_ancestor_with_shared_blocks() {
        let (filename_a, filename_b) = ("test_ancestor_a.json", "test_ancestor_b.json");
        let _ = fs::remove_file(filename_a);
        let _ = fs::remove_file(filename_b);
        let common = build_valid_chain(3, "test_ancestor_common.json");

        let mut chain_a = Blockchain::new(filename_a);
        for b in &common { chain_a.try_add_block(b.clone()); }
        chain_a.add_block(vec![]); // diverge

        let mut chain_b = Blockchain::new(filename_b);
        for b in &common { chain_b.try_add_block(b.clone()); }
        let alice = Wallet::new();
        chain_b.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 4)]); // diverge differently

        let ancestor = chain_b.find_common_ancestor(&chain_a.create_locator_hashes());
        assert_eq!(ancestor, Some(3), "Common ancestor should be block 3");

        let _ = fs::remove_file(filename_a);
        let _ = fs::remove_file(filename_b);
        let _ = fs::remove_file("test_ancestor_common.json");
    }

    #[test]
    fn test_find_common_ancestor_none_when_completely_foreign() {
        let filename = "test_ancestor_foreign.json";
        let _ = fs::remove_file(filename);
        let bc = Blockchain::new(filename);

        let fake_locators = vec!["aaaa".to_string(), "bbbb".to_string(), "cccc".to_string()];
        assert_eq!(bc.find_common_ancestor(&fake_locators), None, "Should find no common ancestor with foreign locators");

        let _ = fs::remove_file(filename);
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Difficulty Tests
    // ═══════════════════════════════════════════════════════════════════════

    const INITIAL_TARGET: &str = "0000ffff00000000000000000000000000000000000000000000000000000000";

    #[test]
    fn test_initial_difficulty_before_first_adjustment() {
        let filename = "test_diff_initial.json";
        let _ = fs::remove_file(filename);
        let bc = Blockchain::new(filename);
        assert_eq!(bc.get_difficulty(), INITIAL_TARGET);
        let _ = fs::remove_file(filename);
    }

    #[test]
    fn test_difficulty_stays_same_between_adjustments() {
        let filename = "test_diff_between.json";
        let _ = fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        // 5 blocks: below the 10-block adjustment interval
        for _ in 0..5 {
            bc.add_block(vec![]);
        }
        assert_eq!(bc.get_difficulty(), INITIAL_TARGET);
        let _ = fs::remove_file(filename);
    }

    #[test]
    fn test_difficulty_adjusts_at_interval() {
        // The first window (blocks 0-9) spans the gap from the fixed genesis timestamp,
        // capping at max target. The second (10-19) is mined milliseconds apart, so the
        // target drops by the 4x damping limit.
        let filename = "test_diff_adjust.json";
        let _ = fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        for _ in 0..20 {
            bc.add_block(vec![]);
        }

        use num_bigint::BigUint;
        use num_traits::Num;
        let block_20_diff = bc.block(20).unwrap().difficulty;
        let diff_val = BigUint::from_str_radix(&block_20_diff, 16).unwrap();
        let initial_val = BigUint::from_str_radix(INITIAL_TARGET, 16).unwrap();
        assert!(diff_val < initial_val, "Block 20 difficulty {} should be harder than initial", block_20_diff);
        assert_eq!(block_20_diff.len(), 64, "Difficulty should be 64 hex chars");

        let _ = fs::remove_file(filename);
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Block PoW Validation Tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn test_mined_block_passes_pow_check() {
        let filename = "test_pow_valid.json";
        let _ = fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        bc.add_block(vec![]);
        assert!(bc.block(1).unwrap().is_valid(INITIAL_TARGET), "Mined block should pass PoW check");
        let _ = fs::remove_file(filename);
    }

    #[test]
    fn test_wrong_difficulty_fails_pow_check() {
        let filename = "test_pow_wrong_diff.json";
        let _ = fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        bc.add_block(vec![]);
        let wrong_diff = "0000000f00000000000000000000000000000000000000000000000000000000";
        assert!(!bc.block(1).unwrap().is_valid(wrong_diff), "Block with wrong difficulty should fail");
        let _ = fs::remove_file(filename);
    }

    #[test]
    fn test_tampered_block_fails_pow_check() {
        let filename = "test_pow_tampered.json";
        let _ = fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        bc.add_block(vec![]);

        let mut block = bc.block(1).unwrap();
        let expected_diff = block.difficulty.clone();
        // Tamper with the nonce: the new hash is (astronomically likely) above the target
        block.nonce += 1;
        block.hash = block.calculate_hash();
        assert!(!block.is_valid(&expected_diff), "Tampered block should fail PoW check");

        let _ = fs::remove_file(filename);
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Persistence Tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn test_chain_save_and_load_roundtrip() {
        let filename = "test_persist_chain.json";
        remove_chain(filename);

        let mut bc = Blockchain::new(filename);
        let alice = Wallet::new();
        bc.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        bc.add_block(vec![]);

        // Every block is saved as it is added
        let loaded = Blockchain::load_chain(filename).expect("Should load chain");
        assert_eq!(loaded.height(), bc.height());
        assert_eq!(loaded.tip().hash, bc.tip().hash);
        assert!(loaded.validate_chain());
        assert_eq!(loaded.get_balance(&alice.get_address()), bc.get_balance(&alice.get_address()));

        remove_chain(filename);
    }

    #[test]
    fn test_wallet_save_and_load_roundtrip() {
        let wallet_path = "test_wallet_persist.bin";
        let _ = fs::remove_file(wallet_path);

        let wallet = Wallet::new();
        let original_pubkey = wallet.get_public_key();
        let msg = b"test message";
        let signature = wallet.sign(msg);

        wallet.save_to_file(wallet_path).expect("Should save wallet");
        let loaded = Wallet::load_from_file(wallet_path).expect("Should load wallet");
        assert_eq!(loaded.get_public_key(), original_pubkey, "Public key should survive round-trip");
        assert_eq!(loaded.get_address(), wallet.get_address());

        let new_sig = loaded.sign(b"another message");
        assert!(Wallet::verify(b"another message", &new_sig, &original_pubkey), "Loaded wallet's signature should be valid");
        assert!(Wallet::verify(msg, &signature, &original_pubkey));

        let _ = fs::remove_file(wallet_path);
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Block Size and Mempool Limit Tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn test_normal_block_within_size_limit() {
        let filename = "test_blocksize_ok.json";
        let _ = fs::remove_file(filename);
        let mut bc = Blockchain::new(filename);
        let miner = Wallet::new();
        bc.add_block(vec![Transaction::new_coinbase(&miner.get_address(), 1)]);
        assert_eq!(bc.height(), 1);

        let block_bytes = serde_json::to_vec(&bc.block(1).unwrap()).unwrap();
        assert!(block_bytes.len() < crate::block::MAX_BLOCK_SIZE, "Normal block should be well under the limit");

        let _ = fs::remove_file(filename);
    }

    #[test]
    fn test_mempool_capacity_limit() {
        let filename = "test_mempool_cap.json";
        remove_chain(filename);
        let mut bc = Blockchain::new(filename);
        let (alice, bob) = (Wallet::new(), Wallet::new());
        bc.add_block(vec![Transaction::new_coinbase(&alice.get_address(), 1)]);
        let (inputs, _) = bc.find_spendable_outputs(&alice.get_address(), COIN);
        let valid = Transaction::new(inputs, &bob.get_address(), COIN, &alice);

        // Fill the mempool to capacity; only the count matters to the limit
        bc.mempool = vec![valid.clone(); 5000];
        assert!(!bc.add_to_mempool(valid.clone()), "Transaction should be rejected when mempool is full (5000 limit)");
        assert_eq!(bc.mempool.len(), 5000, "Mempool count should not increase");

        bc.mempool.clear();
        assert!(bc.add_to_mempool(valid), "the same transaction is accepted below the limit");

        remove_chain(filename);
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Coinbase and Multi-output Transaction Tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn test_coinbase_overpaying_rejected() {
        let filename = "test_coinbase_overpay.json";
        let _ = fs::remove_file(filename);
        let bc = Blockchain::new(filename);
        let miner = Wallet::new();

        let mut greedy_coinbase = Transaction::new_coinbase(&miner.get_address(), 1);
        greedy_coinbase.outputs[0].amount = 9999 * COIN;
        greedy_coinbase.id = greedy_coinbase.calculate_hash();
        assert!(!bc.validate_transaction(&greedy_coinbase, 1), "Coinbase paying more than block reward should be rejected");

        let _ = fs::remove_file(filename);
    }

    #[test]
    fn test_coinbase_at_exact_reward_accepted() {
        let filename = "test_coinbase_exact.json";
        let _ = fs::remove_file(filename);
        let bc = Blockchain::new(filename);
        let miner = Wallet::new();

        let coinbase = Transaction::new_coinbase(&miner.get_address(), 1);
        assert!(bc.validate_transaction(&coinbase, 1), "Coinbase at exact block reward should be accepted");

        let _ = fs::remove_file(filename);
    }

    #[test]
    fn test_sendmany_multiple_recipients() {
        let (alice, bob, charlie) = (Wallet::new(), Wallet::new(), Wallet::new());
        let (bob_addr, charlie_addr) = (bob.get_address(), charlie.get_address());

        let utxo_inputs = vec![("aaa".to_string(), 0, 100 * COIN)];
        let recipients = vec![(bob_addr.as_str(), 30 * COIN), (charlie_addr.as_str(), 40 * COIN)];
        let tx = Transaction::new_multi(utxo_inputs, recipients, &alice);

        // 30 to Bob, 40 to Charlie, 30 change to Alice
        assert_eq!(tx.outputs.len(), 3);
        assert_eq!((tx.outputs[0].amount, tx.outputs[0].recipient.as_str()), (30 * COIN, bob_addr.as_str()));
        assert_eq!((tx.outputs[1].amount, tx.outputs[1].recipient.as_str()), (40 * COIN, charlie_addr.as_str()));
        assert_eq!(tx.outputs[2].amount, 30 * COIN);
        assert_eq!(tx.outputs[2].recipient, alice.get_address());
        assert!(tx.verify_signatures());
    }

    #[test]
    fn test_sendmany_exact_amount_no_change() {
        let (alice, bob, charlie) = (Wallet::new(), Wallet::new(), Wallet::new());
        let (bob_addr, charlie_addr) = (bob.get_address(), charlie.get_address());

        let utxo_inputs = vec![("aaa".to_string(), 0, 50 * COIN)];
        let recipients = vec![(bob_addr.as_str(), 30 * COIN), (charlie_addr.as_str(), 20 * COIN)];
        let tx = Transaction::new_multi(utxo_inputs, recipients, &alice);

        assert_eq!(tx.outputs.len(), 2, "30 + 20 = 50: no change output");
        assert!(tx.verify_signatures());
    }
}
