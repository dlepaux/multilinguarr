//! Filesystem link manager.
//!
//! Maps content between an instance's storage tree and its library
//! tree using either symlinks or hardlinks. Movies are linked at the
//! directory level (symlink) or as a mirrored tree of hardlinked files
//! (hardlink). TV episodes are always linked at the file level — the
//! season directory is created on demand.
//!
//! The cross-filesystem safety check for hardlink instances runs at
//! startup in [`crate::config::validation`]; by the time a
//! `LinkManager` is constructed, that invariant is guaranteed.

mod error;

#[cfg(test)]
mod tests;

use std::path::{Component, Path, PathBuf};

use tokio::fs;

pub use error::LinkError;

use crate::config::{route_root, InstanceConfig, InstanceKind, LibraryRoute, LinkStrategy};

/// Outcome of a link operation. `Created` means the library now has a
/// link it did not have before; `AlreadyPresent` means an equivalent
/// link already existed and the call was a no-op.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkAction {
    Created,
    AlreadyPresent,
}

/// Per-instance link manager. It links into one library root at a
/// time: the instance's default root, unless [`Self::for_tags`] pointed
/// it at a tag-routed one.
#[derive(Debug, Clone)]
pub struct LinkManager {
    instance_name: String,
    instance_kind: InstanceKind,
    storage_root: PathBuf,
    library_root: PathBuf,
    default_root: PathBuf,
    routes: Vec<LibraryRoute>,
    strategy: LinkStrategy,
}

impl LinkManager {
    /// Build a `LinkManager` for a configured instance.
    #[must_use]
    pub fn from_instance(instance: &InstanceConfig) -> Self {
        Self {
            instance_name: instance.name.clone(),
            instance_kind: instance.kind,
            storage_root: instance.storage_path.clone(),
            library_root: instance.library_path.clone(),
            default_root: instance.library_path.clone(),
            routes: instance.library_routes.clone(),
            strategy: instance.link_strategy,
        }
    }

    /// This manager pointed at the root a title with these arr tag
    /// labels belongs in.
    #[must_use]
    pub fn for_tags(&self, tags: &[String]) -> Self {
        self.at_root(route_root(&self.default_root, &self.routes, tags))
    }

    /// One manager per configured library root, the default one first.
    /// A delete or an upgrade walks them all, so it still finds a link
    /// left under an old root by a title whose tags changed.
    #[must_use]
    pub fn every_root(&self) -> Vec<Self> {
        std::iter::once(self.default_root.as_path())
            .chain(self.routes.iter().map(|r| r.library_path.as_path()))
            .map(|root| self.at_root(root))
            .collect()
    }

    /// Every configured root but the one this manager links into: where
    /// a routed title must not appear, since it belongs to one library.
    #[must_use]
    pub fn other_roots(&self) -> Vec<Self> {
        self.every_root()
            .into_iter()
            .filter(|m| m.library_root != self.library_root)
            .collect()
    }

    fn at_root(&self, root: &Path) -> Self {
        Self {
            library_root: root.to_path_buf(),
            ..self.clone()
        }
    }

    #[must_use]
    pub fn library_root(&self) -> &Path {
        &self.library_root
    }

    #[must_use]
    pub fn instance_name(&self) -> &str {
        &self.instance_name
    }

    #[must_use]
    pub fn strategy(&self) -> LinkStrategy {
        self.strategy
    }

    #[must_use]
    pub fn kind(&self) -> InstanceKind {
        self.instance_kind
    }

    // ---------------------------------------------------------------
    // Movie-level (Radarr): directory symlink OR mirrored hardlinks.
    // ---------------------------------------------------------------

    /// Link a movie folder from `storage_root/folder_name` into
    /// `library_root/folder_name`.
    ///
    /// * `symlink` strategy: single directory symlink.
    /// * `hardlink` strategy: mirror the directory tree and hardlink
    ///   every file individually.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError`] on I/O failure, missing source directory,
    /// path traversal, or if the target already exists with a different source.
    pub async fn link_movie(&self, folder_name: &str) -> Result<LinkAction, LinkError> {
        let source = self.storage_root.join(folder_name);
        self.link_movie_from(&source, folder_name).await
    }

    /// Link a movie folder from an explicit `source` (which may live
    /// under a different instance's storage tree) into this instance's
    /// `library_root/folder_name`.
    ///
    /// Used by the cross-instance multi-audio import path: when
    /// radarr-fr downloads a file with both fr and en audio, the en
    /// alternate's library needs a link whose source is fr's storage,
    /// not en's.
    ///
    /// **Cross-filesystem caveat for hardlinks**: the startup
    /// validation in `config::validation` only checks each instance's
    /// own `storage_path → library_path` pairing. A hardlink instance
    /// linked from a foreign storage on a different device will fail
    /// at runtime with `LinkError::CrossFilesystem`. Story 08b is
    /// scoped to extend the startup check to cover cross-instance
    /// pairs implied by the language layout.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `folder_name` is absolute or contains `..`.
    /// - [`LinkError::NotFound`] / [`LinkError::ExpectedDirectory`] if source is missing or not a directory.
    /// - [`LinkError::AlreadyExists`] if the target exists but does not match the source.
    /// - [`LinkError::CrossFilesystem`] on hardlink across devices.
    /// - [`LinkError::Io`] on other filesystem errors.
    pub async fn link_movie_from(
        &self,
        source: &Path,
        folder_name: &str,
    ) -> Result<LinkAction, LinkError> {
        reject_unsafe_relative(Path::new(folder_name))?;
        ensure_source_is_dir(source).await?;

        let target = self.library_root.join(folder_name);
        match self.strategy {
            LinkStrategy::Symlink => create_symlink_idempotent(source, &target).await,
            LinkStrategy::Hardlink => mirror_dir_with_hardlinks(source, &target).await,
        }
    }

    /// Remove a previously linked movie folder from the library.
    /// Delegates to [`Self::unlink_folder`] — kept for call-site
    /// clarity at movie handlers.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError`] on path traversal or I/O failure during removal.
    pub async fn unlink_movie(&self, folder_name: &str) -> Result<(), LinkError> {
        self.unlink_folder(folder_name).await
    }

    /// Recursively remove a top-level library folder and prune empty
    /// parents up to (but not past) the library root. Works for both
    /// movie folders (Radarr) and series folders (Sonarr series
    /// delete) because the on-disk shape is the same: either a
    /// directory symlink or a mirrored subtree.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `folder_name` is absolute or contains `..`.
    /// - [`LinkError::Io`] / [`LinkError::PermissionDenied`] on filesystem failure.
    pub async fn unlink_folder(&self, folder_name: &str) -> Result<(), LinkError> {
        reject_unsafe_relative(Path::new(folder_name))?;

        let target = self.library_root.join(folder_name);
        match fs::symlink_metadata(&target).await {
            Ok(meta) if meta.file_type().is_symlink() => {
                fs::remove_file(&target)
                    .await
                    .map_err(|e| LinkError::from_io(target.clone(), e))?;
            }
            Ok(meta) if meta.is_dir() => {
                fs::remove_dir_all(&target)
                    .await
                    .map_err(|e| LinkError::from_io(target.clone(), e))?;
            }
            Ok(_) => {
                fs::remove_file(&target)
                    .await
                    .map_err(|e| LinkError::from_io(target.clone(), e))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(LinkError::from_io(target, e)),
        }

        prune_empty_parents(&target, &self.library_root).await
    }

    /// Remove a top-level library folder like [`Self::unlink_folder`],
    /// but keep every symlink that resolves into one of `kept_roots`.
    /// Such a link serves another instance's file, and an instance only
    /// deletes what lives in its own storage. The walk goes link by link
    /// because one series tree can hold both kinds. Directories left
    /// empty are removed. Returns how many links were kept.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `folder_name` is absolute or contains `..`.
    /// - [`LinkError::Io`] / [`LinkError::PermissionDenied`] on filesystem failure.
    pub async fn unlink_folder_keeping(
        &self,
        folder_name: &str,
        kept_roots: &[PathBuf],
    ) -> Result<usize, LinkError> {
        reject_unsafe_relative(Path::new(folder_name))?;
        let top = self.library_root.join(folder_name);
        let meta = match fs::symlink_metadata(&top).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(LinkError::from_io(top, e)),
        };
        if !meta.is_dir() {
            if meta.file_type().is_symlink() && link_points_into(&top, kept_roots).await? {
                return Ok(1);
            }
            self.unlink_folder(folder_name).await?;
            return Ok(0);
        }

        let (kept, dirs) = remove_links_except_into(&top, kept_roots).await?;
        // `dirs` lists parents before children: reversed, each directory
        // is tried only after everything beneath it.
        for dir in dirs.iter().rev() {
            match fs::remove_dir(dir).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
                Err(e) => return Err(LinkError::from_io(dir.clone(), e)),
            }
        }
        if !fs::try_exists(&top)
            .await
            .map_err(|e| LinkError::from_io(top.clone(), e))?
        {
            prune_empty_parents(&top, &self.library_root).await?;
        }
        Ok(kept)
    }

    /// **Storage-aware delete probe.** For a hardlink instance, return
    /// `true` when the file at `library_path/relative` is the *last*
    /// hardlink to its inode (`nlink == 1`) — meaning removing it
    /// would lose the underlying data. For a symlink instance, this
    /// check is meaningless (a symlink never owns data) and always
    /// returns `Ok(false)`. Also returns `Ok(false)` if the path does
    /// not exist (nothing to lose).
    ///
    /// Used by the 08b delete handlers to refuse to remove a library
    /// link that would orphan the source file.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `relative` is absolute or contains `..`.
    /// - [`LinkError::Io`] on metadata read failure (other than not-found).
    pub async fn is_last_hardlink(&self, relative: &Path) -> Result<bool, LinkError> {
        reject_unsafe_relative(relative)?;
        if !matches!(self.strategy, LinkStrategy::Hardlink) {
            return Ok(false);
        }
        let target = self.library_root.join(relative);
        match fs::metadata(&target).await {
            Ok(meta) => Ok(nlink_of(&meta) <= 1),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(LinkError::from_io(target, e)),
        }
    }

    /// **Storage-aware delete probe.** For a symlink instance, return
    /// `true` when the entry at `library_path/relative`:
    ///
    /// - is a symlink whose target lives under `foreign_storage_root`, **or**
    /// - is a directory containing at least one symlink (recursively)
    ///   whose target lives under `foreign_storage_root`.
    ///
    /// Used to detect "this library entry is actually served by
    /// another instance's storage — do not remove it just because the
    /// local arr forgot about the file." The directory case covers
    /// per-episode symlink trees created by Sonarr handlers.
    ///
    /// For hardlink instances the concept does not apply (a hardlink
    /// has no "target"), and the method returns `Ok(false)`.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `relative` is absolute or contains `..`.
    /// - [`LinkError::Io`] on symlink metadata or readlink failure.
    pub async fn resolves_into(
        &self,
        relative: &Path,
        foreign_storage_root: &Path,
    ) -> Result<bool, LinkError> {
        reject_unsafe_relative(relative)?;
        if !matches!(self.strategy, LinkStrategy::Symlink) {
            return Ok(false);
        }
        let target = self.library_root.join(relative);
        match fs::symlink_metadata(&target).await {
            Ok(meta) if meta.file_type().is_symlink() => Ok(link_target(&target)
                .await?
                .starts_with(foreign_storage_root)),
            Ok(meta) if meta.is_dir() => {
                first_symlink_resolves_into(&target, foreign_storage_root).await
            }
            Ok(_) => Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(LinkError::from_io(target, e)),
        }
    }

    // ---------------------------------------------------------------
    // Episode-level (Sonarr): per-file link.
    // ---------------------------------------------------------------

    /// Link a single episode file `storage_root/relative` into
    /// `library_root/relative`, creating season directories as needed.
    /// Works identically for symlink and hardlink strategies.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError`] on I/O failure, missing source file,
    /// path traversal, or if the target already exists with a different source.
    pub async fn link_episode(&self, relative: &Path) -> Result<LinkAction, LinkError> {
        let source = self.storage_root.join(relative);
        self.link_episode_from(&source, relative).await
    }

    /// Link an episode file from an explicit `source` (potentially in
    /// another instance's storage) into this instance's
    /// `library_root/relative`. See [`Self::link_movie_from`] for the
    /// cross-instance rationale and the cross-filesystem caveat.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `relative` is absolute or contains `..`.
    /// - [`LinkError::NotFound`] / [`LinkError::ExpectedFile`] if source is missing or not a file.
    /// - [`LinkError::AlreadyExists`] if the target exists but does not match the source.
    /// - [`LinkError::CrossFilesystem`] on hardlink across devices.
    /// - [`LinkError::Io`] on other filesystem errors.
    pub async fn link_episode_from(
        &self,
        source: &Path,
        relative: &Path,
    ) -> Result<LinkAction, LinkError> {
        reject_unsafe_relative(relative)?;
        ensure_source_is_file(source).await?;

        let target = self.library_root.join(relative);
        ensure_parent_dir(&target).await?;

        match self.strategy {
            LinkStrategy::Symlink => create_symlink_idempotent(source, &target).await,
            LinkStrategy::Hardlink => create_hardlink_idempotent(source, &target).await,
        }
    }

    /// Find an existing link in the same season folder that resolves to the
    /// *same episode* as `relative` but comes from a different release file.
    ///
    /// This is what prevents two files for one `SxxEyy` from coexisting in a
    /// single library — Jellyfin renders those as two distinct episodes,
    /// because release filenames never satisfy its version-stacking
    /// convention. Matching is done on the `SxxEyy` marker rather than on the
    /// filename, since two releases of one episode share nothing else.
    ///
    /// An entry at the exact target name counts too, unless it already is
    /// this link to `source`. Two instances import the same release under the
    /// same name whenever one hardlinks the other's download, and that entry
    /// would otherwise block the link as [`LinkError::AlreadyExists`].
    ///
    /// Returns `None` when the season folder does not exist yet, or when no
    /// other file claims `(season, episode)`.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `relative` is absolute or contains `..`.
    /// - [`LinkError::Io`] on filesystem failure.
    pub async fn find_conflicting_episode_link(
        &self,
        source: &Path,
        relative: &Path,
        season: u32,
        episode: u32,
    ) -> Result<Option<PathBuf>, LinkError> {
        reject_unsafe_relative(relative)?;

        let target = self.library_root.join(relative);
        // Checked first: an entry at the exact name blocks the link outright.
        // A stat error other than "absent" resurfaces when the link is made.
        if fs::symlink_metadata(&target).await.is_ok() && !self.is_link_to(&target, source).await? {
            return Ok(Some(target));
        }

        let Some(season_dir) = target.parent() else {
            return Ok(None);
        };
        let incoming_name = relative.file_name();

        let mut entries = match fs::read_dir(season_dir).await {
            Ok(entries) => entries,
            // Season folder not created yet — nothing can conflict.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(LinkError::from_io(season_dir.to_path_buf(), e)),
        };

        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| LinkError::from_io(season_dir.to_path_buf(), e))?
        {
            let name = entry.file_name();
            if Some(name.as_os_str()) == incoming_name {
                continue;
            }
            let Some(name) = name.to_str() else { continue };
            if parse_season_episode(name) == Some((season, episode)) {
                return Ok(Some(entry.path()));
            }
        }
        Ok(None)
    }

    /// Whether the existing entry at `entry` already is this manager's link to
    /// `source`: a symlink naming it, or under the hardlink strategy the same
    /// inode.
    async fn is_link_to(&self, entry: &Path, source: &Path) -> Result<bool, LinkError> {
        match self.strategy {
            LinkStrategy::Symlink => {
                let meta = fs::symlink_metadata(entry)
                    .await
                    .map_err(|e| LinkError::from_io(entry.to_path_buf(), e))?;
                if !meta.file_type().is_symlink() {
                    return Ok(false);
                }
                let target = fs::read_link(entry)
                    .await
                    .map_err(|e| LinkError::from_io(entry.to_path_buf(), e))?;
                Ok(target == source)
            }
            LinkStrategy::Hardlink => same_inode(source, entry).await,
        }
    }

    /// Remove a link by absolute path. Used by the de-duplication path to
    /// evict a losing link; never touches the storage file it points at.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `path` escapes the library root.
    /// - [`LinkError::Io`] / [`LinkError::PermissionDenied`] on filesystem failure.
    pub async fn unlink_absolute(&self, path: &Path) -> Result<(), LinkError> {
        let relative = path
            .strip_prefix(&self.library_root)
            .map_err(|_| LinkError::InvalidRelativePath(path.to_path_buf()))?;
        self.unlink_episode(relative).await
    }

    /// Remove a linked episode file. Prunes empty parent directories
    /// up to (but not past) the library root.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `relative` is absolute or contains `..`.
    /// - [`LinkError::Io`] / [`LinkError::PermissionDenied`] on filesystem failure.
    pub async fn unlink_episode(&self, relative: &Path) -> Result<(), LinkError> {
        reject_unsafe_relative(relative)?;

        let target = self.library_root.join(relative);
        match fs::symlink_metadata(&target).await {
            Ok(_) => {
                fs::remove_file(&target)
                    .await
                    .map_err(|e| LinkError::from_io(target.clone(), e))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(LinkError::from_io(target, e)),
        }

        prune_empty_parents(&target, &self.library_root).await
    }

    // ---------------------------------------------------------------
    // Routing: a title lives under one root of its library.
    // ---------------------------------------------------------------

    /// After `source` is linked here as `folder_name`, remove its link
    /// from every other root of this library, so a retagged title moves.
    ///
    /// Only a link to this same `source` goes. Several instances feed
    /// one library and each routes by its own tags, so another root can
    /// hold the same folder name served by another instance's file. That
    /// link is not ours to remove: when owners' tags disagree the title
    /// shows in two libraries, which is visible and harmless, where
    /// removing it would let the owners delete each other's links.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `folder_name` is absolute or contains `..`.
    /// - [`LinkError::Io`] / [`LinkError::PermissionDenied`] on filesystem failure.
    pub async fn prune_movie_elsewhere(
        &self,
        source: &Path,
        folder_name: &str,
    ) -> Result<(), LinkError> {
        reject_unsafe_relative(Path::new(folder_name))?;
        for other in self.other_roots() {
            if other.holds_movie_link_to(source, folder_name).await? {
                other.unlink_movie(folder_name).await?;
            }
        }
        Ok(())
    }

    async fn holds_movie_link_to(
        &self,
        source: &Path,
        folder_name: &str,
    ) -> Result<bool, LinkError> {
        let entry = self.library_root.join(folder_name);
        let meta = match fs::symlink_metadata(&entry).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(LinkError::from_io(entry, e)),
        };
        match self.strategy {
            LinkStrategy::Symlink => {
                Ok(meta.file_type().is_symlink() && link_target(&entry).await? == source)
            }
            // A mirror is ours when it shares a file's inode with the
            // source. No file to compare means no proof, so it stays.
            LinkStrategy::Hardlink => {
                if !meta.is_dir() {
                    return Ok(false);
                }
                let Some(name) = first_file_name(source).await? else {
                    return Ok(false);
                };
                let mirrored = entry.join(&name);
                if fs::symlink_metadata(&mirrored).await.is_err() {
                    return Ok(false);
                }
                same_inode(&source.join(&name), &mirrored).await
            }
        }
    }

    /// After the episode `source` is linked here as `relative`, remove
    /// from every other root of this library the links for the same
    /// episode that come from the same series of the same storage: this
    /// release, or an older release of it that an upgrade replaced.
    /// As with [`Self::prune_movie_elsewhere`], a link served by another
    /// instance's storage stays.
    ///
    /// Under the hardlink strategy an older release cannot be traced to
    /// its storage, so only a link to this very file goes.
    ///
    /// # Errors
    ///
    /// - [`LinkError::InvalidRelativePath`] if `relative` is absolute or contains `..`.
    /// - [`LinkError::Io`] / [`LinkError::PermissionDenied`] on filesystem failure.
    pub async fn prune_episode_elsewhere(
        &self,
        source: &Path,
        relative: &Path,
    ) -> Result<(), LinkError> {
        reject_unsafe_relative(relative)?;
        let wanted = EpisodeOrigin {
            source,
            name: relative.file_name(),
            episode: relative
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(parse_season_episode),
            series_dir: series_source_dir(source, relative),
        };
        for other in self.other_roots() {
            for entry in other.episode_links_from(relative, &wanted).await? {
                other.unlink_absolute(&entry).await?;
            }
        }
        Ok(())
    }

    async fn episode_links_from(
        &self,
        relative: &Path,
        wanted: &EpisodeOrigin<'_>,
    ) -> Result<Vec<PathBuf>, LinkError> {
        let target = self.library_root.join(relative);
        let Some(season_dir) = target.parent() else {
            return Ok(Vec::new());
        };
        let mut entries = match fs::read_dir(season_dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(LinkError::from_io(season_dir.to_path_buf(), e)),
        };
        let mut found = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| LinkError::from_io(season_dir.to_path_buf(), e))?
        {
            let name = entry.file_name();
            let exact = Some(name.as_os_str()) == wanted.name;
            let same_episode = wanted.episode.is_some()
                && name.to_str().and_then(parse_season_episode) == wanted.episode;
            if (exact || same_episode)
                && self
                    .is_episode_link_from(&entry.path(), exact, wanted)
                    .await?
            {
                found.push(entry.path());
            }
        }
        Ok(found)
    }

    async fn is_episode_link_from(
        &self,
        entry: &Path,
        exact: bool,
        wanted: &EpisodeOrigin<'_>,
    ) -> Result<bool, LinkError> {
        // Gone since the directory was read (a concurrent unlink): not
        // ours to prune, and no reason to fail an import already linked.
        let meta = match fs::symlink_metadata(entry).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(LinkError::from_io(entry.to_path_buf(), e)),
        };
        match self.strategy {
            // Read without following: an upgrade's old release is gone
            // from storage, so its link dangles.
            LinkStrategy::Symlink => {
                if !meta.file_type().is_symlink() {
                    return Ok(false);
                }
                let target = link_target(entry).await?;
                Ok(target == wanted.source
                    || wanted.series_dir.is_some_and(|dir| target.starts_with(dir)))
            }
            LinkStrategy::Hardlink => Ok(exact && same_inode(wanted.source, entry).await?),
        }
    }
}

/// What identifies the links an episode import may prune elsewhere.
struct EpisodeOrigin<'a> {
    source: &'a Path,
    name: Option<&'a std::ffi::OsStr>,
    episode: Option<(u32, u32)>,
    /// The series folder in the source's storage: `source` with
    /// `relative`'s season and file components taken off.
    series_dir: Option<&'a Path>,
}

/// The series folder `source` lives in, when `source` ends with
/// `relative` (`Series/Season 1/file.mkv` gives `<storage>/Series`).
fn series_source_dir<'a>(source: &'a Path, relative: &Path) -> Option<&'a Path> {
    let depth = relative.components().count();
    if depth < 2 || !source.ends_with(relative) {
        return None;
    }
    source.ancestors().nth(depth - 1)
}

/// The name of the first regular file directly in `dir`, if any.
async fn first_file_name(dir: &Path) -> Result<Option<std::ffi::OsString>, LinkError> {
    let mut entries = match fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(LinkError::from_io(dir.to_path_buf(), e)),
    };
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| LinkError::from_io(dir.to_path_buf(), e))?
    {
        let is_file = entry
            .file_type()
            .await
            .map_err(|e| LinkError::from_io(entry.path(), e))?
            .is_file();
        if is_file {
            return Ok(Some(entry.file_name()));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------

/// What to do with an incoming episode link when another release already
/// claims the same `SxxEyy` in the target library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupVerdict {
    /// No conflict, or the incoming release wins: create the link.
    Link,
    /// The incumbent wins: leave the library untouched.
    Skip,
    /// The incoming release wins: evict the incumbent, then link.
    Replace,
}

/// Decide which of two releases of the same episode may occupy `target`'s
/// library. `incumbent` is the instance whose storage backs the link already
/// present, or `None` when there is no conflict (or its owner is unresolvable).
///
/// The rules, in order:
/// 1. An instance always replaces its **own** link — an upgrade or re-import,
///    not a cross-instance duplicate.
/// 2. A release whose source instance speaks the library's language beats one
///    that does not; that is the native-audio copy.
/// 3. Otherwise the incumbent stays, so the surviving link never depends on
///    the order files happen to be imported or walked.
///
/// Shared by the import handler and the reconcile walk so a `regenerate` can
/// never resurrect a duplicate the handler just resolved.
#[must_use]
pub fn dedup_verdict(
    incumbent: Option<&InstanceConfig>,
    source: &InstanceConfig,
    target: &InstanceConfig,
) -> DedupVerdict {
    let Some(incumbent) = incumbent else {
        return DedupVerdict::Link;
    };
    if incumbent.name == source.name {
        return DedupVerdict::Replace;
    }
    if incumbent.language == target.language {
        return DedupVerdict::Skip;
    }
    if source.language == target.language {
        return DedupVerdict::Replace;
    }
    DedupVerdict::Skip
}

/// Extract a `SxxEyy` season/episode marker from a release filename.
///
/// Deliberately hand-rolled rather than pulling in `regex`: the grammar is
/// `S<digits>E<digits>`, case-insensitive, anywhere in the name. Returns the
/// first match so that `Show.S09E05.1080p-GRP.mkv` yields `(9, 5)`.
pub(crate) fn parse_season_episode(name: &str) -> Option<(u32, u32)> {
    let bytes = name.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if !b.eq_ignore_ascii_case(&b'S') {
            continue;
        }
        // Every failure below must resume the scan, not abort it: the first
        // `s` in `show.s103e04.mkv` is not the marker.
        let Some((season, next)) = take_number(bytes, i + 1) else {
            continue;
        };
        let Some(marker) = bytes.get(next) else {
            continue;
        };
        if !marker.eq_ignore_ascii_case(&b'E') {
            continue;
        }
        let Some((episode, _)) = take_number(bytes, next + 1) else {
            continue;
        };
        return Some((season, episode));
    }
    None
}

/// Read a run of ASCII digits starting at `from`, returning the value and the
/// index just past it. `None` when there is no digit at `from`.
fn take_number(bytes: &[u8], from: usize) -> Option<(u32, usize)> {
    let end = bytes[from..]
        .iter()
        .position(|b| !b.is_ascii_digit())
        .map_or(bytes.len(), |off| from + off);
    if end == from {
        return None;
    }
    let value: u32 = std::str::from_utf8(&bytes[from..end]).ok()?.parse().ok()?;
    Some((value, end))
}

/// Reject absolute paths and `..` traversal — the link manager only
/// accepts relative, well-behaved descendants.
fn reject_unsafe_relative(path: &Path) -> Result<(), LinkError> {
    if path.is_absolute() {
        return Err(LinkError::InvalidRelativePath(path.to_path_buf()));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir) {
            return Err(LinkError::InvalidRelativePath(path.to_path_buf()));
        }
    }
    Ok(())
}

async fn ensure_source_is_dir(path: &Path) -> Result<(), LinkError> {
    let meta = fs::metadata(path)
        .await
        .map_err(|e| LinkError::from_io(path.to_path_buf(), e))?;
    if !meta.is_dir() {
        return Err(LinkError::ExpectedDirectory {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

async fn ensure_source_is_file(path: &Path) -> Result<(), LinkError> {
    let meta = fs::metadata(path)
        .await
        .map_err(|e| LinkError::from_io(path.to_path_buf(), e))?;
    if !meta.is_file() {
        return Err(LinkError::ExpectedFile {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

async fn ensure_parent_dir(path: &Path) -> Result<(), LinkError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .await
            .map_err(|e| LinkError::from_io(parent.to_path_buf(), e))?;
    }
    Ok(())
}

/// Create `target` as a symlink pointing at `source`, idempotently.
///
/// * Missing target → create. `Created`.
/// * Existing symlink resolving to `source` → `AlreadyPresent`.
/// * Existing symlink pointing elsewhere OR existing non-symlink → error.
async fn create_symlink_idempotent(source: &Path, target: &Path) -> Result<LinkAction, LinkError> {
    ensure_parent_dir(target).await?;

    match fs::symlink_metadata(target).await {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let existing = fs::read_link(target)
                    .await
                    .map_err(|e| LinkError::from_io(target.to_path_buf(), e))?;
                if existing == source {
                    return Ok(LinkAction::AlreadyPresent);
                }
            }
            return Err(LinkError::AlreadyExists {
                from: source.to_path_buf(),
                target: target.to_path_buf(),
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(LinkError::from_io(target.to_path_buf(), e)),
    }

    #[cfg(unix)]
    {
        tokio::fs::symlink(source, target)
            .await
            .map_err(|e| LinkError::from_io(target.to_path_buf(), e))?;
    }
    #[cfg(not(unix))]
    {
        return Err(LinkError::from_io(
            target.to_path_buf(),
            std::io::Error::other("symlinks unsupported on non-unix target"),
        ));
    }
    Ok(LinkAction::Created)
}

/// Create `target` as a hardlink to `source`, idempotently.
async fn create_hardlink_idempotent(source: &Path, target: &Path) -> Result<LinkAction, LinkError> {
    ensure_parent_dir(target).await?;

    if fs::try_exists(target)
        .await
        .map_err(|e| LinkError::from_io(target.to_path_buf(), e))?
    {
        if same_inode(source, target).await? {
            return Ok(LinkAction::AlreadyPresent);
        }
        return Err(LinkError::AlreadyExists {
            from: source.to_path_buf(),
            target: target.to_path_buf(),
        });
    }

    fs::hard_link(source, target).await.map_err(|e| {
        if e.raw_os_error() == Some(libc_exdev()) {
            LinkError::CrossFilesystem {
                from: source.to_path_buf(),
                target: target.to_path_buf(),
            }
        } else {
            LinkError::from_io(target.to_path_buf(), e)
        }
    })?;
    Ok(LinkAction::Created)
}

#[cfg(unix)]
fn libc_exdev() -> i32 {
    // EXDEV = 18 on Linux, 18 on macOS. Rather than linking libc, just
    // inline the constant — it's been 18 since AT&T System V.
    18
}

#[cfg(not(unix))]
fn libc_exdev() -> i32 {
    0
}

#[cfg(unix)]
async fn same_inode(a: &Path, b: &Path) -> Result<bool, LinkError> {
    use std::os::unix::fs::MetadataExt;
    let a_meta = fs::metadata(a)
        .await
        .map_err(|e| LinkError::from_io(a.to_path_buf(), e))?;
    let b_meta = fs::metadata(b)
        .await
        .map_err(|e| LinkError::from_io(b.to_path_buf(), e))?;
    Ok(a_meta.dev() == b_meta.dev() && a_meta.ino() == b_meta.ino())
}

#[cfg(not(unix))]
async fn same_inode(_a: &Path, _b: &Path) -> Result<bool, LinkError> {
    Ok(false)
}

/// Walk `dir` recursively and return `true` if the first symlink
/// encountered resolves to a path under `foreign_root`. Used by
/// [`LinkManager::resolves_into`] for the directory case.
async fn first_symlink_resolves_into(dir: &Path, foreign_root: &Path) -> Result<bool, LinkError> {
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut entries = fs::read_dir(&current)
            .await
            .map_err(|e| LinkError::from_io(current.clone(), e))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| LinkError::from_io(current.clone(), e))?
        {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .await
                .map_err(|e| LinkError::from_io(path.clone(), e))?;
            if meta.file_type().is_symlink() {
                return Ok(link_target(&path).await?.starts_with(foreign_root));
            } else if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(false)
}

/// Whether the symlink at `link` points under one of `roots`.
async fn link_points_into(link: &Path, roots: &[PathBuf]) -> Result<bool, LinkError> {
    let target = link_target(link).await?;
    Ok(roots.iter().any(|root| target.starts_with(root)))
}

/// The symlink's target as an absolute, lexically normalised path. A
/// relative target, as a hand-placed link often has, is resolved against
/// the link's directory; `..` is folded in both cases so a target cannot
/// climb out of a root and still match it. Lexical on purpose: the target
/// need not exist, and the question is where this link points, not where
/// its target's own links lead.
async fn link_target(link: &Path) -> Result<PathBuf, LinkError> {
    let raw = fs::read_link(link)
        .await
        .map_err(|e| LinkError::from_io(link.to_path_buf(), e))?;
    let mut out = if raw.is_absolute() {
        PathBuf::new()
    } else {
        link.parent().map(Path::to_path_buf).unwrap_or_default()
    };
    for component in raw.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    Ok(out)
}

/// Remove every file and symlink under `dir` except symlinks pointing
/// under `kept_roots`. Returns the kept count and every directory
/// visited, parents before children.
async fn remove_links_except_into(
    dir: &Path,
    kept_roots: &[PathBuf],
) -> Result<(usize, Vec<PathBuf>), LinkError> {
    let mut kept = 0;
    let mut visited = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut entries = fs::read_dir(&current)
            .await
            .map_err(|e| LinkError::from_io(current.clone(), e))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| LinkError::from_io(current.clone(), e))?
        {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .await
                .map_err(|e| LinkError::from_io(path.clone(), e))?;
            if meta.is_dir() {
                stack.push(path);
            } else if meta.file_type().is_symlink() && link_points_into(&path, kept_roots).await? {
                kept += 1;
            } else {
                fs::remove_file(&path)
                    .await
                    .map_err(|e| LinkError::from_io(path.clone(), e))?;
            }
        }
        visited.push(current);
    }
    Ok((kept, visited))
}

#[cfg(unix)]
fn nlink_of(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.nlink()
}

#[cfg(not(unix))]
fn nlink_of(_meta: &std::fs::Metadata) -> u64 {
    // Non-unix targets are not supported deployment targets; treating
    // every file as "not a hardlink" disables the storage-aware probe.
    2
}

/// Mirror a source directory tree into `target`, creating directories
/// and hardlinking every regular file. Idempotent at the file level:
/// if a file already exists as a hardlink to the source, skip it.
async fn mirror_dir_with_hardlinks(source: &Path, target: &Path) -> Result<LinkAction, LinkError> {
    fs::create_dir_all(target)
        .await
        .map_err(|e| LinkError::from_io(target.to_path_buf(), e))?;

    let mut any_created = false;
    let mut stack: Vec<PathBuf> = vec![PathBuf::new()];

    while let Some(relative) = stack.pop() {
        let src_dir = source.join(&relative);
        let dst_dir = target.join(&relative);
        fs::create_dir_all(&dst_dir)
            .await
            .map_err(|e| LinkError::from_io(dst_dir.clone(), e))?;

        let mut read = fs::read_dir(&src_dir)
            .await
            .map_err(|e| LinkError::from_io(src_dir.clone(), e))?;
        while let Some(entry) = read
            .next_entry()
            .await
            .map_err(|e| LinkError::from_io(src_dir.clone(), e))?
        {
            let file_type = entry
                .file_type()
                .await
                .map_err(|e| LinkError::from_io(entry.path(), e))?;
            let child_rel = relative.join(entry.file_name());
            if file_type.is_dir() {
                stack.push(child_rel);
            } else if file_type.is_file() {
                let src_file = source.join(&child_rel);
                let dst_file = target.join(&child_rel);
                match create_hardlink_idempotent(&src_file, &dst_file).await? {
                    LinkAction::Created => any_created = true,
                    LinkAction::AlreadyPresent => {}
                }
            }
            // Skip symlinks inside storage trees — arr clients should
            // never be writing those under storage/.
        }
    }

    Ok(if any_created {
        LinkAction::Created
    } else {
        LinkAction::AlreadyPresent
    })
}

/// Walk upward from `start.parent()` removing empty directories, but
/// stop as soon as we reach `boundary` — the library root must never
/// be deleted, even if it is empty.
async fn prune_empty_parents(start: &Path, boundary: &Path) -> Result<(), LinkError> {
    let Some(mut cursor) = start.parent().map(Path::to_path_buf) else {
        return Ok(());
    };

    while cursor.starts_with(boundary) && cursor != *boundary {
        match fs::remove_dir(&cursor).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            // `remove_dir` returns an io::Error with kind=Other when
            // the directory is non-empty on most platforms — stop
            // walking up and return success.
            Err(_) => return Ok(()),
        }
        let Some(parent) = cursor.parent().map(Path::to_path_buf) else {
            break;
        };
        cursor = parent;
    }
    Ok(())
}
