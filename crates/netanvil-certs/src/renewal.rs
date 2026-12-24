//! Requests for the certificates of a machine: the first of each kind, and all others
//! after it.

use std::path::PathBuf;
use std::time::SystemTime;

use netanvil_serve::{Kind, Mark, Usage};

use crate::certificate::{addresses, check_addresses, how_to_request};
use crate::files::{self, Rule};
use crate::keys::PrivateKey;
use crate::tls::{certificates, check_kind, is_of_another_ca, parse, TrustedCa};
use crate::{Address, Ca, Details, Dir, Error, Fingerprint, Lifetime, Request};

/// A key of this machine, and a request for its certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsigned {
    pub kind: Kind,
    pub request: PathBuf,
    pub key: PathBuf,
    /// Of the public key.
    pub fingerprint: Fingerprint,
    pub addresses: Vec<Address>,
    /// Whether there is something of this kind already. It stays in use until the next
    /// certificate is there, see [`Dir::delivery`].
    pub is_next: bool,
    /// Whose the present certificate is, if there is one that says so.
    pub owner: Option<Mark>,
}

impl Dir {
    /// Make a key, and a request for a certificate for it. The key stays here.
    pub fn new_request(&self, kind: Kind, addresses: &[Address]) -> Result<Unsigned, Error> {
        check_addresses(kind, addresses)?;
        let private = PrivateKey::new()?;
        let text = Request::create(&private, addresses)?;
        files::create_dir_all(self.path())?;
        files::check_dir(self.path())?;
        // One at a time, so that nobody has the wrong one signed.
        if let Some(waiting) = self.waiting(kind)? {
            return Err(Error::Waiting(Box::new(waiting)));
        }
        let (key, request) = (self.key(kind), self.request(kind));
        let mut is_next = false;
        for present in [&self.certificate(kind), &key, &request] {
            is_next |= files::exists(present)?;
        }
        let new = match is_next {
            true => (self.next_key(kind), self.next_request(kind)),
            false => (key.clone(), request),
        };
        // Whoever can read the present one needs this one as well.
        match is_next && files::exists(&key)? {
            true => files::create_key_like(&key, &new.0, private.pem()),
            false => files::create(&new.0, private.pem()),
        }?;
        files::create(&new.1, text).inspect_err(|_| files::remove(&new.0))?;
        Ok(Unsigned {
            kind,
            key: new.0,
            request: new.1,
            fingerprint: private.public()?.fingerprint(),
            addresses: addresses.to_vec(),
            is_next,
            owner: self.owner(kind),
        })
    }

    /// The request of this kind that was made last, if its certificate is not here yet.
    pub fn waiting(&self, kind: Kind) -> Result<Option<Unsigned>, Error> {
        let has = |path: &PathBuf| files::exists(path);
        let next = (self.next_key(kind), self.next_request(kind));
        let first = (self.key(kind), self.request(kind));
        let is_next = has(&next.0)? || has(&next.1)?;
        // A key without its request may be one that somebody else has made.
        let is_first = !has(&self.certificate(kind))? && has(&first.0)? && has(&first.1)?;
        let (key, request) = match (is_next, is_first) {
            (true, _) => next,
            (false, true) => first,
            (false, false) => return Ok(None),
        };
        for (path, missing) in [(&key, &request), (&request, &key)] {
            if !has(missing)? {
                let why = format!("this is of no use without {}. Remove it", missing.display());
                return Err(Error::file(path)(why));
            }
        }
        let asked = Request::read(&request)?;
        Ok(Some(Unsigned {
            kind,
            key,
            request,
            fingerprint: asked.key.fingerprint(),
            addresses: asked.addresses,
            is_next,
            owner: self.owner(kind),
        }))
    }

    /// Whoever wants another certificate need not have one that can be read.
    fn owner(&self, kind: Kind) -> Option<Mark> {
        let pem = files::read(&self.certificate(kind), Rule::Trusted).ok()?;
        Mark::read(&certificates(&pem).ok()?[0]).ok()?
    }

    /// The same as [`Dir::new_request`] with the addresses of the present certificate.
    pub fn renew(&self, kind: Kind) -> Result<Unsigned, Error> {
        let certificate = self.certificate(kind);
        if !files::exists(&certificate)? {
            if let Some(waiting) = self.waiting(kind)? {
                return Err(Error::Waiting(Box::new(waiting)));
            }
            return Err(Error::file(&certificate)(format!(
                "there is nothing to renew. For the first one: {}",
                how_to_request(kind, Some(self.path()))
            )));
        }
        let pem = files::read(&certificate, Rule::Trusted)?;
        let addresses = addresses_of(&pem, kind).map_err(Error::file(&certificate))?;
        self.new_request(kind, &addresses)
    }

    /// The CA in this directory if it has signed the certificate of this kind, and this
    /// machine trusts it. Then it can sign the next one as well.
    pub fn ca_of(&self, kind: Kind) -> Result<Option<Ca>, Error> {
        let certificate = self.certificate(kind);
        if !files::exists(&self.of_ca())? || !files::exists(&certificate)? {
            return Ok(None);
        }
        let ca = self.ca()?;
        let chain = certificates(&files::read(&certificate, Rule::Trusted)?);
        let chain = chain.map_err(Error::file(&certificate))?;
        let is_trusted = self.cas()?.iter().any(|one| one.der == *ca.certificate());
        let only = [TrustedCa::read(ca.certificate().clone())?];
        let is_its_own = is_trusted && !is_of_another_ca(&only, &chain, kind);
        Ok(is_its_own.then_some(ca))
    }

    /// The same as [`Dir::renew`] with the CA in this directory, which signs at once. If
    /// that fails, the present certificate stays in use and nothing is left over.
    pub fn renew_here(
        &self,
        ca: &Ca,
        kind: Kind,
        lifetime: Option<Lifetime>,
        now: SystemTime,
    ) -> Result<Details, Error> {
        let unsigned = self.renew(kind)?;
        self.sign_here(ca, &unsigned, lifetime, now)
            .inspect_err(|_| {
                files::remove(&unsigned.key);
                files::remove(&unsigned.request);
            })
    }

    fn sign_here(
        &self,
        ca: &Ca,
        unsigned: &Unsigned,
        lifetime: Option<Lifetime>,
        now: SystemTime,
    ) -> Result<Details, Error> {
        let owner = unsigned.owner.clone().ok_or_else(|| {
            Error::Refused(format!(
                "the present certificate does not say whose it is, so the next one needs a name. \
                 Begin with a request: {}",
                how_to_request(unsigned.kind, Some(self.path()))
            ))
        })?;
        let request = Request::read(&unsigned.request)?;
        let certificate = ca.sign(owner, &request.addresses, &request.key, lifetime, now)?;
        let details = certificate.details().clone();
        let place = files::unfinished_dir(self.path())?;
        let to = place.path().join("next.crt");
        self.issue(certificate, &to)?;
        self.delivery(&[to], now)?.install()?;
        Ok(details)
    }
}

/// Where the owner of a certificate is. It can be one from before there were marks.
fn addresses_of(pem: &[u8], kind: Kind) -> Result<Vec<Address>, String> {
    let chain = certificates(pem)?;
    if let Some(mark) = Mark::read(&chain[0])? {
        check_kind(&mark, kind)?;
    }
    match kind.usage() {
        Usage::Server => addresses(&parse(&chain[0])?),
        // Those of another program can have some.
        Usage::Client => Ok(Vec::new()),
    }
}
