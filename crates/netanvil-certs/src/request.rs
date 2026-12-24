//! What somebody asks a CA to sign.

use std::path::Path;

use netanvil_serve::Kind;
use rcgen::{CertificateParams, DistinguishedName};
use rustls::pki_types::CertificateSigningRequestDer;
use x509_parser::certification_request::X509CertificationRequest;
use x509_parser::cri_attributes::ParsedCriAttribute;
use x509_parser::extensions::{GeneralName, ParsedExtension};
use x509_parser::oid_registry;
use x509_parser::prelude::FromDer;

use crate::certificate::check_addresses;
use crate::keys::{one, PrivateKey, PublicKey};
use crate::{files, Address, Error};

/// More of them could not be checked by the person who signs them.
const MAX_ADDRESSES: usize = 100;

/// A request for a certificate. It can say a lot, but only the public key and
/// the addresses are used. The CA decides about everything else.
pub struct Request {
    pub key: PublicKey,
    pub addresses: Vec<Address>,
    /// What else it asks for, and does not get.
    pub left_out: Vec<&'static str>,
}

impl Request {
    /// A request for the certificate of this key, in PEM form.
    pub(crate) fn create(key: &PrivateKey, addresses: &[Address]) -> Result<String, String> {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.subject_alt_names = addresses.iter().map(Address::san).collect();
        let request = params.serialize_request(&key.0);
        let request = request.and_then(|request| request.pem());
        request.map_err(|e| format!("cannot make a request: {e}"))
    }

    /// Like [`Request::from_pem`], from a file.
    pub fn read(path: &Path) -> Result<Self, Error> {
        let pem = files::read_untrusted(path)?;
        Self::from_pem(&pem).map_err(Error::file(path))
    }

    /// Whether it can be for somebody of this kind: servers have addresses.
    pub fn check(&self, kind: Kind) -> Result<(), Error> {
        Ok(check_addresses(kind, &self.addresses)?)
    }

    /// Read a request in PEM form. Whoever has made it has the key.
    pub fn from_pem(pem: &[u8]) -> Result<Self, String> {
        let der: CertificateSigningRequestDer = one(pem, "certificate request")?;
        let request = match X509CertificationRequest::from_der(&der) {
            Ok((&[], request)) => request,
            _ => return Err("the certificate request is damaged".into()),
        };
        let algorithm = &request.signature_algorithm.algorithm;
        // This one would also accept short keys.
        let is_old = *algorithm == oid_registry::OID_PKCS1_SHA1WITHRSA
            || *algorithm == oid_registry::OID_SHA1_WITH_RSA;
        if is_old || request.verify_signature().is_err() {
            return Err(
                "the signature of the certificate request is wrong or of an unknown \
                        kind. Use an EC key with P-256 or P-384, Ed25519, or RSA from 2048 bits"
                    .into(),
            );
        }

        let info = &request.certification_request_info;
        let mut addresses = Vec::new();
        let mut left_out = Vec::new();
        let mut leave_out = |what| {
            if !left_out.contains(&what) {
                left_out.push(what);
            }
        };
        if info.subject.iter().next().is_some() {
            leave_out("a name of its own");
        }
        for attribute in info.iter_attributes() {
            let ParsedCriAttribute::ExtensionRequest(wanted) = attribute.parsed_attribute() else {
                leave_out("attributes");
                continue;
            };
            for extension in &wanted.extensions {
                match extension.parsed_extension() {
                    ParsedExtension::SubjectAlternativeName(names) => {
                        for name in &names.general_names {
                            let address = match name {
                                GeneralName::DNSName(name) => Address::from_name(name)?,
                                GeneralName::IPAddress(bytes) => Address::from_ip(bytes)?,
                                _ => {
                                    leave_out("names that are not addresses");
                                    continue;
                                }
                            };
                            if addresses.contains(&address) {
                                continue;
                            }
                            // Now, as it takes long to compare very many.
                            if addresses.len() == MAX_ADDRESSES {
                                return Err(format!(
                                    "the certificate request names more than {MAX_ADDRESSES} \
                                     addresses, which nobody could check"
                                ));
                            }
                            addresses.push(address);
                        }
                    }
                    _ if extension.oid == oid_registry::OID_X509_EXT_SUBJECT_ALT_NAME => {
                        return Err("the addresses in the certificate request are damaged".into())
                    }
                    _ => leave_out("extensions such as usages"),
                }
            }
        }
        Ok(Self {
            key: PublicKey::from_der(info.subject_pki.raw)?,
            addresses,
            left_out,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::to_pem;
    use rcgen::{CustomExtension, Ia5String, KeyPair, SanType};

    fn named(names: Vec<SanType>) -> CertificateParams {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.subject_alt_names = names;
        params
    }

    fn der(params: CertificateParams) -> Vec<u8> {
        let key = KeyPair::generate().unwrap();
        params.serialize_request(&key).unwrap().der().to_vec()
    }

    fn read(der: &[u8]) -> Result<Request, String> {
        Request::from_pem(to_pem("CERTIFICATE REQUEST", der).as_bytes())
    }

    fn error(der: &[u8]) -> String {
        read(der).err().expect("an error")
    }

    fn dns(name: &str) -> SanType {
        SanType::DnsName(Ia5String::try_from(name).unwrap())
    }

    #[test]
    fn our_own_requests_can_be_read() {
        let key = PrivateKey::new().unwrap();
        let addresses: Vec<Address> = ["agent.example", "*.agents.example", "10.0.0.2", "::1"]
            .map(|address| address.parse().unwrap())
            .into();
        let request = Request::create(&key, &addresses).unwrap();
        let request = Request::from_pem(request.as_bytes()).unwrap();
        assert_eq!(request.addresses, addresses);
        assert_eq!(request.left_out, [""; 0]);
        let fingerprint = key.public().unwrap().fingerprint();
        assert_eq!(request.key.fingerprint(), fingerprint);
        // Leaders have no addresses.
        let request = Request::create(&key, &[]).unwrap();
        let request = Request::from_pem(request.as_bytes()).unwrap();
        assert_eq!(request.addresses, []);
    }

    #[test]
    fn only_the_owner_of_the_key_can_make_a_request() {
        let good = der(named(vec![dns("agent.example")]));
        assert!(read(&good).is_ok());
        let last = good.len() - 1;
        // The signature, and what it is for.
        let name = good.windows(5).position(|part| part == b"agent").unwrap();
        for place in [last, last - 20, name] {
            let mut bad = good.clone();
            bad[place] ^= 1;
            let error = error(&bad);
            assert!(error.contains("signature"), "{error}");
        }
        // The key of somebody else.
        let mut stolen = good.clone();
        let other = der(named(vec![dns("agent.example")]));
        let point = |der: &[u8]| {
            der.windows(2)
                .position(|part| part == [0x00, 0x04])
                .unwrap()
                + 2
        };
        let (to, from) = (point(&good), point(&other));
        stolen[to..to + 64].copy_from_slice(&other[from..from + 64]);
        assert!(error(&stolen).contains("signature"));
    }

    #[test]
    fn addresses_have_no_port_and_are_not_mixed_up() {
        for bad in [
            "agent:9090",
            "10.0.0.2",
            "2001:db8::1",
            "*",
            "a b",
            "",
            "a\nb",
        ] {
            let error = error(&der(named(vec![dns("good.example"), dns(bad)])));
            assert!(error.contains(&format!("{bad:?}")), "{error}");
        }
    }

    #[test]
    fn damaged_requests_are_errors() {
        let good = der(named(vec![dns("agent.example")]));
        assert!(error(&good[..good.len() - 1]).contains("damaged"));
        assert!(error(&[&good[..], &[0]].concat()).contains("damaged"));
        assert!(error(b"").contains("damaged"));

        let pem = to_pem("CERTIFICATE REQUEST", &good);
        let error = |pem: &str| Request::from_pem(pem.as_bytes()).err().unwrap();
        assert!(error(&pem.repeat(2)).contains("more than one"));
        assert!(error("").contains("no certificate request"));
        assert!(error(&to_pem("CERTIFICATE", &good)).contains("no certificate request"));

        // Addresses that cannot be read must not go unnoticed.
        let mut params = named(vec![]);
        let broken = CustomExtension::from_oid_content(&[2, 5, 29, 17], vec![0x30, 0x7f]);
        params.custom_extensions = vec![broken];
        assert!(self::error(&der(params)).contains("addresses"));
    }

    #[test]
    fn nobody_can_check_a_thousand_addresses() {
        let names = |count| (0..count).map(|i| dns(&format!("a{i}.example"))).collect();
        assert_eq!(read(&der(named(names(100)))).unwrap().addresses.len(), 100);
        // Whatever comes after them is not looked at.
        let bad = [names(101), vec![dns("a b")]].concat();
        for too_many in [names(101), bad] {
            let error = error(&der(named(too_many)));
            assert!(error.contains("more than 100"), "{error}");
        }
        // The same one again is not another one.
        let same = vec![dns("a.example"); 101];
        assert_eq!(read(&der(named(same))).unwrap().addresses.len(), 1);
    }
}
