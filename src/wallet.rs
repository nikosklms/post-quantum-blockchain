use aws_lc_rs::signature::{KeyPair, PqdsaKeyPair, UnparsedPublicKey, ML_DSA_65, ML_DSA_65_SIGNING};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;

/// Algorithm ID: the first byte of every encoded public key, signature, address and wallet file.
/// It lets a future scheme be added next to ML-DSA-65 without breaking existing keys.
/// Keys, signatures and addresses are text in URL-safe base64 without padding (strict: one form per value).
pub const ALG_ML_DSA_65: u8 = 1;

#[derive(Clone)]
pub struct Wallet {
    key_pair: PqdsaKeyPair,
}

impl Wallet {
    /// Generate a new random wallet with an ML-DSA-65 (FIPS 204) key pair
    pub fn new() -> Self {
        let key_pair = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).expect("ML-DSA key generation failed");
        Self { key_pair }
    }

    /// Load the wallet, or create one only if the file does not exist.
    /// Any other error is returned, so an existing key is never replaced.
    pub fn new_from_file(path: &str) -> std::io::Result<Self> {
        match Self::load_from_file(path) {
            Ok(w) => {
                println!("🔑 Wallet loaded from {}", path);
                Ok(w)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("⚠️  No wallet found at {}. Creating new...", path);
                let w = Self::new();
                w.save_to_file(path)?;
                println!("💾 Wallet saved to {}", path);
                Ok(w)
            }
            Err(e) => Err(std::io::Error::new(e.kind(), format!("cannot read wallet {}: {}", path, e))),
        }
    }

    /// Save the wallet to a new file: algorithm ID byte, then the private key as PKCS#8 v1 (seed form).
    /// Fails if the file already exists; readable by the owner only.
    pub fn save_to_file(&self, path: &str) -> std::io::Result<()> {
        let pkcs8 = self.key_pair.to_pkcs8v1()
            .map_err(|_| std::io::Error::other("cannot serialize ML-DSA key"))?;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(path)?;
        f.write_all(&[ALG_ML_DSA_65])?;
        f.write_all(pkcs8.as_ref())?;
        f.sync_all()
    }

    /// Load wallet from a file
    pub fn load_from_file(path: &str) -> std::io::Result<Self> {
        let data = fs::read(path)?;
        let invalid = |msg: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_string());
        match data.split_first() {
            Some((&ALG_ML_DSA_65, pkcs8)) => {
                let key_pair = PqdsaKeyPair::from_pkcs8(&ML_DSA_65_SIGNING, pkcs8)
                    .map_err(|e| invalid(&format!("bad ML-DSA-65 key: {}", e)))?;
                Ok(Self { key_pair })
            }
            _ => Err(invalid("unknown wallet format (old Falcon wallets are not supported)")),
        }
    }

    /// Sign a message and return the algorithm ID plus signature, base64 encoded
    pub fn sign(&self, message: &[u8]) -> String {
        let mut signature = vec![0u8; 1 + ML_DSA_65_SIGNING.signature_len()];
        signature[0] = ALG_ML_DSA_65;
        self.key_pair.sign(message, &mut signature[1..]).expect("ML-DSA signing failed");
        B64.encode(signature)
    }

    /// Get the algorithm ID plus raw public key, base64 encoded. Revealed only when spending.
    pub fn get_public_key(&self) -> String {
        let mut bytes = vec![ALG_ML_DSA_65];
        bytes.extend_from_slice(self.key_pair.public_key().as_ref());
        B64.encode(bytes)
    }

    /// The address that receives coins (44 characters).
    pub fn get_address(&self) -> String {
        Self::address_of(&self.get_public_key()).expect("own public key is valid base64")
    }

    /// Address for an encoded public key: algorithm ID byte + SHA-256 of the encoded key bytes, base64.
    /// Returns None if `public_key` is not valid base64; it does not check the key itself.
    pub fn address_of(public_key: &str) -> Option<String> {
        let key = B64.decode(public_key).ok()?;
        let mut address = vec![*key.first()?];
        address.extend_from_slice(&Sha256::digest(&key));
        Some(B64.encode(address))
    }

    /// True if `address` is a well-formed address for a known algorithm (guards against typos).
    pub fn is_valid_address(address: &str) -> bool {
        matches!(B64.decode(address), Ok(bytes) if bytes.len() == 33 && bytes[0] == ALG_ML_DSA_65)
    }

    /// Verify a signature for a given message and public key (static helper).
    /// Only the canonical encoding is accepted: matching algorithm IDs and exact raw lengths,
    /// so one key has exactly one address.
    pub fn verify(message: &[u8], signature: &str, public_key: &str) -> bool {
        let (Ok(pub_bytes), Ok(sig_bytes)) = (B64.decode(public_key), B64.decode(signature)) else {
            return false;
        };
        match (pub_bytes.split_first(), sig_bytes.split_first()) {
            (Some((&ALG_ML_DSA_65, pk)), Some((&ALG_ML_DSA_65, sig)))
                if pk.len() == ML_DSA_65_SIGNING.public_key_len() && sig.len() == ML_DSA_65_SIGNING.signature_len() =>
            {
                UnparsedPublicKey::new(&ML_DSA_65, pk).verify(message, sig).is_ok()
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        use aws_lc_rs::encoding::AsRawBytes;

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
}
