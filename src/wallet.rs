use fn_dsa::{
    KeyPairGenerator, KeyPairGeneratorStandard, 
    SigningKey, SigningKeyStandard, 
    VerifyingKey, VerifyingKeyStandard, 
    sign_key_size, vrfy_key_size, signature_size, 
    FN_DSA_LOGN_512, DOMAIN_NONE, HASH_ID_RAW
};
use rand::rngs::OsRng;
use std::fs;
use std::io::Write;

#[derive(Clone)]
pub struct Wallet {
    // Store raw bytes for Falcon keys
    secret_key: Vec<u8>,
    public_key: Vec<u8>,
}

impl Wallet {
    /// Generate a new random wallet with Falcon-512 keys
    pub fn new() -> Self {
        // Falcon (fn-dsa-512)
        let mut kg = KeyPairGeneratorStandard::default();
        let mut secret_key = vec![0u8; sign_key_size(FN_DSA_LOGN_512)];
        let mut public_key = vec![0u8; vrfy_key_size(FN_DSA_LOGN_512)];
        
        kg.keygen(FN_DSA_LOGN_512, &mut OsRng, &mut secret_key, &mut public_key);

        Self {
            secret_key,
            public_key,
        }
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

    /// Save wallet keys to a new file (raw secret key bytes, then public key bytes).
    /// Fails if the file already exists; readable by the owner only.
    pub fn save_to_file(&self, path: &str) -> std::io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(path)?;
        f.write_all(&self.secret_key)?;
        f.write_all(&self.public_key)?;
        Ok(())
    }

    /// Load wallet from a file
    pub fn load_from_file(path: &str) -> std::io::Result<Self> {
        let data = fs::read(path)?;
        
        // Falcon SK (~1281) + Falcon PK (~897)
        let sk_size = sign_key_size(FN_DSA_LOGN_512);
        let vk_size = vrfy_key_size(FN_DSA_LOGN_512);
        let total_size = sk_size + vk_size;

        if data.len() < total_size {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "File too short"));
        }
        
        let (secret_key, public_key) = data.split_at(sk_size);
        
        Ok(Self {
            secret_key: secret_key.to_vec(),
            public_key: public_key[..vk_size].to_vec(),
        })
    }

    /// Sign a message (byte slice) and return the signature as a hex string
    pub fn sign(&self, message: &[u8]) -> String {
        let mut sk = SigningKeyStandard::decode(&self.secret_key).expect("Invalid Falcon Key");
        let mut signature = vec![0u8; signature_size(FN_DSA_LOGN_512)];
        sk.sign(&mut OsRng, &DOMAIN_NONE, &HASH_ID_RAW, message, &mut signature);
        
        hex::encode(signature)
    }

    /// Get the public key as a hex string
    pub fn get_public_key(&self) -> String {
        hex::encode(&self.public_key)
    }

    /// Verify a signature for a given message and public key (static helper)
    pub fn verify(message: &[u8], signature_hex: &str, public_key_hex: &str) -> bool {
        let pub_bytes = match hex::decode(public_key_hex) {
            Ok(b) => b,
            Err(_) => return false,
        };
        let sig_bytes = match hex::decode(signature_hex) {
            Ok(b) => b,
            Err(_) => return false,
        };

        let vk = match VerifyingKeyStandard::decode(&pub_bytes) {
            Some(k) => k,
            None => return false,
        };
        
        vk.verify(&sig_bytes, &DOMAIN_NONE, &HASH_ID_RAW, message)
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
}
