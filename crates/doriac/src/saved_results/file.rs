//! A file of saved results.
//!
//! Each build that has something new writes the file complete, under a
//! temporary name that then replaces the previous file. A build that stops
//! halfway therefore leaves the previous file. A file that is damaged, or that
//! another build is writing, only costs the work it would have saved.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde::{de::DeserializeOwned, Serialize};

use super::digest;
use super::key::Key;
use crate::collections::HashMap;

const MAGIC: &[u8; 16] = b"doria results 2\n";

/// How many days a package's results stay that no build uses.
const KEPT_DAYS: u32 = 14;

/// After how many days a use of a result is written down again.
const NOTED_DAYS: u32 = 2;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Where each result stands in the file, the digest of its bytes, and the day
/// of its last use.
type Index = Vec<(Key, u32, Key, u32)>;

struct Place {
    range: Range<usize>,
    checksum: Key,
    used: u32,
}

/// What a file holds.
#[derive(Default)]
struct Contents {
    bytes: Vec<u8>,
    index: HashMap<Key, Place>,
}

#[derive(Default)]
struct Used {
    /// Results this build made.
    made: Vec<(Key, Vec<u8>)>,
    /// Results it took from the file.
    taken: Vec<Key>,
}

pub(super) struct SavedFile {
    path: PathBuf,
    previous: Contents,
    used: Mutex<Used>,
    /// Whether other programs use the file too.
    shared: bool,
}

impl SavedFile {
    /// A file that keeps the results of the last build and no others.
    /// Results that no function has any more leave it with the next build.
    pub(super) fn of_project(path: PathBuf) -> Self {
        Self::open(path, false)
    }

    /// A file that keeps the results of every build that used the package in
    /// the last days.
    pub(super) fn of_package(path: PathBuf) -> Self {
        Self::open(path, true)
    }

    fn open(path: PathBuf, shared: bool) -> Self {
        Self {
            previous: Contents::read(&path),
            path,
            used: Mutex::default(),
            shared,
        }
    }

    pub(super) fn find<T: DeserializeOwned>(&self, key: Key) -> Option<T> {
        let place = self.previous.index.get(&key)?;
        let bytes = &self.previous.bytes[place.range.clone()];
        if digest(bytes) != place.checksum {
            return None;
        }
        let value = postcard::from_bytes(bytes).ok()?;
        self.used.lock().ok()?.taken.push(key);
        Some(value)
    }

    pub(super) fn save(&self, key: Key, value: &impl Serialize) {
        let (Ok(bytes), Ok(mut used)) = (postcard::to_allocvec(value), self.used.lock()) else {
            return;
        };
        used.made.push((key, bytes));
    }

    pub(super) fn finish(self) {
        let Ok(mut used) = self.used.into_inner() else {
            return;
        };
        used.taken.sort_unstable();
        used.taken.dedup();
        if self.shared {
            add(&self.path, &self.previous, &used, today());
        } else if !used.made.is_empty() || used.taken.len() != self.previous.index.len() {
            replace(&self.path, &self.previous, &used);
        }
    }
}

/// Replaces the file by the results in `used`.
fn replace(path: &Path, previous: &Contents, used: &Used) {
    let made = used.made.iter().map(|(key, bytes)| (*key, &bytes[..], 0));
    let taken = (used.taken.iter()).map(|key| (*key, previous.of(key), 0));
    let _ = write(path, made.chain(taken));
}

/// Adds the results in `used` to the file, writes down that they were used
/// `today`, and leaves out what no build used for long.
fn add(path: &Path, previous: &Contents, used: &Used, today: u32) {
    let age = |place: &Place| today.saturating_sub(place.used);
    let noted = (used.taken.iter()).all(|key| age(&previous.index[key]) < NOTED_DAYS);
    if used.made.is_empty() && noted {
        return;
    }
    // Another program may have added results since this build began.
    let current = Contents::read(path);
    let mut added = crate::collections::HashSet::default();
    let made = (used.made.iter())
        .filter(|(key, _)| !current.index.contains_key(key) && added.insert(*key))
        .map(|(key, bytes)| (*key, &bytes[..], today));
    let mut kept = (current.index.iter())
        .filter_map(|(key, place)| {
            let used = used.taken.binary_search(key).is_ok();
            let day = if used { today } else { place.used };
            (used || age(place) <= KEPT_DAYS).then(|| (*key, current.of(key), day))
        })
        .collect::<Vec<_>>();
    kept.sort_unstable_by_key(|(key, ..)| *key);
    let _ = write(path, made.chain(kept));
}

/// Removes the files in `folder` that no build has written for long: those of
/// packages that no project has any more, and those of other compilers.
fn remove_unused(folder: &Path) -> std::io::Result<()> {
    for file in std::fs::read_dir(folder)? {
        let file = file?;
        let path = file.path();
        let age = (file.metadata()?.modified()?.elapsed()).unwrap_or_default();
        if holds_results(&path) && age > DAY * (KEPT_DAYS + NOTED_DAYS) {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

/// Whether the name of a file is one that [`super::SavedResults`] gives.
fn holds_results(path: &Path) -> bool {
    let extension = path.extension().and_then(|extension| extension.to_str());
    let name = path.file_name().and_then(|name| name.to_str());
    let context = name.and_then(|name| name.rsplit_once('-')?.1.split_once('.'));
    matches!(extension, Some("saved" | "part"))
        && context.is_some_and(|(context, _)| {
            context.len() == 16 && context.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

fn today() -> u32 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    (now.unwrap_or_default().as_secs() / DAY.as_secs()) as u32
}

impl Contents {
    fn read(path: &Path) -> Self {
        let bytes = std::fs::read(path).unwrap_or_default();
        match read_index(&bytes) {
            Some(index) => Self { bytes, index },
            None => Self::default(),
        }
    }

    fn of(&self, key: &Key) -> &[u8] {
        &self.bytes[self.index[key].range.clone()]
    }
}

fn read_index(file: &[u8]) -> Option<HashMap<Key, Place>> {
    let rest = file.strip_prefix(MAGIC)?;
    let (index, contents) = postcard::take_from_bytes::<Index>(rest).ok()?;
    let mut start = file.len() - contents.len();
    let mut found = HashMap::default();
    for (key, length, checksum, used) in index {
        let end = start.checked_add(length as usize)?;
        if end > file.len() {
            return None;
        }
        let range = start..end;
        found.insert(
            key,
            Place {
                range,
                checksum,
                used,
            },
        );
        start = end;
    }
    Some(found)
}

fn write<'a>(
    path: &Path,
    results: impl Iterator<Item = (Key, &'a [u8], u32)>,
) -> std::io::Result<()> {
    let mut index = Index::new();
    let mut contents = Vec::new();
    for (key, bytes, used) in results {
        index.push((key, bytes.len() as u32, digest(bytes), used));
        contents.extend_from_slice(bytes);
    }
    let mut file = MAGIC.to_vec();
    file.extend(postcard::to_allocvec(&index).map_err(std::io::Error::other)?);
    file.extend_from_slice(&contents);
    let folder = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(folder)?;
    let temporary = path.with_extension(format!("{}.part", std::process::id()));
    std::fs::write(&temporary, file)
        .and_then(|()| std::fs::rename(&temporary, path))
        .inspect_err(|_| drop(std::fs::remove_file(&temporary)))?;
    remove_unused(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: Key = Key([1, 0]);
    const TWO: Key = Key([2, 0]);

    fn held(path: &Path) -> Vec<(u64, String, u32)> {
        let contents = Contents::read(path);
        let mut held = (contents.index.iter())
            .map(|(key, place)| {
                let value = postcard::from_bytes(contents.of(key)).unwrap();
                (key.0[0], value, place.used)
            })
            .collect::<Vec<_>>();
        held.sort();
        held
    }

    fn made(key: Key, value: &str) -> Used {
        Used {
            made: vec![(key, postcard::to_allocvec(value).unwrap())],
            taken: Vec::new(),
        }
    }

    fn taken(key: Key) -> Used {
        Used {
            made: Vec::new(),
            taken: vec![key],
        }
    }

    #[test]
    fn a_package_keeps_what_any_program_used_lately() {
        let folder = std::env::temp_dir().join(format!("doriac-packages-{}", std::process::id()));
        let path = folder.join("acme.shapes-functions-0.saved");
        // Two programs that began when the file was not there.
        add(&path, &Contents::default(), &made(ONE, "one"), 100);
        add(&path, &Contents::default(), &made(TWO, "two"), 100);
        let both = [(1, "one".to_string(), 100), (2, "two".to_string(), 100)];
        assert_eq!(held(&path), both);
        // A use is not written down again every day.
        add(&path, &Contents::read(&path), &taken(ONE), 101);
        assert_eq!(held(&path), both);
        add(&path, &Contents::read(&path), &taken(ONE), 102);
        assert_eq!(held(&path)[0], (1, "one".to_string(), 102));
        // The other one leaves when nothing has used it for long.
        add(&path, &Contents::read(&path), &taken(ONE), 114);
        assert_eq!(held(&path).len(), 2);
        add(&path, &Contents::read(&path), &taken(ONE), 116);
        assert_eq!(held(&path), [(1, "one".to_string(), 116)]);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn files_that_no_build_writes_any_more_leave_the_folder() {
        let folder = std::env::temp_dir().join(format!("doriac-unused-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let long_ago = SystemTime::now() - DAY * 30;
        for name in [
            "functions-0123456789abcdef.saved",
            "acme.shapes-functions-0123456789abcdef.7.part",
            "mine.saved",
            "my-own.saved",
        ] {
            let file = std::fs::File::create(folder.join(name)).unwrap();
            file.set_modified(long_ago).unwrap();
        }
        let new = "functions-fedcba9876543210.saved";
        write(&folder.join(new), std::iter::empty()).unwrap();
        let mut left = (std::fs::read_dir(&folder).unwrap())
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        left.sort();
        assert_eq!(left, [new, "mine.saved", "my-own.saved"]);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
