//! Retained no-follow directory handles keep private publication inside Git admin.

use anyhow::{Context, Result, ensure};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use std::{
    ffi::OsString,
    io::Read,
    path::{Component, Path},
    sync::Arc,
};

#[derive(Clone)]
pub(crate) struct Directory(Vec<Arc<Dir>>);
pub(super) const MAX_PRIVATE_BYTES: usize = 2 * 1024 * 1024;

impl Directory {
    pub fn open(path: &Path) -> Result<Self> {
        let absolute = std::path::absolute(path)?;
        let mut anchor = std::path::PathBuf::new();
        let mut directories = Vec::new();
        for component in absolute.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => anchor.push(component),
                Component::Normal(name) => {
                    if directories.is_empty() {
                        directories.push(Arc::new(Dir::open_ambient_dir(
                            &anchor,
                            cap_std::ambient_authority(),
                        )?));
                    }
                    let child = directories
                        .last()
                        .context("directory root missing")?
                        .open_dir_nofollow(name)?;
                    #[cfg(windows)]
                    check_directory(&child)?;
                    directories.push(Arc::new(child));
                }
                Component::CurDir => (),
                Component::ParentDir => anyhow::bail!("unresolved parent component in setup path"),
            }
        }
        if directories.is_empty() {
            directories.push(Arc::new(Dir::open_ambient_dir(
                anchor,
                cap_std::ambient_authority(),
            )?));
        }
        #[cfg(windows)]
        check_directory(directories[0].as_ref())?;
        Ok(Self(directories))
    }

    pub fn dir(&self) -> &Dir {
        self.0.last().expect("retained directory").as_ref()
    }

    /// Whether both directories are on one filesystem, where hard links work.
    pub fn same_device(&self, other: &Self) -> Result<bool> {
        use cap_fs_ext::MetadataExt;
        Ok(self.dir().dir_metadata()?.dev() == other.dir().dir_metadata()?.dev())
    }

    /// Whether both handles refer to the exact same directory inode/file-index
    /// on the same device.
    pub fn same_identity(&self, other: &Self) -> Result<bool> {
        use cap_fs_ext::MetadataExt;
        let left = self.dir().dir_metadata()?;
        let right = other.dir().dir_metadata()?;
        Ok(left.dev() == right.dev() && left.ino() == right.ino())
    }

    pub fn child(&self, name: &Path) -> Result<Self> {
        one_name(name)?;
        let mut directories = self.0.clone();
        let child = self.dir().open_dir_nofollow(name)?;
        #[cfg(windows)]
        check_directory(&child)?;
        directories.push(Arc::new(child));
        Ok(Self(directories))
    }

    pub fn create_child(&self, name: &Path) -> Result<Self> {
        one_name(name)?;
        let builder = {
            #[cfg(unix)]
            {
                use cap_std::fs::DirBuilderExt;
                let mut builder = cap_std::fs::DirBuilder::new();
                builder.mode(0o700);
                builder
            }
            #[cfg(not(unix))]
            cap_std::fs::DirBuilder::new()
        };
        self.dir().create_dir_with(name, &builder)?;
        self.child(name)
    }

    pub fn names(&self, limit: usize) -> Result<Vec<OsString>> {
        let mut names = Vec::new();
        for entry in self.dir().entries()? {
            ensure!(
                names.len() < limit,
                "materialization directory entry bound exceeded"
            );
            names.push(entry?.file_name());
        }
        names.sort();
        #[cfg(test)]
        DIRECTORY_LISTINGS.with(|count| {
            let (calls, entries) = count.get();
            count.set((calls + 1, entries + names.len()));
        });
        Ok(names)
    }

    pub fn names_with_room(&self, limit: usize, published: &[&str]) -> Result<Vec<OsString>> {
        let names = self.names(limit)?;
        let missing = published
            .iter()
            .filter(|expected| {
                !names
                    .iter()
                    .any(|name| name.as_os_str() == std::ffi::OsStr::new(**expected))
            })
            .count();
        ensure!(
            names.len() + missing <= limit,
            "materialization directory has no room for declared publication within entry bound"
        );
        Ok(names)
    }

    pub fn open_file(&self, name: &Path, write: bool, create: bool) -> Result<std::fs::File> {
        one_name(name)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(write)
            .create_new(create)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_fs_ext::OpenOptionsSyncExt;
            use cap_std::fs::OpenOptionsExt;
            options.nonblock(true).mode(0o600);
        }
        let file = self.dir().open_with(name, &options)?.into_std();
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "setup input must be an ordinary file");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                meta.file_attributes() & 0x400 == 0,
                "setup file is a reparse point"
            );
        }
        Ok(file)
    }

    pub fn open_lock_file(&self, name: &Path) -> Result<std::fs::File> {
        one_name(name)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_fs_ext::OpenOptionsSyncExt;
            use cap_std::fs::OpenOptionsExt;
            options.nonblock(true).mode(0o600);
        }
        let file = self.dir().open_with(name, &options)?.into_std();
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "setup lock must be an ordinary file");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                meta.file_attributes() & 0x400 == 0,
                "setup lock file is a reparse point"
            );
        }
        Ok(file)
    }

    /// Open an existing ordinary non-reparse file with write access (without
    /// truncating) so callers can flush its post-rename metadata on Windows.
    #[cfg(windows)]
    pub fn open_for_sync(&self, name: &Path) -> Result<std::fs::File> {
        use std::os::windows::fs::MetadataExt;

        one_name(name)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(false)
            .truncate(false)
            .follow(FollowSymlinks::No);
        let file = self.dir().open_with(name, &options)?.into_std();
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "sync target must be an ordinary file");
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "sync target is a reparse point"
        );
        Ok(file)
    }

    /// Open (or create) an ordinary non-reparse file strictly in append mode
    /// (`O_APPEND` / `FILE_APPEND_DATA`) without truncating or following
    /// symlinks, so appending a line preserves any concurrent external writes.
    pub fn open_for_append(&self, name: &Path) -> Result<std::fs::File> {
        one_name(name)?;
        let mut options = OpenOptions::new();
        options.append(true).create(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_fs_ext::OpenOptionsSyncExt;
            options.nonblock(true);
        }
        let file = self.dir().open_with(name, &options)?.into_std();
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "append target must be an ordinary file");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                meta.file_attributes() & 0x400 == 0,
                "append target is a reparse point"
            );
        }
        Ok(file)
    }

    pub fn read(&self, name: &Path) -> Result<Option<Vec<u8>>> {
        self.read_bounded(name, MAX_PRIVATE_BYTES)
    }

    pub fn read_bounded(&self, name: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
        ensure!(
            limit <= MAX_PRIVATE_BYTES,
            "setup read bound exceeds private limit"
        );
        self.read_bounded_up_to(name, limit)
    }

    /// Confined, no-follow bounded file read up to a caller-selected `limit`
    /// (for persisted admin records whose admitted size ceiling is shared
    /// between writer and reader).
    pub fn read_bounded_up_to(&self, name: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
        match self.dir().symlink_metadata(name) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(meta) => ensure!(
                meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= limit as u64,
                "setup input must be an ordinary bounded file (limit {limit} bytes)"
            ),
        }
        let file = self.open_file(name, false, false)?;
        ensure!(
            file.metadata()?.len() <= limit as u64,
            "setup input exceeded byte bound"
        );
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= limit, "setup input grew past byte bound");
        Ok(Some(bytes))
    }

    /// Remove a confined child directory and all its contents strictly through
    /// verified no-follow `PrivateDirectory` handles with explicit depth and
    /// entry bounds. Never follows symlinks or Windows junctions.
    pub fn remove_dir_recursive(
        &self,
        name: &Path,
        max_depth: usize,
        max_entries: usize,
    ) -> Result<()> {
        one_name(name)?;
        let dir = self.child(name)?;
        dir.remove_dir_contents(max_depth, max_entries)?;
        drop(dir);
        self.dir().remove_dir(name)?;
        Ok(())
    }

    /// Remove all entries inside this confined directory strictly through
    /// verified no-follow handles with explicit depth and entry bounds.
    pub fn remove_dir_contents(&self, max_depth: usize, max_entries: usize) -> Result<()> {
        let mut seen = 0_usize;
        self.remove_dir_contents_rec(0, max_depth, max_entries, &mut seen)
    }

    fn remove_dir_contents_rec(
        &self,
        depth: usize,
        max_depth: usize,
        max_entries: usize,
        seen: &mut usize,
    ) -> Result<()> {
        for os_name in self.names(max_entries)? {
            *seen = seen.saturating_add(1);
            ensure!(
                *seen <= max_entries,
                "confined directory cleanup exceeds entry count bound"
            );
            let child_name = Path::new(&os_name);
            let meta = self.dir().symlink_metadata(child_name)?;
            if meta.file_type().is_symlink() {
                // Unlink symlinks and Windows directory junctions without
                // ever following them.
                #[cfg(windows)]
                {
                    if meta.is_dir() {
                        self.dir().remove_dir(child_name)?;
                    } else if let Err(error) = self.dir().remove_file(child_name) {
                        self.dir().remove_dir(child_name).or(Err(error))?;
                    }
                }
                #[cfg(not(windows))]
                self.dir().remove_file(child_name)?;
                continue;
            }
            if meta.is_dir() {
                ensure!(
                    depth < max_depth,
                    "confined directory cleanup exceeds maximum nesting depth"
                );
                let child = self.child(child_name)?;
                child.remove_dir_contents_rec(depth + 1, max_depth, max_entries, seen)?;
                drop(child);
                self.dir().remove_dir(child_name)?;
            } else {
                self.dir().remove_file(child_name)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static DIRECTORY_LISTINGS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

fn one_name(name: &Path) -> Result<()> {
    ensure!(
        matches!(
            name.components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        ),
        "expected one ordinary child name"
    );
    Ok(())
}

#[cfg(windows)]
fn check_directory(directory: &Dir) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let meta = directory.try_clone()?.into_std_file().metadata()?;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "setup ancestor is a reparse point"
        );
    }
    Ok(())
}
