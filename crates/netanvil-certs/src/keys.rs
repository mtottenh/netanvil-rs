//! Keys and numbers.

use std::fmt;
use std::str::FromStr;

use rcgen::{KeyPair, PublicKeyData, SubjectPublicKeyInfo};
use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::PrivateKeyDer;

use crate::Error;

/// In front of a fingerprint.
const SHA256_IS: &str = "sha256:";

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
            Err(_) if has_passphrase(pem) => Err(format!("it has a passphrase, and {form}")),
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

/// Whether a key in PEM form is encrypted.
pub(crate) fn has_passphrase(pem: &[u8]) -> bool {
    let word = b"ENCRYPTED";
    pem.windows(word.len()).any(|part| part == word)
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

/// The SHA-256 of something, such as a public key. People can compare it to find
/// out whether two machines talk about the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    pub fn of(bytes: &[u8]) -> Self {
        let hash = digest(&SHA256, bytes);
        Self(hash.as_ref().try_into().expect("32 bytes"))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(SHA256_IS)?;
        to_hex(&self.0, f)
    }
}

impl FromStr for Fingerprint {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let bytes = text.strip_prefix(SHA256_IS).and_then(from_hex);
        bytes.map(Self).ok_or_else(|| {
            format!("{text:?} is not a fingerprint: it is {SHA256_IS} with 64 hexadecimal digits")
        })
    }
}

/// A random number. Nobody else has the same, and nobody can guess it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Id([u8; 16]);

impl Id {
    pub fn new() -> Result<Self, Error> {
        Ok(Self(random()?))
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        to_hex(&self.0, f)
    }
}

impl FromStr for Id {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let bytes = from_hex(text).map(Self);
        bytes.ok_or_else(|| format!("{text:?} is not an ID: it has 32 hexadecimal digits"))
    }
}

fn to_hex(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    bytes.iter().try_for_each(|b| write!(f, "{b:02x}"))
}

/// Only what `to_hex` writes, so there is one text for each number.
fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digit = |b: &u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if (pairs.len(), rest) != (N, &[]) {
        return None;
    }
    let mut bytes = [0; N];
    for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = digit(high)? << 4 | digit(low)?;
    }
    Some(bytes)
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
        assert_ne!(Id::new().unwrap(), Id::new().unwrap());
    }

    /// Otherwise two texts could be the same number, but look different in a list.
    #[test]
    fn each_number_is_written_in_one_way() {
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(id.parse::<Id>().unwrap().to_string(), id);
        let fingerprint = format!("sha256:{}", id.repeat(2));
        let read: Fingerprint = fingerprint.parse().unwrap();
        assert_eq!(read.to_string(), fingerprint);
        // As `sha256sum` shows it for nothing.
        let nothing = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(Fingerprint::of(b"").to_string(), nothing);

        for bad in [
            "",
            &id[..30],
            &id[..31],
            &format!("{id}0"),
            &format!("{id}00"),
        ] {
            assert!(bad.parse::<Id>().is_err(), "{bad}");
        }
        for (digit, bad) in [("a", "A"), ("a", "g"), ("0", "+"), ("0", " "), ("01", "é")] {
            let id = id.replacen(digit, bad, 1);
            assert!(id.parse::<Id>().is_err(), "{id}");
            let fingerprint = fingerprint.replacen(digit, bad, 1);
            assert!(fingerprint.parse::<Fingerprint>().is_err(), "{fingerprint}");
        }
        for bad in [
            &fingerprint[7..],
            &fingerprint[..70],
            &fingerprint.to_uppercase(),
        ] {
            assert!(bad.parse::<Fingerprint>().is_err(), "{bad}");
        }
    }
}
