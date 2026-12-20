//! Filesystem tests for [`LinkManager`].
//!
//! Every test runs against its own tempdir so they are safe to run in
//! parallel. Both the symlink and hardlink strategies are exercised.

use std::path::{Path, PathBuf};

use tempfile::TempDir;
use tokio::fs;

use super::{LinkAction, LinkError, LinkManager};
use crate::config::{InstanceConfig, InstanceKind, LinkStrategy};

// ---------- fixtures ----------

struct Sandbox {
    _tmp: TempDir,
    storage: PathBuf,
    library: PathBuf,
}

impl Sandbox {
    async fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let storage = tmp.path().join("storage");
        let library = tmp.path().join("library");
        fs::create_dir_all(&storage).await.unwrap();
        fs::create_dir_all(&library).await.unwrap();
        Self {
            _tmp: tmp,
            storage,
            library,
        }
    }

    fn manager(&self, kind: InstanceKind, strategy: LinkStrategy) -> LinkManager {
        LinkManager::from_instance(&InstanceConfig {
            name: "test".to_owned(),
            kind,
            language: "fr".to_owned(),
            url: "http://localhost".to_owned(),
            api_key: "k".to_owned(),
            storage_path: self.storage.clone(),
            library_path: self.library.clone(),
            library_routes: vec![],
            link_strategy: strategy,
            propagate_delete: true,
        })
    }
}

async fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await.unwrap();
    }
    fs::write(path, contents).await.unwrap();
}

async fn read_file(path: &Path) -> String {
    fs::read_to_string(path).await.unwrap()
}

// ---------- movie symlink ----------

#[tokio::test]
async fn symlink_movie_creates_directory_symlink() {
    let sandbox = Sandbox::new().await;
    write_file(
        &sandbox.storage.join("The Matrix (1999)/The Matrix.mkv"),
        "bytes",
    )
    .await;

    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    let action = manager.link_movie("The Matrix (1999)").await.unwrap();
    assert_eq!(action, LinkAction::Created);

    let target = sandbox.library.join("The Matrix (1999)");
    let meta = fs::symlink_metadata(&target).await.unwrap();
    assert!(meta.file_type().is_symlink());
    let resolved = fs::read_link(&target).await.unwrap();
    assert_eq!(resolved, sandbox.storage.join("The Matrix (1999)"));
    // Content reachable through the symlink.
    assert_eq!(read_file(&target.join("The Matrix.mkv")).await, "bytes");
}

#[tokio::test]
async fn symlink_movie_is_idempotent_on_repeat() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Inception/Inception.mkv"), "x").await;

    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    assert_eq!(
        manager.link_movie("Inception").await.unwrap(),
        LinkAction::Created
    );
    assert_eq!(
        manager.link_movie("Inception").await.unwrap(),
        LinkAction::AlreadyPresent
    );
}

#[tokio::test]
async fn symlink_movie_unlink_removes_the_link_only() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Arrival/Arrival.mkv"), "x").await;
    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    manager.link_movie("Arrival").await.unwrap();
    manager.unlink_movie("Arrival").await.unwrap();

    // Library target gone.
    assert!(!fs::try_exists(sandbox.library.join("Arrival"))
        .await
        .unwrap());
    // Storage untouched.
    assert!(fs::try_exists(sandbox.storage.join("Arrival/Arrival.mkv"))
        .await
        .unwrap());
}

#[tokio::test]
async fn unlink_movie_is_idempotent_when_missing() {
    let sandbox = Sandbox::new().await;
    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    // No link exists; unlink must succeed silently.
    manager.unlink_movie("Ghost").await.unwrap();
}

// ---------- movie hardlink (mirrored tree) ----------

#[tokio::test]
async fn hardlink_movie_mirrors_tree_and_links_files() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Dune (2021)/Dune.mkv"), "video").await;
    write_file(
        &sandbox.storage.join("Dune (2021)/featurettes/behind.mkv"),
        "extra",
    )
    .await;

    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Hardlink);
    let action = manager.link_movie("Dune (2021)").await.unwrap();
    assert_eq!(action, LinkAction::Created);

    // Target is a real directory, not a symlink.
    let meta = fs::symlink_metadata(sandbox.library.join("Dune (2021)"))
        .await
        .unwrap();
    assert!(meta.is_dir());
    assert!(!meta.file_type().is_symlink());

    // Files exist and hold the same content as the source.
    let linked = sandbox.library.join("Dune (2021)/Dune.mkv");
    assert_eq!(read_file(&linked).await, "video");
    let linked_extra = sandbox.library.join("Dune (2021)/featurettes/behind.mkv");
    assert_eq!(read_file(&linked_extra).await, "extra");

    // Same inode as source — true hardlink, not a copy.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let src_meta = std::fs::metadata(sandbox.storage.join("Dune (2021)/Dune.mkv")).unwrap();
        let tgt_meta = std::fs::metadata(&linked).unwrap();
        assert_eq!(src_meta.ino(), tgt_meta.ino());
    }
}

#[tokio::test]
async fn hardlink_movie_is_idempotent_on_repeat() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Tenet/Tenet.mkv"), "x").await;

    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Hardlink);
    assert_eq!(
        manager.link_movie("Tenet").await.unwrap(),
        LinkAction::Created
    );
    assert_eq!(
        manager.link_movie("Tenet").await.unwrap(),
        LinkAction::AlreadyPresent
    );
}

#[tokio::test]
async fn hardlink_movie_unlink_removes_mirror_and_empty_parents() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Sicario/Sicario.mkv"), "x").await;

    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Hardlink);
    manager.link_movie("Sicario").await.unwrap();
    manager.unlink_movie("Sicario").await.unwrap();

    assert!(!fs::try_exists(sandbox.library.join("Sicario"))
        .await
        .unwrap());
    // Source untouched.
    assert!(fs::try_exists(sandbox.storage.join("Sicario/Sicario.mkv"))
        .await
        .unwrap());
}

// ---------- episode symlink + hardlink ----------

#[tokio::test]
async fn symlink_episode_creates_file_symlink_and_parents() {
    let sandbox = Sandbox::new().await;
    write_file(
        &sandbox.storage.join("Breaking Bad/Season 01/S01E01.mkv"),
        "e1",
    )
    .await;

    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    let relative = Path::new("Breaking Bad/Season 01/S01E01.mkv");
    let action = manager.link_episode(relative).await.unwrap();
    assert_eq!(action, LinkAction::Created);

    let target = sandbox.library.join(relative);
    assert!(fs::symlink_metadata(&target)
        .await
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(read_file(&target).await, "e1");
}

#[tokio::test]
async fn hardlink_episode_creates_hardlink_with_same_inode() {
    let sandbox = Sandbox::new().await;
    let rel = Path::new("The Wire/Season 02/S02E01.mkv");
    write_file(&sandbox.storage.join(rel), "pilot").await;

    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Hardlink);
    let action = manager.link_episode(rel).await.unwrap();
    assert_eq!(action, LinkAction::Created);

    let src = sandbox.storage.join(rel);
    let tgt = sandbox.library.join(rel);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let s = std::fs::metadata(&src).unwrap();
        let t = std::fs::metadata(&tgt).unwrap();
        assert_eq!(s.ino(), t.ino());
    }
    assert_eq!(read_file(&tgt).await, "pilot");
}

#[tokio::test]
async fn episode_unlink_prunes_empty_season_but_not_library_root() {
    let sandbox = Sandbox::new().await;
    let rel = Path::new("Show/Season 01/S01E01.mkv");
    write_file(&sandbox.storage.join(rel), "x").await;

    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    manager.link_episode(rel).await.unwrap();
    manager.unlink_episode(rel).await.unwrap();

    // Season and series dirs cleaned up.
    assert!(!fs::try_exists(sandbox.library.join("Show")).await.unwrap());
    // Library root still present.
    assert!(fs::try_exists(&sandbox.library).await.unwrap());
}

#[tokio::test]
async fn episode_unlink_preserves_non_empty_sibling_directories() {
    let sandbox = Sandbox::new().await;
    let a = Path::new("Show/Season 01/S01E01.mkv");
    let b = Path::new("Show/Season 01/S01E02.mkv");
    write_file(&sandbox.storage.join(a), "a").await;
    write_file(&sandbox.storage.join(b), "b").await;

    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    manager.link_episode(a).await.unwrap();
    manager.link_episode(b).await.unwrap();
    manager.unlink_episode(a).await.unwrap();

    assert!(!fs::try_exists(sandbox.library.join(a)).await.unwrap());
    assert!(fs::try_exists(sandbox.library.join(b)).await.unwrap());
    assert!(fs::try_exists(sandbox.library.join("Show/Season 01"))
        .await
        .unwrap());
}

// ---------- cross-instance link (link_*_from) ----------

#[tokio::test]
async fn symlink_movie_from_foreign_storage_links_into_this_library() {
    // Two sandboxes simulate two instances with different storage but
    // sharing the same parent directory (so the test stays portable).
    let tmp = TempDir::new().unwrap();
    let primary_storage = tmp.path().join("primary-storage");
    let alt_storage = tmp.path().join("alt-storage");
    let alt_library = tmp.path().join("alt-library");
    fs::create_dir_all(&primary_storage).await.unwrap();
    fs::create_dir_all(&alt_storage).await.unwrap();
    fs::create_dir_all(&alt_library).await.unwrap();

    write_file(&primary_storage.join("Multi (2024)/Multi.mkv"), "video").await;

    let alt = LinkManager::from_instance(&InstanceConfig {
        name: "alt".to_owned(),
        kind: InstanceKind::Radarr,
        language: "en".to_owned(),
        url: "http://alt".to_owned(),
        api_key: "k".to_owned(),
        storage_path: alt_storage.clone(),
        library_path: alt_library.clone(),
        library_routes: vec![],
        link_strategy: LinkStrategy::Symlink,
        propagate_delete: true,
    });

    let foreign_source = primary_storage.join("Multi (2024)");
    let action = alt
        .link_movie_from(&foreign_source, "Multi (2024)")
        .await
        .unwrap();
    assert_eq!(action, LinkAction::Created);

    let target = alt_library.join("Multi (2024)");
    let resolved = fs::read_link(&target).await.unwrap();
    assert_eq!(resolved, foreign_source);
    // Content reachable through the alt-library symlink, but the file
    // physically lives under primary storage.
    assert_eq!(read_file(&target.join("Multi.mkv")).await, "video");
}

#[tokio::test]
async fn hardlink_episode_from_foreign_storage_inodes_match() {
    let tmp = TempDir::new().unwrap();
    let primary_storage = tmp.path().join("primary-storage");
    let alt_storage = tmp.path().join("alt-storage");
    let alt_library = tmp.path().join("alt-library");
    fs::create_dir_all(&primary_storage).await.unwrap();
    fs::create_dir_all(&alt_storage).await.unwrap();
    fs::create_dir_all(&alt_library).await.unwrap();

    let foreign_rel = Path::new("Show/Season 01/S01E01.mkv");
    write_file(&primary_storage.join(foreign_rel), "ep").await;

    let alt = LinkManager::from_instance(&InstanceConfig {
        name: "alt".to_owned(),
        kind: InstanceKind::Sonarr,
        language: "en".to_owned(),
        url: "http://alt".to_owned(),
        api_key: "k".to_owned(),
        storage_path: alt_storage.clone(),
        library_path: alt_library.clone(),
        library_routes: vec![],
        link_strategy: LinkStrategy::Hardlink,
        propagate_delete: true,
    });

    let foreign_source = primary_storage.join(foreign_rel);
    alt.link_episode_from(&foreign_source, foreign_rel)
        .await
        .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let s = std::fs::metadata(&foreign_source).unwrap();
        let t = std::fs::metadata(alt_library.join(foreign_rel)).unwrap();
        assert_eq!(s.ino(), t.ino());
    }
}

#[tokio::test]
async fn link_movie_from_rejects_unsafe_folder_name() {
    let sandbox = Sandbox::new().await;
    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    // Even with an explicit source path, the folder_name (used as the
    // relative target) must remain safe.
    let err = manager
        .link_movie_from(Path::new("/tmp/whatever"), "../escape")
        .await
        .unwrap_err();
    assert!(matches!(err, LinkError::InvalidRelativePath(_)));
}

// ---------- storage-aware probes (08b) ----------

#[tokio::test]
async fn is_last_hardlink_returns_false_for_symlink_strategy() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Show/S01E01.mkv"), "x").await;

    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    manager
        .link_episode(Path::new("Show/S01E01.mkv"))
        .await
        .unwrap();

    // Symlink instances always answer false: the concept does not apply.
    assert!(!manager
        .is_last_hardlink(Path::new("Show/S01E01.mkv"))
        .await
        .unwrap());
}

#[tokio::test]
async fn is_last_hardlink_returns_false_when_source_still_exists() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Show/S01E01.mkv"), "x").await;

    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Hardlink);
    manager
        .link_episode(Path::new("Show/S01E01.mkv"))
        .await
        .unwrap();

    // Two hardlinks to the same inode (storage + library) → nlink == 2.
    assert!(!manager
        .is_last_hardlink(Path::new("Show/S01E01.mkv"))
        .await
        .unwrap());
}

#[tokio::test]
async fn is_last_hardlink_returns_true_after_source_removed() {
    let sandbox = Sandbox::new().await;
    let source_rel = Path::new("Show/S01E01.mkv");
    write_file(&sandbox.storage.join(source_rel), "x").await;

    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Hardlink);
    manager.link_episode(source_rel).await.unwrap();
    fs::remove_file(sandbox.storage.join(source_rel))
        .await
        .unwrap();

    // Source gone — only the library hardlink owns the inode now.
    assert!(manager.is_last_hardlink(source_rel).await.unwrap());
}

#[tokio::test]
async fn is_last_hardlink_returns_false_when_path_missing() {
    let sandbox = Sandbox::new().await;
    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Hardlink);
    assert!(!manager
        .is_last_hardlink(Path::new("missing.mkv"))
        .await
        .unwrap());
}

#[tokio::test]
async fn resolves_into_returns_true_when_symlink_points_under_foreign_root() {
    let tmp = TempDir::new().unwrap();
    let foreign_storage = tmp.path().join("foreign-storage");
    let alt_storage = tmp.path().join("alt-storage");
    let alt_library = tmp.path().join("alt-library");
    for d in [&foreign_storage, &alt_storage, &alt_library] {
        fs::create_dir_all(d).await.unwrap();
    }
    write_file(&foreign_storage.join("Movie/movie.mkv"), "x").await;

    let alt = LinkManager::from_instance(&InstanceConfig {
        name: "alt".to_owned(),
        kind: InstanceKind::Radarr,
        language: "en".to_owned(),
        url: "http://alt".to_owned(),
        api_key: "k".to_owned(),
        storage_path: alt_storage,
        library_path: alt_library,
        library_routes: vec![],
        link_strategy: LinkStrategy::Symlink,
        propagate_delete: true,
    });

    alt.link_movie_from(&foreign_storage.join("Movie"), "Movie")
        .await
        .unwrap();

    assert!(alt
        .resolves_into(Path::new("Movie"), &foreign_storage)
        .await
        .unwrap());
    // Negative: the symlink does not resolve under an unrelated root.
    let unrelated = tmp.path().join("unrelated");
    assert!(!alt
        .resolves_into(Path::new("Movie"), &unrelated)
        .await
        .unwrap());
}

#[tokio::test]
async fn resolves_into_returns_false_for_hardlink_strategy() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Movie/movie.mkv"), "x").await;
    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Hardlink);
    manager.link_movie("Movie").await.unwrap();
    // Hardlink strategy: not a symlink, can't resolve, returns false.
    assert!(!manager
        .resolves_into(Path::new("Movie"), Path::new("/tmp"))
        .await
        .unwrap());
}

#[tokio::test]
async fn unlink_folder_works_for_a_series_subtree() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Show/Season 01/S01E01.mkv"), "a").await;
    write_file(&sandbox.storage.join("Show/Season 01/S01E02.mkv"), "b").await;
    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    manager
        .link_episode(Path::new("Show/Season 01/S01E01.mkv"))
        .await
        .unwrap();
    manager
        .link_episode(Path::new("Show/Season 01/S01E02.mkv"))
        .await
        .unwrap();

    // unlink_folder("Show") should remove the entire library/Show tree.
    manager.unlink_folder("Show").await.unwrap();
    assert!(!fs::try_exists(sandbox.library.join("Show")).await.unwrap());
}

// ---------- error paths ----------

#[tokio::test]
async fn link_movie_rejects_absolute_path() {
    let sandbox = Sandbox::new().await;
    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    let err = manager.link_movie("/etc/passwd").await.unwrap_err();
    assert!(matches!(err, LinkError::InvalidRelativePath(_)));
}

#[tokio::test]
async fn link_episode_rejects_parent_traversal() {
    let sandbox = Sandbox::new().await;
    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    let err = manager
        .link_episode(Path::new("../../etc/passwd"))
        .await
        .unwrap_err();
    assert!(matches!(err, LinkError::InvalidRelativePath(_)));
}

#[tokio::test]
async fn link_movie_errors_when_source_missing() {
    let sandbox = Sandbox::new().await;
    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    let err = manager.link_movie("Nothing Here").await.unwrap_err();
    assert!(matches!(err, LinkError::NotFound(_)));
}

#[tokio::test]
async fn link_movie_errors_when_source_is_a_file() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Weird"), "notadir").await;
    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    let err = manager.link_movie("Weird").await.unwrap_err();
    assert!(matches!(err, LinkError::ExpectedDirectory { .. }));
}

#[tokio::test]
async fn symlink_refuses_to_overwrite_unrelated_target() {
    let sandbox = Sandbox::new().await;
    write_file(&sandbox.storage.join("Movie/Movie.mkv"), "x").await;
    // Pre-existing bystander file at the target path.
    write_file(&sandbox.library.join("Movie"), "existing").await;

    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    let err = manager.link_movie("Movie").await.unwrap_err();
    assert!(matches!(err, LinkError::AlreadyExists { .. }));
    // Bystander untouched.
    assert_eq!(read_file(&sandbox.library.join("Movie")).await, "existing");
}

// ---------------------------------------------------------------------
// find_conflicting_episode_link — an entry at the exact name
// ---------------------------------------------------------------------

const EPISODE: &str = "Show/Season 1/Show.Multi.S01E01.mkv";

/// The other instance imported the same release first, so the library already
/// holds this exact filename, linked to that instance's copy (Poldark S01).
#[tokio::test]
async fn conflict_scan_reports_a_same_named_link_to_another_source() {
    let sandbox = Sandbox::new().await;
    let source = sandbox.storage.join(EPISODE);
    write_file(&source, "multi").await;
    let other_copy = sandbox.storage.join("other-instance").join(EPISODE);
    write_file(&other_copy, "multi").await;
    let entry = sandbox.library.join(EPISODE);
    fs::create_dir_all(entry.parent().unwrap()).await.unwrap();
    fs::symlink(&other_copy, &entry).await.unwrap();

    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    let conflict = manager
        .find_conflicting_episode_link(&source, Path::new(EPISODE), 1, 1)
        .await
        .unwrap();

    assert_eq!(conflict, Some(entry));
}

/// A re-import of the same file must stay a no-op, not a conflict with itself.
#[tokio::test]
async fn conflict_scan_ignores_the_same_named_link_to_this_source() {
    let sandbox = Sandbox::new().await;
    let source = sandbox.storage.join(EPISODE);
    write_file(&source, "multi").await;
    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    manager
        .link_episode_from(&source, Path::new(EPISODE))
        .await
        .unwrap();

    let conflict = manager
        .find_conflicting_episode_link(&source, Path::new(EPISODE), 1, 1)
        .await
        .unwrap();

    assert_eq!(conflict, None);
}

/// Under the hardlink strategy the library entry has no link target to read,
/// so "already this link" means the same inode.
#[tokio::test]
async fn hardlink_conflict_scan_ignores_the_same_inode() {
    let sandbox = Sandbox::new().await;
    let source = sandbox.storage.join(EPISODE);
    write_file(&source, "multi").await;
    let entry = sandbox.library.join(EPISODE);
    fs::create_dir_all(entry.parent().unwrap()).await.unwrap();
    fs::hard_link(&source, &entry).await.unwrap();

    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Hardlink);
    let conflict = manager
        .find_conflicting_episode_link(&source, Path::new(EPISODE), 1, 1)
        .await
        .unwrap();

    assert_eq!(conflict, None);
}

#[tokio::test]
async fn hardlink_conflict_scan_reports_a_different_file_under_the_same_name() {
    let sandbox = Sandbox::new().await;
    let source = sandbox.storage.join(EPISODE);
    write_file(&source, "multi").await;
    let entry = sandbox.library.join(EPISODE);
    write_file(&entry, "another release").await;

    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Hardlink);
    let conflict = manager
        .find_conflicting_episode_link(&source, Path::new(EPISODE), 1, 1)
        .await
        .unwrap();

    assert_eq!(conflict, Some(entry));
}

// ---------------------------------------------------------------------
// SxxEyy marker parsing — the de-dup key for episode links.
// ---------------------------------------------------------------------

#[test]
fn parses_season_episode_from_typical_release_names() {
    use super::parse_season_episode;

    assert_eq!(
        parse_season_episode("Rick.and.Morty.S09E05.1080p.WEB.h264-EDITH.mkv"),
        Some((9, 5))
    );
    assert_eq!(
        parse_season_episode("Rick and Morty S09E07 Mortgully 1080p-FLUX.mkv"),
        Some((9, 7))
    );
    // Lowercase, and a three-digit season.
    assert_eq!(parse_season_episode("show.s103e04.mkv"), Some((103, 4)));
    // Jellyfin-style naming.
    assert_eq!(
        parse_season_episode("Show - S01E11 - Ricksy Business.mkv"),
        Some((1, 11))
    );
}

#[test]
fn rejects_names_without_a_season_episode_marker() {
    use super::parse_season_episode;

    // The bare EZTV payload that Sonarr itself cannot parse.
    assert_eq!(parse_season_episode("info[EZTVx.to].mkv"), None);
    assert_eq!(parse_season_episode("movie.mkv"), None);
    // `S` not followed by digits, and `S<digits>` not followed by `E`.
    assert_eq!(parse_season_episode("Sabrina.mkv"), None);
    assert_eq!(parse_season_episode("S09.Complete.mkv"), None);
}

// ---------------------------------------------------------------------
// dedup_verdict — the single keep-policy shared by import + reconcile.
// ---------------------------------------------------------------------

#[cfg(test)]
mod dedup_policy {
    use super::super::{dedup_verdict, DedupVerdict};
    use crate::config::{InstanceConfig, InstanceKind, LinkStrategy};
    use std::path::PathBuf;

    fn inst(name: &str, language: &str) -> InstanceConfig {
        InstanceConfig {
            name: name.to_owned(),
            kind: InstanceKind::Sonarr,
            language: language.to_owned(),
            url: "http://localhost".to_owned(),
            api_key: "k".to_owned(),
            storage_path: PathBuf::from("/storage").join(name),
            library_path: PathBuf::from("/library").join(language),
            library_routes: vec![],
            link_strategy: LinkStrategy::Symlink,
            propagate_delete: true,
        }
    }

    #[test]
    fn no_incumbent_links() {
        let fr = inst("sonarr-fr", "fr");
        assert_eq!(dedup_verdict(None, &fr, &fr), DedupVerdict::Link);
    }

    #[test]
    fn an_instance_replaces_its_own_link() {
        let en = inst("sonarr-en", "en");
        // Same instance, even in a library whose language it does not speak.
        let fr_lib = inst("sonarr-fr", "fr");
        assert_eq!(
            dedup_verdict(Some(&en), &en, &en),
            DedupVerdict::Replace,
            "upgrade / re-import"
        );
        assert_eq!(
            dedup_verdict(Some(&en), &en, &fr_lib),
            DedupVerdict::Replace
        );
    }

    #[test]
    fn native_language_source_beats_foreign_one() {
        let fr = inst("sonarr-fr", "fr");
        let en = inst("sonarr-en", "en");
        // English library: the English instance's release evicts the fr MULTi.
        assert_eq!(dedup_verdict(Some(&fr), &en, &en), DedupVerdict::Replace);
        // ...and the reverse is skipped, so order does not matter.
        assert_eq!(dedup_verdict(Some(&en), &fr, &en), DedupVerdict::Skip);
    }

    #[test]
    fn ties_and_unresolvable_owners_keep_the_incumbent() {
        let fr = inst("sonarr-fr", "fr");
        let en = inst("sonarr-en", "en");
        let other_fr = inst("sonarr-fr2", "fr");
        // Both native -> incumbent stays.
        assert_eq!(dedup_verdict(Some(&fr), &other_fr, &fr), DedupVerdict::Skip);
        // Neither native (spanish library, say) -> incumbent stays.
        let es_lib = inst("sonarr-es", "es");
        assert_eq!(dedup_verdict(Some(&fr), &en, &es_lib), DedupVerdict::Skip);
    }
}

// ---------- unlink_folder_keeping ----------

/// A sandbox with a second, foreign storage root beside the library.
async fn sandbox_with_foreign() -> (Sandbox, PathBuf) {
    let sandbox = Sandbox::new().await;
    let foreign = sandbox.library.parent().unwrap().join("foreign");
    fs::create_dir_all(&foreign).await.unwrap();
    (sandbox, foreign)
}

#[tokio::test]
async fn unlink_folder_keeping_removes_an_own_top_level_symlink() {
    let (sandbox, foreign) = sandbox_with_foreign().await;
    write_file(&sandbox.storage.join("Movie/movie.mkv"), "x").await;
    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    manager.link_movie("Movie").await.unwrap();

    let kept = manager
        .unlink_folder_keeping("Movie", &[foreign])
        .await
        .unwrap();

    assert_eq!(kept, 0);
    assert!(!fs::try_exists(sandbox.library.join("Movie")).await.unwrap());
}

#[tokio::test]
async fn unlink_folder_keeping_prunes_a_tree_left_empty() {
    let (sandbox, foreign) = sandbox_with_foreign().await;
    write_file(&sandbox.storage.join("Show/Season 01/S01E01.mkv"), "x").await;
    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    manager
        .link_episode(Path::new("Show/Season 01/S01E01.mkv"))
        .await
        .unwrap();

    let kept = manager
        .unlink_folder_keeping("Show", &[foreign])
        .await
        .unwrap();

    assert_eq!(kept, 0);
    assert!(!fs::try_exists(sandbox.library.join("Show")).await.unwrap());
    assert!(fs::try_exists(&sandbox.library).await.unwrap());
}

#[tokio::test]
async fn unlink_folder_keeping_returns_zero_for_a_missing_folder() {
    let (sandbox, foreign) = sandbox_with_foreign().await;
    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    assert_eq!(
        manager
            .unlink_folder_keeping("Nothing", &[foreign])
            .await
            .unwrap(),
        0
    );
}

/// A hand-placed fallback link is often relative; it still points into
/// the foreign storage and must survive.
#[tokio::test]
async fn unlink_folder_keeping_keeps_a_relative_link_into_a_kept_root() {
    let (sandbox, foreign) = sandbox_with_foreign().await;
    write_file(&foreign.join("Show/Season 01/S01E02.mkv"), "theirs").await;
    write_file(&sandbox.storage.join("Show/Season 01/S01E01.mkv"), "ours").await;
    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);
    manager
        .link_episode(Path::new("Show/Season 01/S01E01.mkv"))
        .await
        .unwrap();
    let season = sandbox.library.join("Show/Season 01");
    std::os::unix::fs::symlink(
        "../../../foreign/Show/Season 01/S01E02.mkv",
        season.join("S01E02.mkv"),
    )
    .unwrap();

    let kept = manager
        .unlink_folder_keeping("Show", &[foreign])
        .await
        .unwrap();

    assert_eq!(kept, 1);
    assert_eq!(read_file(&season.join("S01E02.mkv")).await, "theirs");
    assert!(!fs::try_exists(season.join("S01E01.mkv")).await.unwrap());
}

#[tokio::test]
async fn resolves_into_follows_a_relative_symlink() {
    let (sandbox, foreign) = sandbox_with_foreign().await;
    write_file(&foreign.join("Show/Season 01/S01E02.mkv"), "theirs").await;
    let season = sandbox.library.join("Show/Season 01");
    fs::create_dir_all(&season).await.unwrap();
    std::os::unix::fs::symlink(
        "../../../foreign/Show/Season 01/S01E02.mkv",
        season.join("S01E02.mkv"),
    )
    .unwrap();
    let manager = sandbox.manager(InstanceKind::Sonarr, LinkStrategy::Symlink);

    assert!(manager
        .resolves_into(Path::new("Show/Season 01/S01E02.mkv"), &foreign)
        .await
        .unwrap());
}

#[tokio::test]
async fn unlink_folder_keeping_keeps_a_top_level_link_into_a_kept_root() {
    let (sandbox, foreign) = sandbox_with_foreign().await;
    write_file(&foreign.join("Movie/movie.mkv"), "theirs").await;
    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    manager
        .link_movie_from(&foreign.join("Movie"), "Movie")
        .await
        .unwrap();

    let kept = manager
        .unlink_folder_keeping("Movie", &[foreign])
        .await
        .unwrap();

    assert_eq!(kept, 1);
    assert_eq!(
        read_file(&sandbox.library.join("Movie/movie.mkv")).await,
        "theirs"
    );
}

#[tokio::test]
async fn unlink_folder_keeping_does_not_keep_an_absolute_link_that_climbs_out() {
    let (sandbox, foreign) = sandbox_with_foreign().await;
    write_file(&sandbox.storage.join("Movie/movie.mkv"), "ours").await;
    let manager = sandbox.manager(InstanceKind::Radarr, LinkStrategy::Symlink);
    let climbing = foreign.join("..").join("storage").join("Movie");
    std::os::unix::fs::symlink(&climbing, sandbox.library.join("Movie")).unwrap();

    let kept = manager
        .unlink_folder_keeping("Movie", &[foreign])
        .await
        .unwrap();

    assert_eq!(kept, 0);
    assert!(!fs::try_exists(sandbox.library.join("Movie")).await.unwrap());
}

// ---------------------------------------------------------------------
// Tag routes — a routed title lives under its route's root only.
// ---------------------------------------------------------------------

#[cfg(test)]
mod routes {
    use super::super::LinkManager;
    use crate::config::{InstanceConfig, InstanceKind, LibraryRoute, LinkStrategy};
    use std::path::{Path, PathBuf};

    fn manager() -> LinkManager {
        LinkManager::from_instance(&InstanceConfig {
            name: "radarr-fr".to_owned(),
            kind: InstanceKind::Radarr,
            language: "fr".to_owned(),
            url: "http://localhost".to_owned(),
            api_key: "k".to_owned(),
            storage_path: PathBuf::from("/storage/fr"),
            library_path: PathBuf::from("/library/movies/fr"),
            library_routes: vec![
                LibraryRoute {
                    tag: "kids".to_owned(),
                    library_path: PathBuf::from("/library/kids/movies/fr"),
                    propagate_add: true,
                },
                LibraryRoute {
                    tag: "anime".to_owned(),
                    library_path: PathBuf::from("/library/anime/fr"),
                    propagate_add: true,
                },
            ],
            link_strategy: LinkStrategy::Symlink,
            propagate_delete: true,
        })
    }

    fn tags(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|l| (*l).to_owned()).collect()
    }

    fn roots(managers: &[LinkManager]) -> Vec<&Path> {
        managers.iter().map(LinkManager::library_root).collect()
    }

    #[test]
    fn untagged_title_takes_the_default_root() {
        let mgr = manager().for_tags(&tags(&["4k"]));
        assert_eq!(mgr.library_root(), Path::new("/library/movies/fr"));
    }

    #[test]
    fn tag_matches_case_insensitively() {
        let mgr = manager().for_tags(&tags(&["Kids"]));
        assert_eq!(mgr.library_root(), Path::new("/library/kids/movies/fr"));
    }

    #[test]
    fn first_configured_route_wins_over_tag_order() {
        let mgr = manager().for_tags(&tags(&["anime", "kids"]));
        assert_eq!(mgr.library_root(), Path::new("/library/kids/movies/fr"));
    }

    #[test]
    fn every_root_lists_the_default_first_and_other_roots_skip_the_current() {
        let mgr = manager().for_tags(&tags(&["kids"]));
        assert_eq!(
            roots(&mgr.every_root()),
            [
                Path::new("/library/movies/fr"),
                Path::new("/library/kids/movies/fr"),
                Path::new("/library/anime/fr"),
            ]
        );
        assert_eq!(
            roots(&mgr.other_roots()),
            [
                Path::new("/library/movies/fr"),
                Path::new("/library/anime/fr")
            ]
        );
    }
}

// ---------- prune at the other roots (library routes) ----------

mod prune {
    use super::{write_file, InstanceConfig, InstanceKind, LinkManager, LinkStrategy};
    use crate::config::LibraryRoute;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;
    use tokio::fs;

    /// One library (default root + kids root), fed by its own storage
    /// and by a sibling's storage.
    struct Rig {
        _tmp: TempDir,
        own: PathBuf,
        sibling: PathBuf,
        default_root: PathBuf,
        kids_root: PathBuf,
    }

    impl Rig {
        async fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let p = |s: &str| tmp.path().join(s);
            let rig = Self {
                own: p("storage/en"),
                sibling: p("storage/fr"),
                default_root: p("library/en"),
                kids_root: p("library/kids/en"),
                _tmp: tmp,
            };
            for dir in [&rig.own, &rig.sibling, &rig.default_root, &rig.kids_root] {
                fs::create_dir_all(dir).await.unwrap();
            }
            rig
        }

        fn kids(&self, kind: InstanceKind, strategy: LinkStrategy) -> LinkManager {
            LinkManager::from_instance(&InstanceConfig {
                name: "en".to_owned(),
                kind,
                language: "en".to_owned(),
                url: "http://localhost".to_owned(),
                api_key: "k".to_owned(),
                storage_path: self.own.clone(),
                library_path: self.default_root.clone(),
                library_routes: vec![LibraryRoute {
                    tag: "kids".to_owned(),
                    library_path: self.kids_root.clone(),
                    propagate_add: true,
                }],
                link_strategy: strategy,
                propagate_delete: true,
            })
            .for_tags(&["kids".to_owned()])
        }
    }

    async fn exists(path: &Path) -> bool {
        fs::symlink_metadata(path).await.is_ok()
    }

    #[tokio::test]
    async fn movie_prune_removes_this_source_and_keeps_a_sibling_link() {
        let rig = Rig::new().await;
        let mgr = rig.kids(InstanceKind::Radarr, LinkStrategy::Symlink);
        let fr_cars = rig.sibling.join("Cars (2006)");
        write_file(&fr_cars.join("cars.mkv"), "fr").await;
        let en_cars = rig.own.join("Cars (2006)");
        write_file(&en_cars.join("cars.mkv"), "en").await;

        // Retagged on fr: fr's link moves. en's own untagged copy, linked
        // at the default root, is not fr's to remove.
        fs::symlink(&en_cars, rig.default_root.join("Cars (2006)"))
            .await
            .unwrap();
        mgr.link_movie_from(&fr_cars, "Cars (2006)").await.unwrap();
        mgr.prune_movie_elsewhere(&fr_cars, "Cars (2006)")
            .await
            .unwrap();
        assert!(exists(&rig.default_root.join("Cars (2006)")).await);

        // Its own link at the default root does go.
        fs::remove_file(rig.default_root.join("Cars (2006)"))
            .await
            .unwrap();
        fs::symlink(&fr_cars, rig.default_root.join("Cars (2006)"))
            .await
            .unwrap();
        mgr.prune_movie_elsewhere(&fr_cars, "Cars (2006)")
            .await
            .unwrap();
        assert!(!exists(&rig.default_root.join("Cars (2006)")).await);
        assert!(exists(&rig.kids_root.join("Cars (2006)")).await);
    }

    #[tokio::test]
    async fn episode_prune_removes_an_older_release_and_keeps_a_sibling_one() {
        let rig = Rig::new().await;
        let mgr = rig.kids(InstanceKind::Sonarr, LinkStrategy::Symlink);
        let season = "Bluey/Season 01";
        let new_rel = PathBuf::from(format!("{season}/Bluey.S01E01.NEW.mkv"));
        let source = rig.own.join(&new_rel);
        write_file(&source, "new").await;
        let old_dir = rig.default_root.join(season);
        fs::create_dir_all(&old_dir).await.unwrap();
        // The upgrade deleted the old release from storage: its link dangles.
        fs::symlink(
            rig.own.join(format!("{season}/Bluey.S01E01.OLD.mkv")),
            old_dir.join("Bluey.S01E01.OLD.mkv"),
        )
        .await
        .unwrap();
        let sibling_file = rig.sibling.join(format!("{season}/Bluey.S01E02.FR.mkv"));
        write_file(&sibling_file, "fr").await;
        fs::symlink(&sibling_file, old_dir.join("Bluey.S01E02.FR.mkv"))
            .await
            .unwrap();
        let other_episode = rig.own.join(format!("{season}/Bluey.S01E03.mkv"));
        write_file(&other_episode, "e3").await;
        fs::symlink(&other_episode, old_dir.join("Bluey.S01E03.mkv"))
            .await
            .unwrap();

        mgr.link_episode_from(&source, &new_rel).await.unwrap();
        mgr.prune_episode_elsewhere(&source, &new_rel)
            .await
            .unwrap();

        assert!(!exists(&old_dir.join("Bluey.S01E01.OLD.mkv")).await);
        assert!(exists(&old_dir.join("Bluey.S01E02.FR.mkv")).await);
        // Another episode of the series moves at its own import.
        assert!(exists(&old_dir.join("Bluey.S01E03.mkv")).await);
        assert!(exists(&rig.kids_root.join(&new_rel)).await);
    }

    #[tokio::test]
    async fn hardlink_movie_prune_needs_a_shared_inode() {
        let rig = Rig::new().await;
        let mgr = rig.kids(InstanceKind::Radarr, LinkStrategy::Hardlink);
        let up = rig.own.join("Up (2009)");
        write_file(&up.join("up.mkv"), "up").await;
        let foreign = rig.default_root.join("Up (2009)");
        write_file(&foreign.join("up.mkv"), "another copy").await;

        mgr.link_movie_from(&up, "Up (2009)").await.unwrap();
        mgr.prune_movie_elsewhere(&up, "Up (2009)").await.unwrap();
        assert!(exists(&foreign).await, "a mirror of another file stayed");

        fs::remove_dir_all(&foreign).await.unwrap();
        fs::create_dir_all(&foreign).await.unwrap();
        fs::hard_link(up.join("up.mkv"), foreign.join("up.mkv"))
            .await
            .unwrap();
        mgr.prune_movie_elsewhere(&up, "Up (2009)").await.unwrap();
        assert!(!exists(&foreign).await);
        assert!(exists(&up.join("up.mkv")).await);
    }
}
