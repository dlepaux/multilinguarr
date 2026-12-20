//! Story 08a tests — Radarr + Sonarr Download handler matrix.
//!
//! Each test builds a self-contained fixture: a tempdir for two
//! instances (one primary, one alternate), wiremock servers backing
//! the arr APIs, and a `HandlerRegistry` constructed from the same
//! Config the production code would use. Filesystem state is
//! asserted directly through `tokio::fs`.
//!
//! Coverage:
//! - Radarr Download: primary multi-audio, primary single, alt multi, alt single
//! - Sonarr Download: same four branches at episode level
//! - `isUpgrade = true` removes the prior link before re-linking
//! - Undetermined-language guard short-circuits cleanly
//! - Unknown instance returns a permanent error
//! - `JobProcessor` dispatch round-trip via `process(Job)`

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use serde_json::json;
use tempfile::TempDir;
use tokio::fs;
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::delete::{
    handle_radarr_movie_delete, handle_radarr_movie_file_delete, handle_sonarr_episode_file_delete,
    handle_sonarr_series_delete,
};
use super::import::{handle_radarr_download, handle_sonarr_download};
use super::registry::HandlerRegistry;
use super::HandlerError;
use crate::config::{
    Config, InstanceConfig, InstanceKind, JellyfinConfig, LanguageDefinition, LanguagesConfig,
    LibraryRoute, LinkStrategy, QueueConfig,
};
use crate::db::Database;
use crate::detection::{AudioStream, DetectionError, FfprobeProber, LanguageDetector, ProbeReport};
use crate::jellyfin::NoopMediaServer;
use crate::queue::{JobPayload, JobProcessor, JobStore, ProcessOutcome};
use crate::webhook::{
    RadarrDownload, RadarrEvent, RadarrMovieDelete, RadarrMovieFileDelete, RadarrMovieFileRef,
    RadarrMovieRef, RadarrWebhookJob, SonarrDownload, SonarrEpisodeFileDelete,
    SonarrEpisodeFileRef, SonarrEpisodeRef, SonarrEvent, SonarrSeriesDelete, SonarrSeriesRef,
    SonarrWebhookJob,
};

// =====================================================================
// Fixture
// =====================================================================

struct Rig {
    tmp: TempDir,
    primary_storage: PathBuf,
    primary_library: PathBuf,
    alt_storage: PathBuf,
    alt_library: PathBuf,
    primary_server: MockServer,
    alt_server: MockServer,
}

impl Rig {
    async fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let primary_storage = tmp.path().join("radarr-fr-storage");
        let primary_library = tmp.path().join("radarr-fr-library");
        let alt_storage = tmp.path().join("radarr-en-storage");
        let alt_library = tmp.path().join("radarr-en-library");
        for d in [
            &primary_storage,
            &primary_library,
            &alt_storage,
            &alt_library,
        ] {
            fs::create_dir_all(d).await.unwrap();
        }
        let primary_server = MockServer::start().await;
        let alt_server = MockServer::start().await;
        Self {
            tmp,
            primary_storage,
            primary_library,
            alt_storage,
            alt_library,
            primary_server,
            alt_server,
        }
    }

    /// Build a Radarr-flavoured config + matching registry. The first
    /// instance is the FR primary, the second is the EN alternate.
    fn config_radarr(&self) -> Config {
        let mut defs = HashMap::new();
        defs.insert(
            "fr".to_owned(),
            LanguageDefinition {
                iso_639_1: vec!["fr".to_owned()],
                iso_639_2: vec!["fra".to_owned()],
                radarr_id: 2,
                sonarr_id: 2,
            },
        );
        defs.insert(
            "en".to_owned(),
            LanguageDefinition {
                iso_639_1: vec!["en".to_owned()],
                iso_639_2: vec!["eng".to_owned()],
                radarr_id: 1,
                sonarr_id: 1,
            },
        );
        Config {
            port: 3100,
            log_level: "info".to_owned(),
            media_base_path: self.tmp.path().to_path_buf(),
            database_path: ":memory:".into(),
            api_key: "root".to_owned(),
            queue: QueueConfig { concurrency: 2 },
            languages: LanguagesConfig {
                primary: "fr".to_owned(),
                alternates: vec!["en".to_owned()],
                definitions: defs,
            },
            instances: vec![
                InstanceConfig {
                    name: "radarr-fr".to_owned(),
                    kind: InstanceKind::Radarr,
                    language: "fr".to_owned(),
                    url: self.primary_server.uri(),
                    api_key: "k1".to_owned(),
                    storage_path: self.primary_storage.clone(),
                    library_path: self.primary_library.clone(),
                    library_routes: vec![],
                    link_strategy: LinkStrategy::Symlink,
                    propagate_delete: true,
                },
                InstanceConfig {
                    name: "radarr-en".to_owned(),
                    kind: InstanceKind::Radarr,
                    language: "en".to_owned(),
                    url: self.alt_server.uri(),
                    api_key: "k2".to_owned(),
                    storage_path: self.alt_storage.clone(),
                    library_path: self.alt_library.clone(),
                    library_routes: vec![],
                    link_strategy: LinkStrategy::Symlink,
                    propagate_delete: true,
                },
            ],
            jellyfin: None::<JellyfinConfig>,
        }
    }

    fn config_sonarr(&self) -> Config {
        let mut cfg = self.config_radarr();
        cfg.instances[0].name = "sonarr-fr".to_owned();
        cfg.instances[0].kind = InstanceKind::Sonarr;
        cfg.instances[1].name = "sonarr-en".to_owned();
        cfg.instances[1].kind = InstanceKind::Sonarr;
        cfg
    }

    fn registry(cfg: Config, streams: Vec<AudioStream>) -> HandlerRegistry<StubFfprobe> {
        Self::registry_with_probe(cfg, ProbeReport::audio_only(streams))
    }

    fn registry_with_probe(cfg: Config, probe: ProbeReport) -> HandlerRegistry<StubFfprobe> {
        let languages = Arc::new(cfg.languages.clone());
        let detector = LanguageDetector::new(languages, StubFfprobe(probe));
        HandlerRegistry::build(Arc::new(cfg), detector, Arc::new(NoopMediaServer))
            .expect("registry")
    }
}

/// Stub ffprobe that returns a pre-configured report for any path.
#[derive(Debug, Clone)]
struct StubFfprobe(ProbeReport);

impl FfprobeProber for StubFfprobe {
    fn probe(
        &self,
        _path: &Path,
        _timeout: std::time::Duration,
    ) -> impl std::future::Future<Output = Result<ProbeReport, DetectionError>> + Send {
        std::future::ready(Ok(self.0.clone()))
    }
}

// ---- helpers ----------------------------------------------------------

fn multi_audio_streams() -> Vec<AudioStream> {
    vec![
        AudioStream {
            language: Some("eng".to_owned()),
            channels: None,
            is_commentary: false,
        },
        AudioStream {
            language: Some("fra".to_owned()),
            channels: None,
            is_commentary: false,
        },
    ]
}

fn fr_only_streams() -> Vec<AudioStream> {
    vec![AudioStream {
        language: Some("fra".to_owned()),
        channels: None,
        is_commentary: false,
    }]
}

fn en_only_streams() -> Vec<AudioStream> {
    vec![AudioStream {
        language: Some("eng".to_owned()),
        channels: None,
        is_commentary: false,
    }]
}

fn no_streams() -> Vec<AudioStream> {
    vec![]
}

async fn write_movie_file(folder: &Path, contents: &str) {
    fs::create_dir_all(folder).await.unwrap();
    fs::write(folder.join("movie.mkv"), contents).await.unwrap();
}

async fn write_episode_file(series_dir: &Path, contents: &str) {
    let path = series_dir.join("Season 01");
    fs::create_dir_all(&path).await.unwrap();
    fs::write(path.join("S01E01.mkv"), contents).await.unwrap();
}

// ---- canned events --------------------------------------------------

fn radarr_download_event(folder_path: &str, file_path: &str) -> RadarrDownload {
    RadarrDownload {
        movie: Some(RadarrMovieRef {
            id: 1,
            title: "Test Movie".to_owned(),
            year: 2024,
            tmdb_id: 42,
            folder_path: Some(folder_path.to_owned()),
            ..Default::default()
        }),
        movie_file: Some(RadarrMovieFileRef {
            id: 11,
            path: Some(file_path.to_owned()),
            relative_path: Some("movie.mkv".to_owned()),
            ..Default::default()
        }),
        is_upgrade: false,
    }
}

fn sonarr_download_event(series_path: &str, episode_path: &str) -> SonarrDownload {
    SonarrDownload {
        series: Some(SonarrSeriesRef {
            id: 7,
            title: "Show".to_owned(),
            tvdb_id: 81189,
            path: Some(series_path.to_owned()),
            ..Default::default()
        }),
        episodes: vec![SonarrEpisodeRef {
            id: 1,
            episode_number: 1,
            season_number: 1,
            ..Default::default()
        }],
        episode_file: Some(SonarrEpisodeFileRef {
            id: 100,
            path: Some(episode_path.to_owned()),
            relative_path: Some("Season 01/S01E01.mkv".to_owned()),
            ..Default::default()
        }),
        is_upgrade: false,
    }
}

// ---- wiremock builders for cross-instance propagation ----------------

async fn mount_radarr_lookup_empty(server: &MockServer, api_key: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v3/movie"))
        .and(query_param("tmdbId", "42"))
        .and(header("X-Api-Key", api_key))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(server)
        .await;
}

async fn mount_radarr_lookup_existing(
    server: &MockServer,
    api_key: &str,
    internal_id: u32,
    has_file: bool,
) {
    let body = json!([{
        "id": internal_id,
        "title": "Test Movie",
        "year": 2024,
        "tmdbId": 42,
        "qualityProfileId": 1,
        "hasFile": has_file
    }]);
    Mock::given(method("GET"))
        .and(path("/api/v3/movie"))
        .and(query_param("tmdbId", "42"))
        .and(header("X-Api-Key", api_key))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

async fn mount_radarr_quality_and_root(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v3/qualityprofile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "id": 7, "name": "HD" }])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/rootfolder"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "path": "/movies-en" }])))
        .mount(server)
        .await;
}

async fn mount_radarr_add(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/api/v3/movie"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": 999,
            "title": "Test Movie",
            "year": 2024,
            "tmdbId": 42,
            "qualityProfileId": 7,
            "hasFile": false
        })))
        .mount(server)
        .await;
}

/// Mount the cascade's DELETE, expected exactly `times` times: wiremock
/// verifies the count when the server drops at the end of the test.
async fn mount_radarr_delete(server: &MockServer, internal_id: u32, times: u64) {
    Mock::given(method("DELETE"))
        .and(path(format!("/api/v3/movie/{internal_id}")))
        .respond_with(ResponseTemplate::new(200))
        .expect(times)
        .mount(server)
        .await;
}

async fn mount_sonarr_lookup_empty(server: &MockServer, api_key: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v3/series"))
        .and(query_param("tvdbId", "81189"))
        .and(header("X-Api-Key", api_key))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(server)
        .await;
}

/// Mount source Sonarr series lookup — returns series with season data
/// so `propagate_add_series` can copy season monitoring to the target.
async fn mount_sonarr_source_series(server: &MockServer, api_key: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v3/series"))
        .and(query_param("tvdbId", "81189"))
        .and(header("X-Api-Key", api_key))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 7,
            "title": "Show",
            "tvdbId": 81189,
            "qualityProfileId": 7,
            "seasonFolder": true,
            "monitored": true,
            "seasons": [
                { "seasonNumber": 1, "monitored": true }
            ]
        }])))
        .mount(server)
        .await;
}

async fn mount_sonarr_quality_root_and_add(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v3/qualityprofile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "id": 7, "name": "HD" }])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/rootfolder"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "path": "/tv-en" }])))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v3/series"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": 999,
            "title": "Show",
            "tvdbId": 81189,
            "qualityProfileId": 7,
            "seasonFolder": true,
            "monitored": true,
            "seasons": []
        })))
        .mount(server)
        .await;
}

// =====================================================================
// Radarr import matrix
// =====================================================================

#[tokio::test]
async fn radarr_primary_multi_audio_links_into_both_libraries() {
    let rig = Rig::new().await;
    let folder = rig.primary_storage.join("Multi (2024)");
    write_movie_file(&folder, "video").await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, multi_audio_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    // Both libraries got a link to the same source.
    let primary_link = rig.primary_library.join("Multi (2024)/movie.mkv");
    let alt_link = rig.alt_library.join("Multi (2024)/movie.mkv");
    assert_eq!(fs::read_to_string(&primary_link).await.unwrap(), "video");
    assert_eq!(fs::read_to_string(&alt_link).await.unwrap(), "video");
}

#[tokio::test]
async fn radarr_primary_single_language_links_only_primary_library() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("FR Only (2024)");
    write_movie_file(&folder, "fr-video").await;

    // Cross-instance add propagation: alt has no copy yet.
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    assert!(
        fs::try_exists(rig.primary_library.join("FR Only (2024)/movie.mkv"))
            .await
            .unwrap()
    );
    assert!(!fs::try_exists(rig.alt_library.join("FR Only (2024)"))
        .await
        .unwrap());
}

#[tokio::test]
async fn radarr_alternate_multi_audio_only_links_alternate_library() {
    let rig = Rig::new().await;
    // Source file lives under the ALT instance's storage (this is an
    // alternate import scenario).
    let folder = rig.alt_storage.join("Alt Multi (2024)");
    write_movie_file(&folder, "alt-video").await;

    let cfg = rig.config_radarr();
    let alternate = cfg.instances[1].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, multi_audio_streams());

    handle_radarr_download(&alternate, &event, &registry)
        .await
        .unwrap();

    // Alt library has the link.
    assert!(
        fs::try_exists(rig.alt_library.join("Alt Multi (2024)/movie.mkv"))
            .await
            .unwrap()
    );
    // Primary library does NOT — alternate imports never write to primary.
    assert!(
        !fs::try_exists(rig.primary_library.join("Alt Multi (2024)"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn radarr_alternate_single_language_links_alternate_only() {
    let rig = Rig::new().await;
    let folder = rig.alt_storage.join("EN Only (2024)");
    write_movie_file(&folder, "en-video").await;

    let cfg = rig.config_radarr();
    let alternate = cfg.instances[1].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, en_only_streams());

    handle_radarr_download(&alternate, &event, &registry)
        .await
        .unwrap();

    assert!(
        fs::try_exists(rig.alt_library.join("EN Only (2024)/movie.mkv"))
            .await
            .unwrap()
    );
    assert!(!fs::try_exists(rig.primary_library.join("EN Only (2024)"))
        .await
        .unwrap());
}

// =====================================================================
// Sonarr import matrix
// =====================================================================

#[tokio::test]
async fn sonarr_primary_multi_audio_links_episode_into_both_libraries() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "ep").await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, multi_audio_streams());

    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    let rel = "Show/Season 01/S01E01.mkv";
    assert!(fs::try_exists(rig.primary_library.join(rel)).await.unwrap());
    assert!(fs::try_exists(rig.alt_library.join(rel)).await.unwrap());
}

#[tokio::test]
async fn sonarr_primary_single_language_links_only_primary_library() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "ep").await;

    // Source series lookup — provides season monitoring to copy.
    mount_sonarr_source_series(&rig.primary_server, "k1").await;
    // Cross-instance add: alt has no copy yet.
    mount_sonarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_sonarr_quality_root_and_add(&rig.alt_server).await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    let rel = "Show/Season 01/S01E01.mkv";
    assert!(fs::try_exists(rig.primary_library.join(rel)).await.unwrap());
    assert!(!fs::try_exists(rig.alt_library.join("Show")).await.unwrap());
}

/// `mount_sonarr_source_series` with the series' original language set, as the
/// *arr's language id (fr = 2, en = 1 in `config_sonarr`).
async fn mount_sonarr_source_series_original(
    server: &MockServer,
    api_key: &str,
    original_language_id: u32,
) {
    Mock::given(method("GET"))
        .and(path("/api/v3/series"))
        .and(query_param("tvdbId", "81189"))
        .and(header("X-Api-Key", api_key))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 7,
            "title": "Show",
            "tvdbId": 81189,
            "qualityProfileId": 7,
            "seasonFolder": true,
            "monitored": true,
            "seasons": [{ "seasonNumber": 1, "monitored": true }],
            "originalLanguage": { "id": original_language_id, "name": "set by the test" }
        }])))
        .mount(server)
        .await;
}

#[tokio::test]
async fn sonarr_primary_language_original_is_not_cross_added() {
    // MED-17 (2026-09-25): a French-original series lives in the French library
    // only, so the alternate is never asked to add it.
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "fr-only").await;
    mount_sonarr_source_series_original(&rig.primary_server, "k1", 2).await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    let rel = "Show/Season 01/S01E01.mkv";
    assert!(fs::try_exists(rig.primary_library.join(rel)).await.unwrap());
    assert!(rig.alt_server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn sonarr_primary_foreign_original_still_cross_adds() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "fr-only").await;
    mount_sonarr_source_series_original(&rig.primary_server, "k1", 1).await;
    mount_sonarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_sonarr_quality_root_and_add(&rig.alt_server).await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    assert!(posted_to(&rig.alt_server, "/api/v3/series").await);
}

// MED-83 (2026-11-27): the alternate already holds the series, with the
// season being imported unmonitored (Edgerunners S2, fre+jpn, in Sonarr-EN).
// The add is a no-op there, so the season must be monitored and searched.

/// The alternate's copy of the series, id 30, as Sonarr serves it: specials
/// unmonitored, then `seasons`, plus fields the PUT must hand back.
fn existing_series(series_monitored: bool, seasons: &[serde_json::Value]) -> serde_json::Value {
    let mut all = vec![json!({ "seasonNumber": 0, "monitored": false })];
    all.extend_from_slice(seasons);
    json!({
        "id": 30,
        "title": "Show",
        "tvdbId": 81189,
        "qualityProfileId": 7,
        "seasonFolder": true,
        "monitored": series_monitored,
        "monitorNewItems": "all",
        "tags": [3],
        "seasons": all
    })
}

fn season_1(monitored: bool, files: u32) -> serde_json::Value {
    json!({ "seasonNumber": 1, "monitored": monitored, "statistics": { "episodeFileCount": files } })
}

async fn mount_sonarr_existing_on_alt(server: &MockServer, series: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/api/v3/series"))
        .and(query_param("tvdbId", "81189"))
        .and(header("X-Api-Key", "k2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([series.clone()])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/series/30"))
        .and(header("X-Api-Key", "k2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(series.clone()))
        .mount(server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v3/series/30"))
        .respond_with(ResponseTemplate::new(202).set_body_json(series))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v3/command"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 1 })))
        .mount(server)
        .await;
}

/// Bodies of the requests `server` received with this method and path.
async fn bodies(server: &MockServer, verb: &str, api_path: &str) -> Vec<serde_json::Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == verb && r.url.path() == api_path)
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

/// Import a French-only episode of `season` on the primary, and return the
/// rendered metrics it recorded.
async fn import_fr_only_episode_of_season(rig: &Rig, season: u32) -> String {
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "fr-only").await;
    mount_sonarr_source_series(&rig.primary_server, "k1").await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let mut event =
        sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    event.episodes[0].season_number = season;
    let registry = Rig::registry(cfg, fr_only_streams());

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let recorder_guard = metrics::set_default_local_recorder(&recorder);
    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();
    drop(recorder_guard);
    handle.render()
}

fn add_outcome(outcome: &str) -> String {
    format!(
        "multilinguarr_cross_instance_add_total{{instance=\"sonarr-fr\",target=\"sonarr-en\",outcome=\"{outcome}\"}} 1"
    )
}

#[tokio::test]
async fn sonarr_primary_import_monitors_and_searches_the_season_an_existing_alternate_lacks() {
    let rig = Rig::new().await;
    let series = existing_series(true, &[season_1(false, 0)]);
    mount_sonarr_existing_on_alt(&rig.alt_server, series.clone()).await;

    let metrics = import_fr_only_episode_of_season(&rig, 1).await;

    // The whole series goes back as served, with only season 1's flag changed.
    let mut expected = series;
    expected["seasons"][1]["monitored"] = json!(true);
    assert_eq!(
        bodies(&rig.alt_server, "PUT", "/api/v3/series/30").await,
        vec![expected]
    );
    assert_eq!(
        bodies(&rig.alt_server, "POST", "/api/v3/command").await,
        vec![json!({ "name": "SeasonSearch", "seriesId": 30, "seasonNumber": 1 })]
    );
    assert!(
        !posted_to(&rig.alt_server, "/api/v3/series").await,
        "never a second add"
    );
    assert!(
        metrics.contains(&add_outcome("season_monitored")),
        "{metrics}"
    );
}

/// A retry after the PUT landed and the search failed finds the season
/// monitored: with no file there yet, it must still search.
#[tokio::test]
async fn sonarr_primary_import_searches_a_monitored_season_the_alternate_holds_no_file_of() {
    let rig = Rig::new().await;
    mount_sonarr_existing_on_alt(&rig.alt_server, existing_series(true, &[season_1(true, 0)]))
        .await;

    let metrics = import_fr_only_episode_of_season(&rig, 1).await;

    let puts = bodies(&rig.alt_server, "PUT", "/api/v3/series/30").await;
    assert_eq!(puts.len(), 0, "no season update: {puts:?}");
    assert_eq!(
        bodies(&rig.alt_server, "POST", "/api/v3/command").await,
        vec![json!({ "name": "SeasonSearch", "seriesId": 30, "seasonNumber": 1 })]
    );
    assert!(
        metrics.contains(&add_outcome("season_searched")),
        "{metrics}"
    );
}

#[tokio::test]
async fn sonarr_primary_import_leaves_a_monitored_season_with_files_alone() {
    let rig = Rig::new().await;
    mount_sonarr_existing_on_alt(&rig.alt_server, existing_series(true, &[season_1(true, 3)]))
        .await;

    let metrics = import_fr_only_episode_of_season(&rig, 1).await;

    assert!(rig
        .alt_server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.method.as_str() == "GET"));
    assert!(
        metrics.contains(&add_outcome("already_existed")),
        "{metrics}"
    );
}

/// An unmonitored series is a tombstone the operator left on purpose.
#[tokio::test]
async fn sonarr_primary_import_never_touches_an_unmonitored_alternate_series() {
    let rig = Rig::new().await;
    mount_sonarr_existing_on_alt(
        &rig.alt_server,
        existing_series(false, &[season_1(false, 0)]),
    )
    .await;

    let metrics = import_fr_only_episode_of_season(&rig, 1).await;

    assert!(rig
        .alt_server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.method.as_str() == "GET"));
    assert!(
        metrics.contains(&add_outcome("series_unmonitored")),
        "{metrics}"
    );
}

/// A season pack can land before the alternate has refreshed and listed the
/// season: ask for the refresh, and say so.
#[tokio::test]
async fn sonarr_primary_import_refreshes_an_alternate_that_does_not_list_the_season() {
    let rig = Rig::new().await;
    mount_sonarr_existing_on_alt(&rig.alt_server, existing_series(true, &[])).await;

    let metrics = import_fr_only_episode_of_season(&rig, 1).await;

    let puts = bodies(&rig.alt_server, "PUT", "/api/v3/series/30").await;
    assert_eq!(puts.len(), 0, "no season update: {puts:?}");
    assert_eq!(
        bodies(&rig.alt_server, "POST", "/api/v3/command").await,
        vec![json!({ "name": "RefreshSeries", "seriesId": 30 })]
    );
    assert!(
        metrics.contains(&add_outcome("season_not_listed")),
        "{metrics}"
    );
}

/// Specials stay unmonitored by design: importing one never turns them on.
#[tokio::test]
async fn sonarr_primary_import_of_a_special_never_monitors_specials() {
    let rig = Rig::new().await;
    mount_sonarr_existing_on_alt(
        &rig.alt_server,
        existing_series(true, &[season_1(false, 0)]),
    )
    .await;

    import_fr_only_episode_of_season(&rig, 0).await;

    let puts = bodies(&rig.alt_server, "PUT", "/api/v3/series/30").await;
    assert_eq!(puts.len(), 0, "no season update: {puts:?}");
    assert!(!posted_to(&rig.alt_server, "/api/v3/command").await);
}

/// A new alternate series is created with the imported season monitored,
/// whatever the source's flag says, so the add's own search covers it: the
/// first episode then behaves as every later one does.
#[tokio::test]
async fn sonarr_primary_cross_add_monitors_the_imported_season_on_the_new_series() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "fr-only").await;
    Mock::given(method("GET"))
        .and(path("/api/v3/series"))
        .and(query_param("tvdbId", "81189"))
        .and(header("X-Api-Key", "k1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 7,
            "title": "Show",
            "tvdbId": 81189,
            "qualityProfileId": 7,
            "seasonFolder": true,
            "monitored": true,
            "seasons": [
                { "seasonNumber": 1, "monitored": false },
                { "seasonNumber": 2, "monitored": false }
            ]
        }])))
        .mount(&rig.primary_server)
        .await;
    mount_sonarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_sonarr_quality_root_and_add(&rig.alt_server).await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());
    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    let adds = bodies(&rig.alt_server, "POST", "/api/v3/series").await;
    assert_eq!(adds.len(), 1);
    assert_eq!(
        adds[0]["seasons"],
        json!([
            { "seasonNumber": 1, "monitored": true },
            { "seasonNumber": 2, "monitored": false }
        ])
    );
}

#[tokio::test]
async fn sonarr_alternate_multi_audio_links_alternate_only() {
    let rig = Rig::new().await;
    let series_dir = rig.alt_storage.join("Show");
    write_episode_file(&series_dir, "ep").await;

    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, multi_audio_streams());

    handle_sonarr_download(&alternate, &event, &registry)
        .await
        .unwrap();

    let rel = "Show/Season 01/S01E01.mkv";
    assert!(fs::try_exists(rig.alt_library.join(rel)).await.unwrap());
    assert!(!fs::try_exists(rig.primary_library.join("Show"))
        .await
        .unwrap());
}

#[tokio::test]
async fn sonarr_alternate_single_language_links_alternate_only() {
    let rig = Rig::new().await;
    let series_dir = rig.alt_storage.join("Show");
    write_episode_file(&series_dir, "ep").await;

    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, en_only_streams());

    handle_sonarr_download(&alternate, &event, &registry)
        .await
        .unwrap();

    let rel = "Show/Season 01/S01E01.mkv";
    assert!(fs::try_exists(rig.alt_library.join(rel)).await.unwrap());
    assert!(!fs::try_exists(rig.primary_library.join("Show"))
        .await
        .unwrap());
}

// =====================================================================
// isUpgrade + undetermined-language guard
// =====================================================================

#[tokio::test]
async fn radarr_is_upgrade_unlinks_then_relinks_for_primary_multi() {
    let rig = Rig::new().await;
    let folder = rig.primary_storage.join("Upgrade (2024)");
    write_movie_file(&folder, "old-video").await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, multi_audio_streams());

    // First import — establishes the links.
    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    // Now overwrite the source file (simulating a quality upgrade) and
    // run again with isUpgrade=true. The unlink-then-relink sequence
    // must end up pointing at the (new) source.
    fs::write(folder.join("movie.mkv"), "new-video")
        .await
        .unwrap();
    let mut upgrade_event =
        radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    upgrade_event.is_upgrade = true;
    handle_radarr_download(&primary, &upgrade_event, &registry)
        .await
        .unwrap();

    let primary_link = rig.primary_library.join("Upgrade (2024)/movie.mkv");
    let alt_link = rig.alt_library.join("Upgrade (2024)/movie.mkv");
    assert_eq!(
        fs::read_to_string(&primary_link).await.unwrap(),
        "new-video"
    );
    assert_eq!(fs::read_to_string(&alt_link).await.unwrap(), "new-video");
}

#[tokio::test]
async fn radarr_undetermined_language_assumes_instance_language_and_propagates() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Mystery (2024)");
    write_movie_file(&folder, "??").await;

    // Cross-instance add: alt has no copy yet (propagation expected).
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, no_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    // Undetermined language assumed as instance language (fr) →
    // primary library linked, alternate gets propagate-add.
    assert!(
        fs::try_exists(rig.primary_library.join("Mystery (2024)/movie.mkv"))
            .await
            .unwrap()
    );
    // Alt library not linked directly (propagation tells arr to fetch).
    assert!(!fs::try_exists(rig.alt_library.join("Mystery (2024)"))
        .await
        .unwrap());
}

// =====================================================================
// Error path
// =====================================================================

#[tokio::test]
async fn unknown_instance_in_payload_is_permanent_error() {
    let rig = Rig::new().await;
    let cfg = rig.config_radarr();
    let folder = rig.primary_storage.join("Ghost (2024)");
    let file_path = folder.join("movie.mkv");
    let registry = Rig::registry(cfg, multi_audio_streams());

    // Build a Job with an instance name that does not exist in config.
    let bad = RadarrWebhookJob {
        instance: "ghost".to_owned(),
        event: RadarrEvent::Download(radarr_download_event(
            folder.to_str().unwrap(),
            file_path.to_str().unwrap(),
        )),
    };
    let db = Database::in_memory().await.unwrap();
    let store = JobStore::new(db);
    let id = store.enqueue(&bad, 5, Utc::now()).await.unwrap();
    let job = store.get(id).await.unwrap().unwrap();

    let outcome = registry.process(job).await;
    assert!(matches!(outcome, ProcessOutcome::Permanent(_)));
}

// =====================================================================
// Handler failure counter (MED-16): the alertable signal for a job that
// will never be retried. Before it, those failures lived only in logs.
// =====================================================================

async fn stored_job<P: JobPayload>(payload: &P) -> crate::queue::Job {
    let store = JobStore::new(Database::in_memory().await.unwrap());
    let id = store.enqueue(payload, 5, Utc::now()).await.unwrap();
    store.get(id).await.unwrap().unwrap()
}

/// Run one job through the processor under a local recorder; return the
/// outcome and what `/metrics` would render.
async fn process_recording(
    registry: &HandlerRegistry<StubFfprobe>,
    job: crate::queue::Job,
) -> (ProcessOutcome, String) {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let guard = metrics::set_default_local_recorder(&recorder);
    let outcome = registry.process(job).await;
    drop(guard);
    (outcome, handle.render())
}

#[tokio::test]
async fn permanent_failure_is_counted_by_error_kind() {
    let rig = Rig::new().await;
    let folder = rig.primary_storage.join("Ghost (2024)");
    let registry = Rig::registry(rig.config_radarr(), multi_audio_streams());
    let job = stored_job(&RadarrWebhookJob {
        instance: "ghost".to_owned(),
        event: RadarrEvent::Download(radarr_download_event(
            folder.to_str().unwrap(),
            folder.join("movie.mkv").to_str().unwrap(),
        )),
    })
    .await;

    let (outcome, render) = process_recording(&registry, job).await;

    assert!(matches!(outcome, ProcessOutcome::Permanent(_)));
    assert!(
        render.contains("multilinguarr_handler_failures_total{kind=\"unknown_instance\"} 1"),
        "{render}"
    );
}

/// A transient failure is retried, so counting it would page on every retry
/// of a job that goes on to succeed. Exhausted retries are the dead-letter
/// gauge's to report.
#[tokio::test]
async fn transient_failure_is_not_counted_as_a_handler_failure() {
    let rig = Rig::new().await;
    Mock::given(method("GET"))
        .and(path("/api/v3/movie"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&rig.primary_server)
        .await;
    let folder = rig.primary_storage.join("Flaky (2024)");
    write_movie_file(&folder, "v").await;
    let registry = Rig::registry(rig.config_radarr(), fr_only_streams());
    let job = stored_job(&RadarrWebhookJob {
        instance: "radarr-fr".to_owned(),
        event: RadarrEvent::Download(radarr_download_event(
            folder.to_str().unwrap(),
            folder.join("movie.mkv").to_str().unwrap(),
        )),
    })
    .await;

    let (outcome, render) = process_recording(&registry, job).await;

    assert!(
        matches!(outcome, ProcessOutcome::Transient(_)),
        "{outcome:?}"
    );
    assert!(
        !render.contains("multilinguarr_handler_failures_total"),
        "{render}"
    );
}

/// A counter series does not exist until its first increment, and
/// `increase()` cannot see a series appear already at 1. Without this the
/// first failure after every restart would never page.
#[test]
fn every_failure_kind_is_exported_at_zero_before_the_first_failure() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, super::register_failure_counters);
    let render = handle.render();

    for kind in HandlerError::KINDS {
        assert!(
            render.contains(&format!(
                "multilinguarr_handler_failures_total{{kind=\"{kind}\"}} 0"
            )),
            "{kind} missing in:\n{render}"
        );
    }
}

/// Same reason as the failure kinds: the first bare-HEVC import after a
/// restart must be visible to `increase()`.
#[tokio::test]
async fn hevc_header_counter_is_exported_at_zero_for_every_instance() {
    let rig = Rig::new().await;
    let cfg = rig.config_radarr();
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        super::register_hevc_header_counters(&cfg.instances);
    });
    let render = handle.render();

    for instance in &cfg.instances {
        assert!(
            render.contains(&format!(
                "multilinguarr_hevc_empty_header_total{{instance=\"{}\"}} 0",
                instance.name
            )),
            "{} missing in:\n{render}",
            instance.name
        );
    }
}

/// `KINDS` is what gets exported at zero, so it must name exactly the kinds
/// `kind()` can return.
#[test]
fn failure_kinds_name_every_handler_error_variant() {
    let one_of_each = [
        HandlerError::Arr(crate::client::ArrError::NotFound {
            instance: String::new(),
            endpoint: String::new(),
        }),
        HandlerError::Link(crate::link::LinkError::NotFound(PathBuf::new())),
        HandlerError::Detection(DetectionError::FfprobeUnavailable),
        HandlerError::UnknownInstance(String::new()),
        HandlerError::MissingField("movie"),
        HandlerError::MalformedPath(PathBuf::new()),
        HandlerError::Decode(serde_json::from_str::<u8>("x").unwrap_err()),
        HandlerError::Queue(crate::queue::QueueError::UnknownKind(String::new())),
    ];

    let kinds: std::collections::HashSet<&str> =
        one_of_each.iter().map(HandlerError::kind).collect();

    assert_eq!(kinds, std::collections::HashSet::from(HandlerError::KINDS));
}

// =====================================================================
// JobProcessor dispatch round-trip
// =====================================================================

#[tokio::test]
async fn process_dispatches_radarr_download_via_jobprocessor() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Dispatch (2024)");
    write_movie_file(&folder, "v").await;

    // Single-language -> cross-instance add propagation hits alt server.
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;

    let cfg = rig.config_radarr();
    let file_path = folder.join("movie.mkv");
    let registry = Rig::registry(cfg, fr_only_streams());

    // Construct a real Job in an in-memory store and process it.
    let payload = RadarrWebhookJob {
        instance: "radarr-fr".to_owned(),
        event: RadarrEvent::Download(radarr_download_event(
            folder.to_str().unwrap(),
            file_path.to_str().unwrap(),
        )),
    };
    let db = Database::in_memory().await.unwrap();
    let store = JobStore::new(db);
    let id = store.enqueue(&payload, 5, Utc::now()).await.unwrap();
    let job = store.get(id).await.unwrap().unwrap();
    assert_eq!(job.kind, RadarrWebhookJob::KIND);

    let outcome = registry.process(job).await;
    assert!(matches!(outcome, ProcessOutcome::Success));
    assert!(
        fs::try_exists(rig.primary_library.join("Dispatch (2024)/movie.mkv"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn process_dispatches_sonarr_download_via_jobprocessor() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "ep").await;

    mount_sonarr_source_series(&rig.primary_server, "k1").await;
    mount_sonarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_sonarr_quality_root_and_add(&rig.alt_server).await;

    let cfg = rig.config_sonarr();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let registry = Rig::registry(cfg, fr_only_streams());

    let payload = SonarrWebhookJob {
        instance: "sonarr-fr".to_owned(),
        event: SonarrEvent::Download(sonarr_download_event(
            series_dir.to_str().unwrap(),
            episode_path.to_str().unwrap(),
        )),
    };
    let db = Database::in_memory().await.unwrap();
    let store = JobStore::new(db);
    let id = store.enqueue(&payload, 5, Utc::now()).await.unwrap();
    let job = store.get(id).await.unwrap().unwrap();

    let outcome = registry.process(job).await;
    assert!(matches!(outcome, ProcessOutcome::Success));
    assert!(
        fs::try_exists(rig.primary_library.join("Show/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
}

// =====================================================================
// 08b — delete + cross-instance helpers
// =====================================================================

fn radarr_movie_delete_event(deleted_files: bool, folder_abs: &str) -> RadarrMovieDelete {
    RadarrMovieDelete {
        movie: Some(RadarrMovieRef {
            id: 1,
            title: "Test Movie".to_owned(),
            year: 2024,
            tmdb_id: 42,
            folder_path: Some(folder_abs.to_owned()),
            ..Default::default()
        }),
        deleted_files,
    }
}

#[tokio::test]
async fn radarr_primary_movie_delete_unlinks_both_libraries_and_propagates() {
    let rig = Rig::new().await;
    // Pre-state: both libraries link to a movie under primary storage.
    let folder = rig.primary_storage.join("Doomed (2024)");
    write_movie_file(&folder, "v").await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, multi_audio_streams());

    // Run the import to set up the cross-instance link state.
    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();
    assert!(
        fs::try_exists(rig.primary_library.join("Doomed (2024)/movie.mkv"))
            .await
            .unwrap()
    );
    assert!(
        fs::try_exists(rig.alt_library.join("Doomed (2024)/movie.mkv"))
            .await
            .unwrap()
    );

    // Now exercise the delete path: alt instance must be queried for
    // its internal id and DELETE issued.
    // The alternate's record holds no file of its own (it was added
    // by the cascade), so the delete propagates.
    mount_radarr_lookup_existing(&rig.alt_server, "k2", 555, false).await;
    mount_radarr_delete(&rig.alt_server, 555, 1).await;

    handle_radarr_movie_delete(
        &primary,
        &radarr_movie_delete_event(true, folder.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    // Both library entries gone (storage-aware: both resolved into
    // primary's storage so both got removed).
    assert!(!fs::try_exists(rig.primary_library.join("Doomed (2024)"))
        .await
        .unwrap());
    assert!(!fs::try_exists(rig.alt_library.join("Doomed (2024)"))
        .await
        .unwrap());
    // Source untouched.
    assert!(fs::try_exists(folder.join("movie.mkv")).await.unwrap());
}

#[tokio::test]
async fn radarr_movie_delete_skipped_when_deleted_files_false() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Stays (2024)");
    write_movie_file(&folder, "v").await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    // Establish a link first.
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;
    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();
    assert!(
        fs::try_exists(rig.primary_library.join("Stays (2024)/movie.mkv"))
            .await
            .unwrap()
    );

    // Delete with deletedFiles=false -> no fs ops.
    handle_radarr_movie_delete(
        &primary,
        &radarr_movie_delete_event(false, folder.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    // Link still present.
    assert!(
        fs::try_exists(rig.primary_library.join("Stays (2024)/movie.mkv"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn radarr_alternate_movie_delete_only_touches_alt_library() {
    let rig = Rig::new().await;
    let folder = rig.alt_storage.join("EN Local (2024)");
    write_movie_file(&folder, "v").await;

    let cfg = rig.config_radarr();
    let alternate = cfg.instances[1].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, en_only_streams());

    // Set up the alt link.
    handle_radarr_download(&alternate, &event, &registry)
        .await
        .unwrap();
    assert!(
        fs::try_exists(rig.alt_library.join("EN Local (2024)/movie.mkv"))
            .await
            .unwrap()
    );

    // No mocks on primary_server: any propagation attempt would
    // hang/fail. The handler MUST not propagate from alternates.
    handle_radarr_movie_delete(
        &alternate,
        &radarr_movie_delete_event(true, folder.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    assert!(!fs::try_exists(rig.alt_library.join("EN Local (2024)"))
        .await
        .unwrap());
    // Primary library was never touched (no link existed there to
    // begin with), and the assertion that no primary mock was hit is
    // implicit in the test passing.
}

#[tokio::test]
async fn storage_aware_alternate_link_to_foreign_storage_is_preserved_on_alt_delete() {
    // Setup: primary fr is gone (no fetch needed). The alt en
    // library has a symlink that resolves into FR storage from a
    // previous primary multi-audio import.
    let rig = Rig::new().await;
    let folder_name = "Shared (2024)";
    let folder = rig.primary_storage.join(folder_name);
    write_movie_file(&folder, "shared").await;

    // Manually create the cross-instance link in the alt library
    // (simulating a prior primary multi-audio import).
    let cfg = rig.config_radarr();
    let alt_link_mgr = crate::link::LinkManager::from_instance(&cfg.instances[1]);
    alt_link_mgr
        .link_movie_from(&folder, folder_name)
        .await
        .unwrap();
    assert!(
        fs::try_exists(rig.alt_library.join(folder_name).join("movie.mkv"))
            .await
            .unwrap()
    );

    let alternate = cfg.instances[1].clone();
    let registry = Rig::registry(cfg, multi_audio_streams());

    // Now the alternate issues a delete. The link in its library
    // resolves into the primary's storage: it serves the primary's
    // file, so it is not the alternate's to remove. An instance only
    // deletes what lives in its own storage, and `regenerate` cannot
    // rebuild a hand-placed fallback link once it is gone (MED-2).
    let primary_lib_before = rig.primary_library.join(folder_name);
    handle_radarr_movie_delete(
        &alternate,
        &radarr_movie_delete_event(true, rig.alt_storage.join(folder_name).to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    // Primary library never had this entry — still not present.
    assert!(!fs::try_exists(&primary_lib_before).await.unwrap());
    // Source content under primary storage — untouched.
    assert!(fs::try_exists(folder.join("movie.mkv")).await.unwrap());
    // The alternate's link into foreign storage survives its delete.
    assert!(
        fs::try_exists(rig.alt_library.join(folder_name).join("movie.mkv"))
            .await
            .unwrap()
    );
}

// ----- cross_instance::propagate_add_movie via primary single-language import -----

/// The source instance's own record for tmdbId 42, carrying the title's original
/// language as the *arr's language id (fr = 2, en = 1 in `config_radarr`).
async fn mount_radarr_source_movie(server: &MockServer, api_key: &str, original_language_id: u32) {
    let body = json!([{
        "id": 1,
        "title": "Test Movie",
        "year": 2024,
        "tmdbId": 42,
        "qualityProfileId": 1,
        "hasFile": true,
        "originalLanguage": { "id": original_language_id, "name": "set by the test" }
    }]);
    Mock::given(method("GET"))
        .and(path("/api/v3/movie"))
        .and(query_param("tmdbId", "42"))
        .and(header("X-Api-Key", api_key))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

async fn posted_to(server: &MockServer, api_path: &str) -> bool {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| r.method.as_str() == "POST" && r.url.path() == api_path)
}

#[tokio::test]
async fn radarr_primary_single_language_propagates_add_to_alternate() {
    let rig = Rig::new().await;
    let folder = rig.primary_storage.join("FR Solo (2024)");
    write_movie_file(&folder, "fr-only").await;

    // An English-original film imported with French audio only: the alternate
    // needs its own English copy.
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    // Alternate has no copy yet — dedup check returns empty array.
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    // Library state: only the primary library got a link.
    assert!(
        fs::try_exists(rig.primary_library.join("FR Solo (2024)/movie.mkv"))
            .await
            .unwrap()
    );
    assert!(!fs::try_exists(rig.alt_library.join("FR Solo (2024)"))
        .await
        .unwrap());
    assert!(posted_to(&rig.alt_server, "/api/v3/movie").await);
}

#[tokio::test]
async fn radarr_primary_language_original_is_not_cross_added() {
    // A French original has no English release to fetch. Decision of record
    // (MED-17, 2026-09-25): French originals live in the French library only,
    // so the alternate is never asked to add one.
    let rig = Rig::new().await;
    let folder = rig.primary_storage.join("Le Film (2024)");
    write_movie_file(&folder, "fr-only").await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 2).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    assert!(
        fs::try_exists(rig.primary_library.join("Le Film (2024)/movie.mkv"))
            .await
            .unwrap()
    );
    assert!(rig.alt_server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn radarr_primary_single_language_skips_add_when_target_already_has_movie() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Already (2024)");
    write_movie_file(&folder, "v").await;

    // Dedup check: alternate ALREADY has the movie. No add call mounted —
    // an unexpected POST would surface in wiremock as an unmatched request.
    mount_radarr_lookup_existing(&rig.alt_server, "k2", 999, true).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();
}

// ----- Sonarr delete -----

fn sonarr_series_delete_event(deleted_files: bool, series_path_abs: &str) -> SonarrSeriesDelete {
    SonarrSeriesDelete {
        series: Some(SonarrSeriesRef {
            id: 7,
            title: "Show".to_owned(),
            tvdb_id: 81189,
            path: Some(series_path_abs.to_owned()),
            ..Default::default()
        }),
        deleted_files,
    }
}

fn sonarr_episode_file_delete_event(
    series_path_abs: &str,
    episode_relative: &str,
) -> SonarrEpisodeFileDelete {
    SonarrEpisodeFileDelete {
        series: Some(SonarrSeriesRef {
            id: 7,
            title: "Show".to_owned(),
            tvdb_id: 81189,
            path: Some(series_path_abs.to_owned()),
            ..Default::default()
        }),
        episodes: vec![SonarrEpisodeRef {
            id: 1,
            episode_number: 1,
            season_number: 1,
            ..Default::default()
        }],
        episode_file: Some(SonarrEpisodeFileRef {
            id: 100,
            relative_path: Some(episode_relative.to_owned()),
            ..Default::default()
        }),
        delete_reason: None,
    }
}

#[tokio::test]
async fn sonarr_primary_series_delete_clears_both_libraries() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "ep").await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, multi_audio_streams());

    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();
    let rel = "Show/Season 01/S01E01.mkv";
    assert!(fs::try_exists(rig.primary_library.join(rel)).await.unwrap());
    assert!(fs::try_exists(rig.alt_library.join(rel)).await.unwrap());

    // Series delete: alt instance gets a series-lookup + delete call.
    // The alternate's series holds no episode file of its own.
    mount_sonarr_series_on_alt(&rig.alt_server, 0, 1).await;

    handle_sonarr_series_delete(
        &primary,
        &sonarr_series_delete_event(true, series_dir.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    assert!(!fs::try_exists(rig.primary_library.join("Show"))
        .await
        .unwrap());
    assert!(!fs::try_exists(rig.alt_library.join("Show")).await.unwrap());
}

#[tokio::test]
async fn sonarr_episode_file_delete_removes_only_that_episode() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "ep").await;
    // Add a second episode that should survive.
    fs::write(
        rig.primary_storage
            .join("Show/Season 01")
            .join("S01E02.mkv"),
        "ep2",
    )
    .await
    .unwrap();

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, multi_audio_streams());

    // Establish links by importing.
    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    // Manually link the second episode for the assertion.
    let primary_link_mgr = crate::link::LinkManager::from_instance(&registry.config_instances()[0]);
    primary_link_mgr
        .link_episode(Path::new("Show/Season 01/S01E02.mkv"))
        .await
        .unwrap();

    // handle_radarr_movie_file_delete is now tested in its own test above

    handle_sonarr_episode_file_delete(
        &primary,
        &sonarr_episode_file_delete_event(series_dir.to_str().unwrap(), "Season 01/S01E01.mkv"),
        &registry,
    )
    .await
    .unwrap();

    assert!(
        !fs::try_exists(rig.primary_library.join("Show/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
    // Sibling episode survives.
    assert!(
        fs::try_exists(rig.primary_library.join("Show/Season 01/S01E02.mkv"))
            .await
            .unwrap()
    );
}

// ----- Radarr MovieFileDelete (behavioral test) -----

fn radarr_movie_file_delete_event(folder_path: &str) -> RadarrMovieFileDelete {
    RadarrMovieFileDelete {
        movie: Some(RadarrMovieRef {
            id: 1,
            title: "Test".to_owned(),
            year: 2024,
            tmdb_id: 42,
            folder_path: Some(folder_path.to_owned()),
            ..Default::default()
        }),
        movie_file: Some(RadarrMovieFileRef {
            id: 11,
            ..Default::default()
        }),
        delete_reason: Some("upgrade".to_owned()),
    }
}

#[tokio::test]
async fn radarr_movie_file_delete_unlinks_primary_without_propagation() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Deleted (2024)");
    write_movie_file(&folder, "content").await;

    // Import first to establish links.
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    // Primary library link exists.
    assert!(
        fs::try_exists(rig.primary_library.join("Deleted (2024)/movie.mkv"))
            .await
            .unwrap()
    );

    // Now delete the file — no mocks on alt_server for delete,
    // so any propagation attempt would panic via wiremock.
    handle_radarr_movie_file_delete(
        &primary,
        &radarr_movie_file_delete_event(folder.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    // Primary library link removed.
    assert!(!fs::try_exists(rig.primary_library.join("Deleted (2024)"))
        .await
        .unwrap());
    // Storage file still present (MovieFileDelete only removes links).
    assert!(fs::try_exists(&folder).await.unwrap());
}

// ----- Sonarr EpisodeFileDelete from alternate -----

#[tokio::test]
async fn sonarr_episode_file_delete_from_alternate_only_removes_alt_link() {
    let rig = Rig::new().await;
    let series_dir = rig.alt_storage.join("Show");
    write_episode_file(&series_dir, "ep").await;

    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, multi_audio_streams());

    // Import from alternate to establish alt link.
    handle_sonarr_download(&alternate, &event, &registry)
        .await
        .unwrap();

    assert!(
        fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );

    // Delete from alternate — should only remove alt link.
    handle_sonarr_episode_file_delete(
        &alternate,
        &sonarr_episode_file_delete_event(series_dir.to_str().unwrap(), "Season 01/S01E01.mkv"),
        &registry,
    )
    .await
    .unwrap();

    assert!(
        !fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
    // Primary library untouched (no link was created there for alt import).
    assert!(!fs::try_exists(rig.primary_library.join("Show"))
        .await
        .unwrap());
}

// ----- Symlink target verification -----

#[tokio::test]
async fn symlink_target_points_to_correct_storage() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Verified (2024)");
    write_movie_file(&folder, "content").await;

    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    let link_path = rig.primary_library.join("Verified (2024)");
    assert!(fs::try_exists(&link_path).await.unwrap());

    // Verify the symlink actually points to the primary storage.
    let target = fs::read_link(&link_path).await.unwrap();
    assert!(
        target.starts_with(&rig.primary_storage),
        "symlink target {target:?} should point to primary storage {:?}",
        rig.primary_storage
    );
}

// =====================================================================
// Language-tag fallback: INFO level + counter
// =====================================================================

#[tokio::test]
async fn radarr_fallback_no_language_tags_increments_counter() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Untagged (2024)");
    write_movie_file(&folder, "??").await;

    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, no_streams());

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    // Hold the guard across all .awaits — single-thread executor keeps us
    // on the same thread, so the TL recorder stays active throughout.
    let recorder_guard = metrics::set_default_local_recorder(&recorder);

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    drop(recorder_guard);
    let render = handle.render();
    assert!(
        render.contains(
            "multilinguarr_language_tag_fallback_total{instance=\"radarr-fr\",source=\"radarr\",fallback_language=\"fr\"} 1"
        ),
        "expected fallback counter with radarr labels in:\n{render}"
    );
}

#[tokio::test]
async fn sonarr_fallback_no_language_tags_increments_counter() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "??").await;

    mount_sonarr_source_series(&rig.primary_server, "k1").await;
    mount_sonarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_sonarr_quality_root_and_add(&rig.alt_server).await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, no_streams());

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let recorder_guard = metrics::set_default_local_recorder(&recorder);

    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    drop(recorder_guard);
    let render = handle.render();
    assert!(
        render.contains(
            "multilinguarr_language_tag_fallback_total{instance=\"sonarr-fr\",source=\"sonarr\",fallback_language=\"fr\"} 1"
        ),
        "expected fallback counter with sonarr labels in:\n{render}"
    );
}

// =====================================================================
// Audio-truth skip counter (observe-only: linking is unchanged)
// =====================================================================

#[tokio::test]
async fn radarr_import_no_base_audio_track_increments_counter_observe_only() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Liar 7.1 (2024)");
    write_movie_file(&folder, "fr-71-only").await;

    // single-language primary import still propagates the add to the alternate
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    // fr main track but 7.1 (8ch) — no <=5.1 base in the instance language
    let registry = Rig::registry(
        cfg,
        vec![AudioStream {
            language: Some("fra".to_owned()),
            channels: Some(8),
            is_commentary: false,
        }],
    );

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let recorder_guard = metrics::set_default_local_recorder(&recorder);

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    drop(recorder_guard);
    let render = handle.render();
    assert!(
        render.contains(
            "multilinguarr_audio_skipped_total{instance=\"radarr-fr\",source=\"radarr\"} 1"
        ),
        "expected audio-skip counter with radarr labels in:\n{render}"
    );
    // observe-only: the file is still linked into the primary library
    assert!(
        fs::try_exists(rig.primary_library.join("Liar 7.1 (2024)/movie.mkv"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn sonarr_import_no_base_audio_track_increments_counter_observe_only() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show 7.1");
    write_episode_file(&series_dir, "fr-71-only").await;

    mount_sonarr_source_series(&rig.primary_server, "k1").await;
    mount_sonarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_sonarr_quality_root_and_add(&rig.alt_server).await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(
        cfg,
        vec![AudioStream {
            language: Some("fra".to_owned()),
            channels: Some(8),
            is_commentary: false,
        }],
    );

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let recorder_guard = metrics::set_default_local_recorder(&recorder);

    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    drop(recorder_guard);
    let render = handle.render();
    assert!(
        render.contains(
            "multilinguarr_audio_skipped_total{instance=\"sonarr-fr\",source=\"sonarr\"} 1"
        ),
        "expected audio-skip counter with sonarr labels in:\n{render}"
    );
    // observe-only: the episode is still linked into the primary library
    assert!(
        fs::try_exists(rig.primary_library.join("Show 7.1/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
}

// =====================================================================
// HEVC header counter (observe-only: linking is unchanged)
// =====================================================================

fn empty_hevc_header_probe() -> ProbeReport {
    ProbeReport {
        audio_streams: vec![AudioStream {
            language: Some("fra".to_owned()),
            channels: Some(6),
            is_commentary: false,
        }],
        hevc_header_bytes: Some(23),
    }
}

#[tokio::test]
async fn radarr_import_with_empty_hevc_header_increments_counter_observe_only() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Bare HEVC (2024)");
    write_movie_file(&folder, "hevc-no-params").await;
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry_with_probe(cfg, empty_hevc_header_probe());

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let recorder_guard = metrics::set_default_local_recorder(&recorder);

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    drop(recorder_guard);
    let render = handle.render();
    assert!(
        render.contains("multilinguarr_hevc_empty_header_total{instance=\"radarr-fr\"} 1"),
        "expected HEVC header counter with radarr labels in:\n{render}"
    );
    assert!(
        fs::try_exists(rig.primary_library.join("Bare HEVC (2024)/movie.mkv"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn sonarr_import_with_empty_hevc_header_increments_counter_observe_only() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Bare HEVC Show");
    write_episode_file(&series_dir, "hevc-no-params").await;
    mount_sonarr_source_series(&rig.primary_server, "k1").await;
    mount_sonarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_sonarr_quality_root_and_add(&rig.alt_server).await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry_with_probe(cfg, empty_hevc_header_probe());

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let recorder_guard = metrics::set_default_local_recorder(&recorder);

    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    drop(recorder_guard);
    let render = handle.render();
    assert!(
        render.contains("multilinguarr_hevc_empty_header_total{instance=\"sonarr-fr\"} 1"),
        "expected HEVC header counter with sonarr labels in:\n{render}"
    );
    assert!(fs::try_exists(
        rig.primary_library
            .join("Bare HEVC Show/Season 01/S01E01.mkv")
    )
    .await
    .unwrap());
}

#[tokio::test]
async fn radarr_import_with_healthy_hevc_header_does_not_count() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Good HEVC (2024)");
    write_movie_file(&folder, "hevc-ok").await;
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    mount_radarr_add(&rig.alt_server).await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let mut probe = empty_hevc_header_probe();
    probe.hevc_header_bytes = Some(110);
    let registry = Rig::registry_with_probe(cfg, probe);

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let recorder_guard = metrics::set_default_local_recorder(&recorder);

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    drop(recorder_guard);
    let render = handle.render();
    assert!(
        !render.contains("multilinguarr_hevc_empty_header_total"),
        "a healthy header must not count:\n{render}"
    );
}

// =====================================================================
// Wrong-language skip counter
// =====================================================================

#[tokio::test]
async fn radarr_wrong_language_alternate_increments_counter() {
    let rig = Rig::new().await;
    // EN-alternate instance; file contains only French audio.
    let folder = rig.alt_storage.join("FR Film (2024)");
    write_movie_file(&folder, "fr").await;

    let cfg = rig.config_radarr();
    let alternate = cfg.instances[1].clone(); // radarr-en
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let recorder_guard = metrics::set_default_local_recorder(&recorder);

    handle_radarr_download(&alternate, &event, &registry)
        .await
        .unwrap();

    drop(recorder_guard);
    let render = handle.render();
    assert!(
        render.contains(
            "multilinguarr_wrong_language_skip_total{instance=\"radarr-en\",source=\"radarr\",expected_language=\"en\",detected_language=\"fr\"} 1"
        ),
        "expected wrong-language counter with radarr labels in:\n{render}"
    );
}

#[tokio::test]
async fn sonarr_wrong_language_alternate_increments_counter() {
    let rig = Rig::new().await;
    // EN-alternate sonarr instance; episode contains only French audio.
    let series_dir = rig.alt_storage.join("Show");
    write_episode_file(&series_dir, "fr").await;

    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone(); // sonarr-en
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let recorder_guard = metrics::set_default_local_recorder(&recorder);

    handle_sonarr_download(&alternate, &event, &registry)
        .await
        .unwrap();

    drop(recorder_guard);
    let render = handle.render();
    assert!(
        render.contains(
            "multilinguarr_wrong_language_skip_total{instance=\"sonarr-en\",source=\"sonarr\",expected_language=\"en\",detected_language=\"fr\"} 1"
        ),
        "expected wrong-language counter with sonarr labels in:\n{render}"
    );
}

// =====================================================================
// HandlerError classification
// =====================================================================

#[test]
fn missing_field_is_permanent() {
    let err = HandlerError::MissingField("movie");
    assert!(!err.is_transient());
}

#[test]
fn unknown_instance_is_permanent() {
    let err = HandlerError::UnknownInstance("nope".to_owned());
    assert!(!err.is_transient());
}

/// Each library is linked on its own. If one failed permanently and another
/// only transiently, reporting the permanent one would drop the retry that
/// could still link the second library.
#[test]
fn a_job_with_one_transient_target_failure_is_retried() {
    let permanent = HandlerError::Link(crate::link::LinkError::AlreadyExists {
        from: PathBuf::new(),
        target: PathBuf::new(),
    });
    let transient = HandlerError::Link(crate::link::LinkError::Io {
        path: PathBuf::new(),
        source: std::io::Error::other("busy"),
    });

    let err = super::import::job_error(vec![permanent, transient]).unwrap_err();

    assert!(err.is_transient(), "{err}");
}

// =====================================================================
// Language-driven linking + per-library episode de-duplication
//
// Regression cover for the two defects that produced ~416 redundant
// library symlinks and one redundant multi-GB download:
//   1. the primary propagated an add for a language its own file already
//      carried (VOSTFR grab -> sibling re-downloads the same movie);
//   2. nothing enforced one file per SxxEyy per library, so a primary
//      MULTi link and an alternate native grab both landed in the
//      English library and Jellyfin rendered two episodes.
// =====================================================================

/// Build a Sonarr download event for an explicit episode filename, so a
/// test can stage two *different* releases of the same `SxxEyy`.
fn sonarr_download_event_named(
    series_path: &str,
    episode_path: &str,
    relative: &str,
) -> SonarrDownload {
    let mut event = sonarr_download_event(series_path, episode_path);
    event.episode_file = Some(SonarrEpisodeFileRef {
        id: 100,
        path: Some(episode_path.to_owned()),
        relative_path: Some(relative.to_owned()),
        ..Default::default()
    });
    event
}

async fn write_named_episode(series_dir: &Path, file_name: &str, contents: &str) -> PathBuf {
    let dir = series_dir.join("Season 01");
    fs::create_dir_all(&dir).await.unwrap();
    let path = dir.join(file_name);
    fs::write(&path, contents).await.unwrap();
    path
}

#[tokio::test]
async fn radarr_primary_alternate_language_file_links_both_libraries_without_propagating() {
    let rig = Rig::new().await;
    let folder = rig.primary_storage.join("VOSTFR (2026)");
    write_movie_file(&folder, "en-audio-fr-subs").await;

    // Deliberately mount NO add/lookup mocks on the alt server: any
    // cross-instance propagation would hit an unmatched route and the
    // handler would return Err. Reaching `.unwrap()` proves we did not
    // ask radarr-en to re-download a movie we already hold in English.
    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let registry = Rig::registry(cfg, en_only_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    // The single storage copy serves both libraries.
    assert_eq!(
        fs::read_to_string(rig.primary_library.join("VOSTFR (2026)/movie.mkv"))
            .await
            .unwrap(),
        "en-audio-fr-subs",
        "primary library keeps the movie it was asked to fetch"
    );
    assert_eq!(
        fs::read_to_string(rig.alt_library.join("VOSTFR (2026)/movie.mkv"))
            .await
            .unwrap(),
        "en-audio-fr-subs",
        "english library is served by the same file, not a second download"
    );
}

#[tokio::test]
async fn sonarr_primary_alternate_language_file_links_both_libraries_without_propagating() {
    let rig = Rig::new().await;
    let series = rig.primary_storage.join("Show");
    write_episode_file(&series, "en-audio").await;

    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let episode_path = series.join("Season 01/S01E01.mkv");
    let event = sonarr_download_event(series.to_str().unwrap(), episode_path.to_str().unwrap());
    let registry = Rig::registry(cfg, en_only_streams());

    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    assert!(
        fs::try_exists(rig.primary_library.join("Show/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
    assert!(
        fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn sonarr_native_alternate_release_evicts_primary_multi_link_in_its_own_library() {
    let rig = Rig::new().await;

    // 1. Primary imports a MULTi release (fr + en). It fans out into both
    //    libraries, because it can legitimately serve both.
    let primary_series = rig.primary_storage.join("Show");
    let multi_path = write_named_episode(&primary_series, "S01E01.MULTi-TyHD.mkv", "multi").await;
    let multi_event = sonarr_download_event_named(
        primary_series.to_str().unwrap(),
        multi_path.to_str().unwrap(),
        "Season 01/S01E01.MULTi-TyHD.mkv",
    );
    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    handle_sonarr_download(
        &primary,
        &multi_event,
        &Rig::registry(cfg, multi_audio_streams()),
    )
    .await
    .unwrap();

    let multi_in_en = rig.alt_library.join("Show/Season 01/S01E01.MULTi-TyHD.mkv");
    assert!(
        fs::try_exists(&multi_in_en).await.unwrap(),
        "multi fans out"
    );

    // 2. The English instance then imports its own native English release
    //    of the SAME episode. Both files carry English, so without a
    //    de-dup rule the English library would show S01E01 twice.
    let alt_series = rig.alt_storage.join("Show");
    let en_path = write_named_episode(&alt_series, "S01E01.EN-EDITH.mkv", "english").await;
    let en_event = sonarr_download_event_named(
        alt_series.to_str().unwrap(),
        en_path.to_str().unwrap(),
        "Season 01/S01E01.EN-EDITH.mkv",
    );
    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone();
    handle_sonarr_download(
        &alternate,
        &en_event,
        &Rig::registry(cfg, en_only_streams()),
    )
    .await
    .unwrap();

    // The native English release wins its own library...
    assert_eq!(
        fs::read_to_string(rig.alt_library.join("Show/Season 01/S01E01.EN-EDITH.mkv"))
            .await
            .unwrap(),
        "english"
    );
    assert!(
        !fs::try_exists(&multi_in_en).await.unwrap(),
        "the non-native MULTi link must be evicted, not left as a duplicate episode"
    );

    // ...and the French library still holds the MULTi release untouched.
    assert_eq!(
        fs::read_to_string(
            rig.primary_library
                .join("Show/Season 01/S01E01.MULTi-TyHD.mkv")
        )
        .await
        .unwrap(),
        "multi"
    );
}

#[tokio::test]
async fn sonarr_non_native_release_does_not_displace_incumbent_native_link() {
    let rig = Rig::new().await;

    // English instance already holds the native English release.
    let alt_series = rig.alt_storage.join("Show");
    let en_path = write_named_episode(&alt_series, "S01E01.EN-EDITH.mkv", "english").await;
    let en_event = sonarr_download_event_named(
        alt_series.to_str().unwrap(),
        en_path.to_str().unwrap(),
        "Season 01/S01E01.EN-EDITH.mkv",
    );
    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone();
    handle_sonarr_download(
        &alternate,
        &en_event,
        &Rig::registry(cfg, en_only_streams()),
    )
    .await
    .unwrap();

    // Now the French primary imports a MULTi release of the same episode.
    let primary_series = rig.primary_storage.join("Show");
    let multi_path = write_named_episode(&primary_series, "S01E01.MULTi-TyHD.mkv", "multi").await;
    let multi_event = sonarr_download_event_named(
        primary_series.to_str().unwrap(),
        multi_path.to_str().unwrap(),
        "Season 01/S01E01.MULTi-TyHD.mkv",
    );
    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    handle_sonarr_download(
        &primary,
        &multi_event,
        &Rig::registry(cfg, multi_audio_streams()),
    )
    .await
    .unwrap();

    // English library keeps its native file; the MULTi is skipped there.
    assert!(
        fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.EN-EDITH.mkv"))
            .await
            .unwrap()
    );
    assert!(
        !fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.MULTi-TyHD.mkv"))
            .await
            .unwrap(),
        "import order must not decide which release survives"
    );
    // French library gets the MULTi, as it is the only fr-capable file.
    assert!(fs::try_exists(
        rig.primary_library
            .join("Show/Season 01/S01E01.MULTi-TyHD.mkv")
    )
    .await
    .unwrap());
}

#[tokio::test]
async fn sonarr_upgrade_replaces_this_instances_own_link_even_when_renamed() {
    let rig = Rig::new().await;

    // Alternate imports an English release.
    let alt_series = rig.alt_storage.join("Show");
    let old = write_named_episode(&alt_series, "S01E01.OLD-GRP.mkv", "old").await;
    let old_event = sonarr_download_event_named(
        alt_series.to_str().unwrap(),
        old.to_str().unwrap(),
        "Season 01/S01E01.OLD-GRP.mkv",
    );
    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone();
    handle_sonarr_download(
        &alternate,
        &old_event,
        &Rig::registry(cfg, en_only_streams()),
    )
    .await
    .unwrap();
    assert!(
        fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.OLD-GRP.mkv"))
            .await
            .unwrap()
    );

    // Same instance re-imports the same episode under a DIFFERENT release
    // name. The upgrade unlink matches on the new name, so the old link is
    // still there — the instance must replace its own link, not skip.
    let new = write_named_episode(&alt_series, "S01E01.NEW-GRP.mkv", "new").await;
    let new_event = sonarr_download_event_named(
        alt_series.to_str().unwrap(),
        new.to_str().unwrap(),
        "Season 01/S01E01.NEW-GRP.mkv",
    );
    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone();
    handle_sonarr_download(
        &alternate,
        &new_event,
        &Rig::registry(cfg, en_only_streams()),
    )
    .await
    .unwrap();

    assert_eq!(
        fs::read_to_string(rig.alt_library.join("Show/Season 01/S01E01.NEW-GRP.mkv"))
            .await
            .unwrap(),
        "new"
    );
    assert!(
        !fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.OLD-GRP.mkv"))
            .await
            .unwrap(),
        "an instance must replace its own stale link, not leave a duplicate"
    );
}

// =====================================================================
// Two instances, one filename (MED-16)
//
// A ManualImport `copy` hardlinks one instance's download into the other's
// storage, so both import the same release under the same name. The English
// library then already holds that exact filename, linked to the other copy.
// =====================================================================

/// Production order: `ConfigRepo` loads instances `ORDER BY name`, so the
/// English instance is linked first. The rig declares French first.
fn en_first(mut cfg: Config) -> Config {
    cfg.instances.reverse();
    cfg
}

const MULTI_NAME: &str = "Show.Multi.S01E01.mkv";

async fn import_episode(
    instance: &crate::config::InstanceConfig,
    series: &Path,
    file: &Path,
    cfg: Config,
) -> Result<(), HandlerError> {
    let event = sonarr_download_event_named(
        series.to_str().unwrap(),
        file.to_str().unwrap(),
        &format!("Season 01/{MULTI_NAME}"),
    );
    handle_sonarr_download(instance, &event, &Rig::registry(cfg, multi_audio_streams())).await
}

/// Poldark S01, jobs 2857–2864: the French link was never made.
#[tokio::test]
async fn sonarr_primary_keeps_the_alternates_same_named_link_and_links_french() {
    let rig = Rig::new().await;
    let alt_series = rig.alt_storage.join("Show");
    let en_copy = write_named_episode(&alt_series, MULTI_NAME, "multi").await;
    let cfg = en_first(rig.config_sonarr());
    import_episode(&cfg.instances[0].clone(), &alt_series, &en_copy, cfg)
        .await
        .unwrap();

    let fr_series = rig.primary_storage.join("Show");
    fs::create_dir_all(fr_series.join("Season 01"))
        .await
        .unwrap();
    let fr_copy = fr_series.join("Season 01").join(MULTI_NAME);
    fs::hard_link(&en_copy, &fr_copy).await.unwrap();
    let cfg = en_first(rig.config_sonarr());
    import_episode(&cfg.instances[1].clone(), &fr_series, &fr_copy, cfg)
        .await
        .unwrap();

    let entry = PathBuf::from("Show/Season 01").join(MULTI_NAME);
    assert_eq!(
        fs::read_link(rig.alt_library.join(&entry)).await.unwrap(),
        en_copy,
        "the English library keeps its native instance's copy"
    );
    assert_eq!(
        fs::read_link(rig.primary_library.join(&entry))
            .await
            .unwrap(),
        fr_copy,
        "the French library gets its link"
    );
}

/// The mirror order: the French primary linked the file into both libraries
/// first, then the English instance imports its own copy under the same name.
#[tokio::test]
async fn sonarr_alternate_native_copy_replaces_the_primarys_same_named_link() {
    let rig = Rig::new().await;
    let fr_series = rig.primary_storage.join("Show");
    let fr_copy = write_named_episode(&fr_series, MULTI_NAME, "multi").await;
    let cfg = en_first(rig.config_sonarr());
    import_episode(&cfg.instances[1].clone(), &fr_series, &fr_copy, cfg)
        .await
        .unwrap();

    let alt_series = rig.alt_storage.join("Show");
    fs::create_dir_all(alt_series.join("Season 01"))
        .await
        .unwrap();
    let en_copy = alt_series.join("Season 01").join(MULTI_NAME);
    fs::hard_link(&fr_copy, &en_copy).await.unwrap();
    let cfg = en_first(rig.config_sonarr());
    import_episode(&cfg.instances[0].clone(), &alt_series, &en_copy, cfg)
        .await
        .unwrap();

    let entry = PathBuf::from("Show/Season 01").join(MULTI_NAME);
    assert_eq!(
        fs::read_link(rig.alt_library.join(&entry)).await.unwrap(),
        en_copy,
        "the native instance's copy wins its own library"
    );
    assert_eq!(
        fs::read_link(rig.primary_library.join(&entry))
            .await
            .unwrap(),
        fr_copy,
        "the French library is untouched"
    );
}

/// Something multilinguarr cannot identify, a plain file rather than a link,
/// already holds the English name. English fails, and French must still link.
#[tokio::test]
async fn sonarr_primary_links_every_library_even_when_one_target_fails() {
    let rig = Rig::new().await;
    let blocker = rig.alt_library.join("Show/Season 01").join(MULTI_NAME);
    fs::create_dir_all(blocker.parent().unwrap()).await.unwrap();
    fs::write(&blocker, "not ours").await.unwrap();

    let fr_series = rig.primary_storage.join("Show");
    let fr_copy = write_named_episode(&fr_series, MULTI_NAME, "multi").await;
    let cfg = en_first(rig.config_sonarr());
    let err = import_episode(&cfg.instances[1].clone(), &fr_series, &fr_copy, cfg)
        .await
        .unwrap_err();

    assert!(
        matches!(
            err,
            HandlerError::Link(crate::link::LinkError::AlreadyExists { .. })
        ),
        "the job still fails, so it is counted and alerted: {err}"
    );
    assert!(
        fs::try_exists(rig.primary_library.join("Show/Season 01").join(MULTI_NAME))
            .await
            .unwrap(),
        "the French link is made even though English failed first"
    );
    assert_eq!(
        fs::read_to_string(&blocker).await.unwrap(),
        "not ours",
        "an entry multilinguarr cannot identify is never removed"
    );
}

#[tokio::test]
async fn radarr_primary_links_every_library_even_when_one_target_fails() {
    let rig = Rig::new().await;
    // A real directory, not a link, already holds the English folder name.
    fs::create_dir_all(rig.alt_library.join("Movie (2024)"))
        .await
        .unwrap();

    let folder = rig.primary_storage.join("Movie (2024)");
    write_movie_file(&folder, "multi").await;
    let cfg = en_first(rig.config_radarr());
    let primary = cfg.instances[1].clone();
    let file_path = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap());
    let err = handle_radarr_download(&primary, &event, &Rig::registry(cfg, multi_audio_streams()))
        .await
        .unwrap_err();

    assert!(
        matches!(
            err,
            HandlerError::Link(crate::link::LinkError::AlreadyExists { .. })
        ),
        "{err}"
    );
    assert!(
        fs::try_exists(rig.primary_library.join("Movie (2024)/movie.mkv"))
            .await
            .unwrap(),
        "the French link is made even though English failed first"
    );
}

// ----- MED-2: a delete never destroys what a sibling owns -----

/// The alternate's Sonarr record for tvdb 81189, holding
/// `episode_file_count` files of its own, and its DELETE expected
/// exactly `delete_times` times.
async fn mount_sonarr_series_on_alt(
    server: &MockServer,
    episode_file_count: u32,
    delete_times: u64,
) {
    let series_body = json!([{
        "id": 7,
        "title": "Show",
        "tvdbId": 81189,
        "qualityProfileId": 1,
        "seasonFolder": true,
        "monitored": true,
        "seasons": [],
        "statistics": { "episodeFileCount": episode_file_count }
    }]);
    Mock::given(method("GET"))
        .and(path("/api/v3/series"))
        .and(query_param("tvdbId", "81189"))
        .and(header("X-Api-Key", "k2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(series_body))
        .mount(server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v3/series/7"))
        .respond_with(ResponseTemplate::new(200))
        .expect(delete_times)
        .mount(server)
        .await;
}

#[tokio::test]
async fn primary_movie_delete_spares_a_sibling_that_holds_its_own_file() {
    let rig = Rig::new().await;
    let folder_name = "Both (2024)";
    let fr_folder = rig.primary_storage.join(folder_name);
    let en_folder = rig.alt_storage.join(folder_name);
    write_movie_file(&fr_folder, "fr").await;
    write_movie_file(&en_folder, "en").await;

    let cfg = rig.config_radarr();
    let primary = cfg.instances[0].clone();
    crate::link::LinkManager::from_instance(&cfg.instances[0])
        .link_movie_from(&fr_folder, folder_name)
        .await
        .unwrap();
    crate::link::LinkManager::from_instance(&cfg.instances[1])
        .link_movie_from(&en_folder, folder_name)
        .await
        .unwrap();
    let registry = Rig::registry(cfg, multi_audio_streams());

    // radarr-en grabbed its own copy: the record is not the cascade's.
    mount_radarr_lookup_existing(&rig.alt_server, "k2", 555, true).await;
    mount_radarr_delete(&rig.alt_server, 555, 0).await;

    handle_radarr_movie_delete(
        &primary,
        &radarr_movie_delete_event(true, fr_folder.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    assert!(!fs::try_exists(rig.primary_library.join(folder_name))
        .await
        .unwrap());
    assert!(fs::try_exists(en_folder.join("movie.mkv")).await.unwrap());
    assert!(
        fs::try_exists(rig.alt_library.join(folder_name).join("movie.mkv"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn primary_series_delete_spares_a_sibling_that_holds_its_own_episodes() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "ep").await;
    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let registry = Rig::registry(cfg, multi_audio_streams());

    mount_sonarr_series_on_alt(&rig.alt_server, 3, 0).await;

    handle_sonarr_series_delete(
        &primary,
        &sonarr_series_delete_event(true, series_dir.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn primary_series_delete_spares_a_sibling_whose_file_count_is_unknown() {
    // A record without `statistics` cannot prove it owns nothing, so
    // the cascade leaves it alone rather than guess.
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Show");
    write_episode_file(&series_dir, "ep").await;
    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let registry = Rig::registry(cfg, multi_audio_streams());

    Mock::given(method("GET"))
        .and(path("/api/v3/series"))
        .and(query_param("tvdbId", "81189"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 7, "title": "Show", "tvdbId": 81189, "qualityProfileId": 1,
            "seasonFolder": true, "monitored": true, "seasons": []
        }])))
        .mount(&rig.alt_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v3/series/7"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&rig.alt_server)
        .await;

    handle_sonarr_series_delete(
        &primary,
        &sonarr_series_delete_event(true, series_dir.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn alternate_series_delete_keeps_links_into_foreign_storage() {
    let rig = Rig::new().await;
    let fr_series = rig.primary_storage.join("Show");
    write_episode_file(&fr_series, "fr").await;
    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone();
    crate::link::LinkManager::from_instance(&cfg.instances[1])
        .link_episode_from(
            &fr_series.join("Season 01/S01E01.mkv"),
            Path::new("Show/Season 01/S01E01.mkv"),
        )
        .await
        .unwrap();
    let registry = Rig::registry(cfg, multi_audio_streams());

    handle_sonarr_series_delete(
        &alternate,
        &sonarr_series_delete_event(true, rig.alt_storage.join("Show").to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    assert!(
        fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn alternate_episode_delete_keeps_a_link_into_foreign_storage() {
    let rig = Rig::new().await;
    let fr_series = rig.primary_storage.join("Show");
    write_episode_file(&fr_series, "fr").await;
    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone();
    crate::link::LinkManager::from_instance(&cfg.instances[1])
        .link_episode_from(
            &fr_series.join("Season 01/S01E01.mkv"),
            Path::new("Show/Season 01/S01E01.mkv"),
        )
        .await
        .unwrap();
    let registry = Rig::registry(cfg, multi_audio_streams());

    handle_sonarr_episode_file_delete(
        &alternate,
        &sonarr_episode_file_delete_event(
            rig.alt_storage.join("Show").to_str().unwrap(),
            "Season 01/S01E01.mkv",
        ),
        &registry,
    )
    .await
    .unwrap();

    assert!(
        fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn alternate_series_delete_removes_its_own_links_and_keeps_foreign_ones() {
    let rig = Rig::new().await;
    let fr_series = rig.primary_storage.join("Show");
    let en_series = rig.alt_storage.join("Show");
    write_episode_file(&fr_series, "fr").await;
    fs::create_dir_all(en_series.join("Season 01"))
        .await
        .unwrap();
    fs::write(en_series.join("Season 01/S01E02.mkv"), "en")
        .await
        .unwrap();
    let cfg = rig.config_sonarr();
    let alternate = cfg.instances[1].clone();
    let alt_mgr = crate::link::LinkManager::from_instance(&cfg.instances[1]);
    alt_mgr
        .link_episode_from(
            &fr_series.join("Season 01/S01E01.mkv"),
            Path::new("Show/Season 01/S01E01.mkv"),
        )
        .await
        .unwrap();
    alt_mgr
        .link_episode(Path::new("Show/Season 01/S01E02.mkv"))
        .await
        .unwrap();
    let registry = Rig::registry(cfg, multi_audio_streams());

    handle_sonarr_series_delete(
        &alternate,
        &sonarr_series_delete_event(true, en_series.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    assert!(
        fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
    assert!(
        !fs::try_exists(rig.alt_library.join("Show/Season 01/S01E02.mkv"))
            .await
            .unwrap()
    );
}

/// A sibling kept by the cascade keeps its own links too: a primary
/// delete takes only the links into the primary's storage, whatever
/// order the directory lists them in.
#[tokio::test]
async fn primary_series_delete_keeps_the_siblings_own_links_in_a_mixed_folder() {
    let rig = Rig::new().await;
    let fr_series = rig.primary_storage.join("Show");
    let en_series = rig.alt_storage.join("Show");
    write_episode_file(&fr_series, "fr").await;
    fs::create_dir_all(en_series.join("Season 01"))
        .await
        .unwrap();
    fs::write(en_series.join("Season 01/S01E02.mkv"), "en")
        .await
        .unwrap();
    let cfg = rig.config_sonarr();
    let primary = cfg.instances[0].clone();
    let alt_mgr = crate::link::LinkManager::from_instance(&cfg.instances[1]);
    alt_mgr
        .link_episode_from(
            &fr_series.join("Season 01/S01E01.mkv"),
            Path::new("Show/Season 01/S01E01.mkv"),
        )
        .await
        .unwrap();
    alt_mgr
        .link_episode(Path::new("Show/Season 01/S01E02.mkv"))
        .await
        .unwrap();
    let registry = Rig::registry(cfg, multi_audio_streams());
    mount_sonarr_series_on_alt(&rig.alt_server, 1, 0).await;

    handle_sonarr_series_delete(
        &primary,
        &sonarr_series_delete_event(true, fr_series.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    assert!(
        !fs::try_exists(rig.alt_library.join("Show/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
    assert!(
        fs::try_exists(rig.alt_library.join("Show/Season 01/S01E02.mkv"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn alternate_movie_delete_keeps_a_link_into_foreign_storage() {
    let rig = Rig::new().await;
    let fr_folder = rig.primary_storage.join("Shared (2024)");
    write_movie_file(&fr_folder, "fr").await;
    let cfg = rig.config_radarr();
    let alternate = cfg.instances[1].clone();
    let alt_mgr = crate::link::LinkManager::from_instance(&cfg.instances[1]);
    alt_mgr
        .link_movie_from(&fr_folder, "Shared (2024)")
        .await
        .unwrap();
    let registry = Rig::registry(cfg, en_only_streams());

    handle_radarr_movie_delete(
        &alternate,
        &radarr_movie_delete_event(
            true,
            rig.alt_storage.join("Shared (2024)").to_str().unwrap(),
        ),
        &registry,
    )
    .await
    .unwrap();

    assert!(
        fs::try_exists(rig.alt_library.join("Shared (2024)/movie.mkv"))
            .await
            .unwrap()
    );
}

// =====================================================================
// MED-111 — tag-routed library roots
// =====================================================================

/// Give both instances a `kids` route; answers the two kids roots
/// (primary, alternate).
fn with_kids_routes(rig: &Rig, cfg: &mut Config) -> (PathBuf, PathBuf) {
    let roots = (
        rig.tmp.path().join("kids-fr-library"),
        rig.tmp.path().join("kids-en-library"),
    );
    for (instance, root) in cfg.instances.iter_mut().zip([&roots.0, &roots.1]) {
        instance.library_routes = vec![LibraryRoute {
            tag: "kids".to_owned(),
            library_path: root.clone(),
            propagate_add: true,
        }];
    }
    roots
}

fn tagged(mut event: RadarrDownload, tags: &[&str]) -> RadarrDownload {
    if let Some(movie) = event.movie.as_mut() {
        movie.tags = tags.iter().map(|t| (*t).to_owned()).collect();
    }
    event
}

#[tokio::test]
async fn radarr_kids_title_links_only_under_the_kids_roots() {
    let rig = Rig::new().await;
    let folder = rig.primary_storage.join("Cars (2006)");
    write_movie_file(&folder, "video").await;
    let mut cfg = rig.config_radarr();
    let (kids_fr, kids_en) = with_kids_routes(&rig, &mut cfg);
    let primary = cfg.instances[0].clone();
    let file_path = folder.join("movie.mkv");
    let event = tagged(
        radarr_download_event(folder.to_str().unwrap(), file_path.to_str().unwrap()),
        &["Kids"],
    );
    let registry = Rig::registry(cfg, multi_audio_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    let rel = "Cars (2006)/movie.mkv";
    assert_eq!(
        fs::read_to_string(kids_fr.join(rel)).await.unwrap(),
        "video"
    );
    assert_eq!(
        fs::read_to_string(kids_en.join(rel)).await.unwrap(),
        "video"
    );
    assert!(!fs::try_exists(rig.primary_library.join("Cars (2006)"))
        .await
        .unwrap());
    assert!(!fs::try_exists(rig.alt_library.join("Cars (2006)"))
        .await
        .unwrap());
}

#[tokio::test]
async fn radarr_retagged_title_moves_out_of_the_default_root_and_leaves_others_alone() {
    let rig = Rig::new().await;
    let folder = rig.primary_storage.join("Cars (2006)");
    write_movie_file(&folder, "video").await;
    let other = rig.primary_storage.join("Heat (1995)");
    write_movie_file(&other, "heat").await;
    let mut cfg = rig.config_radarr();
    let (kids_fr, _) = with_kids_routes(&rig, &mut cfg);
    let primary = cfg.instances[0].clone();
    let registry = Rig::registry(cfg, multi_audio_streams());

    // Both linked untagged first, as before the kids tag existed.
    for f in [&folder, &other] {
        let file = f.join("movie.mkv");
        let event = radarr_download_event(f.to_str().unwrap(), file.to_str().unwrap());
        handle_radarr_download(&primary, &event, &registry)
            .await
            .unwrap();
    }
    assert!(fs::try_exists(rig.primary_library.join("Cars (2006)"))
        .await
        .unwrap());

    // A plain re-import, not an upgrade: the prune alone must move it.
    let file = folder.join("movie.mkv");
    let event = tagged(
        radarr_download_event(folder.to_str().unwrap(), file.to_str().unwrap()),
        &["kids"],
    );
    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    assert!(fs::try_exists(kids_fr.join("Cars (2006)/movie.mkv"))
        .await
        .unwrap());
    assert!(!fs::try_exists(rig.primary_library.join("Cars (2006)"))
        .await
        .unwrap());
    assert!(!fs::try_exists(rig.alt_library.join("Cars (2006)"))
        .await
        .unwrap());
    assert!(
        fs::try_exists(rig.primary_library.join("Heat (1995)/movie.mkv"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn radarr_delete_finds_a_link_under_a_route_whatever_the_event_tags() {
    let rig = Rig::new().await;
    let folder = rig.primary_storage.join("Cars (2006)");
    write_movie_file(&folder, "video").await;
    let mut cfg = rig.config_radarr();
    let (kids_fr, kids_en) = with_kids_routes(&rig, &mut cfg);
    let primary = cfg.instances[0].clone();
    let file = folder.join("movie.mkv");
    let event = tagged(
        radarr_download_event(folder.to_str().unwrap(), file.to_str().unwrap()),
        &["kids"],
    );
    let registry = Rig::registry(cfg, multi_audio_streams());
    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();
    assert!(fs::try_exists(kids_en.join("Cars (2006)")).await.unwrap());

    // The tag was removed before the delete: the event carries none.
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    handle_radarr_movie_delete(
        &primary,
        &radarr_movie_delete_event(true, folder.to_str().unwrap()),
        &registry,
    )
    .await
    .unwrap();

    assert!(!fs::try_exists(kids_fr.join("Cars (2006)")).await.unwrap());
    assert!(!fs::try_exists(kids_en.join("Cars (2006)")).await.unwrap());
}

#[tokio::test]
async fn radarr_cross_add_carries_only_the_routed_tag() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Cars (2006)");
    write_movie_file(&folder, "fr-video").await;
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    Mock::given(method("GET"))
        .and(path("/api/v3/tag"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "id": 3, "label": "4k" }])))
        .mount(&rig.alt_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v3/tag"))
        .and(body_partial_json(json!({ "label": "kids" })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 5, "label": "kids" })))
        .expect(1)
        .mount(&rig.alt_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v3/movie"))
        .and(body_partial_json(json!({ "tmdbId": 42, "tags": [5] })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": 999, "title": "Test Movie", "year": 2024, "tmdbId": 42,
            "qualityProfileId": 7, "hasFile": false
        })))
        .expect(1)
        .mount(&rig.alt_server)
        .await;

    let mut cfg = rig.config_radarr();
    with_kids_routes(&rig, &mut cfg);
    let primary = cfg.instances[0].clone();
    let file = folder.join("movie.mkv");
    let event = tagged(
        radarr_download_event(folder.to_str().unwrap(), file.to_str().unwrap()),
        &["4k", "kids"],
    );
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();
}

/// MED-114: the primary's kids route keeps its titles in French only.
fn french_only_kids(cfg: &mut Config) {
    cfg.instances[0].library_routes[0].propagate_add = false;
}

#[tokio::test]
async fn radarr_kids_title_on_a_french_only_route_is_not_cross_added() {
    let rig = Rig::new().await;
    let folder = rig.primary_storage.join("Cars (2006)");
    write_movie_file(&folder, "fr-video").await;
    let mut cfg = rig.config_radarr();
    let (kids_fr, _) = with_kids_routes(&rig, &mut cfg);
    french_only_kids(&mut cfg);
    let primary = cfg.instances[0].clone();
    let file = folder.join("movie.mkv");
    let event = tagged(
        radarr_download_event(folder.to_str().unwrap(), file.to_str().unwrap()),
        &["Kids"],
    );
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    assert!(fs::try_exists(kids_fr.join("Cars (2006)/movie.mkv"))
        .await
        .unwrap());
    assert!(rig.alt_server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn radarr_untagged_title_still_cross_adds_beside_a_french_only_route() {
    let rig = Rig::new().await;
    mount_radarr_source_movie(&rig.primary_server, "k1", 1).await;
    let folder = rig.primary_storage.join("Heat (1995)");
    write_movie_file(&folder, "fr-video").await;
    mount_radarr_lookup_empty(&rig.alt_server, "k2").await;
    mount_radarr_quality_and_root(&rig.alt_server).await;
    Mock::given(method("GET"))
        .and(path("/api/v3/tag"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&rig.alt_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v3/movie"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": 999, "title": "Test Movie", "year": 2024, "tmdbId": 42,
            "qualityProfileId": 7, "hasFile": false
        })))
        .expect(1)
        .mount(&rig.alt_server)
        .await;

    let mut cfg = rig.config_radarr();
    with_kids_routes(&rig, &mut cfg);
    french_only_kids(&mut cfg);
    let primary = cfg.instances[0].clone();
    let file = folder.join("movie.mkv");
    let event = radarr_download_event(folder.to_str().unwrap(), file.to_str().unwrap());
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_radarr_download(&primary, &event, &registry)
        .await
        .unwrap();
}

#[tokio::test]
async fn sonarr_kids_series_on_a_french_only_route_is_not_cross_added() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Bluey (2018)");
    write_episode_file(&series_dir, "fr-only").await;
    let mut cfg = rig.config_sonarr();
    let (kids_fr, _) = with_kids_routes(&rig, &mut cfg);
    french_only_kids(&mut cfg);
    let primary = cfg.instances[0].clone();
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let mut event =
        sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    event.series.as_mut().unwrap().tags = vec!["kids".to_owned()];
    let registry = Rig::registry(cfg, fr_only_streams());

    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    assert!(
        fs::try_exists(kids_fr.join("Bluey (2018)/Season 01/S01E01.mkv"))
            .await
            .unwrap()
    );
    assert!(rig.alt_server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn sonarr_kids_episode_moves_from_the_default_root_alone() {
    let rig = Rig::new().await;
    let series_dir = rig.primary_storage.join("Bluey (2018)");
    write_episode_file(&series_dir, "ep1").await;
    let second = series_dir.join("Season 01/S01E02.mkv");
    fs::write(&second, "ep2").await.unwrap();
    let mut cfg = rig.config_sonarr();
    let (kids_fr, _) = with_kids_routes(&rig, &mut cfg);
    let primary = cfg.instances[0].clone();
    let registry = Rig::registry(cfg, multi_audio_streams());

    // Two episodes linked before the tag; then E01 is re-imported tagged.
    let episode_path = series_dir.join("Season 01/S01E01.mkv");
    let untagged =
        sonarr_download_event(series_dir.to_str().unwrap(), episode_path.to_str().unwrap());
    handle_sonarr_download(&primary, &untagged, &registry)
        .await
        .unwrap();
    let mut e02 = sonarr_download_event(series_dir.to_str().unwrap(), second.to_str().unwrap());
    e02.episodes[0].episode_number = 2;
    e02.episode_file.as_mut().unwrap().relative_path = Some("Season 01/S01E02.mkv".to_owned());
    handle_sonarr_download(&primary, &e02, &registry)
        .await
        .unwrap();

    let mut event = untagged.clone();
    event.series.as_mut().unwrap().tags = vec!["kids".to_owned()];
    handle_sonarr_download(&primary, &event, &registry)
        .await
        .unwrap();

    let e01 = "Bluey (2018)/Season 01/S01E01.mkv";
    let e02 = "Bluey (2018)/Season 01/S01E02.mkv";
    assert!(fs::try_exists(kids_fr.join(e01)).await.unwrap());
    assert!(!fs::try_exists(rig.primary_library.join(e01)).await.unwrap());
    // The sweep moves the rest; one import moves only its own episode.
    assert!(fs::try_exists(rig.primary_library.join(e02)).await.unwrap());
}
