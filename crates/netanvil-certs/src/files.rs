//! Reading and writing the files that decide who can do what.
//!
//! A file is there completely or not at all, and only [`replace`] touches one that
//! exists. What others could have read or changed is not used.

use std::ffi::CString;
use std::fs::{DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::Error;

/// None of these files is nearly as large.
const MAX_BYTES: u64 = 1024 * 1024;

const FOR_ITS_OWNER: u32 = 0o600;
/// Others can read it.
const PUBLIC: u32 = 0o644;
const DIR_FOR_ITS_OWNER: u32 = 0o700;

/// Begins the names of what is not complete yet.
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
pub fn read(path: &Path, rule: Rule) -> Result<Vec<u8>, Error> {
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

/// The same for several files that are no secrets, one after the other. The first one
/// is only replaced when all are written. Others can read them: a service can get its
/// key by way of a group, and needs its certificate as well.
pub(crate) fn replace_public(files: &[(PathBuf, Vec<u8>)]) -> Result<(), Error> {
    let written = files
        .iter()
        .map(|(path, content)| Ok((path, unfinished_file(path, content, PUBLIC)?)));
    for (path, file) in written.collect::<Result<Vec<_>, Error>>()? {
        file.persist(path).map_err(|e| Error::io(path)(e.error))?;
        sync_dir(above(path))?;
    }
    Ok(())
}

/// Wait until nobody else changes a file, and let others wait until the result is
/// dropped. Without this, one of two changes at the same time would be lost.
pub fn lock(path: &Path) -> Result<File, Error> {
    // Not the file itself, as `replace` puts another one in its place. It stays,
    // because others may already wait for it.
    let path = path.with_extension("lock");
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(FOR_ITS_OWNER)
        .open(&path)
        .map_err(Error::io(&path))?;
    lock.lock().map_err(Error::io(&path))?;
    Ok(lock)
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
    let mut file = tempfile::Builder::new()
        .prefix(UNFINISHED)
        .tempfile_in(above(path))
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
pub(crate) fn create_dir_all(path: &Path) -> Result<(), Error> {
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
pub(crate) fn unfinished_dir(place: &Path) -> Result<tempfile::TempDir, Error> {
    let error = Error::io(place);
    let dir = tempfile::Builder::new()
        .prefix(UNFINISHED)
        .tempdir_in(place)
        .map_err(&error)?;
    only_for_its_owner(dir.path()).map_err(&error)?;
    Ok(dir)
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

/// The directory in which something is.
pub fn above(path: &Path) -> &Path {
    match path.parent() {
        Some(above) if !above.as_os_str().is_empty() => above,
        _ => Path::new("."),
    }
}

impl Error {
    pub(crate) fn io(path: &Path) -> impl Fn(io::Error) -> Self + use<'_> {
        move |source| match source.kind() {
            io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty => {
                Self::Exists(path.into())
            }
            _ => Self::Io {
                path: path.into(),
                source,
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
    #[test]
    fn a_pipe_is_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pipe");
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: `name` ends with a zero byte.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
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
