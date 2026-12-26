//! Connections on which both sides prove who they are.

use std::cell::Cell;
use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use netanvil_serve::{timestamp, Kind, Mark, RevocationList, Serial, Usage};
use rcgen::CertificateParams;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, ServerName, SignatureVerificationAlgorithm, TrustAnchor,
    UnixTime,
};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::WebPkiClientVerifier;
use rustls::sign::CertifiedKey;
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, OtherError, RootCertStore,
    SignatureScheme,
};
use webpki::{
    EndEntityCert, KeyUsage, RevocationCheckDepth, RevocationOptionsBuilder, UnknownStatusPolicy,
    VerifiedPath,
};
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::certificate::{
    addresses, check_addresses, how_to_renew, how_to_request, point_in_time, utc,
};
use crate::files::{self, Rule};
use crate::keys::{has_passphrase, to_pem};
use crate::{Address, Details, Error, Fingerprint, Lifetime, List, Number, Scope, UserCa};

/// The name of the file with the lists of revoked certificates.
pub(crate) const LISTS: &str = "crl.pem";

/// Whoever changes something in a directory locks this name in it.
pub(crate) const LOCK: &str = "certs";

/// What one side of a connection needs, in PEM form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    /// The CAs that it trusts.
    pub trusted: PathBuf,
    /// Its own certificate, with those between it and the CA if there are any.
    pub certificate: PathBuf,
    pub key: PathBuf,
}

impl Files {
    /// Where the lists of revoked certificates are: beside the CAs that have signed
    /// them.
    pub fn lists(&self) -> PathBuf {
        files::above(&self.trusted).join(LISTS)
    }

    /// The directory of these files if they have the names that they have in a
    /// [`Dir`](crate::Dir). Otherwise no command replaces them.
    pub(crate) fn dir(&self, kind: Kind) -> Option<&Path> {
        let dir = files::above(&self.key);
        let names = [self.key.clone(), self.certificate.clone()];
        let usual = ["key", "crt"].map(|ending| dir.join(format!("{kind}.{ending}")));
        (names == usual).then_some(dir)
    }

    pub(crate) fn read_trust(&self) -> Result<TrustContent, Error> {
        files::check_dir(files::above(&self.trusted))?;
        let lists = self.lists();
        Ok(TrustContent {
            cas: files::read(&self.trusted, Rule::Trusted)?,
            lists: match files::exists(&lists)? {
                true => Some(files::read(&lists, Rule::Trusted)?),
                false => None,
            },
        })
    }

    pub(crate) fn read_own(&self) -> Result<OwnContent, Error> {
        for path in [&self.certificate, &self.key] {
            files::check_dir(files::above(path))?;
        }
        Ok(OwnContent {
            certificate: files::read(&self.certificate, Rule::Trusted)?,
            key: files::read(&self.key, Rule::Secret)?,
        })
    }

    /// Whom to believe, if this is in the files. The paths are for errors.
    pub(crate) fn trust(&self, content: &TrustContent) -> Result<Trust, Error> {
        let cas = certificates(&content.cas)
            .and_then(TrustedCa::all_of_a_cluster)
            .map_err(Error::file(&self.trusted))?;
        let lists = match &content.lists {
            Some(pem) => List::all(pem),
            None => Ok(Vec::new()),
        };
        lists
            .and_then(|lists| Trust::new(cas, lists))
            .map_err(Error::file(&self.lists()))
    }

    /// Whether anybody could be believed now.
    pub(crate) fn check_cas(&self, trust: &Trust, now: SystemTime) -> Result<(), Error> {
        // Others may be there for later, or still.
        let checked = trust.cas.iter().map(|ca| ca.check_dates(now));
        checked
            .reduce(|one, other| one.or(other))
            .unwrap_or(Ok(()))
            .map_err(Error::file(&self.trusted))
    }

    /// Who somebody of this kind is, if this is in the files. The paths are for errors,
    /// and so is `dir`, where a command can replace the certificate.
    pub(crate) fn own(
        &self,
        content: &OwnContent,
        kind: Kind,
        dir: Option<&Path>,
        now: SystemTime,
    ) -> Result<Own, Error> {
        let certificate = Error::file(&self.certificate);
        let chain = certificates(&content.certificate).map_err(&certificate)?;
        check_number(&chain[1..]).map_err(&certificate)?;
        let validity = check_own(&chain[0], kind, dir, now).map_err(&certificate)?;
        let mark = Mark::read(&chain[0]).map_err(&certificate)?;
        let serial = Serial::read(&chain[0]).map_err(&certificate)?;
        let key = PrivateKeyDer::from_pem_slice(&content.key).map_err(|_| {
            Error::file(&self.key)(match has_passphrase(&content.key) {
                true => "it has a passphrase, but nobody can be asked for it".into(),
                false => "there is no private key in it".into(),
            })
        })?;
        let certificate = CertifiedKey::from_der(chain, key, &provider()).map_err(|e| {
            Error::file(&self.key)(match e {
                rustls::Error::InconsistentKeys(_) => {
                    let remedy = match self.dir(kind) {
                        Some(_) => {
                            ". If 'netanvil-cli certs install' or 'certs renew' was interrupted, \
                             do that again"
                        }
                        None => "",
                    };
                    format!(
                        "this is not the key of {}, which was signed for another request{remedy}",
                        self.certificate.display()
                    )
                }
                _ => format!("cannot use this key: {e}"),
            })
        })?;
        Ok(Own {
            is_login: is_login(&certificate.cert[0]),
            certificate: Arc::new(certificate),
            mark,
            validity,
            serial,
        })
    }
}

/// What is in the files that say whom to believe.
#[derive(PartialEq, Eq)]
pub(crate) struct TrustContent {
    pub cas: Vec<u8>,
    pub lists: Option<Vec<u8>>,
}

/// What is in the other [`Files`]. It has no `Debug`, because of the key.
#[derive(PartialEq, Eq)]
pub(crate) struct OwnContent {
    pub certificate: Vec<u8>,
    pub key: Vec<u8>,
}

/// Who one side of a connection is.
#[derive(Clone)]
pub(crate) struct Own {
    /// The certificate, with the key.
    pub certificate: Arc<CertifiedKey>,
    /// Only an agent can be there without one.
    pub mark: Option<Mark>,
    pub validity: Validity,
    pub serial: Serial,
    /// Whether it comes from a login. Then the other side knows its CA, and nobody else has
    /// to.
    pub is_login: bool,
}

/// Whom one side of a connection believes.
#[derive(Clone, Default)]
pub(crate) struct Trust {
    /// None of them means nobody.
    pub cas: Vec<TrustedCa>,
    /// The lists of those between one of these and a certificate. If one was in a file,
    /// nobody can say in advance whether it is genuine: that shows in a connection. Until
    /// then, there can be several of one CA.
    pub others: Vec<List>,
}

impl Files {
    /// How much of the file with all lists those of CAs between others may fill if somebody
    /// brings them. Otherwise such a CA could leave no room for the list that revokes it.
    pub const ROOM_FOR_CAS_BETWEEN: usize = files::MAX_BYTES as usize / 2;

    /// The same for each of these CAs, or one of them could leave no room for the others.
    /// Those that are revoked have as much together.
    pub const ROOM_FOR_ONE_CA: usize = Self::ROOM_FOR_CAS_BETWEEN / 4;

    /// So many others may come with a certificate: those of the CAs between it and the trusted
    /// one, and maybe that itself. Nobody needs more, and looking at them takes time before
    /// anybody has proven who it is.
    pub const MOST_OTHERS: usize = 3;
}

/// Whether as many `others` come with a certificate as there may be.
pub(crate) fn check_number(others: &[CertificateDer]) -> Result<(), String> {
    match others.len() {
        0..=Files::MOST_OTHERS => Ok(()),
        number => Err(format!(
            "{number} other certificates come with it, and no more than {} are accepted. Only \
             those of the CAs between it and the trusted one are needed: leave out the trusted \
             one itself, and older ones of a CA that has been renewed",
            Files::MOST_OTHERS
        )),
    }
}

/// So many characters of the name of a CA are told to others.
const MAX_NAME: usize = 256;

/// What has become of a list that somebody has brought.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Taken {
    /// It counts from now on.
    Yes,
    /// It is not newer, or none of these CAs has signed it.
    No,
    /// It would only count if somebody put it into the file, for this reason.
    OnlyByHand(String),
}

impl Trust {
    pub fn new(mut cas: Vec<TrustedCa>, lists: Vec<List>) -> Result<Self, String> {
        let mut others = Vec::new();
        for list in lists {
            let (mut is_named, mut is_genuine) = (false, false);
            for ca in &mut cas {
                is_named |= list.names(&parse(&ca.der)?);
                is_genuine |= ca.take(&list)?;
            }
            match (is_named, is_genuine) {
                (true, false) => {
                    return Err(
                        "there is a list of revoked certificates in it that a CA with the \
                                same name has signed, but with another key"
                            .into(),
                    )
                }
                (true, true) => {}
                (false, _) => others.push(list),
            }
        }
        Ok(Self {
            cas,
            others: List::newest(others),
        })
    }

    /// The lists with their CAs, for people.
    pub fn lists_by_ca(&self) -> impl Iterator<Item = (String, &List)> {
        let of_cas = self
            .cas
            .iter()
            .filter_map(|ca| Some((ca.to_string(), ca.list()?)));
        let of_others = self.others.iter().map(|list| (list.name_of_ca(), list));
        of_cas.chain(of_others)
    }

    /// All lists, each of them once.
    pub fn lists(&self) -> impl Iterator<Item = &List> {
        let of_cas = self.cas.iter().enumerate().filter_map(|(n, ca)| {
            let list = ca.list.as_ref()?;
            // One CA can be there with two certificates.
            let is_first = self.cas[..n]
                .iter()
                .all(|ca| ca.list.as_ref() != Some(list));
            is_first.then_some(list)
        });
        of_cas.chain(&self.others)
    }

    /// The newest list that this CA has signed, whether it is one of these or not.
    fn list_of(&self, ca: &CertificateDer) -> Result<Option<&List>, String> {
        let mut newest: Option<&List> = None;
        for list in self.lists() {
            if newest.is_none_or(|newest| list.is_newer_than(newest)) && list.is_signed_by(ca)? {
                newest = Some(list);
            }
        }
        Ok(newest)
    }

    /// Lists of these CAs, which are in a certificate file of this machine, are known as
    /// theirs from now on, before anybody shows them.
    pub fn show(&self, cas: &[CertificateDer]) {
        for list in &self.others {
            for ca in cas {
                // One that cannot be checked is not known as theirs, and that is all.
                let _ = list.is_signed_by(ca);
            }
        }
    }

    /// What to write into the file, which can only be so large. Lists of revoked CAs belong
    /// there, too, as such a CA can have another certificate with the same key. But after a
    /// start, nobody knows any more that they are of revoked CAs. So they must not take much
    /// room from others.
    pub fn lists_for_file(&self) -> Vec<&List> {
        let size = |lists: &[&List]| List::to_pem(lists.iter().copied()).len();
        let is_of_revoked =
            |list: &&List| self.others.contains(list) && self.is_of_revoked_ca(list);
        let (mut revoked, mut lists): (Vec<_>, Vec<_>) = self.lists().partition(is_of_revoked);
        let rest = (files::MAX_BYTES as usize).saturating_sub(size(&lists));
        // Without the largest ones, the most of them stay. If two have the same size, it is
        // always the same one that stays, in whatever order they are here.
        revoked.sort_by_cached_key(|list| (list.pem().len(), list.id()));
        while size(&revoked) > rest.min(Files::ROOM_FOR_ONE_CA) {
            revoked.pop();
        }
        lists.append(&mut revoked);
        lists
    }

    fn is_of_revoked_ca(&self, list: &List) -> bool {
        list.signer().is_some_and(|ca| self.has_revoked(ca))
    }

    /// Whether one of these CAs has revoked this one. Its key may still be in another
    /// certificate.
    fn has_revoked(&self, ca: &CertificateDer) -> bool {
        let Ok(ca) = parse(ca) else {
            return false;
        };
        let serial = Serial::from_bytes(ca.raw_serial());
        self.cas.iter().any(|trusted| {
            let has_signed = parse(&trusted.der).is_ok_and(|trusted| {
                ca.issuer().as_raw() == trusted.subject().as_raw()
                    && ca.verify_signature(Some(trusted.public_key())).is_ok()
            });
            has_signed && trusted.list().is_some_and(|list| list.has(&serial))
        })
    }

    /// Go by a list that somebody has brought if it is genuine and newer than the present
    /// one of the same CA. That has to be one of these, or one that these have signed
    /// themselves: the last of those `between` them and the certificate of whoever has
    /// brought it. Only the owner of a trusted CA can make more of these, but whoever has
    /// the key of one of them can make as many others below it as he likes.
    pub fn take(&mut self, list: &List, between: &[CertificateDer]) -> Result<Taken, String> {
        let only_for_some = "it is only for some of the certificates of this CA, and nobody could \
                             come with another one then";
        let (mut is_known, mut taken) = (false, Taken::No);
        for ca in &mut self.cas {
            // Two CAs can have the same name, but no file can have the lists of both then.
            is_known |= list.names(&parse(&ca.der)?);
            if !list.is_signed_by(&ca.der)? || !list.replaces(ca.list()) {
                continue;
            }
            taken = match list.leaves_some_out(ca.list()) {
                true => Taken::OnlyByHand(only_for_some.into()),
                false => {
                    ca.list = Some(list.clone());
                    Taken::Yes
                }
            };
        }
        let Some((ca, below)) = between.split_last().filter(|_| !is_known) else {
            return Ok(taken);
        };
        if !list.is_signed_by(ca)? {
            // One that cannot be checked is not known as theirs, and that is all.
            let signer = |ca: &&CertificateDer| list.is_signed_by(ca).unwrap_or(false);
            let present = below.iter().find(signer).map(|ca| self.list_of(ca));
            return Ok(match present {
                Some(Ok(present)) if list.replaces(present) => {
                    Taken::OnlyByHand("none of the trusted CAs has signed this CA itself".into())
                }
                _ => Taken::No,
            });
        }
        // `webpki` accepts nothing of a CA with a list that it may not sign.
        let signer = parse(ca)?;
        let usage = signer.key_usage().ok().flatten();
        let may_sign = usage.is_none_or(|usage| usage.value.crl_sign());
        let present = self.list_of(ca)?;
        if !may_sign || !list.replaces(present) {
            return Ok(Taken::No);
        }
        if list.leaves_some_out(present) {
            return Ok(Taken::OnlyByHand(only_for_some.into()));
        }
        let (for_one, for_all) = (Files::ROOM_FOR_ONE_CA, Files::ROOM_FOR_CAS_BETWEEN);
        let size = list.pem().len();
        if size > for_one {
            return Ok(Taken::OnlyByHand(format!(
                "it has {size} bytes, and there is only room for {for_one}"
            )));
        }
        let others = self.others.iter().filter(|other| !other.has_same_ca(list));
        let others: Vec<_> = others.chain([list]).cloned().collect();
        // Those of revoked CAs take no room from others.
        let counted = others.iter().filter(|list| !self.is_of_revoked_ca(list));
        match List::to_pem(counted).len() {
            size if size > for_all => Ok(Taken::OnlyByHand(format!(
                "all lists of such CAs together would have {size} bytes, and there is only room \
                 for {for_all}"
            ))),
            _ => {
                self.others = others;
                Ok(Taken::Yes)
            }
        }
    }

    /// The newest list of each of these CAs, and of those `between` them and a certificate,
    /// for others to compare.
    pub fn newest_lists(&self, between: &[CertificateDer]) -> Vec<RevocationList> {
        let of_cas = self.cas.iter().map(|ca| (ca.name.clone(), ca.list()));
        let of_others = between.iter().filter_map(|ca| {
            let name = parse(ca).ok()?.subject().to_string();
            Some((name, self.list_of(ca).ok()?))
        });
        let mut newest = Vec::new();
        for (ca, list) in of_cas.chain(of_others) {
            let one = RevocationList {
                // Nobody has to read or keep more than that.
                ca: ca.chars().take(MAX_NAME).collect(),
                number: list.map(|list| list.number().to_string()),
                issued: list.map(|list| timestamp(list.issued())),
            };
            // One CA can be there with two certificates.
            if !newest.contains(&one) {
                newest.push(one);
            }
        }
        newest
    }

    /// These lists in PEM form. Those of others in the file are left out: nobody could say
    /// whether they are genuine.
    pub fn lists_for_others(&self, between: &[CertificateDer]) -> String {
        let of_cas = self.cas.iter().filter_map(TrustedCa::list);
        let of_others = between.iter().filter_map(|ca| self.list_of(ca).ok()?);
        let mut lists: Vec<&List> = Vec::new();
        for list in of_cas.chain(of_others) {
            if !lists.contains(&list) {
                lists.push(list);
            }
        }
        List::to_pem(lists)
    }

    /// The same for one that somebody wants to have here, where an older one is a mistake.
    /// Returns whether one of these CAs has signed it.
    pub fn take_new(&mut self, list: &List) -> Result<bool, String> {
        let mut is_genuine = false;
        for ca in &mut self.cas {
            if !ca.take(list)? {
                continue;
            }
            is_genuine = true;
            if let Some(present) = ca.list.as_ref().filter(|p| p.is_newer_than(list)) {
                return Err(format!(
                    "this list of revoked certificates has the number {}, but this machine has a \
                     newer one with the number {}",
                    list.number(),
                    present.number()
                ));
            }
        }
        Ok(is_genuine)
    }

    /// Go on with the lists of before where these are older or missing. Returns the CAs
    /// for which that is so: whoever starts with these files does not know what was
    /// revoked since. Of a CA between others, that is only known once somebody has shown
    /// which one has signed it. The others are up to whoever writes the files.
    pub fn keep(&mut self, before: &Self) -> Result<Vec<Kept>, String> {
        let (mut kept, mut others) = (Vec::new(), Vec::new());
        for list in before.lists() {
            let mut is_known = false;
            for ca in &mut self.cas {
                is_known |= list.names(&parse(&ca.der)?);
                if list.is_signed_by(&ca.der)? && list.replaces(ca.list()) {
                    let old = ca.list.replace(list.clone());
                    kept.push(Kept {
                        ca: ca.to_string(),
                        was: old.map(|old| old.number().clone()),
                        list: list.clone(),
                    });
                }
            }
            // That of a CA that is not trusted any more goes with this CA.
            if !is_known && list.signer().is_some() && before.others.contains(list) {
                others.push(list.clone());
            }
        }
        let in_files = std::mem::take(&mut self.others);
        others.extend(in_files.iter().cloned());
        self.others = List::newest(others);
        for list in self.others.iter().filter(|list| !in_files.contains(list)) {
            let older = in_files.iter().filter(|other| other.has_same_ca(list));
            kept.push(Kept {
                ca: list.name_of_ca(),
                was: older.map(|older| older.number().clone()).max(),
                list: list.clone(),
            });
        }
        Ok(kept)
    }

    /// The one of these CAs that has signed the certificate of somebody of this kind.
    pub fn signer(&self, chain: &[CertificateDer], kind: Kind) -> Option<&TrustedCa> {
        self.cas.iter().find(|ca| {
            let only = Self {
                cas: vec![TrustedCa::clone(ca)],
                others: Vec::new(),
            };
            !is_of_another_ca(&only, chain, kind)
        })
    }
}

/// A list in use that is newer than the one in the files.
pub(crate) struct Kept {
    /// Its CA, for people.
    pub ca: String,
    /// The number of the one in the files, if there is one.
    pub was: Option<Number>,
    pub list: List,
}

/// A CA that somebody trusts.
#[derive(Clone)]
pub struct TrustedCa {
    pub(crate) der: CertificateDer<'static>,
    /// It keeps that if it is renewed, and all that it signs has it.
    name: String,
    pub(crate) validity: Validity,
    pub(crate) list: Option<List>,
}

/// For people, who can compare it.
impl fmt::Display for TrustedCa {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fingerprint().fmt(f)
    }
}

impl TrustedCa {
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.der)
    }

    /// When its certificate ends, and with it all that it has signed.
    pub fn until(&self) -> SystemTime {
        self.validity.until
    }

    /// Whether it can only vouch for servers on this machine.
    pub(crate) fn is_for_this_machine(&self) -> bool {
        // Whatever cannot be read does not say so.
        let params = CertificateParams::from_ca_cert_der(&self.der);
        params.is_ok_and(|params| params.name_constraints == Scope::ThisMachine.limits())
    }

    /// Whether it is still allowed to vouch for anybody. The error is for those on this
    /// machine.
    pub(crate) fn check_dates(&self, now: SystemTime) -> Result<(), String> {
        let remedy = "give it another life where it is (netanvil-cli certs renew ca), and \
                      install its new ca.crt here";
        self.validity.check(&format!("the CA {self}"), now, remedy)
    }

    /// The newest list that it has signed. Without one, nobody knows whether it has
    /// revoked anything.
    pub fn list(&self) -> Option<&List> {
        self.list.as_ref()
    }

    pub(crate) fn pem(&self) -> String {
        to_pem("CERTIFICATE", &self.der)
    }

    /// All that somebody in a cluster is to trust. A [`UserCa`] is not one of them: its key
    /// is on a machine that many can reach.
    pub(crate) fn all_of_a_cluster(cas: Vec<CertificateDer<'static>>) -> Result<Vec<Self>, String> {
        let cas = cas.into_iter().map(Self::read);
        let cas: Vec<_> = cas.collect::<Result<_, _>>()?;
        match cas.iter().any(|ca| UserCa::is(&ca.der)) {
            true => Err(
                "there is a CA in it that is only for the users of a leader. Nobody but the API of \
                 that leader may trust it"
                    .into(),
            ),
            false => Ok(cas),
        }
    }

    /// With the key of anything else, its owner could sign for others.
    pub(crate) fn read(der: CertificateDer<'static>) -> Result<Self, String> {
        if !is_ca(&der)? {
            return Err("there is a certificate in it that is not that of a CA".into());
        }
        let validity = Validity::of(&der)?;
        Ok(Self {
            name: parse(&der)?.subject().to_string(),
            der,
            validity,
            list: None,
        })
    }

    /// Go by this list if it is newer than the present one. Returns whether this CA has
    /// signed it.
    pub(crate) fn take(&mut self, list: &List) -> Result<bool, String> {
        if !list.is_signed_by(&self.der)? {
            return Ok(false);
        }
        if list.replaces(self.list()) {
            self.list = Some(list.clone());
        }
        Ok(true)
    }
}

/// Whether a certificate says that its owner may sign others.
pub(crate) fn is_ca(certificate: &CertificateDer) -> Result<bool, String> {
    Ok(parse(certificate)?.is_ca())
}

pub(crate) fn parse<'a>(certificate: &'a CertificateDer) -> Result<X509Certificate<'a>, String> {
    let (_, certificate) =
        X509Certificate::from_der(certificate).map_err(|_| "a certificate is damaged")?;
    Ok(certificate)
}

/// Whether everybody who trusts the same believes a certificate: that of a client, or
/// of a server at each of its addresses. In the `chain`, those between it and the CA
/// come after it, if there are any.
pub(crate) fn believe(
    trust: &Trust,
    chain: &[CertificateDer],
    details: &Details,
    now: SystemTime,
) -> Result<(), String> {
    let kind = details.mark.kind;
    // Without an address, there would be nothing to ask for.
    check_addresses(kind, &details.addresses)?;
    let (certificate, others) = chain.split_first().ok_or("there is no certificate")?;
    let now = unix_time(now)?;
    let verified = match kind.usage() {
        Usage::Client => {
            let clients = Clients::new(trust)?;
            clients
                .verify_client_cert(certificate, others, now)
                .map(drop)
        }
        Usage::Server => {
            let servers = Servers::new(kind, trust)?;
            details.addresses.iter().try_for_each(|address| {
                let name = address.as_server_name();
                let verified = servers.verify_server_cert(certificate, others, &name, &[], now);
                verified.map(drop)
            })
        }
    };
    verified.map_err(|e| match e {
        e if is_about_the_ca(&e) => {
            "another CA has signed it, or the one between them is missing in the file".into()
        }
        rustls::Error::InvalidCertificate(CertificateError::Revoked) => {
            "it has been revoked".into()
        }
        rustls::Error::InvalidCertificate(CertificateError::Other(why))
        | rustls::Error::Other(why) => why.to_string(),
        e => e.to_string(),
    })
}

/// Whether none of these CAs has signed a certificate for somebody of this kind,
/// whatever else may be wrong with it.
pub(crate) fn is_of_another_ca(trust: &Trust, chain: &[CertificateDer], kind: Kind) -> bool {
    let is_unknown = || -> Result<bool, String> {
        let (certificate, others) = chain.split_first().ok_or("there is no certificate")?;
        // It may have ended, which would be said first.
        let then = unix_time(Validity::of(certificate)?.from)?;
        Ok(match kind.usage() {
            Usage::Client => {
                let clients = Clients::new(trust)?.trusted;
                clients.have_not_signed(|ca| ca.verify_client_cert(certificate, others, then))
            }
            Usage::Server => {
                let servers = Servers::new(kind, trust)?.trusted;
                // The address comes after the CA.
                let nowhere = ServerName::from(IpAddr::from([0, 0, 0, 0]));
                servers.have_not_signed(|ca| {
                    ca.verify_server_cert(certificate, others, &nowhere, &[], then)
                })
            }
        })
    };
    is_unknown().unwrap_or(false)
}

/// Whether one of these CAs has revoked the own certificate of somebody of this kind, or a
/// CA between them. The others see that in the same way.
pub(crate) fn has_been_revoked(
    trust: &Trust,
    chain: &[CertificateDer],
    kind: Kind,
    now: SystemTime,
) -> bool {
    let verified = || -> Result<Result<(), rustls::Error>, String> {
        let (certificate, others) = chain.split_first().ok_or("there is no certificate")?;
        let now = unix_time(now)?;
        // What else may be wrong with it is not the question here.
        let by_this_ca = |e| match is_about_the_ca(&e) {
            true => Err(e),
            false => Ok(()),
        };
        Ok(match kind.usage() {
            Usage::Client => {
                let clients = Clients::new(trust)?.trusted;
                let verified = clients.verify(certificate, others, now, |ca| {
                    let verified = ca.verify_client_cert(certificate, others, now);
                    verified.map(drop).or_else(by_this_ca)
                });
                verified.map(drop)
            }
            Usage::Server => {
                let servers = Servers::new(kind, trust)?.trusted;
                // The address comes after the CA.
                let nowhere = ServerName::from(IpAddr::from([0, 0, 0, 0]));
                let verified = servers.verify(certificate, others, now, |ca| {
                    let verified = ca.verify_server_cert(certificate, others, &nowhere, &[], now);
                    verified.map(drop).or_else(by_this_ca)
                });
                verified.map(drop)
            }
        })
    };
    verified().is_ok_and(|verified| verified.is_err_and(|e| is_revoked(&e)))
}

fn is_revoked(error: &rustls::Error) -> bool {
    matches!(
        error,
        rustls::Error::InvalidCertificate(CertificateError::Revoked)
    )
}

/// The names of two CAs can be the same.
fn is_about_the_ca(error: &rustls::Error) -> bool {
    use CertificateError::{BadSignature, UnknownIssuer};
    matches!(
        error,
        rustls::Error::InvalidCertificate(UnknownIssuer | BadSignature)
    )
}

/// The time as `rustls` counts it.
pub(crate) fn unix_time(time: SystemTime) -> Result<UnixTime, String> {
    let since = time.duration_since(UNIX_EPOCH);
    since
        .map(UnixTime::since_unix_epoch)
        .map_err(|_| "the clock of this machine is wrong".into())
}

/// All certificates in a text, which are at least one.
pub(crate) fn certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let all = certificates_in(pem)?;
    match all.is_empty() {
        true => Err("there is no certificate in it".into()),
        false => Ok(all),
    }
}

/// The same if there may be none.
pub(crate) fn certificates_in(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let all: Result<_, _> = CertificateDer::pem_slice_iter(pem).collect();
    all.map_err(|e| format!("a certificate is damaged: {e}"))
}

/// Whether the other side accepts the own certificate, and how long it does.
fn check_own(
    certificate: &CertificateDer,
    kind: Kind,
    dir: Option<&Path>,
    now: SystemTime,
) -> Result<Validity, String> {
    let ask = |wrong| format!("{wrong}. To ask for one: {}", how_to_request(kind, dir));
    let is_login = is_login(certificate);
    if let Some(mark) = Mark::read(certificate)? {
        // Whoever logs in again can have got another role.
        if !(is_login && Lifetime::by_login(kind).is_some()) {
            check_kind(&mark, kind).map_err(ask)?;
        }
    }
    match kind.usage() {
        Usage::Client => drop(Mark::of_client(certificate).map_err(ask)?),
        Usage::Server => {
            mark_of_server(certificate, kind, dir)?;
            if !is_for_servers(certificate)? {
                return Err(ask(format!("this certificate {NOT_FOR_SERVERS}")));
            }
        }
    }
    let validity = Validity::of(certificate)?;
    let remedy = match dir {
        _ if is_login => "log in again".into(),
        Some(_) => format!("for the next one: {}", how_to_renew(kind, dir)),
        None => "replace it by the next one".into(),
    };
    validity.check("this certificate", now, &remedy)?;
    Ok(validity)
}

fn is_login(certificate: &CertificateDer) -> bool {
    Details::read(certificate).is_ok_and(|details| details.login.is_some())
}

/// Who a server is that should be one of this kind. `None` is an agent whose
/// certificate is from before there were marks.
fn mark_of_server(
    certificate: &CertificateDer,
    kind: Kind,
    dir: Option<&Path>,
) -> Result<Option<Mark>, String> {
    match Mark::read(certificate)? {
        None if kind != Kind::Agent => Err(without_mark(certificate, kind, dir)),
        mark => Ok(mark),
    }
}

const NOT_FOR_SERVERS: &str =
    "is not for a server: serverAuth is missing in its extended key usage";

/// As `webpki` sees it: a certificate that does not say anything about its usage is
/// for everything.
fn is_for_servers(certificate: &CertificateDer) -> Result<bool, String> {
    let certificate = parse(certificate)?;
    let usage = certificate.extended_key_usage();
    let usage = usage.map_err(|e| format!("the extended key usage of the certificate: {e}"))?;
    Ok(usage.is_none_or(|usage| usage.value.server_auth))
}

/// What to say about a server with a certificate for something else.
fn not_a_server(certificate: &CertificateDer, kind: Kind) -> String {
    // That it is the one of a leader, for example, says more.
    let mark = Mark::read(certificate).ok().flatten();
    let of_another_kind = mark.and_then(|mark| check_kind(&mark, kind).err());
    of_another_kind.unwrap_or_else(|| {
        format!(
            "its certificate {NOT_FOR_SERVERS}. To ask for another one, on its machine: {}",
            how_to_request(kind, None)
        )
    })
}

/// What to say about a certificate for something of this kind that has no mark.
pub(crate) fn without_mark(certificate: &CertificateDer, kind: Kind, dir: Option<&Path>) -> String {
    match Validity::of(certificate) {
        // Nothing has to be done.
        Ok(validity) if kind == Kind::Agent => format!(
            "this certificate does not say whose it is, like those of netanvil-rs 0.1.36 and \
             before. Leaders accept it for an agent, with a warning, until {}",
            utc(validity.until)
        ),
        Ok(_) => format!(
            "this certificate does not say that it is of kind {kind}, so nobody accepts it. For \
             one that does: {}",
            how_to_request(kind, dir)
        ),
        Err(damaged) => damaged,
    }
}

/// What to say about a server that somebody has reached by an address which is not
/// in its certificate.
fn not_at(name: &str, certificate: &CertificateDer, kind: Kind) -> String {
    let own = parse(certificate).and_then(|c| addresses(&c));
    let mut all = own.unwrap_or_default();
    let is_for = match all.is_empty() {
        true => "is not".into(),
        false => format!("is for {}, and not", crate::list(&all)),
    };
    all.extend(name.parse());
    let remedy = match check_addresses(kind, &all) {
        Ok(()) => format!(
            ", or get one that has this address as well, on its machine: netanvil-cli certs \
             request {} --as {kind}",
            all.iter()
                .map(Address::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        ),
        // There is none, for example for 0.0.0.0.
        Err(_) => String::new(),
    };
    format!(
        "its certificate {is_for} for {name}. Reach it by an address in its certificate{remedy}"
    )
}

/// With the key of an agent, nobody can pose as something else at the same address.
pub(crate) fn check_kind(mark: &Mark, kind: Kind) -> Result<(), String> {
    if mark.kind == kind {
        return Ok(());
    }
    Err(format!(
        "this certificate is of kind {} ({}), but has to be one of kind {kind}",
        mark.kind, mark.name
    ))
}

/// When a certificate is valid.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Validity {
    pub from: SystemTime,
    pub until: SystemTime,
}

impl Validity {
    pub fn of(certificate: &CertificateDer) -> Result<Self, String> {
        let certificate = parse(certificate)?;
        Ok(Self {
            from: point_in_time(certificate.validity().not_before)?,
            until: point_in_time(certificate.validity().not_after)?,
        })
    }

    /// Say what is wrong. The `remedy` is for one that has ended.
    pub(crate) fn check(&self, what: &str, now: SystemTime, remedy: &str) -> Result<(), String> {
        let advice = match now {
            now if now < self.from => "check the clock of this machine",
            now if now >= self.until => remedy,
            _ => return Ok(()),
        };
        Err(format!(
            "{what} is valid from {} until {}, but here it is {}: {advice}",
            timestamp(self.from),
            timestamp(self.until),
            timestamp(now)
        ))
    }
}

/// Signatures of other kinds count for nothing.
fn algorithms() -> &'static [&'static dyn SignatureVerificationAlgorithm] {
    provider().signature_verification_algorithms.all
}

pub(crate) fn provider() -> Arc<CryptoProvider> {
    #[allow(
        deprecated,
        reason = "it lacks a way to exchange keys that is not needed among our own programs"
    )]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The CAs that somebody trusts, with what they have revoked.
struct Trusted<V: ?Sized> {
    /// Each has a verifier of its own, as those do not say which one has vouched for a
    /// certificate. They do not know the lists.
    cas: Vec<(TrustAnchor<'static>, Arc<V>)>,
    trust: Trust,
    usage: KeyUsage,
    without_list: Mutex<Vec<CaWithoutList>>,
}

/// A CA between a trusted one and a certificate that somebody uses, if there is no list
/// of it here. Whatever it has revoked is still accepted then.
#[derive(Clone)]
pub(crate) struct CaWithoutList {
    pub id: Fingerprint,
    /// Whoever makes a certificate chooses the names in it.
    pub name: String,
}

/// How somebody has come to trust a certificate.
struct Way {
    ca: Validity,
    /// The CAs between that one and the certificate.
    between: Vec<CertificateDer<'static>>,
}

impl<V: ?Sized> Trusted<V> {
    fn new<E: fmt::Display>(
        trust: &Trust,
        usage: Usage,
        verifier: impl Fn(Arc<RootCertStore>) -> Result<Arc<V>, E>,
    ) -> Result<Self, String> {
        let each = trust.cas.iter().map(|ca| {
            let mut roots = RootCertStore::empty();
            roots
                .add(ca.der.clone())
                .map_err(|e| format!("this CA cannot be used: {e}"))?;
            let ca = roots.roots[0].clone();
            let verifier = verifier(Arc::new(roots));
            let verifier = verifier.map_err(|e| format!("this CA cannot be used: {e}"))?;
            Ok((ca, verifier))
        });
        Ok(Self {
            cas: each.collect::<Result<_, String>>()?,
            trust: trust.clone(),
            usage: match usage {
                Usage::Client => KeyUsage::client_auth(),
                Usage::Server => KeyUsage::server_auth(),
            },
            without_list: Mutex::default(),
        })
    }

    /// One of them, for what does not depend on the CA.
    fn any(&self) -> &V {
        &self.cas.first().expect("there is no file without a CA").1
    }

    /// Whether none of the CAs has signed a certificate, whatever may be wrong with it.
    fn have_not_signed<T>(&self, verify: impl Fn(&V) -> Result<T, rustls::Error>) -> bool {
        let mut verified = self.cas.iter().map(|(_, verifier)| verify(verifier));
        verified.all(|verified| verified.is_err_and(|e| is_about_the_ca(&e)))
    }

    /// Whether one of the CAs vouches for a certificate, which came with these `others`,
    /// and is still allowed to: `webpki` does not look at the dates of a CA. Nothing on
    /// the way may have been revoked.
    fn verify<T>(
        &self,
        certificate: &CertificateDer,
        others: &[CertificateDer],
        now: UnixTime,
        verify: impl Fn(&V) -> Result<T, rustls::Error>,
    ) -> Result<(T, Way), rustls::Error> {
        // Before anything else, as nobody has proven anything yet.
        check_number(others).map_err(Unclear)?;
        let unknown = rustls::Error::from(CertificateError::UnknownIssuer);
        let mut refused = unknown.clone();
        let time = UNIX_EPOCH + Duration::from_secs(now.as_secs());
        for ((anchor, verifier), ca) in self.cas.iter().zip(&self.trust.cas) {
            let verified = verify(verifier).map_err(|e| about_dates(e, certificate, time));
            let verified = verified.and_then(|verified| {
                ca.check_dates(time).map_err(Unclear)?;
                let between = self.look_into_lists(anchor, ca, certificate, others, now)?;
                let ca = ca.validity;
                Ok((verified, Way { ca, between }))
            });
            match verified {
                Err(e) if e == unknown => {}
                // That says more than what is wrong with another CA of the same name.
                Err(_) if is_revoked(&refused) => {}
                Err(e) => refused = e,
                Ok((verified, way)) => {
                    self.note_missing_lists(&way.between);
                    return Ok((verified, way));
                }
            }
        }
        Err(refused)
    }

    /// Whether a certificate that comes from this CA is in a list, or one of the CAs
    /// between them. Returns those.
    fn look_into_lists(
        &self,
        anchor: &TrustAnchor<'_>,
        ca: &TrustedCa,
        certificate: &CertificateDer,
        others: &[CertificateDer],
        now: UnixTime,
    ) -> Result<Vec<CertificateDer<'static>>, rustls::Error> {
        let certificate = EndEntityCert::try_from(certificate).map_err(unclear)?;
        // `webpki` tries all ways if there are several, and what it says in the end can be
        // about something else.
        let why = Cell::new(None);
        let check = |way: &VerifiedPath| {
            let checked = self.check_status(anchor, ca, way, now);
            checked.inspect_err(|e| why.set(Some(e.clone())))
        };
        let way = certificate.verify_for_usage(
            algorithms(),
            slice::from_ref(anchor),
            others,
            now,
            self.usage,
            None,
            Some(&check),
        );
        match way {
            Ok(way) => {
                let between = way.intermediate_certificates();
                Ok(between.map(|ca| ca.der().into_owned()).collect())
            }
            Err(e) => match why.take().unwrap_or(e) {
                webpki::Error::CertRevoked => Err(CertificateError::Revoked.into()),
                e => Err(unclear(e)),
            },
        }
    }

    /// The same for one way that is good otherwise. Each CA counts for itself: if there is
    /// a list of it, that has to have an answer about what the CA has signed on this way.
    /// If there is none, nobody can know whether the CA has revoked anything.
    fn check_status(
        &self,
        anchor: &TrustAnchor<'_>,
        ca: &TrustedCa,
        way: &VerifiedPath<'_>,
        now: UnixTime,
    ) -> Result<(), webpki::Error> {
        use {RevocationCheckDepth as Depth, UnknownStatusPolicy as Unknown};
        let between: Vec<_> = way.intermediate_certificates().map(|ca| ca.der()).collect();
        // From the CA that has signed the certificate up to the trusted one.
        let mut lists = Vec::new();
        for ca in &between {
            // If nobody can check a list that says that it is of this CA, nobody knows.
            let list = self.trust.list_of(ca);
            lists.push(list.map_err(|_| webpki::Error::UnknownRevocationStatus)?);
        }
        lists.push(ca.list());

        let ask = |lists: &[Option<&List>], depth, unknown| {
            let lists: Vec<_> = lists.iter().flatten().map(|list| list.parsed()).collect();
            let Ok(options) = RevocationOptionsBuilder::new(&lists) else {
                // There is none.
                return Ok(());
            };
            let options = options.with_depth(depth).with_status_policy(unknown);
            let verified = way.end_entity().verify_for_usage(
                algorithms(),
                slice::from_ref(anchor),
                &between,
                now,
                self.usage,
                Some(options.build()),
                None,
            );
            verified.map(drop)
        };
        ask(&lists[..1], Depth::EndEntity, Unknown::Deny)?;
        // The same for the CAs in between. `webpki` cannot ask about one of them alone, so
        // it must not mind that another one has no list. But a list that is only for some
        // certificates may have no answer.
        let mut of_cas = lists[1..].iter().flatten().peekable();
        if of_cas.peek().is_none() {
            return Ok(());
        }
        let unknown = match of_cas.any(|list| list.scope().is_some()) {
            true => Unknown::Deny,
            false => Unknown::Allow,
        };
        ask(&lists, Depth::Chain, unknown)
    }

    /// Remember which of these CAs have no list here, as nobody would notice otherwise.
    fn note_missing_lists(&self, between: &[CertificateDer]) {
        // Whoever has the key of a CA can make as many others as he likes.
        const MAX_NOTED: usize = 100;
        for ca in between {
            if !self.trust.list_of(ca).is_ok_and(|list| list.is_none()) {
                continue;
            }
            let id = Fingerprint::of(ca);
            let mut noted = self.without_list.lock().unwrap();
            if noted.len() < MAX_NOTED && noted.iter().all(|other| other.id != id) {
                let name = parse(ca).map(|ca| ca.subject().to_string());
                let name = name.unwrap_or_default();
                noted.push(CaWithoutList { id, name });
            }
        }
    }

    fn without_list(&self) -> Vec<CaWithoutList> {
        self.without_list.lock().unwrap().clone()
    }
}

/// Why a certificate does not count here, although a trusted CA may have signed it, if it is
/// not revoked. `rustls` has no error for that, or none that helps.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Unclear(String);

impl From<Unclear> for rustls::Error {
    fn from(why: Unclear) -> Self {
        CertificateError::Other(OtherError(Arc::new(why))).into()
    }
}

/// `webpki` does not say whose dates are wrong, and people would look at the certificate.
fn about_dates(
    error: rustls::Error,
    certificate: &CertificateDer,
    now: SystemTime,
) -> rustls::Error {
    use CertificateError::{ExpiredContext, NotValidYetContext};
    let date = |time: &UnixTime| timestamp(UNIX_EPOCH + Duration::from_secs(time.as_secs()));
    let of_ca = match &error {
        rustls::Error::InvalidCertificate(ExpiredContext { not_after, .. }) => {
            format!("was valid until {}", date(not_after))
        }
        rustls::Error::InvalidCertificate(NotValidYetContext { not_before, .. }) => {
            format!("is not valid before {}", date(not_before))
        }
        _ => return error,
    };
    match Validity::of(certificate) {
        Ok(own) if (own.from..own.until).contains(&now) => Unclear(format!(
            "a CA between it and the trusted one {of_ca}, and here it is {}",
            timestamp(now)
        ))
        .into(),
        _ => error,
    }
}

fn unclear(error: webpki::Error) -> rustls::Error {
    let why = format!(
        "no list of revoked certificates here says whether it, or a CA between it and the \
         trusted one, has been revoked ({error}). The newest crl.pem of each CA has to be here"
    );
    Unclear(why).into()
}

/// Lets clients in that have a certificate of a trusted CA.
pub(crate) struct Clients {
    trusted: Trusted<dyn ClientCertVerifier>,
    names: Vec<DistinguishedName>,
}

impl Clients {
    pub fn new(trust: &Trust) -> Result<Self, String> {
        let provider = provider();
        let trusted: Trusted<dyn ClientCertVerifier> = Trusted::new(trust, Usage::Client, |ca| {
            WebPkiClientVerifier::builder_with_provider(ca, provider.clone()).build()
        })?;
        let verifiers = trusted.cas.iter().map(|(_, verifier)| verifier);
        let names = verifiers.flat_map(|verifier| verifier.root_hint_subjects().to_vec());
        Ok(Self {
            names: names.collect(),
            trusted,
        })
    }

    /// Those that have vouched for a client so far.
    pub fn cas_without_list(&self) -> Vec<CaWithoutList> {
        self.trusted.without_list()
    }

    /// The CAs between a trusted one and the certificate of a client, which comes first
    /// in the `chain`. If this is an error, the client is not let in.
    pub fn between(
        &self,
        chain: &[CertificateDer],
        now: UnixTime,
    ) -> Result<Vec<CertificateDer<'static>>, rustls::Error> {
        let none = rustls::Error::NoCertificatesPresented;
        let (certificate, others) = chain.split_first().ok_or(none)?;
        self.verify(certificate, others, now)
            .map(|(_, way)| way.between)
    }

    fn verify(
        &self,
        certificate: &CertificateDer,
        others: &[CertificateDer],
        now: UnixTime,
    ) -> Result<(ClientCertVerified, Way), rustls::Error> {
        self.trusted.verify(certificate, others, now, |ca| {
            ca.verify_client_cert(certificate, others, now)
        })
    }
}

impl fmt::Debug for Clients {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clients").finish_non_exhaustive()
    }
}

impl ClientCertVerifier for Clients {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.names
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let verified = self.verify(end_entity, intermediates, now);
        verified.map(|(verified, _)| verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.trusted
            .any()
            .verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.trusted
            .any()
            .verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.trusted.any().supported_verify_schemes()
    }
}

/// Talks to servers of one kind that have a certificate of a trusted CA for their
/// address.
pub(crate) struct Servers {
    pub kind: Kind,
    trusted: Arc<Trusted<WebPkiServerVerifier>>,
    /// Agents that do not say what they are, for one warning about each.
    unmarked: Arc<Mutex<HashSet<String>>>,
    accepted: Mutex<Unchanged>,
}

/// A time in which no certificate begins or ends, so far as somebody has looked at
/// them.
#[derive(Debug, Clone, Copy, Default)]
struct Unchanged {
    from: Option<SystemTime>,
    until: Option<SystemTime>,
}

impl Unchanged {
    fn note(&mut self, date: SystemTime, now: SystemTime) {
        match date <= now {
            true => self.from = self.from.max(Some(date)),
            false => self.until = Some(self.until.map_or(date, |until| until.min(date))),
        }
    }

    fn has(&self, now: SystemTime) -> bool {
        self.from.is_none_or(|from| from <= now) && self.until.is_none_or(|until| now < until)
    }
}

impl Servers {
    pub fn new(kind: Kind, trust: &Trust) -> Result<Self, String> {
        let provider = provider();
        Ok(Self {
            kind,
            trusted: Arc::new(Trusted::new(trust, Usage::Server, |ca| {
                WebPkiServerVerifier::builder_with_provider(ca, provider.clone()).build()
            })?),
            unmarked: Arc::default(),
            accepted: Mutex::default(),
        })
    }

    /// The same without what it has seen so far.
    pub fn afresh(&self) -> Self {
        Self {
            kind: self.kind,
            trusted: self.trusted.clone(),
            unmarked: self.unmarked.clone(),
            accepted: Mutex::default(),
        }
    }

    /// Those that have vouched for a server so far.
    pub fn cas_without_list(&self) -> Vec<CaWithoutList> {
        self.trusted.without_list()
    }

    /// Whether each server that it has accepted would still be accepted now.
    pub fn still_accepts_all(&self, now: SystemTime) -> bool {
        self.accepted.lock().unwrap().has(now)
    }

    /// Remember the dates of what was accepted.
    fn accept(&self, certificate: &CertificateDer, way: &Way, now: UnixTime) {
        let now = UNIX_EPOCH + Duration::from_secs(now.as_secs());
        let all = [certificate].into_iter().chain(&way.between);
        let all = all.filter_map(|certificate| Validity::of(certificate).ok());
        let mut accepted = self.accepted.lock().unwrap();
        for one in all.chain([way.ca]) {
            accepted.note(one.from, now);
            accepted.note(one.until, now);
        }
    }

    fn check_mark(&self, certificate: &CertificateDer, name: &str) -> Result<(), String> {
        let Some(mark) = mark_of_server(certificate, self.kind, None)? else {
            if self.unmarked.lock().unwrap().insert(name.into()) {
                tracing::warn!(
                    "the certificate of {name} only says that it is for this address, and not \
                     that it is for an agent. One from 'netanvil-cli certs' says both"
                );
            }
            return Ok(());
        };
        check_kind(&mark, self.kind)
    }
}

impl fmt::Debug for Servers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Servers").finish_non_exhaustive()
    }
}

/// For what `rustls` has no error, or none that helps.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct WrongServer(pub String);

impl From<WrongServer> for rustls::Error {
    fn from(why: WrongServer) -> Self {
        OtherError(Arc::new(why)).into()
    }
}

impl ServerCertVerifier for Servers {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let name = server_name.to_str();
        let verified = self.trusted.verify(end_entity, intermediates, now, |ca| {
            ca.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        });
        let verified = verified.map_err(|e| match e {
            rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            ) => WrongServer(not_at(&name, end_entity, self.kind)).into(),
            rustls::Error::InvalidCertificate(
                CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. },
            ) => WrongServer(not_a_server(end_entity, self.kind)).into(),
            rustls::Error::InvalidCertificate(CertificateError::Other(why)) => {
                WrongServer(format!("its certificate does not count here: {why}")).into()
            }
            e => e,
        });
        let (verified, way) = verified?;
        self.check_mark(end_entity, &name).map_err(WrongServer)?;
        self.accept(end_entity, &way, now);
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.trusted
            .any()
            .verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.trusted
            .any()
            .verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.trusted.any().supported_verify_schemes()
    }
}
