//! The size and SHA-256 of runtime files on disk, hashed once per process
//! while a file stays unchanged.
//!
//! Every native compile checks its runtime archive against the digest its
//! sidecar records. The debug archive is about 30 MB, and the compiler's own
//! SHA-256 takes over a second for it in a debug build, so a process that
//! compiles many programs (the compiler's tests, a long-lived tool) would
//! spend most of each compile rehashing a file that has not changed.
//!
//! A digest is remembered with the file's stamp: the volume and file
//! identity, size, modification time and change time (on Unix the device,
//! inode, `mtime` and `ctime`; on Windows the volume serial number, the
//! 128-bit file ID, `LastWriteTime` and `ChangeTime`). Writing a file's
//! contents or replacing it changes the stamp, so a file whose stamp still
//! matches holds the bytes that were hashed. Unix gives programs no way to
//! set a change time. Windows does (`SetFileInformationByHandle`), so there a
//! program that rewrites an archive and then restores both of its times on
//! purpose would pass; nothing that writes runtime archives does so. Two
//! cases keep the stamp true:
//!
//! - The stamp is taken before and after the bytes are read. A file that
//!   changed while it was read is not remembered.
//! - A file system records times at a granularity as coarse as two seconds.
//!   A file changed within that window of being read could change again
//!   without changing its stamp, so its digest is not remembered either; it
//!   is hashed every time until it settles.
//!
//! A file system that records no file identity or change time gives no
//! stamp, and its files are hashed each time they are checked.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use crate::runtime_digest::sha256_hex;

/// The size and SHA-256 of a file's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileDigest {
    pub(super) bytes: u64,
    pub(super) sha256: String,
}

impl FileDigest {
    pub(super) fn of(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        }
    }
}

static DIGESTS: Mutex<DigestCache> = Mutex::new(DigestCache::new());

/// The digest of the file at `path` as it is on disk now. A file unchanged
/// since this process last hashed it is not read again.
pub(super) fn digest(path: &Path) -> io::Result<FileDigest> {
    lock().digest(path, SystemTime::now())
}

/// The bytes of the file at `path` and their digest. The bytes are always
/// read; a file unchanged since this process last hashed it is not hashed
/// again.
pub(super) fn read(path: &Path) -> io::Result<(Vec<u8>, FileDigest)> {
    lock().read(path, SystemTime::now())
}

/// One lock for every file, held while a file is hashed, so callers that
/// check the same file at once wait for one hash rather than each making
/// their own.
fn lock() -> std::sync::MutexGuard<'static, DigestCache> {
    // Each entry is inserted or removed in one step, so a panic while the
    // lock was held cannot have left a half-written entry.
    DIGESTS.lock().unwrap_or_else(PoisonError::into_inner)
}

struct DigestCache {
    files: BTreeMap<PathBuf, (stamp::FileStamp, FileDigest)>,
}

impl DigestCache {
    const fn new() -> Self {
        Self {
            files: BTreeMap::new(),
        }
    }

    /// `now` is the time the check starts, before the file is read.
    fn digest(&mut self, path: &Path, now: SystemTime) -> io::Result<FileDigest> {
        if let Some(digest) = self.remembered(path, stamp::of(path)?.as_ref()) {
            return Ok(digest.clone());
        }
        self.read(path, now).map(|(_, digest)| digest)
    }

    fn read(&mut self, path: &Path, now: SystemTime) -> io::Result<(Vec<u8>, FileDigest)> {
        let before = stamp::of(path)?;
        let bytes = fs::read(path)?;
        let after = stamp::of(path)?;
        let unchanged = before.filter(|before| after.as_ref() == Some(before));
        if let Some(digest) = self.remembered(path, unchanged.as_ref()) {
            let digest = digest.clone();
            return Ok((bytes, digest));
        }
        let digest = FileDigest::of(&bytes);
        match unchanged.filter(|stamp| stamp.settled_before(now)) {
            Some(stamp) => {
                self.files
                    .insert(path.to_path_buf(), (stamp, digest.clone()));
            }
            None => {
                self.files.remove(path);
            }
        }
        Ok((bytes, digest))
    }

    fn remembered(&self, path: &Path, stamp: Option<&stamp::FileStamp>) -> Option<&FileDigest> {
        let stamp = stamp?;
        self.files
            .get(path)
            .filter(|(remembered, _)| remembered == stamp)
            .map(|(_, digest)| digest)
    }
}

/// The coarsest granularity a file system records times at: FAT's two
/// seconds.
#[cfg(any(unix, windows))]
const COARSEST_TIME_GRANULARITY: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(unix)]
mod stamp {
    use std::fs;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::COARSEST_TIME_GRANULARITY;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct FileStamp {
        device: u64,
        inode: u64,
        bytes: u64,
        modified: (i64, i64),
        changed: (i64, i64),
    }

    /// The stamp of the file at `path` as it is on disk now.
    pub(super) fn of(path: &Path) -> io::Result<Option<FileStamp>> {
        let metadata = fs::metadata(path)?;
        Ok(Some(FileStamp {
            device: metadata.dev(),
            inode: metadata.ino(),
            bytes: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }))
    }

    impl FileStamp {
        /// Whether the file last changed long enough before `now` that a
        /// later change records a different change time.
        pub(super) fn settled_before(&self, now: SystemTime) -> bool {
            let (seconds, nanoseconds) = self.changed;
            let (Ok(seconds), Ok(nanoseconds)) =
                (u64::try_from(seconds), u32::try_from(nanoseconds))
            else {
                return false;
            };
            UNIX_EPOCH
                .checked_add(Duration::new(seconds, nanoseconds))
                .and_then(|changed| changed.checked_add(COARSEST_TIME_GRANULARITY))
                .is_some_and(|settled| settled < now)
        }
    }
}

#[cfg(windows)]
mod stamp {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::COARSEST_TIME_GRANULARITY;

    /// `FILE_BASIC_INFO`. Times count 100-nanosecond intervals since
    /// 1601-01-01 UTC.
    #[repr(C)]
    #[derive(Default)]
    struct FileBasicInfo {
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        file_attributes: u32,
    }

    /// `FILE_ID_INFO`.
    #[repr(C)]
    #[derive(Default)]
    struct FileIdInfo {
        volume_serial_number: u64,
        file_id: [u8; 16],
    }

    /// The `FILE_INFO_BY_HANDLE_CLASS` values this module reads.
    const FILE_BASIC_INFO_CLASS: i32 = 0;
    const FILE_ID_INFO_CLASS: i32 = 18;

    /// 100-nanosecond intervals from 1601-01-01 to 1970-01-01.
    const INTERVALS_BEFORE_UNIX_EPOCH: i64 = 116_444_736_000_000_000;
    const INTERVALS_PER_SECOND: u64 = 10_000_000;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            class: i32,
            information: *mut c_void,
            size: u32,
        ) -> i32;
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct FileStamp {
        volume: u64,
        file_id: [u8; 16],
        bytes: u64,
        modified: i64,
        changed: i64,
    }

    /// The stamp of the file at `path` as it is on disk now, or `None` when
    /// its file system reports no file identity or change time.
    pub(super) fn of(path: &Path) -> io::Result<Option<FileStamp>> {
        let file = File::open(path)?;
        let bytes = file.metadata()?.len();
        let (Some(basic), Some(identity)) = (
            information::<FileBasicInfo>(&file, FILE_BASIC_INFO_CLASS),
            information::<FileIdInfo>(&file, FILE_ID_INFO_CLASS),
        ) else {
            return Ok(None);
        };
        if basic.change_time == 0 {
            return Ok(None);
        }
        Ok(Some(FileStamp {
            volume: identity.volume_serial_number,
            file_id: identity.file_id,
            bytes,
            modified: basic.last_write_time,
            changed: basic.change_time,
        }))
    }

    /// One information class of an open file, or `None` when its file
    /// system does not report it.
    fn information<T: Default>(file: &File, class: i32) -> Option<T> {
        let mut information = T::default();
        let size = u32::try_from(size_of::<T>()).ok()?;
        // SAFETY: the handle is open for the whole call, and `information`
        // is a writable `T` of `size` bytes, the structure `class` names.
        let succeeded = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                class,
                (&raw mut information).cast(),
                size,
            )
        };
        (succeeded != 0).then_some(information)
    }

    impl FileStamp {
        /// Whether the file last changed long enough before `now` that a
        /// later change records a different change time.
        pub(super) fn settled_before(&self, now: SystemTime) -> bool {
            let Some(Ok(intervals)) = self
                .changed
                .checked_sub(INTERVALS_BEFORE_UNIX_EPOCH)
                .map(u64::try_from)
            else {
                return false;
            };
            let changed = Duration::from_secs(intervals / INTERVALS_PER_SECOND)
                + Duration::from_nanos((intervals % INTERVALS_PER_SECOND) * 100);
            UNIX_EPOCH
                .checked_add(changed)
                .and_then(|changed| changed.checked_add(COARSEST_TIME_GRANULARITY))
                .is_some_and(|settled| settled < now)
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod stamp {
    use std::io;
    use std::path::Path;
    use std::time::SystemTime;

    /// No stamp proves a file unchanged here, so none is ever made.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum FileStamp {}

    pub(super) fn of(_path: &Path) -> io::Result<Option<FileStamp>> {
        Ok(None)
    }

    impl FileStamp {
        pub(super) fn settled_before(&self, _now: SystemTime) -> bool {
            match *self {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_directory(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "doria-file-digest-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    /// A time far enough ahead that every file written now has settled.
    fn later() -> SystemTime {
        SystemTime::now() + Duration::from_secs(3600)
    }

    #[test]
    fn a_settled_file_is_remembered_with_its_digest() {
        let directory = temp_directory("settled");
        let path = directory.join("runtime.a");
        fs::write(&path, b"runtime bytes").unwrap();
        let mut cache = DigestCache::new();

        let digest = cache.digest(&path, later()).unwrap();
        assert_eq!(digest, FileDigest::of(b"runtime bytes"));
        let stamp = stamp::of(&path).unwrap();
        assert_eq!(cache.remembered(&path, stamp.as_ref()), Some(&digest));
        assert_eq!(cache.digest(&path, later()).unwrap(), digest);
        let (bytes, read) = cache.read(&path, later()).unwrap();
        assert_eq!((bytes.as_slice(), read), (&b"runtime bytes"[..], digest));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_file_changed_just_before_it_is_read_is_not_remembered() {
        let directory = temp_directory("unsettled");
        let path = directory.join("runtime.a");
        fs::write(&path, b"runtime bytes").unwrap();
        let mut cache = DigestCache::new();

        let digest = cache.digest(&path, SystemTime::now()).unwrap();
        assert_eq!(digest, FileDigest::of(b"runtime bytes"));
        assert!(cache.files.is_empty());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_rewritten_file_is_hashed_again() {
        let directory = temp_directory("rewritten");
        let path = directory.join("runtime.a");
        fs::write(&path, b"runtime bytes").unwrap();
        let mut cache = DigestCache::new();
        cache.digest(&path, later()).unwrap();

        fs::write(&path, b"other runtime bytes").unwrap();
        assert_eq!(
            cache.digest(&path, later()).unwrap(),
            FileDigest::of(b"other runtime bytes")
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_replaced_file_of_the_same_size_is_hashed_again() {
        let directory = temp_directory("replaced");
        let path = directory.join("runtime.a");
        fs::write(&path, b"runtime bytes").unwrap();
        let mut cache = DigestCache::new();
        cache.digest(&path, later()).unwrap();

        let replacement = directory.join("replacement.a");
        fs::write(&replacement, b"RUNTIME BYTES").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(
            cache.digest(&path, later()).unwrap(),
            FileDigest::of(b"RUNTIME BYTES")
        );
        assert_eq!(
            cache.read(&path, later()).unwrap(),
            (b"RUNTIME BYTES".to_vec(), FileDigest::of(b"RUNTIME BYTES"))
        );
        fs::remove_dir_all(directory).unwrap();
    }
}
