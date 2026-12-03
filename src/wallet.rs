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
