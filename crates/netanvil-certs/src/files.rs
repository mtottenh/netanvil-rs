//! Reading and writing the files that decide who can do what.
//!
//! A file is there completely or not at all, and only [`replace`] and `change` touch
//! one that exists. What others could have read or changed is not used.

use std::ffi::CString;
use std::fs::{DirBuilder, File, Metadata, OpenOptions, Permissions, TryLockError};
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{fchown, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::Error;

/// None of these files is nearly as large. The documentation gives this, and is tested
/// with it.
pub const MAX_BYTES: u64 = 1024 * 1024;

/// How many symbolic links are followed one after the other. As many as by Linux.
const MAX_LINKS: usize = 40;

const FOR_ITS_OWNER: u32 = 0o600;
/// For what is no secret. A service can get its key by way of a group, and needs its
/// certificate as well.
const PUBLIC: u32 = 0o644;
const DIR_FOR_ITS_OWNER: u32 = 0o700;

/// Begins the names of what is not complete yet. Whoever is busy with it has locked it.
const UNFINISHED: &str = ".netanvil-new-";

/// What nobody else may do with a file or directory. Only root and the user of
/// this process are not somebody else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Read or change it: a key.
    Secret,
    /// Change it: whom we trust.
    Trusted,
    /// Exchange the files in it, or add one that is missing.
    Directory {
        /// It is mounted like that here. Others may be able to write into it
        /// elsewhere.
        read_only: bool,
    },
}

/// In a directory with this bit, others can add files, but not move or delete
/// those that are there.
const STICKY: u32 = 0o1000;

impl Rule {
    fn check(self, owner: u32, mode: u32, me: u32) -> Result<(), String> {
        if owner != me && owner != 0 {
            return Err("it belongs to another user".into());
        }
        let denied = match self {
            // Root can give a key to a service by way of a group, as in a
            // container with a mounted secret.
            Self::Secret if owner == 0 => 0o037,
            Self::Secret => 0o077,
            // A mounted secret of Kubernetes, whose mode is 1777. What others
            // add elsewhere belongs to them, and so it is not used.
            Self::Directory { read_only: true } if mode & STICKY != 0 => 0,
            Self::Trusted | Self::Directory { .. } => 0o022,
        };
        if mode & denied == 0 {
            return Ok(());
        }
        let mode = mode & 0o7777;
        Err(match self {
            Self::Secret => format!(
                "others can read or change this key, its mode is {mode:04o}. Use chmod 600, or \
                 for a secret in Kubernetes defaultMode: 0400, or 0440 with fsGroup"
            ),
            Self::Trusted => {
                format!("others can change it, its mode is {mode:04o}. Use chmod go-w")
            }
            Self::Directory { read_only } => format!(
                "others can replace the files in it, its mode is {mode:04o}. Use chmod go-w{}",
                if read_only {
                    " where it can be changed"
                } else {
                    ""
                }
            ),
        })
    }

    fn check_metadata(self, metadata: &Metadata) -> Result<(), String> {
        match self {
            Self::Directory { .. } if !metadata.is_dir() => {
                return Err("it is not a directory".into())
            }
            Self::Secret | Self::Trusted if !metadata.is_file() => {
                return Err("it is not a file".into())
            }
            _ => {}
        }
        // SAFETY: it has no conditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        self.check(metadata.uid(), metadata.mode(), me)
    }
}

/// The content of a key, or of something that says whom we trust.
///
/// It can be behind symbolic links. [`check_dir`] is for the directory of the first
/// name, which also matters if the file is missing.
pub fn read(path: &Path, rule: Rule) -> Result<Vec<u8>, Error> {
    check_links(path)?;
    let file = OpenOptions::new()
        .read(true)
        // A pipe would let us wait for somebody who writes into it.
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(Error::io(path))?;
    // Of what is open now: the name could belong to something else by then.
    let metadata = file.metadata().map_err(Error::io(path))?;
    rule.check_metadata(&metadata).map_err(Error::file(path))?;
    read_all(file, path)
}

/// Whether this process gets the content of a file, whoever may read it besides.
pub(crate) fn is_open_to_us(path: &Path) -> Result<bool, Error> {
    Ok(open_to_us(path)?.is_some())
}

fn open_to_us(path: &Path) -> Result<Option<File>, Error> {
    let open = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path);
    if_open(open, path)
}

/// What somebody wanted from a file or directory, if that is there and open to this
/// process.
pub(crate) fn if_open<T>(result: io::Result<T>, path: &Path) -> Result<Option<T>, Error> {
    match result {
        Ok(found) => Ok(Some(found)),
        Err(e) if is_missing(&e) || e.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        Err(e) => Err(Error::io(path)(e)),
    }
}

/// Whether this process can read a private key in this file, whatever its name is: one in
/// PEM format, or one in a file that is called a container for keys.
pub(crate) fn has_key(path: &Path) -> Result<bool, Error> {
    /// Encrypted ones and those of other programs have this, too.
    const KEY: &[u8] = b"PRIVATE KEY-----";
    /// PKCS #12, which is not text.
    const CONTAINERS: [&str; 2] = ["p12", "pfx"];
    let Some(file) = open_to_us(path)? else {
        return Ok(false);
    };
    let ends_with = |name: &str| {
        path.extension()
            .is_some_and(|end| end.eq_ignore_ascii_case(name))
    };
    if CONTAINERS.into_iter().any(ends_with) {
        return Ok(true);
    }
    let mut content = Vec::new();
    file.take(MAX_BYTES)
        .read_to_end(&mut content)
        .map_err(Error::io(path))?;
    Ok(content.windows(KEY.len()).any(|part| part == KEY))
}

/// The content of a file from anybody. Nothing in it may be believed.
pub(crate) fn read_untrusted(path: &Path) -> Result<Vec<u8>, Error> {
    read_all(File::open(path).map_err(Error::io(path))?, path)
}

fn read_all(file: File, path: &Path) -> Result<Vec<u8>, Error> {
    let mut content = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut content)
        .map_err(Error::io(path))?;
    match content.len() as u64 > MAX_BYTES {
        true => Err(Error::file(path)("it is too large".into())),
        false => Ok(content),
    }
}

/// Whether nobody else decides where a symbolic link leads in the end. Whoever can
/// replace its target can also put another link there, so the directory of each one
/// counts.
fn check_links(path: &Path) -> Result<(), Error> {
    let mut place = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        let target = match place.read_link() {
            Ok(target) => target,
            // It is something else.
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => return Ok(()),
            Err(e) => return Err(Error::io(path)(e)),
        };
        place = above(&place).join(target);
        check_dir(above(&place))
            .map_err(|e| Error::file(path)(format!("this is a link to another directory. {e}")))?;
    }
    Err(Error::io(path)(io::Error::from_raw_os_error(libc::ELOOP)))
}

/// Whether nobody else decides which files are in a directory.
pub fn check_dir(path: &Path) -> Result<(), Error> {
    let metadata = path.metadata().map_err(Error::io(path))?;
    let read_only = is_read_only(path).map_err(Error::io(path))?;
    let checked = Rule::Directory { read_only }.check_metadata(&metadata);
    checked.map_err(Error::file(path))
}

/// Whether nobody can write into a directory, whatever its mode is.
fn is_read_only(dir: &Path) -> io::Result<bool> {
    let dir = CString::new(dir.as_os_str().as_bytes())?;
    let mut status = MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `dir` ends with a zero byte, and `status` is large enough.
    if unsafe { libc::statvfs(dir.as_ptr(), status.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: it only has numbers, and has just been filled in.
    let status = unsafe { status.assume_init() };
    Ok(status.f_flag & libc::ST_RDONLY != 0)
}

/// Whether there is something with this name, even if it leads nowhere.
pub fn exists(path: &Path) -> Result<bool, Error> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if is_missing(&e) => Ok(false),
        Err(e) => Err(Error::io(path)(e)),
    }
}

pub(crate) fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Write a new file for this user only, whatever the umask is.
pub(crate) fn create(path: &Path, content: impl AsRef<[u8]>) -> Result<(), Error> {
    let file = unfinished_file(path, content.as_ref(), FOR_ITS_OWNER)?;
    publish_new(file, path)
}

/// Write a new key for this user only, or for the same group as the one in `old` if
/// that is allowed: see [`Rule::Secret`].
pub(crate) fn create_key_like(
    old: &Path,
    path: &Path,
    content: impl AsRef<[u8]>,
) -> Result<(), Error> {
    let old = old.metadata().map_err(Error::io(old))?;
    let file = unfinished_file(path, content.as_ref(), FOR_ITS_OWNER)?;
    let new = file.as_file().metadata().map_err(Error::io(path))?;
    let is_for_a_group = old.mode() & 0o040 != 0;
    if is_for_a_group && old.uid() == new.uid() && Rule::Secret.check_metadata(&old).is_ok() {
        fchown(file.as_file(), None, Some(old.gid()))
            .and_then(|()| {
                let mode = Permissions::from_mode(old.mode() & 0o777);
                file.as_file().set_permissions(mode)
            })
            .map_err(Error::io(path))?;
    }
    publish_new(file, path)
}

fn publish_new(file: tempfile::NamedTempFile, path: &Path) -> Result<(), Error> {
    let created = file.persist_noclobber(path);
    created.map_err(|e| Error::io(path)(e.error))?;
    sync_dir(above(path))
}

/// Write a file for this user only, whether it exists already or not. Whoever
/// reads it at the same time gets all of the old content or all of the new one.
pub fn replace(path: &Path, content: impl AsRef<[u8]>) -> Result<(), Error> {
    let file = unfinished_file(path, content.as_ref(), FOR_ITS_OWNER)?;
    file.persist(path).map_err(|e| Error::io(path)(e.error))?;
    sync_dir(above(path))
}

/// One step of a change that concerns several files.
pub(crate) enum Step {
    /// Write a file, whether it exists already or not. Everybody can read it.
    Public(PathBuf, Vec<u8>),
    /// The same for this user only.
    Secret(PathBuf, Vec<u8>),
    /// Give a file another name. What had it before is gone.
    Rename { from: PathBuf, to: PathBuf },
}

/// Do all of this, one after the other. The first step only begins when everything is
/// written. But if this process is killed, only some of them may be done.
pub(crate) fn change(steps: &[Step]) -> Result<(), Error> {
    let ready = steps.iter().map(|step| {
        Ok(match step {
            Step::Public(path, content) => (path, Ok(unfinished_file(path, content, PUBLIC)?)),
            Step::Secret(path, content) => {
                (path, Ok(unfinished_file(path, content, FOR_ITS_OWNER)?))
            }
            Step::Rename { from, to } => (to, Err(from)),
        })
    });
    for (path, new) in ready.collect::<Result<Vec<_>, Error>>()? {
        match new {
            Ok(file) => file.persist(path).map(drop).map_err(|e| e.error),
            Err(from) => std::fs::rename(from, path),
        }
        .map_err(Error::io(path))?;
        sync_dir(above(path))?;
    }
    Ok(())
}

/// Wait until nobody else changes a file, and let others wait until the result is
/// dropped. Without this, one of two changes at the same time would be lost.
pub fn lock(path: &Path) -> Result<File, Error> {
    let (lock, path) = lock_file(path)?;
    lock.lock().map_err(Error::io(&path))?;
    Ok(lock)
}

/// The same without waiting: `None` if somebody else has it.
pub(crate) fn try_lock(path: &Path) -> Result<Option<File>, Error> {
    let (lock, path) = lock_file(path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(Error::io(&path)(e)),
    }
}

/// Have this for one process alone, until the result is dropped or the process has ended,
/// however that happens. `who` tells people which process it is, in one line. If another one
/// has it, the inner error is what that one has said about itself.
pub fn occupy(path: &Path, who: &str) -> Result<Result<File, String>, Error> {
    let (mut lock, path) = lock_file(path)?;
    match lock.try_lock() {
        Ok(()) => {
            // Only the lock counts, so a full disk is no reason to do without it.
            let _ = lock.set_len(0).and_then(|()| writeln!(lock, "{who}"));
            Ok(Ok(lock))
        }
        Err(TryLockError::WouldBlock) => {
            let other = std::fs::read_to_string(&path).unwrap_or_default();
            Ok(Err(match other.trim_end() {
                "" => "a process that could not write there who it is".into(),
                other => other.into(),
            }))
        }
        Err(TryLockError::Error(e)) => Err(Error::io(&path)(e)),
    }
}

/// Not the file itself, as `replace` puts another one in its place. It stays, because
/// others may already wait for it.
fn lock_file(path: &Path) -> Result<(File, PathBuf), Error> {
    let path = path.with_extension("lock");
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(FOR_ITS_OWNER)
        .open(&path)
        // The umask can have taken something from that.
        .and_then(|lock| {
            lock.set_permissions(Permissions::from_mode(FOR_ITS_OWNER))?;
            Ok(lock)
        })
        .map_err(Error::io(&path))?;
    Ok((lock, path))
}

/// A file that is deleted again unless it gets the name for which it was made.
fn unfinished_file(
    path: &Path,
    content: &[u8],
    mode: u32,
) -> Result<tempfile::NamedTempFile, Error> {
    if content.len() as u64 > MAX_BYTES {
        // Nobody could read it again.
        return Err(Error::file(path)("it would be too large".into()));
    }
    let error = Error::io(path);
    let mut file = unfinished(above(path), |new, place| {
        let file = new.tempfile_in(place)?;
        let is_mine = claim(file.as_file(), file.path())?;
        Ok(is_mine.then_some(file))
    })
    .map_err(&error)?;
    file.as_file()
        .set_permissions(Permissions::from_mode(mode))
        .and_then(|()| file.write_all(content))
        .and_then(|()| file.as_file().sync_all())
        .map_err(&error)?;
    Ok(file)
}

/// Create a directory for this user only, whatever the umask is.
pub(crate) fn create_dir(path: &Path) -> Result<(), Error> {
    DirBuilder::new()
        .mode(DIR_FOR_ITS_OWNER)
        .create(path)
        .and_then(|()| only_for_its_owner(path))
        .map_err(Error::io(path))?;
    sync_dir(above(path))
}

/// The same with all directories above it that are missing.
pub fn create_dir_all(path: &Path) -> Result<(), Error> {
    if path.is_dir() {
        return Ok(());
    }
    create_dir_all(above(path))?;
    match create_dir(path) {
        // By somebody else at the same time.
        Err(Error::Exists(_)) if path.is_dir() => Ok(()),
        created => created,
    }
}

/// A directory that is deleted again unless it gets another name.
pub(crate) struct UnfinishedDir {
    dir: tempfile::TempDir,
    _lock: File,
}

impl UnfinishedDir {
    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

pub(crate) fn unfinished_dir(place: &Path) -> Result<UnfinishedDir, Error> {
    let error = Error::io(place);
    let new = unfinished(place, |new, place| {
        let dir = new.tempdir_in(place)?;
        // The umask can have taken away the right to open it.
        let lock = match only_for_its_owner(dir.path()).and_then(|()| File::open(dir.path())) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            lock => lock?,
        };
        let is_mine = claim(&lock, dir.path())?;
        Ok(is_mine.then_some(UnfinishedDir { dir, _lock: lock }))
    });
    new.map_err(error)
}

/// Make something in this directory that is not complete yet. `new` returns `None` if somebody
/// else has just deleted it.
fn unfinished<T>(
    place: &Path,
    new: impl Fn(&mut tempfile::Builder, &Path) -> io::Result<Option<T>>,
) -> io::Result<T> {
    clean_up(place);
    loop {
        if let Some(new) = new(tempfile::Builder::new().prefix(UNFINISHED), place)? {
            return Ok(new);
        }
    }
}

/// Lock something new, so that others know that it is not left over. `false` if one of them was
/// faster.
fn claim(new: &File, path: &Path) -> io::Result<bool> {
    if let Err(TryLockError::WouldBlock) = new.try_lock() {
        return Ok(false);
    }
    let new = new.metadata()?;
    match path.symlink_metadata() {
        Ok(there) => Ok((there.dev(), there.ino()) == (new.dev(), new.ino())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Delete what a process has left here that was killed. It can contain a key that nobody
/// needs. If this does not succeed, the next one tries it again.
fn clean_up(place: &Path) {
    let Ok(entries) = std::fs::read_dir(place) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.as_bytes().starts_with(UNFINISHED.as_bytes()) {
            continue;
        }
        let path = entry.path();
        let file = OpenOptions::new()
            .read(true)
            // Nothing elsewhere, and a pipe keeps nobody waiting.
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path);
        // The lock has to last until it is gone.
        let Ok(file) = file else { continue };
        if file.try_lock().is_ok() {
            remove(&path);
        }
    }
}

fn only_for_its_owner(dir: &Path) -> io::Result<()> {
    std::fs::set_permissions(dir, Permissions::from_mode(DIR_FOR_ITS_OWNER))
}

/// Give an unfinished file or directory its name, unless there is one already.
/// An empty directory does not count. A file that gets no name is deleted.
pub(crate) fn publish(from: &Path, to: &Path) -> Result<(), Error> {
    if from.is_dir() {
        std::fs::rename(from, to)
    } else {
        let file = tempfile::TempPath::try_from_path(from);
        file.and_then(|file| file.persist_noclobber(to).map_err(|e| e.error))
    }
    .map_err(Error::io(to))?;
    sync_dir(above(to))
}

/// Give several files and directories their names. If one of them is taken, the
/// others do not get theirs either.
pub(crate) fn publish_all(from: &[PathBuf], to: &[PathBuf]) -> Result<(), Error> {
    for (done, (from, name)) in from.iter().zip(to).enumerate() {
        publish(from, name).inspect_err(|_| to[..done].iter().for_each(|path| remove(path)))?;
    }
    Ok(())
}

/// Undo what has just been created. The error that is the reason for it matters
/// more than one that occurs here.
pub(crate) fn remove(path: &Path) {
    let _ = match path.is_dir() {
        true => std::fs::remove_dir_all(path),
        false => std::fs::remove_file(path),
    };
}

/// Make names last beyond a power failure.
pub(crate) fn sync_dir(path: &Path) -> Result<(), Error> {
    let synced = File::open(path).and_then(|dir| dir.sync_all());
    synced.map_err(Error::io(path))
}

/// A path as a shell understands it.
pub fn quoted(path: &Path) -> String {
    let path = path.display().to_string();
    let is_plain = |c: char| c.is_alphanumeric() || "/._-+:,@%".contains(c);
    match !path.is_empty() && path.chars().all(is_plain) {
        true => path,
        false => format!("'{}'", path.replace('\'', r"'\''")),
    }
}

/// Where the last content of a file is kept.
pub(crate) fn old(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".old");
    name.into()
}

/// The directory in which something is.
pub fn above(path: &Path) -> &Path {
    match path.parent() {
        Some(above) if !above.as_os_str().is_empty() => above,
        _ => Path::new("."),
    }
}

impl Error {
    pub(crate) fn io(path: &Path) -> impl Fn(io::Error) -> Self + use<'_> {
        move |error| match error.kind() {
            io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty => {
                Self::Exists(path.into())
            }
            _ => Self::Io {
                path: path.into(),
                error,
            },
        }
    }

    pub(crate) fn file(path: &Path) -> impl Fn(String) -> Self + use<'_> {
        move |problem| Self::File {
            path: PathBuf::from(path),
            problem,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 1000;
    const OTHER: u32 = 1001;

    #[test]
    fn a_key_is_for_its_owner_or_a_group_of_root() {
        let check = |owner, mode| Rule::Secret.check(owner, mode, ME);
        for mode in [0o600, 0o400, 0o700] {
            assert_eq!(check(ME, mode), Ok(()), "{mode:o}");
            assert_eq!(check(0, mode), Ok(()), "{mode:o}");
        }
        for mode in [0o640, 0o440] {
            assert_eq!(check(0, mode), Ok(()), "{mode:o}");
            assert!(check(ME, mode).is_err(), "{mode:o}");
        }
        // One bit is enough.
        for bit in [0o020, 0o010, 0o004, 0o002, 0o001] {
            assert!(check(0, 0o600 | bit).is_err(), "{bit:o}");
            assert!(check(ME, 0o600 | bit).is_err(), "{bit:o}");
        }
        assert!(check(OTHER, 0o600).unwrap_err().contains("another user"));
        // Kubernetes makes them like this unless it is told otherwise.
        let error = check(0, 0o100644).unwrap_err();
        assert!(
            error.contains("0644") && error.contains("defaultMode: 0400"),
            "{error}"
        );
        // Root is nobody special with files of others.
        assert!(Rule::Secret.check(ME, 0o600, 0).is_err());
    }

    #[test]
    fn what_we_trust_can_only_be_changed_by_us() {
        let dir = Rule::Directory { read_only: false };
        for rule in [Rule::Trusted, dir] {
            for owner in [0, ME] {
                for mode in [0o644, 0o755, 0o600, 0o444] {
                    assert_eq!(rule.check(owner, mode, ME), Ok(()), "{mode:o}");
                }
                for bit in [0o020, 0o002] {
                    let error = rule.check(owner, 0o755 | bit, ME).unwrap_err();
                    assert!(error.contains("chmod go-w"), "{error}");
                }
            }
            assert!(rule.check(OTHER, 0o600, ME).is_err());
        }
        // In one like /tmp, others can add what is missing.
        assert!(dir.check(0, 0o1777, ME).is_err());
        // A mounted secret.
        let mounted = Rule::Directory { read_only: true };
        for mode in [0o1777, 0o755, 0o500] {
            assert_eq!(mounted.check(0, mode, ME), Ok(()), "{mode:o}");
            assert!(mounted.check(OTHER, mode, ME).is_err(), "{mode:o}");
        }
        // Where it is not read-only, others could exchange its files.
        for mode in [0o777, 0o775, 0o757, 0o6777] {
            let error = mounted.check(0, mode, ME).unwrap_err();
            assert!(error.contains(&format!("{mode:04o}")), "{error}");
        }
    }

    #[test]
    fn a_directory_is_read_only_if_it_is_mounted_like_that() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_read_only(dir.path()).unwrap());
        assert!(is_read_only(&dir.path().join("missing")).is_err());
        // A mode that denies it is something else: its owner can change it.
        std::fs::set_permissions(dir.path(), Permissions::from_mode(0o500)).unwrap();
        assert!(!is_read_only(dir.path()).unwrap());

        // Not every machine has one, so there may be nothing to compare.
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        for mount in mounts.lines() {
            let (mount, kind) = mount.split_once(" - ").unwrap();
            let fields: Vec<_> = mount.split(' ').collect();
            let (path, options) = (Path::new(fields[4]), fields[5]);
            if kind.starts_with("squashfs ") && path.is_dir() {
                let read_only = options.split(',').any(|option| option == "ro");
                assert_eq!(is_read_only(path).unwrap(), read_only, "{path:?}");
            }
        }
    }

    #[test]
    fn only_proper_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        for rule in [Rule::Secret, Rule::Trusted] {
            let error = read(&path, rule).unwrap_err().to_string();
            assert!(error.contains(path.to_str().unwrap()), "{error}");
            let error = read(dir.path(), rule).unwrap_err().to_string();
            assert!(error.contains("not a file"), "{error}");
        }
        create(&path, "content").unwrap();
        assert_eq!(read(&path, Rule::Secret).unwrap(), b"content");
        assert!(check_dir(&path).is_err());
        check_dir(dir.path()).unwrap();

        // By way of a link, as in a mounted secret. What counts is where it
        // leads.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(read(&link, Rule::Secret).unwrap(), b"content");
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert!(read(&link, Rule::Secret).is_err());
        assert!(read(&link, Rule::Trusted).is_ok());
        std::fs::set_permissions(&path, Permissions::from_mode(0o664)).unwrap();
        assert!(read(&link, Rule::Trusted).is_err());

        let large = dir.path().join("large");
        create(&large, vec![0; MAX_BYTES as usize]).unwrap();
        assert!(read(&large, Rule::Trusted).is_ok());
        assert!(read_untrusted(&large).is_ok());
        let larger = dir.path().join("larger");
        let content = vec![0; MAX_BYTES as usize + 1];
        std::fs::write(&larger, &content).unwrap();
        std::fs::set_permissions(&larger, Permissions::from_mode(0o600)).unwrap();
        assert!(read(&larger, Rule::Trusted).is_err());
        assert!(read_untrusted(&larger).is_err());
        // So nobody can write one either.
        assert!(replace(&large, &content).is_err());
        assert!(read(&large, Rule::Trusted).is_ok());
    }

    /// Nobody has to write into it for this to end.
    fn make_pipe(path: &Path) {
        let name = CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: `name` ends with a zero byte.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    #[test]
    fn a_pipe_is_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pipe");
        make_pipe(&path);
        let error = read(&path, Rule::Secret).unwrap_err().to_string();
        assert!(error.contains("not a file"), "{error}");
    }

    #[test]
    fn nothing_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let is_there = |result| matches!(result, Err(Error::Exists(p)) if p == path);
        create(&path, "first").unwrap();
        assert!(is_there(create(&path, "second")));
        let new = dir.path().join("new");
        create(&new, "second").unwrap();
        assert!(is_there(publish(&new, &path)));
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        assert!(is_there(create_dir(&path)));

        // A link that leads nowhere is something as well.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();
        assert!(exists(&link).unwrap());
        assert!(create(&link, "second").is_err());
        assert!(!dir.path().join("nowhere").exists());

        let (full, other) = (dir.path().join("full"), dir.path().join("other"));
        create_dir(&full).unwrap();
        create(&full.join("file"), "first").unwrap();
        create_dir(&other).unwrap();
        assert!(matches!(publish(&other, &full), Err(Error::Exists(_))));
        assert_eq!(std::fs::read(full.join("file")).unwrap(), b"first");
    }

    #[test]
    fn one_can_be_replaced_as_a_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        replace(&path, "first").unwrap();
        // Now others can read it.
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        let mut old = File::open(&path).unwrap();
        replace(&path, "the second").unwrap();
        assert_eq!(read(&path, Rule::Secret).unwrap(), b"the second");
        let mut content = String::new();
        old.read_to_string(&mut content).unwrap();
        assert_eq!(content, "first");

        // If there is no way to do it, nothing is left behind.
        create_dir(&dir.path().join("dir")).unwrap();
        assert!(replace(&dir.path().join("dir"), "third").is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn whoever_changes_a_file_waits_for_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.json");
        let first = lock(&path).unwrap();
        let second = File::open(dir.path().join("users.lock")).unwrap();
        assert!(second.try_lock().is_err());
        // Another file has another lock.
        lock(&dir.path().join("other.json")).unwrap();
        drop(first);
        second.lock().unwrap();
        let mode = second.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, FOR_ITS_OWNER);
    }

    #[test]
    fn whoever_wants_what_another_one_has_hears_who_that_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon");
        let first = occupy(&path, "the first one").unwrap().unwrap();
        for _ in 0..2 {
            let other = occupy(&path, "somebody else").unwrap().unwrap_err();
            assert_eq!(other, "the first one");
        }
        occupy(&dir.path().join("other"), "me").unwrap().unwrap();
        drop(first);
        let next = occupy(&path, "next").unwrap().unwrap();
        assert_eq!(occupy(&path, "").unwrap().unwrap_err(), "next");
        // Its disk was full, for example.
        next.set_len(0).unwrap();
        let other = occupy(&path, "").unwrap().unwrap_err();
        assert!(other.contains("could not write"), "{other}");
        let lock = path.with_extension("lock").metadata().unwrap();
        assert_eq!(lock.permissions().mode() & 0o7777, FOR_ITS_OWNER);
    }

    #[test]
    fn several_names_are_given_together_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let names = |prefix: &str| {
            ["dir", "file", "last"].map(|name| dir.path().join(format!("{prefix}{name}")))
        };
        let (new, wanted) = (names("new-"), names(""));
        let make = || {
            create_dir(&new[0]).unwrap();
            create(&new[0].join("inside"), "new").unwrap();
            create(&new[1], "new").unwrap();
            create(&new[2], "new").unwrap();
        };
        make();
        create(&wanted[2], "old").unwrap();
        let error = publish_all(&new, &wanted).unwrap_err();
        assert!(matches!(error, Error::Exists(path) if path == wanted[2]));
        assert!(!wanted[0].exists() && !wanted[1].exists());
        assert_eq!(std::fs::read(&wanted[2]).unwrap(), b"old");

        std::fs::remove_file(&wanted[2]).unwrap();
        make();
        publish_all(&new, &wanted).unwrap();
        for path in [&wanted[0].join("inside"), &wanted[1], &wanted[2]] {
            assert_eq!(std::fs::read(path).unwrap(), b"new");
        }
    }

    #[test]
    fn a_shell_gets_the_same_path_back() {
        for (path, expected) in [
            ("/etc/netanvil/ca.crt", "/etc/netanvil/ca.crt"),
            ("certs", "certs"),
            ("my certs", "'my certs'"),
            ("~/certs", "'~/certs'"),
            ("$HOME", "'$HOME'"),
            ("it's", r"'it'\''s'"),
        ] {
            assert_eq!(quoted(Path::new(path)), expected);
        }
    }

    /// Whatever writes into a directory deletes what others have left there, but not what
    /// somebody still needs.
    #[test]
    fn nothing_is_left_over_from_a_process_that_was_killed() {
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("kept"), "").unwrap();
        let path = |name: &str| tmp.path().join(name);
        let link = path(".netanvil-new-link");
        std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
        std::fs::write(path(".another"), "").unwrap();
        let dir = unfinished_dir(tmp.path()).unwrap();
        let file = unfinished_file(&path("x"), b"half", PUBLIC).unwrap();

        type Change = fn(&Path);
        let changes: [Change; 4] = [
            |path| create(path, "").unwrap(),
            |path| replace(path, "").unwrap(),
            |path| change(&[Step::Secret(path.into(), Vec::new())]).unwrap(),
            |path| drop(unfinished_dir(above(path)).unwrap()),
        ];
        for (number, change) in changes.iter().enumerate() {
            std::fs::write(path(".netanvil-new-file"), "a key").unwrap();
            std::fs::create_dir(path(".netanvil-new-dir")).unwrap();
            std::fs::write(path(".netanvil-new-dir/ca.key"), "a key").unwrap();
            // It must not wait for the other end of that.
            make_pipe(&path(".netanvil-new-pipe"));
            change(&path(&number.to_string()));
            let left = std::fs::read_dir(tmp.path()).unwrap();
            let left: Vec<_> = left.map(|entry| entry.unwrap().path()).collect();
            let expected = [dir.path(), file.path(), &link, &path(".another")];
            let new = left
                .iter()
                .filter(|path| !expected.contains(&path.as_path()));
            // Everything else has got its name.
            let new: Vec<_> = new.map(|path| path.file_name().unwrap()).collect();
            assert!(new.iter().all(|name| name.len() == 1), "{number}: {new:?}");
            assert_eq!(left.len(), expected.len() + new.len(), "{number}: {left:?}");
        }
        assert!(elsewhere.path().join("kept").exists());
        publish(dir.path(), &path("dir")).unwrap();
        file.persist(path("x")).unwrap();
    }

    /// Each of them looks for what the others could have left.
    /// Somebody else can clean up between the moment when a file is made and the one when it
    /// belongs to its maker.
    #[test]
    fn nobody_goes_on_with_a_file_that_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("x");
        let new = File::create(&path).unwrap();
        assert!(claim(&new, &path).unwrap());
        assert!(!claim(&File::open(&path).unwrap(), &path).unwrap());
        std::fs::remove_file(&path).unwrap();
        assert!(!claim(&new, &path).unwrap());
        let another = File::create(&path).unwrap();
        assert!(!claim(&new, &path).unwrap());
        assert!(claim(&another, &path).unwrap());
    }

    #[test]
    fn many_can_write_into_a_directory_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let place = tmp.path();
        std::thread::scope(|scope| {
            for thread in 0..8 {
                scope.spawn(move || {
                    for number in 0..50 {
                        let path = place.join(format!("{thread}-{number}"));
                        replace(&path, "complete").unwrap();
                        assert_eq!(std::fs::read(&path).unwrap(), b"complete");
                        let dir = unfinished_dir(place).unwrap();
                        std::fs::write(dir.path().join("key"), "").unwrap();
                        publish(dir.path(), &path.with_extension("dir")).unwrap();
                    }
                });
            }
        });
        assert_eq!(std::fs::read_dir(place).unwrap().count(), 2 * 8 * 50);
    }

    #[test]
    fn a_change_begins_when_all_of_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["public", "secret", "from", "to"] {
            create(&path(name), format!("old {name}")).unwrap();
        }
        let steps = |last: usize| {
            [
                Step::Public(path("public"), b"new public".into()),
                Step::Rename {
                    from: path("from"),
                    to: path("to"),
                },
                Step::Secret(path("secret"), vec![b'x'; last]),
            ]
        };
        let read = |name: &str| std::fs::read_to_string(path(name)).unwrap();
        change(&steps(MAX_BYTES as usize + 1)).unwrap_err();
        for name in ["public", "secret", "from", "to"] {
            assert_eq!(read(name), format!("old {name}"));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);

        change(&steps(1)).unwrap();
        let found = ["public", "secret", "to"].map(read);
        assert_eq!(found, ["new public", "x", "old from"]);
        assert!(!path("from").exists());
        let mode = |name| path(name).metadata().unwrap().mode() & 0o7777;
        assert_eq!((mode("public"), mode("secret")), (PUBLIC, FOR_ITS_OWNER));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    /// Only root can give a key to a group.
    #[test]
    fn a_key_is_for_the_same_group_as_the_last_one() {
        let dir = tempfile::tempdir().unwrap();
        let [old, new] = ["old", "new"].map(|name| dir.path().join(name));
        create(&old, "old").unwrap();
        let is_root = old.metadata().unwrap().uid() == 0;
        let group = is_root.then_some(12345);
        std::os::unix::fs::chown(&old, None, group).unwrap();
        for (mode, for_the_group) in [
            (0o640, true),
            (0o440, true),
            (0o600, false),
            (0o400, false),
            // Others could read these.
            (0o644, false),
            (0o660, false),
        ] {
            std::fs::set_permissions(&old, Permissions::from_mode(mode)).unwrap();
            create_key_like(&old, &new, "new").unwrap();
            let found = new.metadata().unwrap();
            let expected = match for_the_group && is_root {
                true => (mode, 12345),
                false => (FOR_ITS_OWNER, found.gid()),
            };
            assert_eq!((found.mode() & 0o7777, found.gid()), expected, "{mode:o}");
            assert_eq!(found.gid() == 12345, for_the_group && is_root, "{mode:o}");
            assert_eq!(read(&new, Rule::Secret).unwrap(), b"new");
            std::fs::remove_file(&new).unwrap();
        }
    }

    #[test]
    fn a_failure_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        create(&dir.path().join("file"), "first").unwrap();
        create(&dir.path().join("file"), "second").unwrap_err();
        create(&dir.path().join("missing/file"), "second").unwrap_err();
        drop(unfinished_dir(dir.path()).unwrap());
        let names = std::fs::read_dir(dir.path()).unwrap();
        let names: Vec<_> = names.map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, ["file"]);
    }
}
