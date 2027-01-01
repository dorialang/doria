//! Results of one build that a later build can use.
//!
//! A result is saved under the [`key::Key`] of everything it was made from,
//! so a later build either finds exactly the result it would produce or
//! produces it again. Nothing decides whether a saved result is still valid.
//!
//! The project keeps its results beside its build. What is made from
//! downloaded packages alone is the same in every project that uses them, and
//! has a folder that all of them share, with a file for each package. A
//! [`Home`] says where a result belongs.

pub(crate) mod declarations;
mod file;
pub(crate) mod identity;
pub(crate) mod key;
#[cfg(test)]
pub(crate) mod uncovered;

use std::collections::BTreeSet;
use std::hash::Hasher as _;
use std::path::PathBuf;

use serde::{de::DeserializeOwned, Serialize};
use siphasher::sip128::{Hasher128, SipHasher13};

use crate::collections::HashMap;
use crate::mir;
use crate::names::PackageIdentity;
use crate::source::SourceId;
use file::SavedFile;
use key::Key;

/// Where a build keeps its results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedResultsFolders {
    /// For this program alone.
    pub project: PathBuf,
    /// For every program of the user.
    pub packages: Option<PackageResults>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageResults {
    pub folder: PathBuf,
    /// The names of the packages that no edit changes.
    pub downloaded: BTreeSet<String>,
}

/// Where a result belongs. What is made from several parts belongs where the
/// greatest of their homes is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Home {
    /// It is made from nothing that a source declares.
    #[default]
    Anywhere,
    /// The downloaded package with this place among them.
    Package(usize),
    Project,
}

/// The homes of the sources of a program.
#[derive(Default)]
pub(crate) struct Homes(HashMap<SourceId, Home>);

impl Homes {
    fn new(program: &mir::Program, downloaded: &[String]) -> Self {
        let home = |package: &PackageIdentity| match package {
            PackageIdentity::CompilerKnown => Home::Anywhere,
            PackageIdentity::Named(name) => downloaded
                .binary_search(name)
                .map_or(Home::Project, Home::Package),
            PackageIdentity::Standalone | PackageIdentity::SyntheticTooling(_) => Home::Project,
        };
        let sources = program.sources.iter();
        Self(
            sources
                .map(|source| (source.id, home(&source.package)))
                .collect(),
        )
    }

    /// Where something belongs that names these sources.
    fn of(&self, sources: &[u32]) -> Home {
        (sources.iter())
            .filter_map(|source| self.0.get(&SourceId(*source)).copied())
            .max()
            .unwrap_or_default()
    }
}

/// The saved results of one kind of work.
pub(crate) struct SavedResults {
    project: SavedFile,
    /// By their names, in order.
    packages: Vec<(String, SavedFile)>,
}

impl SavedResults {
    /// The results in `folders` of the work `name` in `context`, which is
    /// everything all of them depend on.
    pub(crate) fn open(folders: &SavedResultsFolders, name: &str, context: &[u8]) -> Self {
        let name = format!("{name}-{:016x}.saved", digest(context).0[0]);
        let packages = folders.packages.iter().flat_map(|packages| {
            let folder = &packages.folder;
            (packages.downloaded.iter()).map(move |package| (package.clone(), folder))
        });
        Self {
            project: SavedFile::of_project(folders.project.join(&name)),
            packages: packages
                .map(|(package, folder)| {
                    // No package has a dot in its name.
                    let file = format!("{}-{name}", package.replace('/', "."));
                    (package, SavedFile::of_package(folder.join(file)))
                })
                .collect(),
        }
    }

    pub(crate) fn homes(&self, program: &mir::Program) -> Homes {
        let downloaded = (self.packages.iter()).map(|(name, _)| name.clone());
        Homes::new(program, &downloaded.collect::<Vec<_>>())
    }

    fn file(&self, home: Home) -> &SavedFile {
        match home {
            Home::Package(place) => &self.packages[place].1,
            Home::Anywhere | Home::Project => &self.project,
        }
    }

    pub(crate) fn find<T: DeserializeOwned>(&self, home: Home, key: Key) -> Option<T> {
        self.file(home).find(key)
    }

    pub(crate) fn save(&self, home: Home, key: Key, value: &impl Serialize) {
        self.file(home).save(key, value);
    }

    /// Writes the results. Without them the next build only takes longer, so
    /// a disk that refuses them is no error.
    pub(crate) fn finish(self) {
        self.project.finish();
        for (_, file) in self.packages {
            file.finish();
        }
    }
}

/// The project's results in `project`, and nothing shared.
#[cfg(all(test, feature = "llvm-backend"))]
pub(crate) fn folder(project: PathBuf) -> SavedResultsFolders {
    SavedResultsFolders {
        project,
        packages: None,
    }
}

pub(crate) fn digest(bytes: &[u8]) -> Key {
    let mut hasher = SipHasher13::new();
    hasher.write(bytes);
    hasher.finish128().into()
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
