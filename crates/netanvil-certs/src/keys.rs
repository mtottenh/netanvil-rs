//! Keys and numbers.

use std::fmt;

use rcgen::{KeyPair, PublicKeyData, SubjectPublicKeyInfo};
use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::PrivateKeyDer;

/// The key of whoever a certificate is for. It has no `Debug`, as that of
/// `rcgen` would show it.
pub(crate) struct PrivateKey(pub KeyPair);

impl PrivateKey {
    /// A new one: ECDSA with P-256, which everybody understands.
    pub fn new() -> Result<Self, String> {
        KeyPair::generate()
            .map(Self)
            .map_err(|e| format!("cannot make a key: {e}"))
    }

    pub fn from_pem(pem: &[u8]) -> Result<Self, String> {
        let form = "the key has to be in the form PKCS #8: \
                    openssl pkcs8 -topk8 -nodes -in OLD -out NEW";
        match one::<PrivateKeyDer>(pem, "private key") {
            Ok(PrivateKeyDer::Pkcs8(key)) => KeyPair::try_from(&key)
                .map(Self)
                .map_err(|_| "a key of this kind cannot be used here".into()),
            Ok(_) => Err(form.into()),
            // It is there, but not for everybody.
            Err(_) if contains(pem, b"ENCRYPTED") => {
                Err(format!("it has a passphrase, and {form}"))
            }
            Err(e) => Err(e),
        }
    }

    pub fn pem(&self) -> String {
        self.0.serialize_pem()
    }

    pub fn public(&self) -> Result<PublicKey, String> {
        PublicKey::from_der(&self.0.public_key_der())
    }
}

fn contains(text: &[u8], word: &[u8]) -> bool {
    text.windows(word.len()).any(|part| part == word)
}

/// A public key for which there can be a certificate.
pub struct PublicKey {
    info: SubjectPublicKeyInfo,
    fingerprint: Fingerprint,
}

impl PublicKey {
    /// From DER, as in a certificate.
    pub(crate) fn from_der(der: &[u8]) -> Result<Self, String> {
        let info = SubjectPublicKeyInfo::from_der(der)
            .map_err(|_| "a public key of this kind cannot be used here")?;
        Ok(Self {
            info,
            fingerprint: Fingerprint::of(der),
        })
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }
}

impl PublicKeyData for PublicKey {
    fn der_bytes(&self) -> &[u8] {
        self.info.der_bytes()
    }

    fn algorithm(&self) -> &rcgen::SignatureAlgorithm {
        self.info.algorithm()
    }
}

/// The SHA-256 of a public key. People can compare it to find out whether two
/// machines talk about the same key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    pub(crate) fn of(der: &[u8]) -> Self {
        let hash = digest(&SHA256, der);
        Self(hash.as_ref().try_into().expect("32 bytes"))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("sha256:")?;
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// Bytes that nobody can guess.
pub(crate) fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    match SystemRandom::new().fill(&mut bytes) {
        Ok(()) => Ok(bytes),
        Err(_) => Err("this machine gives no random numbers".into()),
    }
}

/// The only thing of its kind in a text. With several, it would be unclear
/// which one is meant. The errors do not repeat anything of the text.
pub(crate) fn one<T: PemObject>(pem: &[u8], what: &str) -> Result<T, String> {
    let mut all = T::pem_slice_iter(pem);
    match (all.next(), all.next()) {
        (Some(Ok(one)), None) => Ok(one),
        (None, _) => Err(format!("there is no {what} in it (in PEM form)")),
        (Some(Ok(_)), Some(Ok(_))) => Err(format!("there is more than one {what} in it")),
        _ => Err("it is damaged".into()),
    }
}

/// One thing in PEM form, and nothing that was beside it.
pub(crate) fn to_pem(label: &str, der: &[u8]) -> String {
    let config = pem::EncodeConfig::new().set_line_ending(pem::LineEnding::LF);
    pem::encode_config(&pem::Pem::new(label, der), config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_the_same_after_writing_and_reading_it() {
        let key = PrivateKey::new().unwrap();
        let read = PrivateKey::from_pem(key.pem().as_bytes()).unwrap();
        let fingerprint = |key: &PrivateKey| key.public().unwrap().fingerprint();
        assert_eq!(fingerprint(&read), fingerprint(&key));
        let other = PrivateKey::new().unwrap();
        assert_ne!(fingerprint(&other), fingerprint(&key));
    }

    #[test]
    fn unusable_keys_are_explained_without_showing_them() {
        let key = PrivateKey::new().unwrap().pem();
        let secret = key.lines().nth(1).unwrap();
        let relabelled = |label: &str| key.replace("PRIVATE KEY", label);
        for (pem, expected) in [
            (relabelled("EC PRIVATE KEY"), "PKCS #8"),
            (relabelled("ENCRYPTED PRIVATE KEY"), "passphrase"),
            (key.repeat(2), "more than one"),
            (relabelled("CERTIFICATE"), "no private key"),
            (key.replace("-----END", "END"), "damaged"),
            (key.replacen(&secret[..8], "????????", 1), "damaged"),
            (key.replacen(&secret[..8], "AAAAAAAA", 1), "of this kind"),
            (String::new(), "no private key"),
        ] {
            let Err(error) = PrivateKey::from_pem(pem.as_bytes()) else {
                panic!("accepted instead of: {expected}");
            };
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains(&secret[8..24]), "the error shows the key");
        }
    }

    #[test]
    fn random_numbers_differ() {
        assert_ne!(random::<16>().unwrap(), random::<16>().unwrap());
    }
}
