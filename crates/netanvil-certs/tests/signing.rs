//! What a CA signs, and what it does not.

mod common;

use std::time::Duration;

use common::*;
use netanvil_certs::{utc, Address, Ca, Lifetime, Request, Scope};
use netanvil_serve::{Kind, Mark, Usage};
use rcgen::{
    Attribute, CertificateParams, CustomExtension, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose, SanType,
};
use x509_parser::prelude::{FromDer, X509Certificate};

fn mark(kind: Kind) -> Mark {
    format!("netanvil:{kind}:node1").parse().unwrap()
}

/// The name of the owner, and all extensions except the number of its key.
fn content(der: &[u8]) -> (String, Vec<(String, bool, Vec<u8>)>) {
    let (_, certificate) = X509Certificate::from_der(der).unwrap();
    let extensions = certificate.extensions().iter();
    let extensions = extensions.map(|e| (e.oid.to_id_string(), e.critical, e.value.to_vec()));
    let number_of_key = "2.5.29.14";
    (
        certificate.subject().to_string(),
        extensions.filter(|e| e.0 != number_of_key).collect(),
    )
}

#[test]
fn each_kind_gets_what_it_is_for() {
    let machine = Machine::new(Scope::Cluster, &[]);
    for kind in Kind::ALL {
        let addresses = match kind.usage() {
            Usage::Server => &["agent.example", "10.0.0.2", "2001:db8::1"][..],
            Usage::Client => &[],
        };
        let path = machine.sign(&request(addresses), &mark(*kind).to_string(), None);
        let der = certificate(&path.unwrap());
        assert_eq!(Mark::read(&der), Ok(Some(mark(*kind))));
        let (_, parsed) = X509Certificate::from_der(&der).unwrap();
        let name = format!("CN=netanvil {kind} node1");
        assert_eq!(parsed.subject().to_string(), name);

        let usage = parsed.extended_key_usage().unwrap().unwrap().value;
        assert_eq!(usage.server_auth, kind.usage() == Usage::Server);
        assert_eq!(usage.client_auth, kind.usage() == Usage::Client);
        assert!(!usage.any && usage.other.is_empty());
        assert!(!parsed.is_ca() && parsed.basic_constraints().unwrap().is_some());
        let usage = parsed.key_usage().unwrap().unwrap().value;
        assert_eq!(usage.to_string(), "Digital Signature");
        assert_eq!(content(&der).1.len(), 5, "{:?}", content(&der));

        let names = &parsed.subject_alternative_name().unwrap().unwrap().value;
        assert_eq!(names.general_names.len(), 1 + addresses.len());
        for address in addresses {
            assert_eq!(server(&machine.trusted(), &der, &[], address), Ok(()));
        }
        let as_client = client(&machine.trusted(), &der, &[]);
        assert_eq!(as_client.is_ok(), kind.usage() == Usage::Client);
    }
}

/// Whatever else it asks for makes no difference.
#[test]
fn a_request_decides_about_nothing_but_key_and_addresses() {
    let machine = Machine::new(Scope::Cluster, &[]);
    let addresses = ["agent.example", "10.0.0.2"];
    let plain = machine.sign(&request(&addresses), "netanvil:agent:node1", None);
    let plain = certificate(&plain.unwrap());

    let mut params = CertificateParams::new(addresses.map(String::from)).unwrap();
    params.distinguished_name = DistinguishedName::new();
    let name = "netanvil operator eve";
    params.distinguished_name.push(DnType::CommonName, name);
    let text = |text: &str| text.try_into().unwrap();
    params.subject_alt_names.extend([
        SanType::URI(text("netanvil:operator:eve")),
        SanType::URI(text("netanvil:leader:eve")),
        SanType::Rfc822Name(text("eve@example.com")),
    ]);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ClientAuth,
        ExtendedKeyUsagePurpose::Any,
    ];
    // That it is a CA.
    let mut is_ca =
        CustomExtension::from_oid_content(&[2, 5, 29, 19], b"\x30\x03\x01\x01\xff".into());
    is_ca.set_criticality(true);
    let unknown = CustomExtension::from_oid_content(&[1, 2, 3, 4], b"\x05\x00".into());
    params.custom_extensions = vec![is_ca, unknown];
    let key = KeyPair::generate().unwrap();
    // It is called `challengePassword`.
    let password = Attribute {
        oid: &[1, 2, 840, 113549, 1, 9, 7],
        values: b"\x31\x05\x0c\x03abc".into(),
    };
    let greedy = params.serialize_request_with_attributes(&key, vec![password]);
    let greedy = greedy.unwrap().pem().unwrap();

    std::fs::write(machine.tmp.path().join("greedy.csr"), &greedy).unwrap();
    let mut read = Request::read(&machine.tmp.path().join("greedy.csr")).unwrap();
    read.left_out.sort();
    let left_out = [
        "a name of its own",
        "attributes",
        "extensions such as usages",
        "names that are not addresses",
    ];
    assert_eq!(read.left_out, left_out);
    std::fs::remove_file(machine.tmp.path().join("agent-node1.crt")).unwrap();
    let made = machine.sign(&greedy, "netanvil:agent:node1", None);
    let made = certificate(&made.unwrap());
    assert_eq!(content(&made), content(&plain));
    let (_, parsed) = X509Certificate::from_der(&made).unwrap();
    assert_eq!(parsed.public_key().raw, key.public_key_der());

    // Nor does it get to be a client by asking for that.
    assert!(client(&machine.trusted(), &made, &[]).is_err());
}

#[test]
fn servers_have_addresses_and_clients_do_not() {
    let machine = Machine::new(Scope::Cluster, &[]);
    for kind in Kind::ALL {
        let wrong = match kind.usage() {
            Usage::Server => vec![],
            Usage::Client => vec!["agent.example"],
        };
        let error = machine.sign(&request(&wrong), &mark(*kind).to_string(), None);
        let error = error.unwrap_err().to_string();
        assert!(error.contains(kind.as_str()), "{error}");
    }
    assert_eq!(machine.issued(), []);
}

/// It may have been copied from `--listen`.
#[test]
fn a_certificate_is_for_addresses_that_lead_somewhere() {
    let machine = Machine::new(Scope::Cluster, &[]);
    for everywhere in ["0.0.0.0", "::", "::ffff:0.0.0.0"] {
        let addresses = ["agent.example", everywhere];
        let given = addresses.map(|address| address.parse().unwrap());
        let made = machine.dir.new_request(Kind::Agent, &given);
        // Or somebody has asked with another program.
        let params = CertificateParams::new(addresses.map(String::from)).unwrap();
        let asked = params.serialize_request(&KeyPair::generate().unwrap());
        let asked = asked.unwrap().pem().unwrap();
        let signed = machine.sign(&asked, "netanvil:agent:node1", None);
        for error in [made.unwrap_err(), signed.unwrap_err()] {
            let error = error.to_string();
            let expected = format!("{} stands for all", given[1]);
            assert!(error.starts_with(&expected), "{error}");
        }
    }
    assert_eq!(machine.issued(), []);
    let left = [Kind::Agent].map(|kind| machine.dir.key(kind));
    assert!(left.iter().all(|path| !path.exists()));
}

/// Nobody would sign it.
#[test]
fn a_request_has_as_many_addresses_as_can_be_signed() {
    let machine = Machine::empty();
    let addresses = |count| -> Vec<Address> {
        let names = (0..count).map(|i| format!("a{i}.example").parse().unwrap());
        names.collect()
    };
    let refused = machine.dir.new_request(Kind::Agent, &addresses(101));
    let error = refused.unwrap_err().to_string();
    assert!(error.contains("more than 100 addresses"), "{error}");
    assert!(!machine.dir.path().exists());
    let made = machine.dir.new_request(Kind::Agent, &addresses(100));
    let read = Request::read(&made.unwrap().request).unwrap();
    assert_eq!(read.addresses.len(), 100);
}

#[test]
fn a_ca_for_this_machine_says_how_to_get_another_one() {
    let machine = Machine::new(Scope::ThisMachine, &[]);
    for elsewhere in [
        "agent.example",
        "10.0.0.2",
        "2001:db8::1",
        "*.agents.example",
    ] {
        let request = request(&["localhost", elsewhere]);
        let error = machine.sign(&request, "netanvil:agent:node1", None);
        let error = error.unwrap_err().to_string();
        assert!(error.contains(elsewhere), "{error}");
        assert!(error.contains("certs init --cluster"), "{error}");
    }
    assert_eq!(machine.issued(), []);
    let here = request(&["localhost", "a.localhost", "127.1.2.3", "::1"]);
    machine.sign(&here, "netanvil:agent:node1", None).unwrap();
}

#[test]
fn a_certificate_is_valid_for_the_life_of_its_kind_or_less() {
    // A date with a time of day, before and after the year 2050, when dates are
    // written in another way.
    for start in [1_893_470_580, 2_524_608_000 - 86_400] {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(start);
        let ca = Ca::new(Scope::Cluster, now).unwrap();
        let machine = Machine::empty();
        machine.dir.init(&ca, &[], now).unwrap();
        let sign = |kind: Kind, lifetime: Option<&str>| {
            let addresses: Vec<Address> = match kind.usage() {
                Usage::Server => vec!["agent.example".parse().unwrap()],
                Usage::Client => vec![],
            };
            let path = machine.tmp.path().join("request");
            std::fs::write(&path, request(&[])).unwrap();
            let key = Request::read(&path).unwrap().key;
            let lifetime = lifetime.map(|text| text.parse().unwrap());
            ca.sign(mark(kind), &addresses, &key, lifetime, now)
        };
        for kind in Kind::ALL {
            let longest = Lifetime::longest(*kind).as_duration();
            for (wanted, life) in [
                (None, longest),
                (Some("12h"), Duration::from_secs(12 * 3600)),
                (Some("1m"), Duration::from_secs(60)),
            ] {
                let certificate = sign(*kind, wanted).unwrap();
                let details = certificate.details();
                assert_eq!(details.until, now + life, "{kind} {wanted:?}");
                // For clocks that are slow.
                assert_eq!(details.from, now - Duration::from_secs(300));
            }
            let days = longest.as_secs() / DAY.as_secs();
            for longer in [format!("{}d", days + 1), format!("{}m", days * 24 * 60 + 1)] {
                let error = sign(*kind, Some(&longer)).err().unwrap().to_string();
                assert!(error.contains("at most"), "{error}");
            }
        }
    }
}

#[test]
fn nothing_is_valid_for_longer_than_its_ca() {
    let start = now();
    let ca = Ca::new(Scope::Cluster, start).unwrap();
    assert_eq!(ca.until(), start + Lifetime::CA.as_duration());
    let machine = Machine::empty();
    machine.dir.init(&ca, &[], start).unwrap();
    let key = some_key();
    let sign = |now| ca.sign(mark(Kind::Leader), &[], &key, None, now);

    let until = |now| sign(now).unwrap().details().until;
    let last = ca.until() - 90 * DAY;
    assert_eq!(until(last), ca.until());
    assert_eq!(until(last - DAY), ca.until() - DAY);
    assert_eq!(until(last + DAY), ca.until());
    assert_eq!(until(ca.until() - Duration::from_secs(1)), ca.until());
    // Too late, or too early because a clock is wrong.
    let never = std::time::UNIX_EPOCH;
    let another = "netanvil-cli certs init --cluster --certs DIR";
    for (wrong, remedy) in [
        (ca.until(), another),
        (ca.until() + DAY, another),
        (start - DAY, "check the clock"),
        (never, "check the clock"),
    ] {
        let error = sign(wrong).err().unwrap().to_string();
        let expected = format!("here it is {}: ", utc(wrong));
        assert!(error.contains(&expected), "{error}");
        assert!(error.contains(remedy), "{error}");
    }
    let here = Ca::new(Scope::ThisMachine, start).unwrap();
    let error = here.sign(mark(Kind::Leader), &[], &key, None, here.until());
    let error = error.err().unwrap().to_string();
    assert!(error.ends_with("certs init --certs DIR"), "{error}");
}

#[test]
fn every_certificate_has_a_number_of_its_own() {
    let machine = Machine::new(Scope::Cluster, &[]);
    let request = request(&[]);
    // For the same key.
    for name in ["c", "a", "b"] {
        let mark = format!("netanvil:leader:{name}");
        machine.sign(&request, &mark, None).unwrap();
    }
    let issued = machine.issued();
    assert_eq!(issued.len(), 3);
    for (i, one) in issued.iter().enumerate() {
        assert_eq!(one.key, issued[0].key);
        assert!(one.serial.to_string().len() > 16, "{}", one.serial);
        assert!(issued[..i].iter().all(|other| other.serial != one.serial));
    }
}

#[test]
fn the_oldest_certificate_comes_first() {
    let machine = Machine::new(Scope::Cluster, &[]);
    let (ca, key) = (machine.dir.ca().unwrap(), some_key());
    // For most of them it is the same second, so their names decide.
    for (seconds, names) in [(2, "fbdaec"), (3, "0"), (1, "z")] {
        let then = now() + Duration::from_secs(seconds);
        for name in names.chars().map(String::from) {
            let mark = format!("netanvil:leader:{name}").parse().unwrap();
            let certificate = ca.sign(mark, &[], &key, None, then).unwrap();
            let to = machine.tmp.path().join(name);
            machine.dir.issue(&ca, certificate, &to, then).unwrap();
        }
    }
    let issued = machine.issued().into_iter();
    let names: String = issued.map(|one| one.mark.name.to_string()).collect();
    assert_eq!(names, "zabcdef0");
}

#[test]
fn dates_are_written_for_people() {
    let date = |seconds| utc(std::time::UNIX_EPOCH + Duration::from_secs(seconds));
    assert_eq!(date(0), "1970-01-01 00:00 UTC");
    assert_eq!(date(1_893_470_580), "2030-01-01 04:03 UTC");
}
