//! A CA that somebody else has made. These tests need `openssl`.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use common::*;
use netanvil_certs::{Ca, Error, Scope};
use netanvil_serve::Kind;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, SignatureAlgorithm,
    PKCS_ECDSA_P256_SHA256, PKCS_ED25519,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateRevocationListDer;

const OLD_CERTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/old-certs.sh");

/// Take over the CA in a directory.
fn adopt(from: &Path) -> Result<Machine, Error> {
    let machine = Machine::empty();
    machine.dir.init(&Ca::take_over(from)?, &[], now())?;
    Ok(machine)
}

/// Make a CA with a key of this kind.
fn make(dir: &Path, key: &[&str], more: &[&str]) {
    let path = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    let (certificate, secret) = (path("ca.crt"), path("ca.key"));
    let args = [
        "req",
        "-x509",
        "-nodes",
        "-days",
        "100",
        "-out",
        &certificate,
    ];
    let output = openssl(&[&args, &["-keyout", &secret][..], key, more].concat());
    assert!(output.status.success(), "{output:?}");
}

const EC: [&str; 4] = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256"];

fn error(dir: &Path) -> String {
    match adopt(dir) {
        Ok(_) => panic!("accepted"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn the_ca_of_an_older_release_goes_on() {
    let made = tempfile::tempdir().unwrap();
    let output = Command::new(OLD_CERTS).arg(made.path()).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let before = contents(made.path());
    let machine = adopt(made.path()).unwrap();
    assert_eq!(contents(made.path()), before);

    // Everybody still trusts it, and it still knows its agents.
    let ca = machine.trusted();
    assert_eq!(certificate(&made.path().join("ca.crt")), ca);
    let old = certificate(&made.path().join("agent.crt"));
    assert_eq!(server(&ca, &old, &[], "localhost"), Ok(()));

    let agent = machine
        .sign(&request(&["other.example"]), "netanvil:agent:other", None)
        .unwrap();
    let leader = machine
        .sign(&request(&[]), "netanvil:leader:leader1", None)
        .unwrap();
    let (trusted, list) = (machine.dir.trusted(), machine.dir.revoked());
    assert_eq!(
        server(&ca, &certificate(&agent), &[], "other.example"),
        Ok(())
    );
    assert_eq!(client(&ca, &certificate(&leader), &[]), Ok(()));
    // Its list as well, although it has numbered its key in another way.
    let with_list = ["-crl_check", "-CRLfile", list.to_str().unwrap()];
    for path in [&agent, &leader] {
        let verified = openssl_verify_loosely(&trusted, path, &with_list);
        assert_eq!(verified, Ok(()));
    }
    let list = String::from_utf8(openssl(&["crl", "-noout", "-text", "-in", with_list[2]]).stdout);
    let list = list.unwrap();
    assert!(list.contains("No Revoked Certificates"), "{list}");
    let numbers: Vec<_> = [&list, &text(&trusted)]
        .map(|text| after(text, "Key Identifier: \n").replace("keyid:", ""))
        .into();
    assert_eq!(numbers[0], numbers[1]);
}

fn text(certificate: &Path) -> String {
    let path = certificate.to_str().unwrap();
    let output = openssl(&["x509", "-noout", "-text", "-in", path]);
    String::from_utf8(output.stdout).unwrap()
}

/// The line after a text.
fn after(text: &str, before: &str) -> String {
    let rest = text
        .split(before)
        .nth(1)
        .unwrap_or_else(|| panic!("{text}"));
    rest.lines().next().unwrap().trim().into()
}

#[test]
fn a_ca_of_a_company_can_be_used() {
    let usages = "keyUsage=critical,keyCertSign,cRLSign,digitalSignature";
    for (key, name) in [
        (&EC[..], "/C=DE/O=Example GmbH/CN=Example CA"),
        // Nothing here can check with SHA-512 whether it has signed itself.
        (
            &[
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:P-384",
                "-sha512",
            ],
            "/CN=Example CA",
        ),
        (&["-newkey", "ed25519"], "/O=Müller/CN=CA"),
        (&["-newkey", "rsa:2048"], "/CN=Example CA"),
        // Nor with this padding.
        (
            &["-newkey", "rsa:2048", "-sigopt", "rsa_padding_mode:pss"],
            "/CN=Example CA",
        ),
        // And this one does not even say whose key it was.
        (
            &[
                "-newkey",
                "rsa:2048",
                "-sigopt",
                "rsa_padding_mode:pss",
                "-addext",
                "authorityKeyIdentifier=none",
            ],
            "/CN=Example CA",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        make(
            dir.path(),
            key,
            &["-utf8", "-subj", name, "-addext", usages],
        );
        let machine = adopt(dir.path()).unwrap();
        let leader = machine
            .sign(&request(&[]), "netanvil:leader:a", None)
            .unwrap();
        let agent = machine
            .sign(&request(&["a.example"]), "netanvil:agent:a", None)
            .unwrap();
        let (ca, list) = (machine.trusted(), machine.dir.revoked());
        let with_list = ["-crl_check", "-CRLfile", list.to_str().unwrap()];
        let list = CertificateRevocationListDer::from_pem_file(&list).unwrap();
        let leader_cert = certificate(&leader);
        assert_eq!(client(&ca, &leader_cert, &[]), Ok(()));
        assert_eq!(client_with_list(&ca, &leader_cert, &[], Some(list)), Ok(()));
        assert_eq!(server(&ca, &certificate(&agent), &[], "a.example"), Ok(()));
        for path in [&leader, &agent] {
            assert_eq!(
                openssl_verify(&machine.dir.trusted(), path, &with_list),
                Ok(())
            );
        }
        // Not longer than the CA, which ends in 100 days.
        let until = machine.dir.ca().unwrap().until();
        for issued in machine.issued() {
            let expected = match issued.mark.kind {
                Kind::Leader => now() + 90 * DAY,
                _ => until,
            };
            assert_eq!(issued.until, expected, "{}", issued.mark);
        }
    }
    // One that does not say what it may do may do everything.
    let dir = tempfile::tempdir().unwrap();
    make(dir.path(), &EC, &["-subj", "/CN=Example CA"]);
    let machine = adopt(dir.path()).unwrap();
    let leader = machine
        .sign(&request(&[]), "netanvil:leader:a", None)
        .unwrap();
    assert_eq!(
        client(&machine.trusted(), &certificate(&leader), &[]),
        Ok(())
    );
}

/// Nobody else can have put it there.
#[test]
fn a_ca_from_a_public_place_is_not_taken_over() {
    let made = Machine::new(Scope::Cluster, &[]);
    let ca = made.bare_ca();
    adopt(&ca).unwrap();
    for (name, mode) in [("", 0o777), ("ca.key", 0o644), ("ca.crt", 0o666)] {
        let path = ca.join(name);
        let before = path.metadata().unwrap().permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert!(error(&ca).contains(&format!("{mode:04o}")), "{name}");
        fs::set_permissions(&path, before).unwrap();
    }
    adopt(&ca).unwrap();
}

#[test]
fn what_is_no_proper_ca_is_not_taken_over() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let name = ["-subj", "/CN=Example CA"];
    let extension = |text| [&name[..], &["-addext", text]].concat();
    for (more, expected) in [
        (extension("basicConstraints=critical,CA:FALSE"), "not a CA"),
        (extension("keyUsage=critical,keyCertSign"), "lists"),
        (extension("keyUsage=critical,cRLSign"), "certificates"),
        (vec!["-subj", "/"], "such a name"),
        (vec!["-subj", "/OU=a/OU=b/CN=CA"], "such a name"),
        (vec!["-subj", "/O=a+CN=CA"], "such a name"),
    ] {
        make(dir, &EC, &more);
        let error = error(dir);
        assert!(error.contains(expected), "{more:?}: {error}");
    }

    make(dir, &EC, &name);
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
    let write = |name: &str, content: &str| fs::write(dir.join(name), content).unwrap();
    let (certificate, key) = (read("ca.crt"), read("ca.key"));
    adopt(dir).unwrap();

    make(dir, &EC, &name);
    write("ca.crt", &certificate);
    assert!(error(dir).contains("do not belong together"));
    write("ca.key", &key);
    // Which of them is it?
    write("ca.crt", &(certificate.clone() + &certificate));
    assert!(error(dir).contains("more than one"));
    write("ca.crt", "");
    assert!(error(dir).contains("no certificate"));
    fs::remove_file(dir.join("ca.crt")).unwrap();
    assert!(error(dir).contains("ca.crt"));
    write("ca.crt", &certificate);

    // Its key in other forms.
    let (from, to) = (dir.join("ca.key"), dir.join("other.key"));
    let (from, to) = (from.to_str().unwrap(), to.to_str().unwrap());
    for (form, expected) in [
        (&["ec", "-in", from, "-out", to][..], "PKCS #8"),
        (
            &[
                "pkcs8",
                "-topk8",
                "-in",
                from,
                "-out",
                to,
                "-passout",
                "pass:example",
            ],
            "passphrase",
        ),
    ] {
        assert!(openssl(form).status.success());
        write("ca.key", &read("other.key"));
        let error = error(dir);
        assert!(error.contains(expected), "{error}");
        write("ca.key", &key);
    }
    adopt(dir).unwrap();
}

/// Its list and the copies of what it has signed would be missing, and nobody
/// would notice.
#[test]
fn a_ca_of_ours_is_only_moved_as_a_whole() {
    let made = Machine::new(Scope::Cluster, &[]);
    made.sign(&request(&[]), "netanvil:leader:a", None).unwrap();
    let before = contents(made.dir.path());
    // The second is not where the CA is, but somebody could mean it.
    for dir in [made.dir.of_ca(), made.dir.path().into()] {
        let error = error(&dir);
        assert!(error.contains("copy the whole directory"), "{error}");
    }
    assert_eq!(contents(made.dir.path()), before);

    // Either of them is enough.
    let bare = made.bare_ca();
    let [list, issued] = ["crl.pem", "issued"].map(|name| bare.join(name));
    fs::copy(made.dir.revoked(), &list).unwrap();
    assert!(error(&bare).contains(list.to_str().unwrap()));
    fs::remove_file(list).unwrap();
    fs::create_dir(&issued).unwrap();
    assert!(error(&bare).contains(issued.to_str().unwrap()));
    fs::remove_dir(issued).unwrap();
    adopt(&bare).unwrap();

    let copy = made.tmp.path().join("copy");
    let copied = Command::new("cp")
        .args([Path::new("-a"), made.dir.path(), &copy])
        .status();
    assert!(copied.unwrap().success());
    assert_eq!(dir(&copy).issued().unwrap(), made.issued());
    assert_eq!(
        dir(&copy).ca().unwrap().until(),
        made.dir.ca().unwrap().until()
    );
}

/// `webpki` would take it for a CA like any other, but not `openssl`.
#[test]
fn a_ca_below_another_one_is_not_taken_over() {
    let authority = |name: &str, key: &'static SignatureAlgorithm| {
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.use_authority_key_identifier_extension = true;
        (params, KeyPair::generate_for(key).unwrap())
    };
    let ec = &PKCS_ECDSA_P256_SHA256;
    let (root, root_key) = authority("the first", ec);
    let root = root.self_signed(&root_key).unwrap();
    for (name, kind) in [
        ("below it", ec),
        // The first with a new key.
        ("the first", ec),
        // No signature by the first fits such a key, so only the names say it.
        ("below it", &PKCS_ED25519),
    ] {
        let (below, key) = authority(name, kind);
        let below = below.signed_by(&key, &root, &root_key).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let write = |name: &str, content: String| fs::write(path(name), content).unwrap();
        write("ca.crt", below.pem());
        write("ca.key", key.serialize_pem());
        let mode = fs::Permissions::from_mode(0o600);
        fs::set_permissions(path("ca.key"), mode).unwrap();
        let error = error(dir.path());
        assert!(error.contains("another CA has signed this one"), "{error}");

        let own = KeyPair::generate().unwrap();
        let leader = CertificateParams::default().signed_by(&own, &below, &key);
        let leader = leader.unwrap();
        assert_eq!(client(below.der(), leader.der(), &[]), Ok(()));
        write("leader.crt", leader.pem());
        let refused = openssl_verify(&path("ca.crt"), &path("leader.crt"), &[]).unwrap_err();
        assert!(refused.contains("issuer certificate"), "{refused}");
    }
}

/// Not all these signatures can be checked here. For some, only the identifiers of the
/// keys tell.
#[test]
fn a_new_key_that_the_old_one_has_signed_is_another_ca() {
    let p384 = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-384"];
    let rsa = ["-newkey", "rsa:2048"];
    let rsa_pss = ["-newkey", "rsa-pss", "-pkeyopt", "rsa_keygen_bits:2048"];
    let ed25519 = ["-newkey", "ed25519"];
    let ed448 = ["-newkey", "ed448"];
    let pss = &["-sigopt", "rsa_padding_mode:pss"][..];
    let sha512 = &["-sha512"][..];
    let (certain, by_identifier) = (&[true, false][..], &[true][..]);
    for (old, new, how, named) in [
        (&EC[..], &EC[..], &[][..], certain),
        (&EC, &rsa, &[], certain),
        (&EC, &ed25519, &[], certain),
        (&rsa, &rsa, &[], certain),
        (&rsa, &EC, &[], certain),
        (&rsa, &EC, pss, certain),
        (&rsa, &ed25519, pss, certain),
        (&ed25519, &rsa, &[], certain),
        (&EC, &EC, sha512, by_identifier),
        (&EC, &p384, sha512, by_identifier),
        (&p384, &EC, sha512, by_identifier),
        (&rsa, &rsa, pss, by_identifier),
        (&rsa_pss, &rsa, &[], by_identifier),
        (&ed448, &EC, &[], by_identifier),
        (&ed448, &rsa, &[], by_identifier),
        (&ed448, &ed25519, &[], by_identifier),
    ] {
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let name = ["-subj", "/CN=Example CA"];
        make(first.path(), old, &name);

        let path = |dir: &Path, name: &str| dir.join(name).to_str().unwrap().to_owned();
        let [ca, ca_key] = ["ca.crt", "ca.key"].map(|name| path(first.path(), name));
        let [certificate, key, request, extensions] =
            ["ca.crt", "ca.key", "ca.csr", "ca.ext"].map(|name| path(second.path(), name));
        let ask = ["req", "-new", "-nodes", "-keyout", &key, "-out", &request];
        let output = openssl(&[&ask, &name[..], new].concat());
        assert!(output.status.success(), "{output:?}");
        let sign = [
            "x509",
            "-req",
            "-in",
            &request,
            "-CA",
            &ca,
            "-CAkey",
            &ca_key,
            "-days",
            "100",
            "-extfile",
            &extensions,
            "-out",
            &certificate,
        ];
        for named in named {
            let (own, signer) = match named {
                true => ("hash", "keyid:always"),
                false => ("none", "none"),
            };
            let content = format!(
                "basicConstraints=critical,CA:true\nsubjectKeyIdentifier={own}\n\
                 authorityKeyIdentifier={signer}\n"
            );
            fs::write(&extensions, content).unwrap();
            let output = openssl(&[&sign, how].concat());
            assert!(output.status.success(), "{output:?}");
            let error = error(second.path());
            assert!(
                error.contains("another CA has signed this one"),
                "{old:?} for {new:?} {how:?}: {error}"
            );
        }
    }
}

/// It would be of no use to find out when somebody connects.
#[test]
fn what_nobody_would_accept_is_not_signed() {
    let made = tempfile::tempdir().unwrap();
    let limited = |limits: &str| {
        make(
            made.path(),
            &EC,
            &["-subj", "/CN=Example CA", "-addext", limits],
        );
    };
    // Every certificate of ours has a URI.
    limited("nameConstraints=critical,permitted;URI:.example.com");
    assert!(error(made.path()).contains("cannot sign"));

    limited("nameConstraints=critical,permitted;DNS:example.com");
    let machine = adopt(made.path()).unwrap();
    let sign = |address| machine.sign(&request(&[address]), "netanvil:agent:a", None);
    let error = sign("agent.example.org").unwrap_err().to_string();
    assert!(error.contains("cannot sign"), "{error}");
    assert_eq!(machine.issued(), []);
    sign("agent.example.com").unwrap();

    // It ends in 100 days.
    let ca = Ca::take_over(made.path()).unwrap();
    let machine = Machine::empty();
    let error = machine.dir.init(&ca, &[], now() + 101 * DAY).unwrap_err();
    assert!(error.to_string().contains("the CA is valid"), "{error}");
    assert!(!machine.dir.path().exists());
}

/// A file with the certificate and the key is common, and the certificate is
/// what everybody gets.
#[test]
fn the_key_does_not_get_into_the_certificate() {
    let made = tempfile::tempdir().unwrap();
    make(made.path(), &EC, &["-subj", "/CN=Example CA"]);
    let (certificate, key) = (made.path().join("ca.crt"), made.path().join("ca.key"));
    let both = fs::read_to_string(&certificate).unwrap() + &fs::read_to_string(&key).unwrap();
    fs::write(&certificate, &both).unwrap();
    fs::write(&key, &both).unwrap();
    let machine = adopt(made.path()).unwrap();
    for (path, (_, content)) in contents(machine.dir.path()) {
        let has_key = String::from_utf8(content).unwrap().contains("PRIVATE KEY");
        assert_eq!(
            has_key,
            path == machine.dir.of_ca().join("ca.key"),
            "{path:?}"
        );
    }
}

#[test]
fn a_ca_with_the_limits_of_ours_keeps_them() {
    let here = Machine::new(Scope::ThisMachine, &[Kind::Agent]);
    let machine = adopt(&here.bare_ca()).unwrap();
    assert!(machine.dir.ca().unwrap().is_for_this_machine());
    let elsewhere = machine.sign(&request(&["a.example"]), "netanvil:agent:a", None);
    let error = elsewhere.unwrap_err().to_string();
    assert!(error.contains("--cluster"), "{error}");
}

#[test]
fn requests_with_weak_keys_are_refused() {
    let machine = Machine::new(Scope::Cluster, &[]);
    let path = |name: &str| machine.tmp.path().join(name).to_str().unwrap().to_owned();
    let (request, key) = (path("other.csr"), path("other.key"));
    let sign = |options: &[&str], name: &str| {
        let args = ["req", "-new", "-nodes", "-keyout", &key, "-out", &request];
        let subject = ["-subj", "/CN=x"];
        let output = openssl(&[&args, &subject[..], options].concat());
        assert!(output.status.success(), "{output:?}");
        let text = fs::read_to_string(&request).unwrap();
        machine.sign(&text, name, None).map_err(|e| e.to_string())
    };
    for (i, good) in [
        &EC[..],
        &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-384"],
        &["-newkey", "ed25519"],
        &["-newkey", "rsa:2048"],
    ]
    .iter()
    .enumerate()
    {
        let made = sign(good, &format!("netanvil:leader:good{i}")).unwrap();
        let made = certificate(&made);
        assert_eq!(client(&machine.trusted(), &made, &[]), Ok(()), "{good:?}");
    }
    for bad in [
        &["-newkey", "rsa:1024"][..],
        &["-newkey", "rsa:1024", "-sha1"],
        &["-newkey", "rsa:2048", "-sha1"],
        &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-521"],
        &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:secp256k1"],
    ] {
        let error = sign(bad, "netanvil:leader:bad").unwrap_err();
        assert!(error.contains("signature"), "{bad:?}: {error}");
    }
}
