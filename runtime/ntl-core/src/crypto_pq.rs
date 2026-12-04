//! `hybrid-v1`: post-quantum hybrid signatures and key agreement.
//!
//! Replaces the pre-standard Kyber and Dilithium (`pqcrypto-*`) the crate
//! used to declare. Those implemented the round-3 drafts, whose wire formats
//! differ from the final standards, and nothing in the crate ever called
//! them. This module uses the final standards through `aws-lc-rs`:
//!
//! - signatures: **Ed25519 + ML-DSA-65** (FIPS 204). A signature is valid only
//!   if *both* verify, so forging one needs breaking both.
//! - key agreement: **X25519 + ML-KEM-768** (FIPS 203), combined through a
//!   BLAKE3 KDF that binds every public value, so the result is secure if
//!   either component is.
//!
//! # Wire format
//!
//! Every serialised object starts with a one-byte algorithm version
//! ([`VERSION_V1`]). A reader MUST reject any other value rather than guess,
//! which is what lets a later `hybrid-v2` change the algorithms without
//! ambiguity.
//!
//! | object      | layout                                              |
//! | ----------- | --------------------------------------------------- |
//! | private key | `0x01` ‖ 32-byte seed                               |
//! | public key  | `0x01` ‖ Ed25519 (32) ‖ ML-DSA-65 (1952)            |
//! | signature   | `0x01` ‖ Ed25519 (64) ‖ ML-DSA-65 (3309)            |
//! | KEM public  | `0x01` ‖ X25519 (32) ‖ ML-KEM-768 encaps key (1184) |
//! | KEM secret  | `0x01` ‖ X25519 (32) ‖ ML-KEM-768 decaps key (2400) |
//! | KEM ctext   | `0x01` ‖ ephemeral X25519 (32) ‖ ML-KEM-768 (1088)  |
//!
//! Signing keys are derived from one 32-byte seed with domain-separated
//! BLAKE3, so the same seed never feeds two algorithms directly.
//!
//! # Entropy
//!
//! `ntl-core` has no ambient randomness (see [`crate::rng`]). Signing key
//! generation therefore takes a caller-supplied seed, as `classical-v1` does.
//! ML-DSA signing is hedged and ML-KEM encapsulation, KEM key generation and
//! the ephemeral X25519 key draw from the operating-system RNG inside
//! `aws-lc-rs`; that is unavoidable for those operations and is why this
//! module sits behind the `pq-crypto` feature and is not built for wasm32.

use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
use aws_lc_rs::signature::{
    KeyPair as _, ML_DSA_65, ML_DSA_65_SIGNING, PqdsaKeyPair, UnparsedPublicKey,
};
use zeroize::Zeroizing;

use crate::crypto::{
    CryptoModule, Hash, PrivateKey, PublicKey, SharedSecret, Signature, blake3_hash,
};
use crate::{Error, Result};

/// The algorithm version byte that leads every `hybrid-v1` object.
pub const VERSION_V1: u8 = 0x01;

const ED_PK: usize = 32;
const ED_SIG: usize = 64;
const DSA_PK: usize = 1952;
const DSA_SIG: usize = 3309;
const X_LEN: usize = 32;
const KEM_EK: usize = 1184;
const KEM_DK: usize = 2400;
const KEM_CT: usize = 1088;

fn err(msg: impl Into<String>) -> Error {
    Error::Crypto(msg.into())
}

fn derive(label: &str, seed: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(blake3::derive_key(label, seed))
}

fn seed_of(key: &PrivateKey) -> Result<Zeroizing<[u8; 32]>> {
    match key.0.split_first() {
        Some((&VERSION_V1, rest)) => {
            let seed: [u8; 32] = rest.try_into().map_err(|_| {
                err(format!(
                    "hybrid-v1 private key must be 33 bytes, got {}",
                    key.0.len()
                ))
            })?;
            Ok(Zeroizing::new(seed))
        }
        Some((v, _)) => Err(err(format!(
            "unsupported hybrid private key version {v:#04x}"
        ))),
        None => Err(err("empty hybrid private key")),
    }
}

fn dsa_pair(seed: &[u8; 32]) -> Result<PqdsaKeyPair> {
    let s = derive("ntl hybrid-v1 ml-dsa-65 seed", seed);
    PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &*s)
        .map_err(|_| err("ML-DSA-65 key derivation failed"))
}

fn ed_key(seed: &[u8; 32]) -> ed25519_dalek::SigningKey {
    let s = derive("ntl hybrid-v1 ed25519 seed", seed);
    ed25519_dalek::SigningKey::from_bytes(&s)
}

/// The `hybrid-v1` signature module: Ed25519 + ML-DSA-65.
pub struct HybridModule;

impl HybridModule {
    /// Module identifier used in handshakes.
    pub const ID: &'static str = "hybrid-v1";

    /// Derive a keypair deterministically from 32 seed bytes.
    ///
    /// The caller MUST supply cryptographically secure bytes.
    ///
    /// # Errors
    /// Returns [`Error::Crypto`] if the seed is not 32 bytes.
    pub fn keypair_from_seed(seed: &[u8]) -> Result<(PublicKey, PrivateKey)> {
        let seed: [u8; 32] = seed
            .try_into()
            .map_err(|_| err(format!("seed must be 32 bytes, got {}", seed.len())))?;
        let seed = Zeroizing::new(seed);
        let ed = ed_key(&seed).verifying_key().to_bytes();
        let dsa = dsa_pair(&seed)?;
        let mut public = Vec::with_capacity(1 + ED_PK + DSA_PK);
        public.push(VERSION_V1);
        public.extend_from_slice(&ed);
        public.extend_from_slice(dsa.public_key().as_ref());
        let mut private = Vec::with_capacity(33);
        private.push(VERSION_V1);
        private.extend_from_slice(&*seed);
        Ok((PublicKey(public), PrivateKey(private)))
    }

    fn split_public(key: &PublicKey) -> Result<(&[u8], &[u8])> {
        match key.0.split_first() {
            Some((&VERSION_V1, rest)) if rest.len() == ED_PK + DSA_PK => Ok(rest.split_at(ED_PK)),
            Some((&VERSION_V1, rest)) => Err(err(format!(
                "hybrid-v1 public key must be {} bytes, got {}",
                1 + ED_PK + DSA_PK,
                rest.len() + 1
            ))),
            Some((v, _)) => Err(err(format!(
                "unsupported hybrid public key version {v:#04x}"
            ))),
            None => Err(err("empty hybrid public key")),
        }
    }
}

impl CryptoModule for HybridModule {
    fn module_id(&self) -> &str {
        Self::ID
    }

    fn generate_keypair(&self) -> Result<(PublicKey, PrivateKey)> {
        Err(err(
            "use HybridModule::keypair_from_seed with 32 cryptographically \
             secure bytes; this module has no ambient entropy source",
        ))
    }

    fn sign(&self, data: &[u8], key: &PrivateKey) -> Result<Signature> {
        use ed25519_dalek::Signer as _;
        let seed = seed_of(key)?;
        let ed_sig = ed_key(&seed).sign(data).to_bytes();
        let dsa = dsa_pair(&seed)?;
        let mut dsa_sig = vec![0u8; DSA_SIG];
        let n = dsa
            .sign(data, &mut dsa_sig)
            .map_err(|_| err("ML-DSA-65 signing failed"))?;
        if n != DSA_SIG {
            return Err(err("ML-DSA-65 produced an unexpected signature length"));
        }
        let mut out = Vec::with_capacity(1 + ED_SIG + DSA_SIG);
        out.push(VERSION_V1);
        out.extend_from_slice(&ed_sig);
        out.extend_from_slice(&dsa_sig);
        Ok(Signature(out))
    }

    fn verify(&self, data: &[u8], signature: &Signature, key: &PublicKey) -> Result<bool> {
        use ed25519_dalek::Verifier as _;
        let (half_a, half_b) = Self::split_public(key)?;
        let curve_key = ed25519_dalek::VerifyingKey::from_bytes(
            half_a
                .try_into()
                .map_err(|_| err("invalid Ed25519 public key"))?,
        )
        .map_err(|e| err(format!("invalid public key: {e}")))?;
        // A malformed signature is a failed verification, not an error.
        let Some((&VERSION_V1, rest)) = signature.0.split_first() else {
            return Ok(false);
        };
        if rest.len() != ED_SIG + DSA_SIG {
            return Ok(false);
        }
        let (ed_sig, dsa_sig) = rest.split_at(ED_SIG);
        let Ok(ed_bytes) = <[u8; 64]>::try_from(ed_sig) else {
            return Ok(false);
        };
        let curve_passed = curve_key
            .verify(data, &ed25519_dalek::Signature::from_bytes(&ed_bytes))
            .is_ok();
        let lattice_passed = UnparsedPublicKey::new(&ML_DSA_65, half_b)
            .verify(data, dsa_sig)
            .is_ok();
        // Evaluate both before combining so timing does not reveal which
        // component failed.
        Ok(curve_passed & lattice_passed)
    }

    fn encrypt(&self, _data: &[u8], _recipient_key: &PublicKey) -> Result<Vec<u8>> {
        Err(err(
            "payload encryption is not implemented in hybrid-v1; use HybridKem for key agreement",
        ))
    }

    fn decrypt(&self, _data: &[u8], _key: &PrivateKey) -> Result<Vec<u8>> {
        Err(err("payload encryption is not implemented in hybrid-v1"))
    }

    fn key_exchange(
        &self,
        _local_private: &PrivateKey,
        _remote_public: &PublicKey,
    ) -> Result<SharedSecret> {
        Err(err(
            "hybrid-v1 signing keys cannot be used for key agreement; a KEM \
             is one-sided (encapsulate / decapsulate), so use HybridKem",
        ))
    }

    fn hash(&self, data: &[u8]) -> Hash {
        blake3_hash(data)
    }
}

/// X25519 + ML-KEM-768 hybrid key encapsulation.
pub struct HybridKem;

impl HybridKem {
    /// Generate a KEM keypair. Draws from the operating-system RNG.
    ///
    /// # Errors
    /// Returns [`Error::Crypto`] if the system RNG or ML-KEM fails.
    pub fn generate() -> Result<(PublicKey, PrivateKey)> {
        let mut x = Zeroizing::new([0u8; X_LEN]);
        aws_lc_rs::rand::fill(&mut *x).map_err(|_| err("system RNG failed"))?;
        let x_pub = x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(*x));
        let dk = DecapsulationKey::generate(&ML_KEM_768)
            .map_err(|_| err("ML-KEM-768 key generation failed"))?;
        let ek = dk
            .encapsulation_key()
            .map_err(|_| err("ML-KEM-768 encapsulation key failed"))?;
        let ek_bytes = ek
            .key_bytes()
            .map_err(|_| err("ML-KEM-768 encode failed"))?;
        let dk_bytes = dk
            .key_bytes()
            .map_err(|_| err("ML-KEM-768 encode failed"))?;
        let mut public = vec![VERSION_V1];
        public.extend_from_slice(x_pub.as_bytes());
        public.extend_from_slice(ek_bytes.as_ref());
        let mut private = vec![VERSION_V1];
        private.extend_from_slice(&*x);
        private.extend_from_slice(dk_bytes.as_ref());
        Ok((PublicKey(public), PrivateKey(private)))
    }

    fn combine(
        ss_x: &[u8],
        ss_pq: &[u8],
        eph_x: &[u8],
        ct_pq: &[u8],
        recip_x: &[u8],
        recip_ek: &[u8],
    ) -> SharedSecret {
        // Every public value the shared secret depends on goes into the KDF
        // (the "X-Wing" shape), so ciphertext substitution changes the key.
        let mut h = blake3::Hasher::new_derive_key("ntl hybrid-v1 kem combiner");
        for part in [ss_x, ss_pq, eph_x, ct_pq, recip_x, recip_ek] {
            h.update(&(part.len() as u32).to_le_bytes());
            h.update(part);
        }
        SharedSecret(h.finalize().as_bytes().to_vec())
    }

    /// Encapsulate to a recipient's KEM public key, returning
    /// `(ciphertext, shared_secret)`.
    ///
    /// # Errors
    /// Returns [`Error::Crypto`] on a malformed key or RNG failure.
    pub fn encapsulate(recipient: &PublicKey) -> Result<(Vec<u8>, SharedSecret)> {
        let rest = match recipient.0.split_first() {
            Some((&VERSION_V1, r)) if r.len() == X_LEN + KEM_EK => r,
            Some((&VERSION_V1, _)) => return Err(err("malformed hybrid KEM public key")),
            Some((v, _)) => return Err(err(format!("unsupported KEM key version {v:#04x}"))),
            None => return Err(err("empty hybrid KEM public key")),
        };
        let (r_x, r_ek) = rest.split_at(X_LEN);
        let r_x_arr: [u8; 32] = r_x.try_into().map_err(|_| err("bad X25519 key"))?;
        let mut e = Zeroizing::new([0u8; X_LEN]);
        aws_lc_rs::rand::fill(&mut *e).map_err(|_| err("system RNG failed"))?;
        let e_secret = x25519_dalek::StaticSecret::from(*e);
        let e_pub = x25519_dalek::PublicKey::from(&e_secret);
        let dh = e_secret.diffie_hellman(&x25519_dalek::PublicKey::from(r_x_arr));
        if !dh.was_contributory() {
            return Err(err("X25519 peer key is of small order"));
        }
        let ek = EncapsulationKey::new(&ML_KEM_768, r_ek)
            .map_err(|_| err("invalid ML-KEM-768 encapsulation key"))?;
        let (ct, ss_pq) = ek
            .encapsulate()
            .map_err(|_| err("ML-KEM-768 encapsulation failed"))?;
        let ss = Self::combine(
            dh.as_bytes(),
            ss_pq.as_ref(),
            e_pub.as_bytes(),
            ct.as_ref(),
            r_x,
            r_ek,
        );
        let mut out = vec![VERSION_V1];
        out.extend_from_slice(e_pub.as_bytes());
        out.extend_from_slice(ct.as_ref());
        Ok((out, ss))
    }

    /// Recover the shared secret from a ciphertext.
    ///
    /// ML-KEM decapsulation uses implicit rejection: a tampered ML-KEM part
    /// yields an unrelated secret rather than an error, so the two sides
    /// simply fail to agree.
    ///
    /// # Errors
    /// Returns [`Error::Crypto`] on a malformed key or ciphertext.
    pub fn decapsulate(
        public: &PublicKey,
        private: &PrivateKey,
        ciphertext: &[u8],
    ) -> Result<SharedSecret> {
        let p = match public.0.split_first() {
            Some((&VERSION_V1, r)) if r.len() == X_LEN + KEM_EK => r,
            _ => return Err(err("malformed hybrid KEM public key")),
        };
        let s = match private.0.split_first() {
            Some((&VERSION_V1, r)) if r.len() == X_LEN + KEM_DK => r,
            _ => return Err(err("malformed hybrid KEM private key")),
        };
        let c = match ciphertext.split_first() {
            Some((&VERSION_V1, r)) if r.len() == X_LEN + KEM_CT => r,
            Some((&VERSION_V1, _)) => return Err(err("malformed hybrid KEM ciphertext")),
            Some((v, _)) => {
                return Err(err(format!("unsupported KEM ciphertext version {v:#04x}")));
            }
            None => return Err(err("empty hybrid KEM ciphertext")),
        };
        let (r_x, r_ek) = p.split_at(X_LEN);
        let (s_x, s_dk) = s.split_at(X_LEN);
        let (c_x, c_pq) = c.split_at(X_LEN);
        let s_x_arr = Zeroizing::new(<[u8; 32]>::try_from(s_x).map_err(|_| err("bad key"))?);
        let c_x_arr: [u8; 32] = c_x.try_into().map_err(|_| err("bad ciphertext"))?;
        let dh = x25519_dalek::StaticSecret::from(*s_x_arr)
            .diffie_hellman(&x25519_dalek::PublicKey::from(c_x_arr));
        if !dh.was_contributory() {
            return Err(err("X25519 ciphertext key is of small order"));
        }
        let dk = DecapsulationKey::new(&ML_KEM_768, s_dk)
            .map_err(|_| err("invalid ML-KEM-768 decapsulation key"))?;
        let ss_pq = dk
            .decapsulate(Ciphertext::from(c_pq))
            .map_err(|_| err("ML-KEM-768 decapsulation failed"))?;
        Ok(Self::combine(
            dh.as_bytes(),
            ss_pq.as_ref(),
            c_x,
            c_pq,
            r_x,
            r_ek,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> (PublicKey, PrivateKey) {
        HybridModule::keypair_from_seed(&[7u8; 32]).expect("keypair")
    }

    #[test]
    fn sizes_match_the_documented_wire_format() {
        let (pk, sk) = keys();
        assert_eq!(pk.0.len(), 1 + ED_PK + DSA_PK);
        assert_eq!(sk.0.len(), 33);
        let sig = HybridModule.sign(b"m", &sk).expect("sign");
        assert_eq!(sig.0.len(), 1 + ED_SIG + DSA_SIG);
        assert_eq!(pk.0[0], VERSION_V1);
        assert_eq!(sig.0[0], VERSION_V1);
    }

    #[test]
    fn keygen_is_deterministic_and_seed_sensitive() {
        let (a, _) = keys();
        let (b, _) = keys();
        assert_eq!(a, b);
        let (c, _) = HybridModule::keypair_from_seed(&[8u8; 32]).expect("c");
        assert_ne!(a, c);
        assert!(HybridModule::keypair_from_seed(&[0u8; 16]).is_err());
    }

    #[test]
    fn sign_verify_round_trip() {
        let (pk, sk) = keys();
        let sig = HybridModule.sign(b"hello", &sk).expect("sign");
        assert!(HybridModule.verify(b"hello", &sig, &pk).expect("verify"));
        assert!(!HybridModule.verify(b"hellO", &sig, &pk).expect("verify"));
    }

    #[test]
    fn wrong_key_does_not_verify() {
        let (_, sk) = keys();
        let (other, _) = HybridModule::keypair_from_seed(&[9u8; 32]).expect("other");
        let sig = HybridModule.sign(b"m", &sk).expect("sign");
        assert!(!HybridModule.verify(b"m", &sig, &other).expect("verify"));
    }

    #[test]
    fn both_components_are_required() {
        let (pk, sk) = keys();
        let sig = HybridModule.sign(b"m", &sk).expect("sign");
        // Corrupt only the Ed25519 half, then only the ML-DSA half.
        let mut ed_bad = sig.clone();
        ed_bad.0[1] ^= 1;
        assert!(!HybridModule.verify(b"m", &ed_bad, &pk).expect("v"));
        let mut dsa_bad = sig.clone();
        dsa_bad.0[1 + ED_SIG + 10] ^= 1;
        assert!(!HybridModule.verify(b"m", &dsa_bad, &pk).expect("v"));
    }

    #[test]
    fn malformed_signatures_are_failed_verifications_not_errors() {
        let (pk, sk) = keys();
        let sig = HybridModule.sign(b"m", &sk).expect("sign");
        for bad in [
            Signature(vec![]),
            Signature(vec![VERSION_V1]),
            Signature(sig.0[..sig.0.len() - 1].to_vec()),
            Signature([sig.0.clone(), vec![0]].concat()),
        ] {
            assert!(!HybridModule.verify(b"m", &bad, &pk).expect("v"));
        }
        let mut v2 = sig.clone();
        v2.0[0] = 0x02;
        assert!(
            !HybridModule.verify(b"m", &v2, &pk).expect("v"),
            "unknown version rejected"
        );
    }

    #[test]
    fn malformed_keys_are_rejected() {
        let (pk, sk) = keys();
        let mut pk_v2x = pk.clone();
        pk_v2x.0[0] = 0x02;
        assert!(
            HybridModule
                .verify(b"m", &Signature(vec![]), &pk_v2x)
                .is_err()
        );
        assert!(
            HybridModule
                .verify(b"m", &Signature(vec![]), &PublicKey(vec![]))
                .is_err()
        );
        assert!(HybridModule.sign(b"m", &PrivateKey(vec![])).is_err());
        let mut sk_v2 = sk.clone();
        sk_v2.0[0] = 0x02;
        assert!(HybridModule.sign(b"m", &sk_v2).is_err());
        assert!(
            HybridModule
                .sign(b"m", &PrivateKey(sk.0[..20].to_vec()))
                .is_err()
        );
    }

    #[test]
    fn secrets_are_not_printed() {
        let (_, sk) = keys();
        let shown = format!("{sk:?}");
        assert!(shown.contains("redacted"));
        assert!(!shown.contains("7, 7"));
    }

    #[test]
    fn unsupported_operations_refuse() {
        let (pk, sk) = keys();
        assert!(HybridModule.generate_keypair().is_err());
        assert!(HybridModule.encrypt(b"x", &pk).is_err());
        assert!(HybridModule.decrypt(b"x", &sk).is_err());
        assert!(HybridModule.key_exchange(&sk, &pk).is_err());
    }

    /// Known-answer interop: the final-standard ML-DSA-65 public key derived
    /// from a seed by aws-lc-rs must equal the one the independent RustCrypto
    /// `ml-dsa` implementation derives from the same seed, and each
    /// implementation must accept the other's signatures. A pre-standard
    /// Dilithium would fail this.
    #[test]
    fn ml_dsa_65_interoperates_with_an_independent_implementation() {
        use ml_dsa::{MlDsa65, SigningKey};
        let seed = [7u8; 32];
        let xi = blake3::derive_key("ntl hybrid-v1 ml-dsa-65 seed", &seed);
        let aws = dsa_pair(&seed).expect("aws pair");

        let sk = SigningKey::<MlDsa65>::from_seed(&xi.into());
        let rc_pub = ml_dsa::signature::Keypair::verifying_key(&sk).encode();
        assert_eq!(
            aws.public_key().as_ref(),
            rc_pub.as_slice(),
            "same seed, same key"
        );

        let mut sig = vec![0u8; DSA_SIG];
        aws.sign(b"interop", &mut sig).expect("aws sign");
        let parsed = ml_dsa::Signature::<MlDsa65>::try_from(sig.as_slice()).expect("parse");
        assert!(
            ml_dsa::signature::Verifier::verify(
                &ml_dsa::signature::Keypair::verifying_key(&sk),
                b"interop",
                &parsed
            )
            .is_ok(),
            "RustCrypto must accept an aws-lc-rs signature"
        );

        let rc_sig: ml_dsa::Signature<MlDsa65> = ml_dsa::signature::Signer::sign(&sk, b"interop2");
        assert!(
            UnparsedPublicKey::new(&ML_DSA_65, aws.public_key().as_ref())
                .verify(b"interop2", rc_sig.encode().as_slice())
                .is_ok(),
            "aws-lc-rs must accept a RustCrypto signature"
        );
    }

    #[test]
    fn kem_round_trip() {
        let (pk, sk) = HybridKem::generate().expect("gen");
        assert_eq!(pk.0.len(), 1 + X_LEN + KEM_EK);
        assert_eq!(sk.0.len(), 1 + X_LEN + KEM_DK);
        let (ct, ss1) = HybridKem::encapsulate(&pk).expect("enc");
        assert_eq!(ct.len(), 1 + X_LEN + KEM_CT);
        let ss2 = HybridKem::decapsulate(&pk, &sk, &ct).expect("dec");
        assert_eq!(ss1.0, ss2.0);
        assert_eq!(ss1.0.len(), 32);
        let (ct2, ss3) = HybridKem::encapsulate(&pk).expect("enc2");
        assert_ne!(ct, ct2, "encapsulation is randomised");
        assert_ne!(ss1.0, ss3.0);
    }

    #[test]
    fn kem_tampering_changes_the_secret_or_errors() {
        let (pk, sk) = HybridKem::generate().expect("gen");
        let (ct, ss) = HybridKem::encapsulate(&pk).expect("enc");
        // Flip a bit in each component.
        for idx in [5, 1 + X_LEN + 5] {
            let mut bad = ct.clone();
            bad[idx] ^= 1;
            if let Ok(other) = HybridKem::decapsulate(&pk, &sk, &bad) {
                assert_ne!(other.0, ss.0);
            }
        }
        assert!(HybridKem::decapsulate(&pk, &sk, &ct[..ct.len() - 1]).is_err());
        let mut v2 = ct.clone();
        v2[0] = 2;
        assert!(HybridKem::decapsulate(&pk, &sk, &v2).is_err());
        let (_, other_sk) = HybridKem::generate().expect("gen2");
        let wrong = HybridKem::decapsulate(&pk, &other_sk, &ct).expect("implicit rejection");
        assert_ne!(wrong.0, ss.0);
    }

    #[test]
    fn kem_rejects_malformed_inputs_and_small_order_points() {
        assert!(HybridKem::encapsulate(&PublicKey(vec![])).is_err());
        assert!(HybridKem::encapsulate(&PublicKey(vec![VERSION_V1; 10])).is_err());
        let (mut pk, _) = HybridKem::generate().expect("gen");
        pk.0[1..=X_LEN].fill(0); // the all-zero X25519 point has small order
        assert!(HybridKem::encapsulate(&pk).is_err());
    }
}
