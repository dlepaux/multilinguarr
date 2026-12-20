//! Validated, resolved configuration types shared across the crate.
//!
//! These types are constructed by [`super::loader`] and then wrapped in
//! `Arc<Config>` for cheap sharing across async tasks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Instance engine — Radarr or Sonarr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstanceKind {
    Radarr,
    Sonarr,
}

/// Linking strategy between the arr storage tree and the media library tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkStrategy {
    Symlink,
    Hardlink,
}

/// Fully validated, secret-resolved configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    pub log_level: String,
    pub media_base_path: PathBuf,
    pub database_path: PathBuf,
    pub api_key: String,
    pub queue: QueueConfig,
    pub languages: LanguagesConfig,
    pub instances: Vec<InstanceConfig>,
    pub jellyfin: Option<JellyfinConfig>,
}

#[derive(Debug, Clone)]
pub struct QueueConfig {
    pub concurrency: usize,
}

#[derive(Debug, Clone)]
pub struct LanguagesConfig {
    pub primary: String,
    pub alternates: Vec<String>,
    pub definitions: HashMap<String, LanguageDefinition>,
}

#[derive(Debug, Clone)]
pub struct LanguageDefinition {
    pub iso_639_1: Vec<String>,
    pub iso_639_2: Vec<String>,
    pub radarr_id: u32,
    pub sonarr_id: u32,
}

#[derive(Debug, Clone)]
pub struct InstanceConfig {
    pub name: String,
    pub kind: InstanceKind,
    pub language: String,
    pub url: String,
    pub api_key: String,
    pub storage_path: PathBuf,
    pub library_path: PathBuf,
    /// Extra library roots, each serving the titles that carry one arr tag
    /// (for example a `kids` tag routed to a kids library). A routed title
    /// is linked under its route's root only, never under `library_path`.
    pub library_routes: Vec<LibraryRoute>,
    pub link_strategy: LinkStrategy,
    /// When `true`, deletes on this instance fan out to other
    /// instances via the arr API. Defaults to `true`. See story 08b.
    pub propagate_delete: bool,
}

/// A library root for the titles carrying `tag` in the arr.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryRoute {
    /// The arr tag label, matched case-insensitively.
    pub tag: String,
    pub library_path: PathBuf,
    /// When `false`, a title carrying `tag` is never cross-added to the
    /// other-language instances: that library is served in this
    /// instance's language only (MED-114: French only for kids).
    #[serde(default = "default_true")]
    pub propagate_add: bool,
}

const fn default_true() -> bool {
    true
}

impl InstanceConfig {
    /// The library root a title with these arr tag labels belongs in.
    /// See [`route_root`].
    #[must_use]
    pub fn library_root_for(&self, tags: &[String]) -> &Path {
        route_root(&self.library_path, &self.library_routes, tags)
    }

    /// Every library root of this instance, the default one first.
    pub fn library_roots(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.library_path.as_path())
            .chain(self.library_routes.iter().map(|r| r.library_path.as_path()))
    }
}

/// The first route whose tag the title carries, else `default`. Routes
/// are ordered, so a title carrying two routed tags lands in the first
/// one configured.
#[must_use]
pub fn route_root<'a>(default: &'a Path, routes: &'a [LibraryRoute], tags: &[String]) -> &'a Path {
    routes
        .iter()
        .find(|route| tags.iter().any(|t| t.eq_ignore_ascii_case(&route.tag)))
        .map_or(default, |route| route.library_path.as_path())
}

/// The tag of the first route with `propagate_add = false` that the title
/// carries: such a title stays in this instance's language only.
#[must_use]
pub fn add_blocking_route<'a>(routes: &'a [LibraryRoute], tags: &[String]) -> Option<&'a str> {
    routes
        .iter()
        .filter(|route| !route.propagate_add)
        .find(|route| tags.iter().any(|t| t.eq_ignore_ascii_case(&route.tag)))
        .map(|route| route.tag.as_str())
}

#[derive(Debug, Clone)]
pub struct JellyfinConfig {
    pub url: String,
    pub api_key: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_route_without_propagate_add_keeps_cross_adding() {
        // Routes saved before MED-114 have no `propagate_add` in their JSON.
        let routes: Vec<LibraryRoute> =
            serde_json::from_str(r#"[{"tag":"kids","library_path":"/kids"}]"#).unwrap();
        assert!(routes[0].propagate_add);
        assert_eq!(add_blocking_route(&routes, &["kids".to_owned()]), None);
    }

    #[test]
    fn a_french_only_route_blocks_only_titles_carrying_its_tag() {
        let routes = vec![LibraryRoute {
            tag: "kids".to_owned(),
            library_path: PathBuf::from("/kids"),
            propagate_add: false,
        }];
        assert_eq!(
            add_blocking_route(&routes, &["Kids".to_owned()]),
            Some("kids")
        );
        assert_eq!(add_blocking_route(&routes, &["4k".to_owned()]), None);
        assert_eq!(add_blocking_route(&routes, &[]), None);
    }
}
