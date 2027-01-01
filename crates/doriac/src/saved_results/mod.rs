//! Results of one build that the next build of the same program can use.
//!
//! A result is saved under the [`key::Key`] of everything it was made from,
//! so a later build either finds exactly the result it would produce or
//! produces it again. Nothing decides whether a saved result is still valid.
//!
//! Each build writes the results it used to one file, complete, under a
//! temporary name that then replaces the previous file. Results that no
//! function has any more therefore leave with the next build, and a build
//! that stops halfway leaves the previous file. A file that is damaged, or
//! that another build is writing, only costs the work it would have saved.

pub(crate) mod declarations;
pub(crate) mod identity;
pub(crate) mod key;
#[cfg(test)]
pub(crate) mod uncovered;

use std::hash::Hasher as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{de::DeserializeOwned, Serialize};
use siphasher::sip128::{Hasher128, SipHasher13};

use crate::collections::HashMap;
use key::Key;

const MAGIC: &[u8; 16] = b"doria results 1\n";

/// Where each result stands in the file, and the digest of its bytes.
type Index = Vec<(Key, u32, Key)>;

/// The saved results of one kind of work.
pub(crate) struct SavedResults {
    path: PathBuf,
    previous: Vec<u8>,
    index: HashMap<Key, (std::ops::Range<usize>, Key)>,
    used: Mutex<Used>,
}

#[derive(Default)]
struct Used {
    /// Results this build made.
    made: Vec<(Key, Vec<u8>)>,
    /// Results it took from the file.
    taken: Vec<Key>,
}

impl SavedResults {
    /// The results in `directory` of the work `name` in `context`, which is
    /// everything all of them depend on.
    pub(crate) fn open(directory: &Path, name: &str, context: &[u8]) -> Self {
        let path = directory.join(format!("{name}-{:016x}.saved", digest(context).0[0]));
        let previous = std::fs::read(&path).unwrap_or_default();
        let index = read_index(&previous).unwrap_or_default();
        Self {
            path,
            previous,
            index,
            used: Mutex::default(),
        }
    }

    pub(crate) fn find<T: DeserializeOwned>(&self, key: Key) -> Option<T> {
        let (range, checksum) = self.index.get(&key)?;
        let bytes = &self.previous[range.clone()];
        if digest(bytes) != *checksum {
            return None;
        }
        let value = postcard::from_bytes(bytes).ok()?;
        self.used.lock().ok()?.taken.push(key);
        Some(value)
    }

    pub(crate) fn save(&self, key: Key, value: &impl Serialize) {
        let (Ok(bytes), Ok(mut used)) = (postcard::to_allocvec(value), self.used.lock()) else {
            return;
        };
        used.made.push((key, bytes));
    }

    /// Replaces the file by the results this build used. Without them the
    /// next build only takes longer, so a disk that refuses them is no error.
    pub(crate) fn finish(self) {
        let Ok(mut used) = self.used.into_inner() else {
            return;
        };
        used.taken.sort_unstable();
        used.taken.dedup();
        if used.made.is_empty() && used.taken.len() == self.index.len() {
            return;
        }
        let mut index = Index::new();
        let mut contents = Vec::new();
        let made = used.made.iter().map(|(key, bytes)| (*key, &bytes[..]));
        let taken =
            (used.taken.iter()).map(|key| (*key, &self.previous[self.index[key].0.clone()]));
        for (key, bytes) in made.chain(taken) {
            index.push((key, bytes.len() as u32, digest(bytes)));
            contents.extend_from_slice(bytes);
        }
        let _ = write(&self.path, &index, &contents);
    }
}

pub(crate) fn digest(bytes: &[u8]) -> Key {
    let mut hasher = SipHasher13::new();
    hasher.write(bytes);
    hasher.finish128().into()
}

fn read_index(file: &[u8]) -> Option<HashMap<Key, (std::ops::Range<usize>, Key)>> {
    let rest = file.strip_prefix(MAGIC)?;
    let (index, contents) = postcard::take_from_bytes::<Index>(rest).ok()?;
    let mut start = file.len() - contents.len();
    let mut found = HashMap::default();
    for (key, length, checksum) in index {
        let end = start.checked_add(length as usize)?;
        if end > file.len() {
            return None;
        }
        found.insert(key, (start..end, checksum));
        start = end;
    }
    Some(found)
}

fn write(path: &Path, index: &Index, contents: &[u8]) -> std::io::Result<()> {
    let directory = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(directory)?;
    let mut file = MAGIC.to_vec();
    file.extend(postcard::to_allocvec(index).map_err(std::io::Error::other)?);
    file.extend_from_slice(contents);
    let temporary = path.with_extension(format!("{}.part", std::process::id()));
    std::fs::write(&temporary, file)
        .and_then(|()| std::fs::rename(&temporary, path))
        .inspect_err(|_| drop(std::fs::remove_file(&temporary)))
}

/// Identifies the program that runs, which decides every result it saves.
/// Installing another build changes the times the system keeps for its file,
/// also when both builds have the same version and size.
pub(crate) fn compiler_identity() -> Option<Vec<u8>> {
    let file = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
    let mut identity = crate::BUILD_COMMIT.as_bytes().to_vec();
    let mut add = |value: i128| identity.extend_from_slice(&value.to_le_bytes());
    add(file.len().into());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        add(file.ino().into());
        add(file.mtime().into());
        add(file.mtime_nsec().into());
        add(file.ctime().into());
        add(file.ctime_nsec().into());
    }
    #[cfg(not(unix))]
    for time in [file.modified().ok()?, file.created().ok()?] {
        add(time.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos() as i128);
    }
    Some(identity)
}
