//! Sonarr v3 API client.

use serde::{Deserialize, Serialize};

use super::common::{
    resolve_tag_ids, AddOutcome, CustomFormat, Language, MediaQuality, QualityProfile, RootFolder,
    Tag, PATH_TAG,
};
use super::error::ArrError;
use super::http::HttpCore;

const PATH_SERIES: &str = "/api/v3/series";
const PATH_EPISODE_FILE: &str = "/api/v3/episodefile";
const PATH_QUALITY_PROFILE: &str = "/api/v3/qualityprofile";
const PATH_ROOT_FOLDER: &str = "/api/v3/rootfolder";
const PATH_COMMAND: &str = "/api/v3/command";

/// An episode file — used for audio language detection.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpisodeFile {
    pub id: u32,
    pub series_id: u32,
    #[serde(default)]
    pub season_number: Option<u32>,
    #[serde(default)]
    pub relative_path: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    pub quality: MediaQuality,
    #[serde(default)]
    pub languages: Vec<Language>,
    #[serde(default)]
    pub custom_formats: Vec<CustomFormat>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeasonInfo {
    pub season_number: u32,
    pub monitored: bool,
    /// Read from Sonarr, never sent: an add request carries the flag only.
    #[serde(default, skip_serializing)]
    pub statistics: Option<SeasonStatistics>,
}

/// The part of a season's `statistics` the cross-instance add reads.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeasonStatistics {
    pub episode_file_count: u32,
}

/// A full series record as returned by Sonarr.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SonarrSeries {
    pub id: u32,
    pub title: String,
    #[serde(default)]
    pub year: Option<u32>,
    pub tvdb_id: u32,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub root_folder_path: Option<String>,
    pub quality_profile_id: u32,
    pub season_folder: bool,
    pub monitored: bool,
    #[serde(default)]
    pub seasons: Vec<SeasonInfo>,
    /// The series' original language, in this Sonarr's language ids.
    #[serde(default)]
    pub original_language: Option<Language>,
    /// Absent when Sonarr leaves it out; the delete cascade then cannot
    /// prove the series holds no files of its own.
    #[serde(default)]
    pub statistics: Option<SeriesStatistics>,
    /// Tag ids; [`SonarrClient::tags`] maps them to labels.
    #[serde(default)]
    pub tags: Vec<u32>,
}

/// The part of a series' `statistics` the delete cascade reads.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesStatistics {
    pub episode_file_count: u32,
}

/// Payload for `POST /api/v3/series`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddSeriesRequest {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    pub tvdb_id: u32,
    pub quality_profile_id: u32,
    pub root_folder_path: String,
    pub season_folder: bool,
    pub monitored: bool,
    pub seasons: Vec<SeasonInfo>,
    /// Tag ids on this Sonarr.
    pub tags: Vec<u32>,
    pub add_options: AddSeriesOptions,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddSeriesOptions {
    pub search_for_missing_episodes: bool,
}

#[derive(Debug, Clone)]
pub struct SonarrClient {
    http: HttpCore,
}

impl SonarrClient {
    #[must_use]
    pub fn new(http: HttpCore) -> Self {
        Self { http }
    }

    #[must_use]
    pub fn instance(&self) -> &str {
        self.http.instance()
    }

    /// Fetch all series from the Sonarr instance.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn list_series(&self) -> Result<Vec<SonarrSeries>, ArrError> {
        self.http.get_json(PATH_SERIES).await
    }

    /// Fetch a series by TVDB id. Returns `Ok(None)` if no match found.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn get_series_by_tvdb_id(
        &self,
        tvdb_id: u32,
    ) -> Result<Option<SonarrSeries>, ArrError> {
        let endpoint = format!("{PATH_SERIES}?tvdbId={tvdb_id}");
        let series: Vec<SonarrSeries> = self.http.get_json(&endpoint).await?;
        Ok(series.into_iter().next())
    }

    /// Add a series. 409 on POST is resolved via `get_series_by_tvdb_id`
    /// and returned as `AddOutcome::AlreadyExisted`; if the lookup
    /// finds nothing the 409 propagates (different unique constraint).
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn add_series(
        &self,
        req: &AddSeriesRequest,
    ) -> Result<AddOutcome<SonarrSeries>, ArrError> {
        match self
            .http
            .post_json::<_, SonarrSeries>(PATH_SERIES, req)
            .await
        {
            Ok(series) => Ok(AddOutcome::Created(series)),
            Err(ArrError::Conflict {
                instance,
                endpoint,
                body,
            }) => match self.get_series_by_tvdb_id(req.tvdb_id).await? {
                Some(existing) => Ok(AddOutcome::AlreadyExisted(existing)),
                None => Err(ArrError::Conflict {
                    instance,
                    endpoint,
                    body,
                }),
            },
            Err(err) => Err(err),
        }
    }

    /// Delete a series by its Sonarr internal id.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network or HTTP failure.
    pub async fn delete_series(&self, id: u32, delete_files: bool) -> Result<(), ArrError> {
        let endpoint = format!("{PATH_SERIES}/{id}?deleteFiles={delete_files}");
        self.http.delete(&endpoint).await
    }

    /// Monitor one season of a series. Returns `Ok(false)` when the series
    /// has no such season yet.
    ///
    /// The series goes back as the raw resource Sonarr served, with only that
    /// season's flag changed: a typed round-trip would drop every field this
    /// client does not model (tags, `monitorNewItems`, …) and Sonarr's PUT
    /// replaces the whole resource. Sonarr monitors the season's episodes
    /// along with it, as the UI's season toggle does.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn monitor_season(
        &self,
        series_id: u32,
        season_number: u32,
    ) -> Result<bool, ArrError> {
        let endpoint = format!("{PATH_SERIES}/{series_id}");
        let mut series: serde_json::Value = self.http.get_json(&endpoint).await?;
        let season = series
            .get_mut("seasons")
            .and_then(serde_json::Value::as_array_mut)
            .and_then(|seasons| {
                seasons.iter_mut().find(|s| {
                    s.get("seasonNumber").and_then(serde_json::Value::as_u64)
                        == Some(u64::from(season_number))
                })
            });
        let Some(season) = season else {
            return Ok(false);
        };
        season["monitored"] = serde_json::Value::Bool(true);
        let _: serde_json::Value = self.http.put_json(&endpoint, &series).await?;
        Ok(true)
    }

    /// Ask Sonarr to search every monitored episode of one season.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn search_season(&self, series_id: u32, season_number: u32) -> Result<(), ArrError> {
        let body = serde_json::json!({
            "name": "SeasonSearch",
            "seriesId": series_id,
            "seasonNumber": season_number,
        });
        let _: serde_json::Value = self.http.post_json(PATH_COMMAND, &body).await?;
        Ok(())
    }

    /// Ask Sonarr to refresh a series from its metadata source, which lists
    /// any season it did not know yet.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn refresh_series(&self, series_id: u32) -> Result<(), ArrError> {
        let body = serde_json::json!({ "name": "RefreshSeries", "seriesId": series_id });
        let _: serde_json::Value = self.http.post_json(PATH_COMMAND, &body).await?;
        Ok(())
    }

    /// Fetch all episode files for a given series.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn list_episode_files(&self, series_id: u32) -> Result<Vec<EpisodeFile>, ArrError> {
        let endpoint = format!("{PATH_EPISODE_FILE}?seriesId={series_id}");
        self.http.get_json(&endpoint).await
    }

    /// Fetch available quality profiles.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn quality_profiles(&self) -> Result<Vec<QualityProfile>, ArrError> {
        self.http.get_json(PATH_QUALITY_PROFILE).await
    }

    /// Fetch configured root folders.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn root_folders(&self) -> Result<Vec<RootFolder>, ArrError> {
        self.http.get_json(PATH_ROOT_FOLDER).await
    }

    /// Every tag on this instance.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn tags(&self) -> Result<Vec<Tag>, ArrError> {
        self.http.get_json(PATH_TAG).await
    }

    /// The ids of these tag labels, creating any this instance lacks.
    ///
    /// # Errors
    ///
    /// Returns `ArrError` on network, HTTP, or deserialization failure.
    pub async fn resolve_tag_ids(&self, labels: &[String]) -> Result<Vec<u32>, ArrError> {
        resolve_tag_ids(&self.http, labels).await
    }
}
