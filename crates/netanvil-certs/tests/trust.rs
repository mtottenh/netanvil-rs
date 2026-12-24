//! What others accept that trust a CA of ours, among them those who have never
//! heard of netanvil.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::*;
use netanvil_certs::Scope;
use netanvil_serve::{Kind, Mark};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, SanType,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer};
use x509_parser::prelude::{FromDer, X509Certificate};
use x509_parser::revocation_list::CertificateRevocationList;
use ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};

/// A certificate as somebody else would make it.
fn params(name: &str, names: &[&str], usages: &[ExtendedKeyUsagePurpose]) -> CertificateParams {
    let names: Vec<_> = names.iter().map(|name| name.to_string()).collect();
    let mut params = CertificateParams::new(names).unwrap();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = usages.to_vec();
    params.use_authority_key_identifier_extension = true;
    params
}

fn authority(name: &str) -> CertificateParams {
    let mut params = params(name, &[], &[]);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params
}

fn sign(
    params: CertificateParams,
    (issuer, key): &(rcgen::Certificate, KeyPair),
) -> CertificateDer<'static> {
    let own = KeyPair::generate().unwrap();
    params.signed_by(&own, issuer, key).unwrap().der().clone()
}

fn mark(text: &str) -> SanType {
    SanType::URI(text.try_into().unwrap())
}

#[test]
fn a_new_cluster_accepts_its_own_certificates() {
    let machine = Machine::new(Scope::ThisMachine, &[Kind::Agent, Kind::Leader]);
    let (ca, agent) = (machine.trusted(), machine.own(Kind::Agent));
    for address in ["localhost", "127.0.0.1", "::1"] {
        assert_eq!(server(&ca, &agent, &[], address), Ok(()), "{address}");
    }
    assert!(server(&ca, &agent, &[], "127.0.0.2").is_err());
    assert!(server(&ca, &agent, &[], "agent.example").is_err());
    let leader = machine.own(Kind::Leader);
    assert_eq!(client(&ca, &leader, &[]), Ok(()));
    // Also if it is looked up in the list, which has to be that of the CA.
    let list = CertificateRevocationListDer::from_pem_file(machine.dir.revoked()).unwrap();
    assert_eq!(client_with_list(&ca, &leader, &[], Some(list)), Ok(()));

    // With the key of an agent, nobody can use another agent. Nor can a leader
    // be taken for one.
    assert!(client(&ca, &agent, &[]).is_err());
    assert!(server(&ca, &leader, &[], "localhost").is_err());

    // Another CA is somebody else.
    let other = Machine::new(Scope::ThisMachine, &[Kind::Agent, Kind::Leader]);
    assert!(client(&other.trusted(), &leader, &[]).is_err());
    let list = CertificateRevocationListDer::from_pem_file(other.dir.revoked()).unwrap();
    assert!(client_with_list(&ca, &leader, &[], Some(list)).is_err());
    assert!(server(&other.trusted(), &agent, &[], "localhost").is_err());
}

/// The list of a CA is found by its name.
#[test]
fn every_ca_has_a_name_of_its_own() {
    let name = |scope| {
        let ca = Machine::new(scope, &[]).trusted();
        let (_, ca) = X509Certificate::from_der(&ca).unwrap();
        ca.subject().to_string()
    };
    let names = [Scope::ThisMachine, Scope::Cluster, Scope::Cluster].map(name);
    assert!(names.iter().all(|name| name.starts_with("CN=netanvil ")));
    assert!(names[0] != names[1] && names[1] != names[2], "{names:?}");
}

#[test]
fn the_first_list_is_empty_and_good_for_a_year() {
    let machine = Machine::new(Scope::Cluster, &[]);
    let list = CertificateRevocationListDer::from_pem_file(machine.dir.revoked()).unwrap();
    let (_, list) = CertificateRevocationList::from_der(&list).unwrap();
    assert_eq!(list.iter_revoked_certificates().count(), 0);
    assert_eq!(list.crl_number(), Some(&1u8.into()));
    let seconds = |time: SystemTime| time.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let from = now() - Duration::from_secs(5 * 60);
    assert_eq!(list.last_update().timestamp(), seconds(from));
    let next = list.next_update().unwrap().timestamp();
    assert_eq!(next, seconds(now() + 365 * DAY));
}

/// Even if somebody signs with its key what this program would refuse.
#[test]
fn a_ca_for_this_machine_is_worth_nothing_elsewhere() {
    let machine = Machine::new(Scope::ThisMachine, &[]);
    let (ca, stolen) = (machine.trusted(), machine.stolen());
    let key = KeyPair::generate().unwrap();
    let intermediate = authority("intermediate");
    let intermediate = intermediate.signed_by(&key, &stolen.0, &stolen.1).unwrap();
    let chain = vec![intermediate.der().clone()];
    for (issuer, chain) in [(stolen, vec![]), ((intermediate, key), chain)] {
        let make = |names: &[&str]| sign(params("x", names, &[ServerAuth, ClientAuth]), &issuer);
        for (names, address) in [
            (&["localhost", "127.0.0.1", "::1"][..], "localhost"),
            (&["localhost", "127.0.0.1", "::1"], "127.0.0.1"),
            (&["localhost", "127.0.0.1", "::1"], "::1"),
            (&["a.localhost"], "a.localhost"),
            (&["127.200.0.1"], "127.200.0.1"),
        ] {
            let certificate = make(names);
            assert_eq!(server(&ca, &certificate, &chain, address), Ok(()));
            assert_eq!(client(&ca, &certificate, &chain), Ok(()));
        }
        for (names, address) in [
            (&["agent.example.com"][..], "agent.example.com"),
            (&["*.example.com"], "agent.example.com"),
            (&["notlocalhost"], "notlocalhost"),
            (&["localhost.example.com"], "localhost.example.com"),
            (&["10.0.0.2"], "10.0.0.2"),
            (&["126.255.255.255"], "126.255.255.255"),
            (&["128.0.0.1"], "128.0.0.1"),
            (&["2001:db8::1"], "2001:db8::1"),
            (&["::2"], "::2"),
            // One that is allowed does not help.
            (&["localhost", "agent.example.com"], "localhost"),
            (&["localhost", "10.0.0.2"], "localhost"),
            (&["127.0.0.1", "2001:db8::1"], "127.0.0.1"),
        ] {
            let certificate = make(names);
            assert!(
                server(&ca, &certificate, &chain, address).is_err(),
                "{names:?}"
            );
            assert!(client(&ca, &certificate, &chain).is_err(), "{names:?}");
        }
        // Without any name of that kind there is nothing to check. Such a
        // certificate is only good for a client.
        for name in ["agent.example.com", "10.0.0.2"] {
            for mark in [None, Some(mark("netanvil:agent:a"))] {
                let mut nameless = params(name, &[], &[ServerAuth, ClientAuth]);
                nameless.subject_alt_names.extend(mark);
                let nameless = sign(nameless, &issuer);
                assert!(server(&ca, &nameless, &chain, name).is_err());
                assert_eq!(client(&ca, &nameless, &chain), Ok(()));
            }
        }
    }
}

#[test]
fn the_limits_of_a_ca_cannot_be_left_out() {
    let machine = Machine::new(Scope::ThisMachine, &[]);
    let ca = machine.trusted();
    let (original, key) = machine.stolen();
    // The same name and key once more, but without limits.
    let mut second = authority("");
    second.distinguished_name = original.params().distinguished_name.clone();
    let second = second.self_signed(&key).unwrap();
    let chain = [second.der().clone()];
    let server_elsewhere = sign(
        params("x", &["agent.example.com"], &[ServerAuth]),
        &(second, key),
    );
    assert!(server(&ca, &server_elsewhere, &chain, "agent.example.com").is_err());
}

/// What a program with `webpki` has to know about usages.
#[test]
fn usages_are_checked_unless_there_are_none() {
    let machine = Machine::new(Scope::Cluster, &[]);
    let (ca, issuer) = (machine.trusted(), machine.stolen());
    let make = |usages: &[ExtendedKeyUsagePurpose]| {
        let mut params = params("x", &["agent.example"], usages);
        params.subject_alt_names.push(mark("netanvil:leader:x"));
        sign(params, &issuer)
    };
    assert_eq!(client(&ca, &make(&[ClientAuth]), &[]), Ok(()));
    assert!(client(&ca, &make(&[ServerAuth]), &[]).is_err());
    assert!(server(&ca, &make(&[ClientAuth]), &[], "agent.example").is_err());
    // It says nothing about itself, and is accepted as both. None of ours is
    // like this.
    assert_eq!(client(&ca, &make(&[]), &[]), Ok(()));
    assert_eq!(server(&ca, &make(&[]), &[], "agent.example"), Ok(()));

    // A CA for servers does not make clients.
    let mut limited = authority("servers");
    limited.extended_key_usages = vec![ServerAuth];
    let key = KeyPair::generate().unwrap();
    let limited = limited.signed_by(&key, &issuer.0, &issuer.1).unwrap();
    let chain = [limited.der().clone()];
    let client_below = sign(params("x", &[], &[ClientAuth]), &(limited, key));
    assert!(client(&ca, &client_below, &chain).is_err());
}

#[test]
fn openssl_agrees() {
    let machine = Machine::new(Scope::ThisMachine, &[Kind::Agent, Kind::Leader]);
    let ca = machine.dir.trusted();
    let list = machine.dir.revoked();
    let server = ["-purpose", "sslserver"];
    let client = ["-purpose", "sslclient"];
    let agent = machine.dir.certificate(Kind::Agent);
    let leader = machine.dir.certificate(Kind::Leader);
    let with_list = ["-crl_check", "-CRLfile", list.to_str().unwrap()];
    for more in [&[][..], &with_list] {
        for address in [["-verify_hostname", "localhost"], ["-verify_ip", "::1"]] {
            let more = [&server, &address, more].concat();
            assert_eq!(openssl_verify(&ca, &agent, &more), Ok(()));
        }
        let more = [&client, more].concat();
        assert_eq!(openssl_verify(&ca, &leader, &more), Ok(()));
    }
    assert!(openssl_verify(&ca, &agent, &client).is_err());
    assert!(openssl_verify(&ca, &leader, &server).is_err());
    let elsewhere = [&server[..], &["-verify_hostname", "agent.example"]].concat();
    assert!(openssl_verify(&ca, &agent, &elsewhere).is_err());

    // The limits of the CA. A name with a dot in the common name would be one
    // of the names that are checked, so ours never has one there.
    let issuer = machine.stolen();
    let write = |params| {
        let own = KeyPair::generate().unwrap();
        let path = machine.tmp.path().join("other.crt");
        let certificate = CertificateParams::signed_by(params, &own, &issuer.0, &issuer.1);
        std::fs::write(&path, certificate.unwrap().pem()).unwrap();
        path
    };
    for names in [&["agent.example.com"][..], &["localhost", "10.0.0.2"]] {
        let other = write(params("x", names, &[ServerAuth]));
        let error = openssl_verify(&ca, &other, &server).unwrap_err();
        assert!(error.contains("permitted subtree violation"), "{error}");
    }
    let ann = write(params("ann.smith", &[], &[ClientAuth]));
    assert!(openssl_verify(&ca, &ann, &client).is_err());
    let ann = machine.sign(&request(&[]), "netanvil:operator:ann.smith", None);
    assert_eq!(openssl_verify(&ca, &ann.unwrap(), &client), Ok(()));
}

#[test]
fn others_can_read_our_marks() {
    let machine = Machine::new(Scope::Cluster, &[]);
    let path = machine.sign(&request(&["agent.example"]), "netanvil:agent:node1", None);
    let output = openssl(&[
        "x509",
        "-noout",
        "-subject",
        "-ext",
        "subjectAltName,extendedKeyUsage",
        "-in",
        path.unwrap().to_str().unwrap(),
    ]);
    let said = String::from_utf8(output.stdout).unwrap();
    for expected in [
        "CN = netanvil agent node1",
        "URI:netanvil:agent:node1, DNS:agent.example",
        "TLS Web Server Authentication",
    ] {
        assert!(said.contains(expected), "{said}");
    }
    let details = machine.issued().remove(0);
    assert_eq!(details.mark.to_string(), "netanvil:agent:node1");
    let der = certificate(&machine.tmp.path().join("agent-node1.crt"));
    assert_eq!(Mark::read(&der).unwrap(), Some(details.mark));
}
